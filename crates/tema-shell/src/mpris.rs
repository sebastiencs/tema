use std::{collections::HashMap, time::Instant};

use tema_dbus::wire::Value;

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

/// Summary of one discovered MPRIS player for the multi-player switcher.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MediaPlayerSummary {
    pub bus_name: String,
    pub display_name: String,
    pub status: PlaybackStatus,
    pub title: String,
}

/// Snapshot of the active MPRIS media player and all discovered players.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaState {
    pub player_name: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: Option<String>,
    pub track_id: Option<String>,
    pub length_us: Option<u64>,
    pub position_us: u64,
    pub position_sampled_at: Option<Instant>,
    pub can_seek: bool,
    pub status: PlaybackStatus,
    pub players: Vec<MediaPlayerSummary>,
}

/// Media transport and player-selection commands sent from the UI to the D-Bus runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MediaCommand {
    PlayPause,
    Next,
    Previous,
    SetPosition(u64),
    SelectPlayer(String),
    RefreshPosition,
}

impl MediaCommand {
    /// Return the D-Bus method name on `org.mpris.MediaPlayer2.Player`, if this command maps
    /// directly to a zero-argument player method.
    pub fn dbus_method(&self) -> Option<&'static str> {
        match self {
            Self::PlayPause => Some("PlayPause"),
            Self::Next => Some("Next"),
            Self::Previous => Some("Previous"),
            Self::SetPosition(_) | Self::SelectPlayer(_) | Self::RefreshPosition => None,
        }
    }
}

/// Parsed fields from an MPRIS `Metadata` property dictionary.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtractedMetadata {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: Option<String>,
    pub track_id: Option<String>,
    pub length_us: Option<u64>,
}

/// Return a Nerd Font glyph matching the given MPRIS bus name.
pub fn player_icon_glyph(bus_name: Option<&str>) -> &'static str {
    let lower = bus_name.unwrap_or_default().to_ascii_lowercase();
    if lower.contains("spotify") {
        "\u{f04c7}" // nf-md-spotify
    } else if lower.contains("firefox") || lower.contains("zen") || lower.contains("librewolf") {
        "\u{f0239}" // nf-md-firefox
    } else if lower.contains("chromium") || lower.contains("chrome") || lower.contains("brave") {
        "\u{f02af}" // nf-md-google_chrome
    } else if lower.contains("mpv") || lower.contains("vlc") || lower.contains("celluloid") {
        "\u{f057c}" // nf-md-video
    } else {
        "\u{f0388}" // nf-md-music_note
    }
}

/// Return a human-readable player name derived from an MPRIS D-Bus bus name.
pub fn player_display_name(bus_name: &str) -> String {
    let stripped = bus_name.strip_prefix(MPRIS_PREFIX).unwrap_or(bus_name);
    let base = stripped.split('.').next().unwrap_or(stripped);
    let lower = base.to_ascii_lowercase();
    match lower.as_str() {
        "spotify" => "Spotify".to_string(),
        "firefox" => "Firefox".to_string(),
        "chromium" => "Chromium".to_string(),
        "chrome" => "Chrome".to_string(),
        "brave" => "Brave".to_string(),
        "mpv" => "mpv".to_string(),
        "vlc" => "VLC".to_string(),
        _ => {
            let mut chars = base.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => "Media".to_string(),
            }
        }
    }
}

/// Format a microsecond duration as `m:ss` or `h:mm:ss`.
pub fn format_duration_us(us: u64) -> String {
    let total_secs = us / 1_000_000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

impl MediaState {
    /// Return playback position in microseconds at `now`, interpolating forward while `Playing`
    /// and clamping to `length_us` when known.
    pub fn interpolated_position_us(&self, now: Instant) -> u64 {
        let raw = if self.status == PlaybackStatus::Playing {
            let elapsed_us = self
                .position_sampled_at
                .map(|sampled| now.saturating_duration_since(sampled).as_micros() as u64)
                .unwrap_or(0);
            self.position_us.saturating_add(elapsed_us)
        } else {
            self.position_us
        };
        match self.length_us {
            Some(len) => raw.min(len),
            None => raw,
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

fn unwrap_value(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

/// Extract an MPRIS `Position` value in microseconds from `i64` or `u64` variants.
pub(crate) fn extract_mpris_position(value: &Value) -> Option<u64> {
    match unwrap_value(value) {
        Value::Int64(n) => Some((*n).max(0) as u64),
        Value::Uint64(n) => Some(*n),
        _ => None,
    }
}

/// Extract metadata fields from an MPRIS `Metadata` property dictionary.
pub fn extract_metadata(metadata: &HashMap<String, Value>) -> ExtractedMetadata {
    let title = metadata
        .get("xesam:title")
        .and_then(|v| match unwrap_value(v) {
            Value::String(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let artist = metadata
        .get("xesam:artist")
        .and_then(|v| match unwrap_value(v) {
            Value::Array { items, .. } => items
                .iter()
                .map(|item| match unwrap_value(item) {
                    Value::String(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect::<Option<Vec<&str>>>()
                .map(|artists| artists.join(", ")),
            _ => None,
        })
        .unwrap_or_default();
    let album = metadata
        .get("xesam:album")
        .and_then(|v| match unwrap_value(v) {
            Value::String(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let art_url = metadata
        .get("mpris:artUrl")
        .and_then(|v| match unwrap_value(v) {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            _ => None,
        });
    let track_id = metadata
        .get("mpris:trackid")
        .and_then(|v| match unwrap_value(v) {
            Value::ObjectPath(p) => Some(p.clone()),
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            _ => None,
        });
    let length_us = metadata
        .get("mpris:length")
        .and_then(|v| match unwrap_value(v) {
            Value::Int64(n) if *n > 0 => Some(*n as u64),
            Value::Uint64(n) if *n > 0 => Some(*n),
            _ => None,
        });
    ExtractedMetadata { title, artist, album, art_url, track_id, length_us }
}

fn decode_metadata_map(value: &Value) -> Option<HashMap<String, Value>> {
    let Value::Array { items, .. } = unwrap_value(value) else {
        return None;
    };
    let mut map = HashMap::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(key, val) = item else {
            return None;
        };
        let Value::String(k) = unwrap_value(key) else {
            return None;
        };
        map.insert(k.clone(), unwrap_value(val).clone());
    }
    Some(map)
}

/// Apply MPRIS `Player` properties into `state`, returning `true` if `state` changed.
pub(crate) fn apply_mpris_properties<'a, I>(state: &mut MediaState, props: I) -> bool
where
    I: IntoIterator<Item = (&'a str, &'a Value)>,
{
    let before = state.clone();
    let mut saw_position: Option<u64> = None;
    let mut track_changed = false;

    for (key, value) in props {
        match key {
            "PlaybackStatus" => {
                if let Value::String(status_str) = unwrap_value(value) {
                    state.status = playback_status_from_str(status_str);
                }
            }
            "CanSeek" => {
                if let Value::Boolean(can_seek) = *unwrap_value(value) {
                    state.can_seek = can_seek;
                }
            }
            "Position" => {
                if let Some(pos) = extract_mpris_position(value) {
                    saw_position = Some(pos);
                }
            }
            "Metadata" => {
                if let Some(map) = decode_metadata_map(value) {
                    let extracted = extract_metadata(&map);
                    if state.track_id != extracted.track_id || state.title != extracted.title {
                        track_changed = true;
                    }
                    state.title = extracted.title;
                    state.artist = extracted.artist;
                    state.album = extracted.album;
                    state.art_url = extracted.art_url;
                    state.track_id = extracted.track_id;
                    state.length_us = extracted.length_us;
                }
            }
            _ => {}
        }
    }

    if let Some(pos) = saw_position {
        state.position_us = pos;
        state.position_sampled_at = Some(Instant::now());
    } else if track_changed {
        state.position_us = 0;
        state.position_sampled_at = Some(Instant::now());
    }

    *state != before
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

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
            status: PlaybackStatus::Paused,
            ..MediaState::default()
        };
        assert_eq!(format_media_label(&untitled, 36), "No Media");

        let title_only = MediaState {
            player_name: Some("org.mpris.MediaPlayer2.mpv".into()),
            title: "Track One".into(),
            status: PlaybackStatus::Playing,
            ..MediaState::default()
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
            ..MediaState::default()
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
        metadata.insert("xesam:title".to_string(), Value::String("Nightcall".to_string()));
        metadata.insert(
            "xesam:artist".to_string(),
            Value::string_array(vec!["Kavinsky".to_string(), "Guy-Man".to_string()]),
        );
        metadata.insert("xesam:album".to_string(), Value::String("OutRun".to_string()));
        metadata.insert(
            "mpris:artUrl".to_string(),
            Value::String("https://example.com/cover.jpg".to_string()),
        );
        let extracted = extract_metadata(&metadata);
        assert_eq!(extracted.title, "Nightcall");
        assert_eq!(extracted.artist, "Kavinsky, Guy-Man");
        assert_eq!(extracted.album, "OutRun");
        assert_eq!(extracted.art_url.as_deref(), Some("https://example.com/cover.jpg"));
        assert_eq!(extracted.track_id, None);
        assert_eq!(extracted.length_us, None);
    }

    #[test]
    fn mpris_extracts_album_track_id_and_length_for_i64_and_u64() {
        let mut meta_i64 = HashMap::new();
        meta_i64.insert("xesam:album".to_string(), Value::String("Discovery".to_string()));
        meta_i64.insert(
            "mpris:trackid".to_string(),
            Value::ObjectPath("/org/mpris/track/42".to_string()),
        );
        meta_i64.insert("mpris:length".to_string(), Value::Int64(245_000_000));
        let extracted_i64 = extract_metadata(&meta_i64);
        assert_eq!(extracted_i64.album, "Discovery");
        assert_eq!(extracted_i64.track_id.as_deref(), Some("/org/mpris/track/42"));
        assert_eq!(extracted_i64.length_us, Some(245_000_000));

        let mut meta_u64 = HashMap::new();
        meta_u64
            .insert("mpris:trackid".to_string(), Value::String("/spotify/track/abc".to_string()));
        meta_u64.insert("mpris:length".to_string(), Value::Uint64(180_000_000));
        let extracted_u64 = extract_metadata(&meta_u64);
        assert_eq!(extracted_u64.track_id.as_deref(), Some("/spotify/track/abc"));
        assert_eq!(extracted_u64.length_us, Some(180_000_000));

        // Zero or negative lengths are ignored.
        let mut meta_nonpos = HashMap::new();
        meta_nonpos.insert("mpris:length".to_string(), Value::Int64(-10));
        assert_eq!(extract_metadata(&meta_nonpos).length_us, None);
        meta_nonpos.insert("mpris:length".to_string(), Value::Int64(0));
        assert_eq!(extract_metadata(&meta_nonpos).length_us, None);
        meta_nonpos.insert("mpris:length".to_string(), Value::Uint64(0));
        assert_eq!(extract_metadata(&meta_nonpos).length_us, None);
    }

    #[test]
    fn mpris_player_icon_glyph_and_display_name_match_known_players() {
        assert_eq!(player_icon_glyph(Some("org.mpris.MediaPlayer2.spotify")), "\u{f04c7}");
        assert_eq!(
            player_icon_glyph(Some("org.mpris.MediaPlayer2.firefox.instance123")),
            "\u{f0239}"
        );
        assert_eq!(player_icon_glyph(Some("org.mpris.MediaPlayer2.zen")), "\u{f0239}");
        assert_eq!(player_icon_glyph(Some("org.mpris.MediaPlayer2.chromium")), "\u{f02af}");
        assert_eq!(player_icon_glyph(Some("org.mpris.MediaPlayer2.brave")), "\u{f02af}");
        assert_eq!(player_icon_glyph(Some("org.mpris.MediaPlayer2.mpv")), "\u{f057c}");
        assert_eq!(player_icon_glyph(Some("org.mpris.MediaPlayer2.vlc")), "\u{f057c}");
        assert_eq!(player_icon_glyph(Some("org.mpris.MediaPlayer2.rhythmbox")), "\u{f0388}");
        assert_eq!(player_icon_glyph(None), "\u{f0388}");

        assert_eq!(player_display_name("org.mpris.MediaPlayer2.spotify"), "Spotify");
        assert_eq!(player_display_name("org.mpris.MediaPlayer2.firefox.instance_1_42"), "Firefox");
        assert_eq!(player_display_name("org.mpris.MediaPlayer2.chromium"), "Chromium");
        assert_eq!(player_display_name("org.mpris.MediaPlayer2.chrome"), "Chrome");
        assert_eq!(player_display_name("org.mpris.MediaPlayer2.brave"), "Brave");
        assert_eq!(player_display_name("org.mpris.MediaPlayer2.mpv"), "mpv");
        assert_eq!(player_display_name("org.mpris.MediaPlayer2.vlc"), "VLC");
        assert_eq!(player_display_name("org.mpris.MediaPlayer2.rhythmbox"), "Rhythmbox");
        assert_eq!(player_display_name("org.mpris.MediaPlayer2."), "Media");
    }

    #[test]
    fn mpris_format_duration_us_handles_minutes_and_hours() {
        assert_eq!(format_duration_us(0), "0:00");
        assert_eq!(format_duration_us(5_999_999), "0:05");
        assert_eq!(format_duration_us(65_000_000), "1:05");
        assert_eq!(format_duration_us(3_599_000_000), "59:59");
        assert_eq!(format_duration_us(3_600_000_000), "1:00:00");
        assert_eq!(format_duration_us(3_665_000_000), "1:01:05");
    }

    #[test]
    fn mpris_interpolated_position_advances_only_while_playing_and_clamps_to_length() {
        let base = Instant::now();
        let mut state = MediaState {
            status: PlaybackStatus::Playing,
            position_us: 10_000_000,
            position_sampled_at: Some(base),
            length_us: Some(25_000_000),
            ..MediaState::default()
        };

        assert_eq!(state.interpolated_position_us(base + Duration::from_secs(5)), 15_000_000);
        // Clamped to length_us when elapsed passes end of track.
        assert_eq!(state.interpolated_position_us(base + Duration::from_secs(30)), 25_000_000);

        // Does not advance while paused.
        state.status = PlaybackStatus::Paused;
        assert_eq!(state.interpolated_position_us(base + Duration::from_secs(5)), 10_000_000);

        // Unbounded when length_us is None.
        state.status = PlaybackStatus::Playing;
        state.length_us = None;
        assert_eq!(state.interpolated_position_us(base + Duration::from_secs(30)), 40_000_000);
    }

    #[test]
    fn mpris_apply_properties_handles_position_and_metadata_order_independently() {
        let mut state = MediaState {
            player_name: Some("org.mpris.MediaPlayer2.spotify".into()),
            title: "Old".into(),
            position_us: 50_000_000,
            ..MediaState::default()
        };

        let meta_val = Value::dict_sv(vec![
            ("xesam:title".to_string(), Value::String("New Track".to_string())),
            ("mpris:length".to_string(), Value::Int64(120_000_000)),
        ]);
        let pos_val = Value::Int64(12_000_000);
        let can_seek_val = Value::Boolean(true);

        // Even when "Position" appears before "Metadata", "Position" wins over reset-to-0.
        let changed = apply_mpris_properties(
            &mut state,
            [("Position", &pos_val), ("Metadata", &meta_val), ("CanSeek", &can_seek_val)],
        );
        assert!(changed);
        assert_eq!(state.title, "New Track");
        assert_eq!(state.length_us, Some(120_000_000));
        assert_eq!(state.position_us, 12_000_000);
        assert!(state.position_sampled_at.is_some());
        assert!(state.can_seek);

        // When Metadata changes track without Position, position resets to 0.
        let meta2_val = Value::dict_sv(vec![(
            "xesam:title".to_string(),
            Value::String("Next Track".to_string()),
        )]);
        assert!(apply_mpris_properties(&mut state, [("Metadata", &meta2_val)]));
        assert_eq!(state.title, "Next Track");
        assert_eq!(state.position_us, 0);
    }
}
