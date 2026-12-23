# `tema-shell` M13 Plan — Fixed-Width Dual-Rate Stats Pill, Borderless Floating Previews & Option A Bento Control Center

Implement the 3 final UI craft upgrades chosen by the user:
1. **Option 1A:** Fixed-width monospace `Stats` pill with **both** `↓` download and `↑` upload speeds (zero pill width wobble).
2. **Option 2A:** Borderless Floating Workspace Previews (`200 px` tall, no nested double card box, focused/hovered rim glow, clean 1-line title + app dot).
3. **Option 3A:** GNOME / macOS Bento Quick Settings Control Center (`368 px` wide, 2×2 big icon toggle tiles with inline collapsible Wi-Fi / Bluetooth drawers, thick `26 px` pill sliders with embedded icons & thumb knobs + mute toggle + collapsible Audio device picker, auto-sizing compact notifications footer, and 4-icon power bar).

## Prerequisites

- Base branch: `tema-shell` (`d9df1dd`), worktree `.claude/worktrees/tema-shell-m13` (branch `tema-shell-m13`).

## Dependency graph (all 3 phases run in parallel — zero overlapping files!)

- **Phase 1A (parallel):** `crates/tema-shell/src/telemetry.rs`, `crates/tema-shell/src/ui/bar.rs`
- **Phase 1B (parallel):** `crates/tema-shell/src/ui/preview.rs`
- **Phase 1C (parallel):** `crates/tema-shell/src/ui/control_center.rs`, `crates/tema-shell/src/ui/mod.rs`, `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1A (parallel): Fixed-Width Dual-Rate Stats Pill

- **Goal:** Eliminate `Stats` pill width jitter by formatting CPU/RAM/Temp with fixed 2-digit padding and both `↓` download and `↑` upload rates with a constant 6-character monospace formatter.
- **Edit:**
  - `crates/tema-shell/src/telemetry.rs`
  - `crates/tema-shell/src/ui/bar.rs`

### Contracts

In `crates/tema-shell/src/telemetry.rs`:
- Keep existing `pub fn format_rate_bps(bps: u64) -> String` untouched.
- Add `pub fn format_rate_bps_fixed(bps: u64) -> String` returning an **always-6-char** ASCII string (avoiding 7-char rounding boundaries at `9_950` / `9_950_000`):
  - `< 1000`: `format!("{bps:>3}B/s")` (e.g. `"  0B/s"`, `"123B/s"`)
  - `< 9_950`: `format!("{:.1}K/s", (bps as f64 / 1000.0).min(9.9))` (6 chars, e.g. `"1.2K/s"`, `"9.9K/s"`)
  - `< 999_500`: `format!("{:>3}K/s", ((bps + 500) / 1000).min(999))` (6 chars, e.g. `" 10K/s"`, `"999K/s"`)
  - `< 9_950_000`: `format!("{:.1}M/s", (bps as f64 / 1_000_000.0).min(9.9))` (6 chars, e.g. `"1.0M/s"`, `"9.9M/s"`)
  - `< 999_500_000`: `format!("{:>3}M/s", ((bps + 500_000) / 1_000_000).min(999))` (6 chars, e.g. `" 10M/s"`, `"999M/s"`)
  - else: `format!("{:.1}G/s", (bps as f64 / 1_000_000_000.0).min(9.9))` (6 chars).

In `crates/tema-shell/src/ui/bar.rs`:
- Replace `format_rate_bps` with `format_rate_bps_fixed` in `use crate::telemetry::{...}` (so there are no unused-import warnings).
- Update `format_stats_text` to use `format_rate_bps_fixed` and fixed-width padding:
  - `show_cpu` → `format!("\u{f4bc} {:>2.0}%", stats.cpu_pct)`
  - `show_memory` → `format!("\u{efc5} {:>2.0}%", stats.ram_pct)`
  - `show_temp` → `format!("\u{f2c9} {:>2.0}°C", t)`
  - `show_net` → `format!("↓{} ↑{}", format_rate_bps_fixed(stats.net_rx_bps), format_rate_bps_fixed(stats.net_tx_bps))`
- Update `bar_view_formats_live_stats_pill_according_to_flags` and add `telemetry_format_rate_bps_fixed_has_constant_width` (covering `0`, `999`, `9_950`, `9_999`, `999_500`, `9_950_000`, `9_999_999`, `10_000_000_000`).

### Done when

- `cargo fmt -- --check`, `cargo test --offline -p tema-shell telemetry::`, `cargo test --offline -p tema-shell ui::bar::`, and `cargo check --offline --workspace --bins` pass with 0 warnings.

### Commit

`Use fixed-width monospace formatting with download and upload speeds in Stats pill`

---

## Phase 1B (parallel): Option 2A — Borderless Floating Workspace Previews

- **Goal:** Upgrade `WorkspacePreviewView` to taller, borderless floating live window previews with no nested double card box, clean rim glow on focused windows, and a 1-line title + app dot footer.
- **Edit:**
  - `crates/tema-shell/src/ui/preview.rs`

### Contracts

In `crates/tema-shell/src/ui/preview.rs`:
- Keep all existing public types, fields, and method signatures unchanged (`PreviewCardData`, `PreviewAction`, `WorkspacePreviewView`, `card_thumb_width_logical`, `preferred_size`, `preferred_size_for_cards`, `layout`, `build_and_render`, `hit_test`, `open_or_glide`, `set_open`, `step_animations`, `has_active_animations`, `is_fully_closed`, `set_animation_style`, `open_progress`, `last_layout`, `thumb_rects`).
- Update sizing constants:
  - `THUMB_HEIGHT_LOGICAL: u32 = 200`
  - `MIN_THUMB_WIDTH_LOGICAL: u32 = 136`
  - `MAX_THUMB_WIDTH_LOGICAL: u32 = 340`
  - `DEFAULT_THUMB_WIDTH_LOGICAL: u32 = 250`
  - `CARD_PAD_LOGICAL: u32 = 0` (no outer card box!)
  - `CARD_GAP_LOGICAL: u32 = 14`
  - `OUTER_PAD_LOGICAL: u32 = 14`
  - `CARD_META_HEIGHT_LOGICAL: u32 = 26` (`6 px` gap + `20 px` single clean footer row: `6 px` status dot + 1-line title, falling back to `app_id` only if `title` is empty).
- In `build_card_node`:
  - Outer card node has `background: UiBackground::None`, **zero `padding` and zero `border`** on its `Style` (truly borderless!), `hit_id: Some(card_hit_id)`, vertical flex with `gap = 6 * s`.
  - Thumbnail box has `radius = 10.0 * s`, `border_width = (1.5 * s).max(1.5)`, `border_color = if card.focused { theme.highlight } else { theme.accent }`, subtle elevation shadow (`shadow_radius = 8.0 * s`, `shadow_offset_y = 2.0 * s`, `shadow_color = Rgba::new(0, 0, 0, 96)`).
  - Footer row (`height = 20 * s`): `6 px` circular dot (`theme.highlight` if `card.focused` else `theme.muted`) + single-line `11.5 px` title (`theme.text` if `card.focused` else `theme.secondary_text`, truncated cleanly to fit `thumb_w`).
- In `build_and_render`: iterate `self.thumb_rects.iter().enumerate()` pairing `idx` with `cards.get(idx).is_some_and(|c| c.focused)` (since `thumb_rects` is extracted in card order); draw texture with `thumb_radius = 10.0 * s * anim_scale` and overlay the matching `(1.5 * s).max(1.5) * anim_scale` rounded rim border (`theme.highlight` if focused else `theme.accent`, faded by `open_progress`).
- Update `ui::preview::` tests for the new dimensions and borderless structure (noting `card_thumb_width_logical(None, 248)` returns `248` when `CARD_PAD_LOGICAL = 0`).

### Done when

- `cargo fmt -- --check`, `cargo test --offline -p tema-shell ui::preview::`, and `cargo check --offline --workspace --bins` pass with 0 warnings.

### Commit

`Upgrade WorkspacePreviewView to borderless floating preview strip`

---

## Phase 1C (parallel): Option 3A — GNOME / macOS Bento Quick Settings Control Center

- **Goal:** Redesign `ControlCenterView` to the Option A Bento Quick Settings design (`368 px` wide, 2×2 big icon toggle tiles with collapsible Wi-Fi/BT drawers, thick `26 px` pill sliders with embedded icons & circular thumbs + mute toggle + collapsible Audio picker, auto-sizing notifications footer, and 4-icon power bar) and wire dynamic surface resizing in `bin/tema-shell.rs`.
- **Edit:**
  - `crates/tema-shell/src/ui/control_center.rs`
  - `crates/tema-shell/src/ui/mod.rs` (re-export `ControlCenterDrawer`)
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts

In `crates/tema-shell/src/ui/control_center.rs`:
- Set `pub const CC_LOGICAL_W: u32 = 368;` and `pub const CC_LOGICAL_H: u32 = 380;` (default compact height when collapsed and no notifications).
- Define `#[derive(Clone, Copy, Debug, Eq, PartialEq)] pub enum ControlCenterDrawer { Wifi, Bluetooth, Audio }` (re-exported in `ui/mod.rs`).
- Extend `ControlCenterAction` with `ToggleDrawer(ControlCenterDrawer)` (keep `ToggleMute` on the enum!).
- Add `expanded: Option<ControlCenterDrawer>` on `ControlCenterView` with:
  - `pub fn toggle_drawer(&mut self, drawer: ControlCenterDrawer)`
  - `pub fn expanded_drawer(&self) -> Option<ControlCenterDrawer>`
  - `pub fn preferred_height(&self, audio: &AudioState, dbus: &DbusSnapshot) -> u32`:
    - Computes exact height from visible sections so no section ever overflows:
      - Base (outer pad + header + 2×2 tiles + Sound slider card + Power bar + gaps): `~292 px`
      - `+ 56 px` if `dbus.brightness.device.is_some()` (note: `BrightnessState.device`, NOT `.available`!)
      - Expanded drawer height:
        - `Some(Wifi)` (when `dbus.wifi.available`): `44 + 28 * dbus.wifi.access_points.len().min(3).max(1)`
        - `Some(Bluetooth)` (when `dbus.bluetooth.available`): `44 + 28 * dbus.bluetooth.devices.len().min(3).max(1)`
        - `Some(Audio)`: `24 + (if sinks > 0 { 18 + 26 * sinks.min(3) } else { 0 }) + (if sources > 0 { 18 + 26 * sources.min(2) } else { 0 })` (min `48` if empty)
      - Notifications: `+ 24 px` when `dbus.notifications.history.is_empty()` else `+ 38 + 34 * dbus.notifications.history.len().min(3)`
      - Clamped to `300..=720`.
- **Visual layout (matching Option A mockup in ClearNavy):**
  1. **Header (`22 px`):** `7 px` blue dot (`theme.highlight`) + bold `13 px` `"Control Center"` on left; battery `"{:.0}% \u{f0e7}"` when `dbus.battery.is_present` (note: `is_present`, NOT `present`!) else `"ClearNavy"` on right.
  2. **2×2 Big Icon Toggle Tiles (`height: 54 px` each, `radius: 12 px`, `gap: 8 px`):**
     - **Wi-Fi** (split tile: left `flex_grow: 1` emits `ToggleWifi(!wifi.enabled)`, right `28 px` chevron `"›"` emits `ToggleDrawer(Wifi)` when `wifi.available`; solid `theme.highlight` fill with `theme.background` text when `wifi.enabled`, `theme.surface` fill when off; icon `\u{f1eb}`, subtitle active SSID or `"Off"` / `"Unavailable"`).
     - **Bluetooth** (split tile: left emits `ToggleBluetooth(!bt.powered)`, right `28 px` chevron `"›"` emits `ToggleDrawer(Bluetooth)` when `bt.available`; solid `theme.highlight` fill with `theme.background` text when `bt.powered`; icon `\u{f293}`, subtitle first connected device name or `"On"` / `"Off"` / `"Unavailable"`).
     - **Night Light** (full tile emits `ToggleNightLight`; soft `Rgba::new(theme.highlight.r, theme.highlight.g, theme.highlight.b, 46)` fill + `theme.highlight` border when active; icon `\u{f186}`, subtitle `"On · {temp}K"` or `"Off"`).
     - **Do Not Disturb** (full tile emits `ToggleDnd`; soft highlight tint + highlight border when active; icon `\u{f1f6}`, subtitle `"Silenced"` or `"Off"`).
  3. **Inline collapsible drawer** (only when `expanded == Some(Wifi)` or `expanded == Some(Bluetooth)`): compact `theme.surface` card (`radius: 12 px`) with header (`"WI-FI NETWORKS"` + `"Scan"` button, or `"BLUETOOTH DEVICES"` + `"Scan"`/`"Stop"` button) and up to 3 selectable rows.
  4. **Thick Pill Sliders Card (`theme.surface`, `radius: 12 px`, padding `10 px`):**
     - **Sound:** row `"Sound"` on left; compact Mute button (`ToggleMute`, `"Mute"`/`"Muted"` or `\u{f028}`/`\u{f0581}`) + `"{vol}%"` + `"Devices ›"` (`ToggleDrawer(Audio)`) on right; **`26 px` tall pill slider track** (`radius: 13 px`, outer `HitId` = `HIT_VOLUME_SLIDER`, inner fill `theme.highlight` with `hit_id: None`, embedded `\u{f028}`/`\u{f0581}` icon on left, and **`18 px` circular `theme.text` thumb** at the right edge of the fill).
     - Inline collapsible **Audio Output / Input picker** (only when `expanded == Some(Audio)`): compact list of up to 3 sinks (`SelectSink`) and 2 sources (`SelectSource`).
     - **Display** (only when `dbus.brightness.device.is_some()`): row `"Display"` on left, `"{pct}%"` on right; **`26 px` tall pill slider track** (`HIT_BRIGHTNESS_SLIDER`, `theme.success` fill, embedded `\u{f00e0}` icon, `18 px` circular thumb).
  5. **Auto-Sizing Notifications:**
     - When `dbus.notifications.history.is_empty()`: slim `22 px` 1-line muted row `"\u{f009a} No unread notifications"`.
     - When non-empty: compact `theme.surface` card with `"NOTIFICATIONS ({len})"` + `"Clear"` button and up to 3 newest-first entries.
  6. **Icon-only 4-Button Power Bar (`height: 34 px`):** 4 equal rounded pill icon buttons (`\u{f023}` Lock, `\u{f186}` Suspend, `\u{f0709}` Reboot, `\u{f011}` Power Off in `theme.danger`).
- Update `ui::control_center::` unit tests to cover drawer toggling, `preferred_height`, `ToggleMute`, slider hit-testing, and Wi-Fi/BT/Audio drawer actions.

In `crates/tema-shell/src/bin/tema-shell.rs`:
- Import `ControlCenterDrawer` from `tema_shell::ui` and remove `CC_LOGICAL_H` from imports if no longer referenced (0 warnings!).
- Add `logical_h: u32` field to `ControlCenterSurface`.
- In `toggle_control_center` (where `audio` is `&AudioState` and `dbus_snap` is `&DbusSnapshot`): construct `let mut view = ControlCenterView::new();` before `create_layer_surface`, compute `let initial_h = view.preferred_height(audio, dbus_snap);`, pass `(CC_LOGICAL_W, initial_h)` to `create_layer_surface`, and store `logical_h: initial_h` on `ControlCenterSurface`.
- In `LayerConfigure` for `control_center`: fall back to `cc.logical_h` (not `CC_LOGICAL_H`) when `height == 0`.
- Add helper `sync_control_center_height(cc: &mut ControlCenterSurface, audio: &AudioState, dbus: &DbusSnapshot, client: &mut WaylandClient)`: computes `new_h = cc.view.preferred_height(audio, dbus)`; if `new_h != cc.logical_h`, sets `cc.logical_h = new_h`, calls `client.set_layer_size(cc.ids.layer_surface_id, CC_LOGICAL_W, new_h)`, and updates `cc.configured = Some((w, new_h))` if `Some((w, _))`.
- Handle `ControlCenterAction::ToggleDrawer(drawer)` by re-borrowing `if let Some(cc) = control_center.as_mut()`, calling `cc.view.toggle_drawer(drawer)` (sending `NetworkCommand::Refresh` / `BluetoothCommand::Refresh` when expanding Wifi / Bluetooth), calling `sync_control_center_height(cc, &audio.state(), &dbus_snap, &mut client)`, and calling `present_control_center`.
- Call `sync_control_center_height` in the live `audio` and `dbus` update blocks while `control_center` is open before `present_control_center`.

### Done when

- `cargo fmt -- --check`, `cargo test --offline -p tema-ipc`, `cargo test --offline -p tema-shell`, and `cargo build --offline --workspace --bins` pass with 0 warnings.

### Commit

`Redesign ControlCenterView into Option A Bento Quick Settings with collapsible drawers and auto-height`
