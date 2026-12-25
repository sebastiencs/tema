# Plan: `tema-shell` Media Pill Icon/Art & Expandable Media Player Popup

Add a mini rounded album-art thumbnail (Option 1C) with player-aware Nerd Font icon fallback (Option 1B) to the center `BarModule::Media` pill in `tema-shell`, and add a rich expandable media player popup card (Option 2B: full album art, untruncated metadata, transport controls, live clickable seek bar, and multi-player switcher) triggered by hover-with-grace and click-to-pin, matching the System Monitor popup.

**Prerequisites:**
- Branch `tema-shell-media` cut from `tema-shell` (`cfac4d1`) in worktree `.claude/worktrees/tema-shell-media`.
- `cargo test -p tema-shell -- --test-threads=8` and `cargo fmt -- --check` pass cleanly on base commit.

**Read first:**
- `crates/tema-shell/Cargo.toml` (dependencies: `image = "0.25.10"`, `zbus = "6.8.0"`, `taffy = "0.17.0"`, `nix = "0.31"`, `async-channel = "2.5.0"`).
- `crates/tema-shell/src/mpris.rs` (entire file: `MediaState`, `MediaCommand`, `extract_metadata`, `apply_mpris_properties`).
- `crates/tema-shell/src/dbus.rs` (`fetch_mpris_candidate`, `select_mpris_player`, `LoopEvent::Mpris`, `handle_media_command`, `create_wakeup_pipe`).
- `crates/tema-shell/src/ui/bar.rs` (`BarView`, `build_pill_node`, `build_inner_module_node`, `module_text_spec`, `tray_icon_rects`, `is_media_hit`, `stats_pill_center_x`).
- `crates/tema-shell/src/ui/monitor.rs` (`BentoMonitorView` lifecycle, `MotionFloat` open/close, `HitId` layout/hit-test conventions).
- `crates/tema-shell/src/bin/tema-shell.rs` (`MonitorHoverState`, `MonitorSurface`, `handle_bar_monitor_hover`, `monitor_popup_horizontal_alignment`, `open_monitor_popup`, `present_bar`, `BarModule::Media` click handler at L5670-5673).

## What it is, and what it is not

- **What works when done:**
  - Center media pill displays an `18×18` logical px rounded album-art thumbnail when `mpris:artUrl` resolves, falling back to a player-aware Nerd Font glyph (`spotify`, `firefox`, `chrome`/`chromium`/`brave`, `mpv`/`vlc`, generic music note), dimmed when paused.
  - Hovering the media pill opens a `360`-px-wide rich player card centered above/below the bar (matching `bar.position`) with smooth/spring animation and a hover-grace timer; left-clicking the pill pins/unpins the popup (right-click still quick-toggles `PlayPause`, middle-click does `Next` — or scroll/buttons in popup).
  - Popup shows rounded `76×76` album art (or large fallback player glyph), player badge + pin button, full title/artist/album, `⏮` / `⏯` / `⏭` buttons, a live interpolated progress bar (`m:ss / m:ss`) with click-to-seek (`SetPosition`), and a multi-player switcher row whenever 2+ MPRIS players are present.
  - `file://` and `http(s)://` album art URLs are fetched and decoded asynchronously on a background thread with an LRU cache so the UI thread never blocks.
- **What is out of scope:**
  - Shuffle / LoopStatus controls (can be added later to `MediaState` + `MediaCommand`).
  - `data:` URI album art decoding (ignored safely, falls back to player glyph).
  - Wayland-compositor-side changes (all work is self-contained inside `crates/tema-shell`).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | **Media pill icon:** Option 1C (rounded `18×18` logical px album-art thumbnail) with Option 1B fallback (player-aware Nerd Font glyph; `theme.highlight` when `Playing`, `theme.muted` when `Paused`). |
| D2 | **Popup layout:** Option 2B — rich player card (`360` logical px wide) with album art, title/artist/album, player badge + pin button, `⏮ ⏯ ⏭` controls, live progress bar + click-to-seek, and multi-player switcher when >1 player exists. |
| D3 | **Trigger behavior:** Hover-with-grace + click-to-pin on the media pill (identical to System Monitor's `MonitorHoverState`). Right-click on the bar media pill toggles `PlayPause`; middle-click triggers `Next`. |
| D4 | **Zero new crate dependencies:** Decode images with existing `image = "0.25.10"`; fetch `http(s)://` cover art via `curl -fsSL --max-time 5 --max-filesize 8388608 -- <url>` on a dedicated worker thread with a non-blocking `poll()` wakeup pipe. |
| D5 | **Position interpolation:** Sample MPRIS `Position` on track/status change, on popup open, and every 5s while the popup is open and `Playing`; interpolate smoothly every 1s in the UI using `position_sampled_at` to avoid D-Bus spam. |

## Versions

No new dependencies are added to `Cargo.toml` or `Cargo.lock`. Reuses existing workspace crates: `image = "0.25.10"`, `zbus = "6.8.0"`, `taffy = "0.17.0"`, `nix = "0.31"`, `async-channel = "2.5.0"`.

## Dependency Graph

```text
Phase 1 (mpris.rs, dbus.rs, ui/bar.rs test literals) ──┐
                                                       ├──► Phase 3 (ui/bar.rs, ui/media.rs, ui/mod.rs) ──┐
Phase 2 (media_art.rs, lib.rs) ────────────────────────┼──────────────────────────────────────────────────┼──► Phase 4 (bin/tema-shell.rs)
```

- **Phase 1** and **Phase 2** have disjoint **Edit** lists and can run in parallel.
- **Phase 3** depends on Phase 1 (uses extended `MediaState`, `MediaPlayerSummary`, `player_icon_glyph`, `player_display_name`, `format_duration_us`).
- **Phase 4** depends on Phases 1, 2, and 3.

---

## Phase 1: Extended MPRIS Model, Multi-Player Tracking, Seek & Position

**Goal:** Extend `MediaState` and `MediaCommand` with album, track ID, duration, live position, seekability, and multi-player summaries, and wire them in `dbus.rs`.

**Edit:**
- `crates/tema-shell/src/mpris.rs`
- `crates/tema-shell/src/dbus.rs`
- `crates/tema-shell/src/ui/bar.rs` (update the 3 `MediaState { ... }` test literals at L1874, L1903, L1926 to add `..MediaState::default()`)

**Contracts:**

```rust
// crates/tema-shell/src/mpris.rs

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
    pub position_sampled_at: Option<std::time::Instant>,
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

pub struct ExtractedMetadata {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: Option<String>,
    pub track_id: Option<String>,
    pub length_us: Option<u64>,
}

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
    pub fn interpolated_position_us(&self, now: std::time::Instant) -> u64 {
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
```

**Steps:**
1. In `crates/tema-shell/src/mpris.rs`:
   - Add `MediaPlayerSummary`, extend `MediaState` and `MediaCommand` (keep `dbus_method(&self) -> Option<&'static str>` or match in `dbus.rs`, keeping `PlayPause`/`Next`/`Previous` behavior intact).
   - Replace `extract_metadata` return type with `ExtractedMetadata` extracting `xesam:title`, `xesam:artist`, `xesam:album`, `mpris:artUrl`, `mpris:trackid` (supporting both `ObjectPath` and `&str` variants), and `mpris:length` (supporting `i64` and `u64` variants, ignoring `<= 0`).
   - Update `apply_mpris_properties` to also handle `CanSeek` (`bool`) and `Position` (`i64`/`u64`), and on `Metadata` change update `album`, `track_id`, `length_us`. To avoid `HashMap` iteration order clobbering `Position` when both `"Position"` and `"Metadata"` are present in `props`, capture `saw_position: Option<u64>` and `track_changed: bool` during the loop and apply them **after** the loop: if `saw_position` is `Some(pos)`, set `state.position_us = pos` and `state.position_sampled_at = Some(Instant::now())`; otherwise if `track_changed`, reset `state.position_us = 0` and `state.position_sampled_at = Some(Instant::now())`.
   - Implement `player_icon_glyph`, `player_display_name`, `format_duration_us`, and `MediaState::interpolated_position_us`.
2. In `crates/tema-shell/src/dbus.rs`:
   - Track `preferred_player: Option<String>` in `run_dbus_loop`.
   - Update `fetch_mpris_candidate` to also query `Position` (via `proxy.get(MPRIS_IFACE_NAME, "Position")` if absent from `get_all`) and stamp `position_sampled_at = Some(Instant::now())`.
   - Update `select_mpris_player(conn, dbus_proxy, preferred: Option<&str>)` to collect ALL `org.mpris.MediaPlayer2.*` candidates into `players: Vec<MediaPlayerSummary>` (sorted: `Playing` first, then by `display_name`, then `bus_name`), pick `preferred` if still present, else first `Playing`, else first available, and attach `state.players = players`.
   - In `NameOwnerChanged`: whenever ANY `org.mpris.MediaPlayer2.*` name appears or disappears, re-run `select_mpris_player` so `state.players` stays up to date (clearing `preferred_player` only if the preferred player vanished).
   - In `LoopEvent::Mpris(Some(signal))`: after `apply_mpris_properties`, if `status` or `title` changed, sync the matching entry in `snap.media.players` too, and fetch fresh `Position` when transitioning to `Playing` or `Paused` or when `Metadata` changed.
   - Update `handle_media_command` (expanding its signature to accept `dbus_proxy`, `wakeup_write_fd`, `preferred_player`, and `mpris_stream` at both call sites `dbus.rs:985` and `dbus.rs:1088`) to handle:
     - `SelectPlayer(bus_name)` (handled **before** any active-player early return): set `preferred_player = Some(bus_name)`, re-run `select_mpris_player`, update `mpris_stream`, and publish `snap.media` via `update_snapshot(snapshot, wakeup_write_fd, ...)`.
     - `PlayPause | Next | Previous`: call D-Bus method on active player as before, then refresh `Position` via `update_snapshot`.
     - `SetPosition(pos_us)`: if `track_id` is `Some(path)` and `ObjectPath::try_from(path.as_str())` succeeds, call `SetPosition(obj_path, pos_us as i64)`; otherwise compute `delta = pos_us as i64 - media.interpolated_position_us(Instant::now()) as i64` and call `Seek(delta)`. Optimistically update `snap.media.position_us = pos_us` and `position_sampled_at = Some(Instant::now())` via `update_snapshot(snapshot, wakeup_write_fd, ...)`.
     - `RefreshPosition`: query `Position` property on the active player and update `snap.media.position_us` + `position_sampled_at` via `update_snapshot(snapshot, wakeup_write_fd, ...)`.
3. In `crates/tema-shell/src/ui/bar.rs`:
   - Add `..MediaState::default()` to the 3 `MediaState { ... }` test literals (L1874, L1903, L1926).

**Tests:**
- `mpris_formats_and_truncates_artist_title_and_handles_no_media` (updated for `ExtractedMetadata` and new fields)
- `mpris_extracts_album_track_id_and_length_for_i64_and_u64`
- `mpris_player_icon_glyph_and_display_name_match_known_players`
- `mpris_format_duration_us_handles_minutes_and_hours`
- `mpris_interpolated_position_advances_only_while_playing_and_clamps_to_length`

**Done when:**
- `cargo test -p tema-shell -- --test-threads=8 && cargo fmt -- --check` passes.

**Commit:** `tema-shell: extend MPRIS state with album, seek, position, and multi-player support`

---

## Phase 2: Async Album Art Loader & Cache

**Goal:** Add a non-blocking background album art fetcher/decoder (`MediaArtLoader`) supporting `file://` and `http(s)://` URLs with LRU caching and a `poll()` wakeup pipe.

**Edit:**
- `crates/tema-shell/src/media_art.rs` (new file)
- `crates/tema-shell/src/lib.rs` (add `pub mod media_art;`)

**Contracts:**

```rust
// crates/tema-shell/src/media_art.rs

use std::os::unix::io::RawFd;
use crate::ui::DecodedImage;

pub const MEDIA_ART_MAX_DIM: u32 = 256;
pub const MEDIA_ART_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MEDIA_ART_CACHE_CAPACITY: usize = 8;

#[derive(Clone, Debug)]
pub enum ArtEntry {
    Loading,
    Ready(DecodedImage),
    Failed,
}

pub struct MediaArtLoader { /* worker thread + request channel + cache + wakeup pipe */ }

impl MediaArtLoader {
    pub fn start() -> Self;
    pub fn wakeup_fd(&self) -> Option<RawFd>;
    /// Drain all pending bytes from the wakeup pipe, returning `true` if any were read
    /// (matching `DbusRuntime::drain_wakeup` and `AudioRuntime::drain_wakeup`).
    pub fn drain_wakeup(&self) -> bool;
    /// Request `url` if not already cached or in flight. Returns current cached state.
    pub fn request_and_get(&self, url: &str) -> ArtEntry;
    /// Return a cloned `DecodedImage` if `url` is currently cached as `Ready`.
    pub fn get_ready(&self, url: &str) -> Option<DecodedImage>;
    pub fn shutdown(&mut self);
}

/// Decode a `file://` URI to a local filesystem path (percent-decoding `%XX` escapes).
pub fn parse_file_url(url: &str) -> Option<std::path::PathBuf>;

/// Decode raw image bytes (PNG/JPEG/WebP) into a square, center-cropped **straight** RGBA8
/// [`DecodedImage`] with `width == height == min(min(src_w, src_h), max_dim)` so non-square
/// thumbnails (e.g. 16:9 YouTube art) fill square badges without stretching.
/// (`GlesRenderer::upload_rgba_texture` handles premultiplication during GPU upload.)
pub fn decode_art_bytes(bytes: &[u8], max_dim: u32) -> Option<DecodedImage>;
```

**Steps:**
1. Create `crates/tema-shell/src/media_art.rs`:
   - Implement `parse_file_url(url)`: requires `file://` prefix (accepting `file:///path` and `file://localhost/path`), percent-decodes `%XX` hex pairs into UTF-8 bytes, returns `PathBuf`.
   - Implement `decode_art_bytes(bytes, max_dim)`: rejects empty or `> MEDIA_ART_MAX_BYTES`; decodes with `image::load_from_memory(bytes)`; computes `target = img.width().min(img.height()).min(max_dim).max(1)` and center-crops/scales to `(target, target)` via `img.resize_to_fill(target, target, image::imageops::FilterType::Triangle)`; converts to straight RGBA8 (`rgba.into_raw()`), matching `ui/wallpaper.rs::decode_image_file` so `GlesRenderer::upload_rgba_texture` premultiplies once on upload.
   - Implement `fetch_art_bytes(url)`:
     - `file://` → `std::fs::metadata` size check (`<= MEDIA_ART_MAX_BYTES`) then `std::fs::read`.
     - `http://` or `https://` → `std::process::Command::new("curl").args(["-fsSL", "--max-time", "5", "--max-filesize", "8388608", "--", url]).output()`, returning stdout if exit status is success and len `<= MEDIA_ART_MAX_BYTES`.
     - Any other scheme → return `None`.
   - Implement `MediaArtLoader` using a `Mutex<CacheState>` (LRU `VecDeque` + `HashMap<String, ArtEntry>`, bounded to `MEDIA_ART_CACHE_CAPACITY`), `std::sync::mpsc::channel::<Option<String>>()`, a non-blocking wakeup pipe created with `libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK)` (matching `dbus.rs:277-286`), and a `tema-media-art` worker thread. On `Drop`, send shutdown and join the thread cleanly.
2. Export `pub mod media_art;` in `crates/tema-shell/src/lib.rs`.

**Tests:**
- `media_art_parse_file_url_decodes_percent_escapes_and_rejects_non_file`
- `media_art_decode_art_bytes_decodes_png_and_downscales_large_images`
- `media_art_loader_loads_file_url_async_and_memoizes_failures`

**Done when:**
- `cargo test -p tema-shell -- --test-threads=8 && cargo fmt -- --check` passes.

**Commit:** `tema-shell: add async album art loader and cache`

---

## Phase 3: Media Pill Icon/Art in `BarView` & `MediaPopupView` UI

**Goal:** Render the rounded art thumbnail (or player-aware fallback glyph) inside `BarModule::Media`, expose its rects/center X, and implement the rich `MediaPopupView` card with layout, hit-testing, and open/close animation.

**Edit:**
- `crates/tema-shell/src/ui/bar.rs`
- `crates/tema-shell/src/ui/media.rs` (new file)
- `crates/tema-shell/src/ui/mod.rs` (export `media`, `MediaPopupAction`, `MediaPopupView`, `MEDIA_LOGICAL_W`, `MEDIA_BASE_LOGICAL_H`)

**Contracts:**

```rust
// Additions to BarView in crates/tema-shell/src/ui/bar.rs
impl BarView {
    /// Inform `BarView` whether a GPU texture is ready for the active media track's `art_url`.
    pub fn set_has_media_art(&mut self, has_art: bool);
    /// Physical rect of the `18×18` logical px media art slot inside the media pill, when visible and `has_media_art` is true.
    pub fn media_art_rect(&self) -> Option<RectF>;
    /// Physical horizontal center of the media pill (used to anchor `MediaPopupView`).
    pub fn media_pill_center_x(&self) -> Option<f32>;
}

// crates/tema-shell/src/ui/media.rs
pub const MEDIA_LOGICAL_W: u32 = 360;
pub const MEDIA_BASE_LOGICAL_H: u32 = 160;
pub const MEDIA_SWITCHER_EXTRA_H: u32 = 34;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MediaPopupAction {
    Previous,
    PlayPause,
    Next,
    TogglePin,
    SelectPlayer(String),
    Seek,
}

pub struct MediaPopupView { /* opened, open_anim, pinned, last_layout, hit_actions, art_rect, progress_rect */ }

impl MediaPopupView {
    pub fn new() -> Self;
    pub fn preferred_logical_height(media: &MediaState) -> u32;
    pub fn set_pinned(&mut self, pinned: bool);
    pub fn is_pinned(&self) -> bool;
    pub fn set_open(&mut self, open: bool, style: AnimationStyle, now: Instant);
    pub fn step_animations(&mut self, now: Instant) -> bool;
    pub fn has_active_animations(&self) -> bool;
    pub fn open_progress(&self) -> f32;
    pub fn is_fully_closed(&self) -> bool;
    pub fn art_rect(&self) -> Option<RectF>;
    pub fn progress_bar_rect(&self) -> Option<RectF>;
    pub fn hit_test(&self, x: f32, y: f32) -> Option<HitId>;
    pub fn action_for_hit(&self, id: HitId) -> Option<&MediaPopupAction>;
    /// Compute seek target in microseconds for a physical X coordinate on the progress bar.
    pub fn seek_position_us_for_x(&self, x: f32, length_us: u64) -> Option<u64>;
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        bar_pos: BarPosition,
        media: &MediaState,
        has_art_texture: bool,
        now: Instant,
        width: f32,
        height: f32,
        scale: f32,
        text: &mut TextEngine,
    );
    pub fn render(&self, renderer: &mut GlesRenderer, text: &mut TextEngine);
    pub fn last_layout(&self) -> &LayoutOutput;
}
```

**Steps:**
1. In `crates/tema-shell/src/ui/bar.rs`:
   - Add `has_media_art: bool` and `media_art_rect: Option<RectF>` fields to `BarView`, and clear `self.media_art_rect = None;` at the start of `BarView::layout` alongside `self.tray_icon_rects.clear();` (`ui/bar.rs:217-226`).
   - Handle `BarModule::Media` inside `build_inner_module_node` (before `other =>` at L919), which covers both standalone `BarModule::Media` (wrapped by `build_pill_node` with `self.media_hit_ids`) and `BarModule::Media` nested inside `BarModule::Pill`:
     - Return `None` when `player_name.is_none() || title.is_empty() || status == Stopped`.
     - Return a horizontal flex container (`gap = 6 * scale`, `align_items = Center`) with:
       - Left child (`18 * scale` × `18 * scale`): if `self.has_media_art`, emit a sentinel-`HitId` empty container whose laid-out rect is captured into `self.media_art_rect` (and stripped from `hit_rects` just like `tray_icon_rects`); otherwise emit a text leaf with `player_icon_glyph(dbus.media.player_name.as_deref())` colored `config.theme.highlight` (`Playing`) or `config.theme.muted` (`Paused`).
       - Right child: `format_media_label(&dbus.media, MAX_MEDIA_CHARS)` colored `config.theme.text` (`Playing`) or `config.theme.muted` (`Paused`).
   - Implement `media_pill_center_x(&self) -> Option<f32>` by looking up `self.last_layout.hit_rects` for `self.media_hit_ids.contains(&hr.id)` (mirroring `stats_pill_center_x` at `ui/bar.rs:115-120`).
   - Update existing `bar_view_renders_mpris_media_title` test (`ui/bar.rs:1892-1922`): note that adding the player-icon leaf shifts the title `DrawOp::Text` from `draw_ops[1]` to `draw_ops[2]` when `!has_media_art`, and `Paused` uses `config.theme.muted` instead of `config.theme.text`; also assert `media_pill_center_x()` and `media_art_rect()` when `set_has_media_art(true)`.
2. Create `crates/tema-shell/src/ui/media.rs`:
   - Implement `MediaPopupView` mirroring `BentoMonitorView`'s `MotionFloat` open/close slide+scale+fade transform (`OPEN_DURATION = 180ms`, `CLOSE_DURATION = 130ms`, origin aligned to `bar_pos`).
   - At the start of `MediaPopupView::layout`, reset `self.art_rect = None; self.progress_rect = None; self.hit_actions.clear();`.
   - After `compute_layout` and **after** `self.last_layout.apply_motion_transform(...)` (matching `BentoMonitorView::layout` at `ui/monitor.rs:177-209`), extract `self.art_rect` and `self.progress_rect` from `self.last_layout.hit_rects` so the album art texture slides/scales in sync with the popup; strip the `art_rect` sentinel `HitId` from `self.last_layout.hit_rects`, and keep the `progress_rect` `HitId` (`MediaPopupAction::Seek`) in `hit_rects` **only when `media.can_seek` is `true`** (stripping it when `false` so unseekable streams do not trigger `SHAPE_POINTER`).
   - `preferred_logical_height(media)`: `MEDIA_BASE_LOGICAL_H` (`160`) + `MEDIA_SWITCHER_EXTRA_H` (`34`) when `media.players.len() > 1`.
   - Layout tree:
     - Outer rounded card (`theme.background`, `border = theme.accent`, `radius = 12 * scale`, `padding = 14 * scale`, `gap = 10 * scale`).
     - Optional player switcher row (`media.players.len() > 1`): horizontal row of compact rounded pills (`display_name`), active player filled with `theme.highlight` + `theme.background` text, inactive filled with `theme.surface` + `theme.secondary_text`, each mapped to `MediaPopupAction::SelectPlayer(player.bus_name.clone())`.
     - Main row (`gap = 12 * scale`, `align_items = Center`):
       - Left `76×76` logical px art container: sentinel `HitId` captured into `self.art_rect`. If `has_art_texture`, background is transparent (texture drawn by caller with `radius = 10 * scale`); if `!has_art_texture`, background is `theme.surface` (`radius = 10 * scale`) containing centered `player_icon_glyph` (`font_size = 28 * scale`, `theme.highlight` or `theme.muted`).
       - Right column (`flex_grow = 1`, `gap = 4 * scale`):
         - Top row (`justify_content = SpaceBetween`): player badge pill (`player_display_name`) on left; pin button (`\u{f0403}` / `"Pin"`, `MediaPopupAction::TogglePin`, highlighted when `self.pinned`) on right.
         - Title (`13 * scale`, bold, `theme.text`, single-line truncated to column width).
         - Artist (`11.5 * scale`, `theme.secondary_text`, single-line truncated; omitted if empty).
         - Album (`10.5 * scale`, `theme.muted`, single-line truncated; omitted if empty).
         - Transport row (`gap = 8 * scale`, `margin_top = 4 * scale`): `⏮` (`\u{f04ae}`, `Previous`), `⏯` (`\u{f03e4}` when Playing / `\u{f040a}` when Paused, accented pill, `PlayPause`), `⏭` (`\u{f04ad}`, `Next`).
     - Bottom progress row (when `let Some(length_us) = media.length_us` and `length_us > 0`):
       - Left timestamp (`format_duration_us(pos_us)`, `10 * scale`, `theme.muted`).
       - Center track (`flex_grow = 1`, height `14 * scale` hit area with `4 * scale` centered visual track in `theme.accent` and filled portion `ratio = pos_us / length_us` in `theme.highlight`, captured in `self.progress_rect`). Bind `MediaPopupAction::Seek` on the track's `HitId` only when `media.can_seek` is `true` (so unseekable streams still display progress without clickable seek or pointer-hand cursor; seek tests set `can_seek: true`).
       - Right timestamp (`format_duration_us(length_us)`, `10 * scale`, `theme.muted`).
   - Implement `seek_position_us_for_x(x, length_us)`: maps `((x - rect.x) / rect.width).clamp(0.0, 1.0)` × `length_us`.
3. Export `pub mod media;` and its public symbols in `crates/tema-shell/src/ui/mod.rs`.

**Tests:**
- `bar_view_renders_mpris_media_title` (updated in `ui/bar.rs`: checks fallback glyph, `media_pill_center_x`, and `media_art_rect` when `set_has_media_art(true)`)
- `media_popup_layouts_controls_progress_and_hit_tests_actions`
- `media_popup_shows_player_switcher_only_for_multiple_players`
- `media_popup_seek_position_clamps_to_track_bounds`
- `media_popup_open_and_close_animations_settle`

**Done when:**
- `cargo test -p tema-shell -- --test-threads=8 && cargo fmt -- --check` passes.

**Commit:** `tema-shell: add media pill icon/art layout and MediaPopupView`

---

## Phase 4: Wire `MediaSurface`, Art Textures, Hover-Grace & Pin in `tema-shell.rs`

**Goal:** Wire `MediaArtLoader`, GPU art texture caching, `MediaSurface` popup lifecycle (hover-with-grace + click-to-pin, mutual exclusion, horizontal centering), click-to-seek, and 1s live progress updates into `bin/tema-shell.rs`.

**Edit:**
- `crates/tema-shell/src/bin/tema-shell.rs`

**Contracts:**
- Reuse `MonitorHoverState` as-is (do not rename, so existing tests at `bin/tema-shell.rs:7061` stay untouched) for `media_hover`.
- `struct MediaSurface`: mirrors `MonitorSurface` (`output_id`, `output_name: Option<String>`, `bar_pos: BarPosition`, `ids: LayerSurfaceIds`, `configured`, `logical_size: (u32, u32)`, `scale_120`, `shm_buffers`, `targets`, `swapchain`, `swapchain_generation`, `view: MediaPopupView`, `pointer_enter_serial`, `last_cursor_shape`, `pointer_pos`, `frame_pending`, `closing`).
- `struct MediaArtTextureCache { url: Option<String>, texture: Option<GlesTexture> }` (uploads `DecodedImage` once via `gpu.renderer.upload_rgba_texture(img.width, img.height, &img.rgba)` whenever `art_url` resolves to `Ready`, drops when `art_url` becomes `None`).

**Steps:**
1. Start `let mut media_art = MediaArtLoader::start();` alongside `dbus` and add `media_art.wakeup_fd()` to the `poll()` fd list. On each loop iteration, call `if media_art.drain_wakeup() { ... }` (mirroring `dbus.drain_wakeup()` at `bin/tema-shell.rs:6376`) to sync `media_art_tex`, mark `bars_dirty = true`, and redraw `media_popup` when new art arrives.
2. Implement `sync_media_art_texture(art_url: Option<&str>, media_art: &MediaArtLoader, cache: &mut MediaArtTextureCache, gpu: Option<&mut GpuState>) -> bool`:
   - If `art_url` is `None`: clear `cache.url = None; cache.texture = None;` and return whether `texture` changed.
   - If `cache.url.as_deref() == Some(url) && cache.texture.is_some()`: return `false` (already uploaded).
   - Otherwise, if `cache.url.as_deref() != Some(url)`: clear `cache.texture = None; cache.url = None;` so stale cover art from the previous track is never shown while the new URL loads/fails.
   - Call `media_art.request_and_get(url)`: only on `ArtEntry::Ready(img)` upload via `gpu.renderer.upload_rgba_texture(img.width, img.height, &img.rgba)` and set `cache.url = Some(url.to_string()); cache.texture = Some(tex);`.
   - Call `sync_media_art_texture` at three places (mirroring `sync_tray_icon_textures` at `bin/tema-shell.rs:6386-6391`):
     1. Once on startup after initial `dbus_snap` is read (before the startup bar loop at `bin/tema-shell.rs:3508-3517`),
     2. Inside `if dbus.drain_wakeup()` (when `dbus_snap.media.art_url` changes, right alongside `sync_tray_icon_textures` and before updating `bar.view.set_has_media_art(...)` / `present_bar`), and
     3. Inside `if media_art.drain_wakeup()` (when background art finishes decoding).
   - Call `bar.view.set_has_media_art(media_art_tex.texture.is_some())` on all bars whenever `sync_media_art_texture` returns `true`, on initial bars created in the startup loop (`bin/tema-shell.rs:3508-3517`), and on newly created bars in `OutputReady` (`L3709`).
3. In `present_bar`: after `bar.view.build_and_render(...)`, if `let (Some(rect), Some(tex)) = (bar.view.media_art_rect(), media_art_tex.texture.as_ref())`, draw it with `gpu.renderer.draw_texture(rect, 4.0 * scale, tex, Rgba::rgb(0xFF, 0xFF, 0xFF))`.
4. Implement `open_media_popup`, `close_media_popup`, `request_close_media_popup`, `present_media_popup`, `handle_bar_media_hover`, and `media_popup_horizontal_alignment` (mirroring `MonitorSurface` helpers):
   - Use `notification_anchor_and_margins(config, output_name.as_deref())` for vertical anchor/margins (same as `open_monitor_popup` at `bin/tema-shell.rs:2583-2584`), and center horizontally above/below `media_pill_center_x` (`clamp(12, output_logical_w - MEDIA_LOGICAL_W - 12)`).
   - Mutual exclusion: opening `media_popup` closes `monitor_popup`, `control_center`, `preview_popup`, `tray_menu_popup`; opening any of those closes `media_popup`.
   - In `present_media_popup`: after `popup.view.render(&mut gpu.renderer, &mut gpu.text)`, if `let (Some(rect), Some(tex)) = (popup.view.art_rect(), media_art_tex.texture.as_ref())`, draw it with `gpu.renderer.draw_texture(rect, 10.0 * scale, tex, fade_rgba(Rgba::rgb(0xFF, 0xFF, 0xFF), popup.view.open_progress()))` so the album art fades in/out smoothly with the popup.
   - Send `dbus.send_media(MediaCommand::RefreshPosition)` when opening `media_popup`.
5. Wire bar pointer events for `is_media_hit`:
   - Hover on media pill → `handle_bar_media_hover` (opens unpinned on enter, arms grace timer on leave).
   - Left-click (`0x110`) on media pill → toggle pin (opens & pins if closed/unpinned; unpins & closes if already pinned, matching System Monitor).
   - Right-click (`0x111`) on media pill → `dbus.send_media(MediaCommand::PlayPause)` (quick toggle without opening/closing).
   - Middle-click (`0x112`) on media pill → `dbus.send_media(MediaCommand::Next)`.
6. Wire `MediaSurface` pointer & timer events:
   - Enter/leave → `media_hover.on_enter_popup()` / `on_leave_popup(...)`; grace expiry closes unpinned popup.
   - Left-click on `MediaSurface`: dispatch `Previous`, `PlayPause`, `Next`, `TogglePin`, `SelectPlayer(bus)`, or `Seek` (using `popup.view.seek_position_us_for_x(phys_x, length_us)` → `MediaCommand::SetPosition(target_us)`).
   - Resize `MediaSurface` height via `client.set_layer_size(popup.ids.layer_surface_id, MEDIA_LOGICAL_W, new_h)` if `MediaPopupView::preferred_logical_height(&dbus_snap.media)` changes (e.g. a second MPRIS player appears/disappears while popup is open), matching `ControlCenterSurface` (`bin/tema-shell.rs:1657-1671`).
   - Auto-close `media_popup` when `dbus_snap.media.player_name.is_none() || dbus_snap.media.status == PlaybackStatus::Stopped`.
   - Wire `MediaSurface` into all shell lifecycle hooks (matching `MonitorSurface`): `OutputReady` (call `bar.view.set_has_media_art(...)`), `OutputRemoved`, `LayerConfigure`, `LayerClosed`, `PreferredScale`, `FrameDone`, `ConfigReload`, `sync_polkit_modal`, bar `PointerEnter`/`PointerMotion`/`PointerLeave`, and `poll()` timeout for `media_hover.grace` + 1s progress redraw + 5s `RefreshPosition`.
   - On clean shutdown (mirroring `bin/tema-shell.rs:6726-6758`), clear/drop `media_art_tex` and close/drop `media_popup` **before** `drop(gpu);`, and call `media_art.shutdown()`.

**Tests:**
- `media_popup_horizontal_alignment_centers_on_pill_and_clamps_to_edges`
- Existing `tema-shell` binary tests continue to pass unchanged.

**Done when:**
- `cargo test -p tema-shell -- --test-threads=8 && cargo fmt -- --check` passes.

**Commit:** `tema-shell: wire MediaSurface popup with album art, hover-grace, and click-to-pin`
