use std::collections::HashMap;

use zbus::{OwnedVariant, Variant};

/// Prefix shared by all MPRIS D-Bus bus names.
pub const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";

/// Standard MPRIS object path.
pub const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";

/// MPRIS player D-Bus interface name.
pub const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";

/// Playback state reported by an MPRIS player.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaybackStatus {
    #[default]
    Stopped,
    Playing,
    Paused,
}

/// Snapshot of the active MPRIS media player.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaState {
    pub player_name: Option<String>,
    pub title: String,
    pub artist: String,
    pub art_url: Option<String>,
    pub status: PlaybackStatus,
}

/// Media transport commands sent from the UI to the D-Bus runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MediaCommand {
    PlayPause,
    Next,
    Previous,
}

impl MediaCommand {
    /// Return the D-Bus method name on `org.mpris.MediaPlayer2.Player`.
    pub fn dbus_method(&self) -> &'static str {
        match self {
            Self::PlayPause => "PlayPause",
            Self::Next => "Next",
            Self::Previous => "Previous",
        }
    }
}

/// Map an MPRIS `PlaybackStatus` string to [`PlaybackStatus`].
pub fn playback_status_from_str(s: &str) -> PlaybackStatus {
    match s {
        "Playing" => PlaybackStatus::Playing,
        "Paused" => PlaybackStatus::Paused,
        _ => PlaybackStatus::Stopped,
    }
}

/// Format the media pill label, truncating cleanly to at most `max_chars` characters.
pub fn format_media_label(state: &MediaState, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if state.player_name.is_none() || state.title.is_empty() {
        return "No Media".to_string();
    }
    let full = if state.artist.is_empty() {
        state.title.clone()
    } else {
        format!("{} — {}", state.artist, state.title)
    };
    if full.chars().count() <= max_chars {
        full
    } else {
        let mut out: String = full.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Extract `(title, artist, art_url)` from an MPRIS `Metadata` property dictionary.
pub fn extract_metadata(
    metadata: &HashMap<String, OwnedVariant>,
) -> (String, String, Option<String>) {
    let title = metadata
        .get("xesam:title")
        .and_then(|v| <&str>::try_from(v).ok())
        .map(str::to_owned)
        .unwrap_or_default();
    let artist = metadata
        .get("xesam:artist")
        .and_then(|v| Vec::<String>::try_from(v.clone()).ok())
        .map(|artists| artists.join(", "))
        .unwrap_or_default();
    let art_url = metadata
        .get("mpris:artUrl")
        .and_then(|v| <&str>::try_from(v).ok())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (title, artist, art_url)
}

/// Apply MPRIS `Player` properties into `state`, returning `true` if `state` changed.
pub(crate) fn apply_mpris_properties<'a, I>(state: &mut MediaState, props: I) -> bool
where
    I: IntoIterator<Item = (&'a str, &'a Variant<'a>)>,
{
    let before = state.clone();
    for (key, value) in props {
        match key {
            "PlaybackStatus" => {
                if let Ok(status_str) = <&str>::try_from(value) {
                    state.status = playback_status_from_str(status_str);
                }
            }
            "Metadata" => {
                if let Some(map) = value
                    .try_to_owned()
                    .ok()
                    .and_then(|ov| HashMap::<String, OwnedVariant>::try_from(ov).ok())
                {
                    let (title, artist, art_url) = extract_metadata(&map);
                    state.title = title;
                    state.artist = artist;
                    state.art_url = art_url;
                }
            }
            _ => {}
        }
    }
    *state != before
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpris_formats_and_truncates_artist_title_and_handles_no_media() {
        let empty = MediaState::default();
        assert_eq!(format_media_label(&empty, 36), "No Media");
        assert_eq!(format_media_label(&empty, 0), "");

        let untitled = MediaState {
            player_name: Some("org.mpris.MediaPlayer2.mpv".into()),
            title: String::new(),
            artist: "Artist".into(),
            art_url: None,
            status: PlaybackStatus::Paused,
        };
        assert_eq!(format_media_label(&untitled, 36), "No Media");

        let title_only = MediaState {
            player_name: Some("org.mpris.MediaPlayer2.mpv".into()),
            title: "Track One".into(),
            artist: String::new(),
            art_url: None,
            status: PlaybackStatus::Playing,
        };
        assert_eq!(format_media_label(&title_only, 36), "Track One");
        assert_eq!(format_media_label(&title_only, 5), "Trac…");
        assert_eq!(format_media_label(&title_only, 1), "…");

        let artist_title = MediaState {
            player_name: Some("org.mpris.MediaPlayer2.spotify".into()),
            title: "Long Song Title".into(),
            artist: "The Band".into(),
            art_url: Some("file:///tmp/art.png".into()),
            status: PlaybackStatus::Playing,
        };
        assert_eq!(format_media_label(&artist_title, 36), "The Band — Long Song Title");
        let truncated = format_media_label(&artist_title, 12);
        assert_eq!(truncated, "The Band — …");
        assert_eq!(truncated.chars().count(), 12);

        assert_eq!(playback_status_from_str("Playing"), PlaybackStatus::Playing);
        assert_eq!(playback_status_from_str("Paused"), PlaybackStatus::Paused);
        assert_eq!(playback_status_from_str("Stopped"), PlaybackStatus::Stopped);
        assert_eq!(playback_status_from_str("Other"), PlaybackStatus::Stopped);

        let mut metadata = HashMap::new();
        metadata.insert(
            "xesam:title".to_string(),
            OwnedVariant::from(zbus::wire::Str::from("Nightcall")),
        );
        let artists = zbus::wire::Array::from(vec!["Kavinsky", "Guy-Man"]);
        metadata.insert("xesam:artist".to_string(), OwnedVariant::try_from(artists).unwrap());
        metadata.insert(
            "mpris:artUrl".to_string(),
            OwnedVariant::from(zbus::wire::Str::from("https://example.com/cover.jpg")),
        );
        let (title, artist, art_url) = extract_metadata(&metadata);
        assert_eq!(title, "Nightcall");
        assert_eq!(artist, "Kavinsky, Guy-Man");
        assert_eq!(art_url.as_deref(), Some("https://example.com/cover.jpg"));
    }
}
