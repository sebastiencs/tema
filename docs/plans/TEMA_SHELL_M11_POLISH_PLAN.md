# `tema-shell` M11 Plan — Visual Polish, Hover System Monitor & Unified Animations (Smooth + Spring)

Fix font matching and dependency debug-log spam, add crisp Nerd Font icons and auto-hiding `Media` pill to the bar, polish the Bento System Monitor (deduplicated Btrfs mounts, Apple/DRM CPU & GPU model detection, RAM in MB/GB, horizontal process bars, brighter sparklines, `Pin` toggle), add hover-triggered System Monitor with a 180 ms grace timer, and implement unified open/close animations across all popups and bar transitions supporting both **Option A (`smooth` — default)** and **Option B (`spring`)** via KDL config.

## Prerequisites

- Base branch: `tema-shell` (`142d85b`), worktree `.claude/worktrees/tema-shell-polish` (branch `tema-shell-polish`).

## Read first

- `crates/tema-shell/src/config.rs` (`ShellConfig`, `ThemeConfig`, KDL parsing)
- `crates/tema-shell/src/render/text.rs` (`TextEngine`, `shape_line`, `family_from_name`)
- `crates/tema-shell/src/telemetry.rs` (`TelemetrySnapshot`, `ProcessEntry`, `read_mounts`, `read_gpu_metrics`)
- `crates/tema-shell/src/ui/anim.rs` (`AnimFloat`, `SpringFloat`, `CubicBezier`)
- `crates/tema-shell/src/ui/layout.rs` (`LayoutOutput`, `DrawOp`)
- `crates/tema-shell/src/ui/bar.rs`, `ui/monitor.rs`, `ui/control_center.rs`, `ui/preview.rs`, `ui/notifications.rs`, `ui/tray_menu.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M11 is done:**
- **Zero font fallback spam:** Default font is `"JetBrainsMono Nerd Font"`, `TextEngine` resolves and caches requested named families against `FontSystem::db()` once (passing CSS generics straight through), and `StderrLogger` filters non-`tema_shell` dependency logs to `Warn` unless `RUST_LOG` is explicitly set to `debug`/`trace`.
- **Configurable animations (`animations style="smooth" | "spring"`):**
  - Default `AnimationStyle::Smooth` (Option A): `CubicBezier::EASE_OUT_EXPO` (180 ms open / 130 ms close), Slide 12 px away from bar edge + Scale `0.95 → 1.0` + Fade `0 → 1`.
  - Optional `AnimationStyle::Spring` (Option B): `SpringFloat` (`stiffness = 380.0, damping = 24.0`), subtle organic overshoot and instant mid-flight reversal.
  - Applied uniformly across **Bento System Monitor**, **Control Center**, **Workspace Previews** (including smooth close + workspace glide), **Tray Menu**, **Notifications** (slide from right + fade), and **Bar** hover transitions.
- **Bar polish:**
  - Nerd Font icons on `Stats`, `Audio`, `Battery`, `Clock`, and `ControlCenter` (`󰍜`).
  - `BarModule::Media` auto-hides completely when no MPRIS player is active or stopped (no more `"No Media"` pill).
  - `BarModule::Title` caches the last focused window `(id, label)` on `BarView` while that `id` remains in `tema.windows`, avoiding `"Desktop"` flicker when a layer-shell popup takes focus.
- **Bento System Monitor polish + Hover-to-open & Pin:**
  - Hovering the `Stats` bar pill opens the Bento System Monitor (backdrop-free, with 180 ms grace timer so moving the cursor into the popup keeps it open).
  - Clicking **Pin** (inside the monitor header) or clicking the `Stats` pill toggles `monitor_pinned` (stays backdrop-free so you can interact with windows while pinned; `Escape` or clicking `Stats`/`Pin` unpins and smoothly closes it).
  - Deduplicated Btrfs mounts (`/` vs `/home`), detected CPU/GPU model name (including Apple Silicon `/proc/device-tree/model`), Top Processes showing name + horizontal bar + RAM in `MB`/`GB` (no raw PID), and brighter sparkline curves/fills.

## Versions

No new crate dependencies.

## Dependency graph

- **Phase 1:** Config (`AnimationStyle`), font resolution & logger filter, telemetry polish (`config.rs`, `render/text.rs`, `telemetry.rs`, `ui/monitor.rs` test literal update only, `bin/tema-shell.rs` logger only)
- **Phase 2:** `MotionFloat` + `LayoutOutput::apply_motion_transform` + Bar visual polish (`ui/anim.rs`, `ui/layout.rs`, `ui/mod.rs`, `ui/bar.rs`) — depends on Phase 1
- **Phase 3:** Bento Monitor polish + `MotionFloat` animations across popup views (`ui/monitor.rs`, `ui/control_center.rs`, `ui/preview.rs`, `ui/notifications.rs`, `ui/tray_menu.rs`, `bin/tema-shell.rs` temporary `TogglePin` match arm only) — depends on Phase 2
- **Phase 4:** Hover System Monitor + `Pin` + `FrameDone`-paced open/close animations in `bin/tema-shell.rs` — depends on Phase 3

---

## Phase 1: Config (`AnimationStyle`), Font Resolution, Logger Filter & Telemetry Polish

- **Goal:** Add `AnimationStyle` (`Smooth`/`Spring`) to `ShellConfig`, fix default font & cached `TextEngine` family resolution, filter dependency debug logs, and polish `TelemetryCollector` (deduplicated mounts, CPU/GPU model names, process `rss_bytes` + MB/GB formatter).
- **Edit:**
  - `crates/tema-shell/src/config.rs`
  - `crates/tema-shell/src/render/text.rs`
  - `crates/tema-shell/src/telemetry.rs`
  - `crates/tema-shell/src/ui/monitor.rs` (ONLY update `tests::sample_snapshot()` struct literals for `cpu_model` and `rss_bytes`)
  - `crates/tema-shell/src/bin/tema-shell.rs` (ONLY `StderrLogger`)

### Contracts

In `crates/tema-shell/src/config.rs`:
```rust
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AnimationStyle {
    #[default]
    Smooth,
    Spring,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AnimationsConfig {
    pub style: AnimationStyle,
}
```
- Add `pub animations: AnimationsConfig` to `ShellConfig` (defaulting to `AnimationsConfig::default()`).
- Parse KDL node `animations`: property `style="smooth"` → `AnimationStyle::Smooth`, `style="spring"` → `AnimationStyle::Spring`; unknown value logs a warning and keeps `Smooth`.
- Change `ThemeConfig::from_preset` default font from `"JetBrains Mono Nerd Font"` to `"JetBrainsMono Nerd Font"`.

In `crates/tema-shell/src/render/text.rs`:
- Add `resolved_families: HashMap<String, String>` cache on `TextEngine`.
- Pass generic CSS family names (`""`, `"sans-serif"`, `"serif"`, `"monospace"`, `"cursive"`, `"fantasy"`) straight through `family_from_name` without remapping.
- For named families, resolve once against `self.font_system.db().faces()` and cache in `resolved_families`:
  1. Exact case-insensitive match in `db`.
  2. Space-normalized match (stripping ASCII whitespace, e.g. `"JetBrains Mono Nerd Font"` → `"JetBrainsMono Nerd Font"`).
  3. First available from `["JetBrainsMono Nerd Font", "JetBrains Mono", "Adwaita Mono", "DejaVu Sans Mono", "Adwaita Sans", "Cantarell"]` present in `db`.
  4. Generic `"monospace"`.
- Use the cached resolved family in `TextEngine::shape_line`.

In `crates/tema-shell/src/telemetry.rs`:
- Add `pub rss_bytes: u64` to `ProcessEntry` (populated in `sample_top_processes` as `rss_pages.saturating_mul(self.page_size_bytes)`).
- Add `pub fn format_bytes_mb_gb(bytes: u64) -> String`: `0` → `"0 MB"`, `< 1024 MiB` → `"{mb} MB"` (rounded, minimum `1 MB` when `bytes > 0`), `>= 1024 MiB` → `"{gb:.1} GB"`.
- Add `pub cpu_model: String` to `TelemetrySnapshot`, populated once in `TelemetryCollector::new()` via `detect_cpu_model()` (checking `/proc/device-tree/model` first for Apple/ARM SoCs, else `/proc/cpuinfo` `model name`, trimming `(R)`/`(TM)`/`CPU` noise; fallback `"CPU"`).
- Extract pure helper `pub fn dedup_mounts(raw: Vec<(u64, u64, MountMetrics)>) -> Vec<MountMetrics>` deduplicating by `(fsid, total_blocks)` (and `dev` when `fsid == 0`) so Btrfs `/` and `/home` subvolumes sharing the same filesystem are only emitted once (`/`), and call it from `read_mounts()`.
- In `read_gpu_metrics()`: if no DRM card exposes `gpu_busy_percent`/`vram`/`temp_c`, fall back to returning `Some(GpuMetrics { name, busy_pct: None, temp_c: None, vram_used_mb: None, vram_total_mb: None })` when a DRM card driver or Apple `/proc/device-tree/model` (e.g. `"Apple M4 GPU"`) is detected.

In `crates/tema-shell/src/bin/tema-shell.rs`:
- In `StderrLogger::enabled`: if `self.max_level <= log::LevelFilter::Info` and `!metadata.target().starts_with("tema_shell")`, require `metadata.level() <= log::LevelFilter::Warn`.

### Tests

- `config_parses_animations_style_smooth_and_spring` (and update existing tests asserting `"JetBrains Mono Nerd Font"` → `"JetBrainsMono Nerd Font"`)
- `text_engine_normalizes_spaced_font_family_names`
- `telemetry_formats_mb_gb_and_dedups_identical_mounts` (testing `format_bytes_mb_gb` and `dedup_mounts` directly)

### Done when

- `cargo fmt -- --check`, `cargo test --offline -p tema-shell config::`, `cargo test --offline -p tema-shell render::text::`, `cargo test --offline -p tema-shell telemetry::`, and `cargo check --offline --workspace --bins` pass with 0 warnings.

### Commit

`Add animation style config, cached font resolution, log filtering, and telemetry polish`

---

## Phase 2: `MotionFloat`, `LayoutOutput::apply_motion_transform`, and Bar Polish

- **Goal:** Add unified `MotionFloat` (`Smooth` + `Spring`) and `LayoutOutput::apply_motion_transform`, add Nerd Font icons to bar pills, auto-hide idle `Media` pill, cache last focused window title on `BarView`, and expose `is_stats_hit`.
- **Edit:**
  - `crates/tema-shell/src/ui/anim.rs`
  - `crates/tema-shell/src/ui/layout.rs`
  - `crates/tema-shell/src/ui/mod.rs`
  - `crates/tema-shell/src/ui/bar.rs`

### Contracts

In `crates/tema-shell/src/ui/anim.rs`:
```rust
#[derive(Clone, Copy, Debug)]
pub struct MotionFloat { ... }
```
- `MotionFloat::new(initial: f32, style: AnimationStyle, open_duration: Duration, close_duration: Duration) -> Self`
  - `AnimationStyle::Smooth`: uses `AnimFloat` with `CubicBezier::EASE_OUT_EXPO` (uses `open_duration` when target increases, `close_duration` when target decreases).
  - `AnimationStyle::Spring`: uses `SpringFloat::new(initial, 380.0, 24.0)` + `last_step: Option<Instant>` so `step(now: Instant)` computes `dt = now.saturating_duration_since(prev).as_secs_f32()` (defaulting to `1.0 / 60.0` on the first step after `set_target`).
- Methods: `set_style(&mut self, style: AnimationStyle)`, `set_target(&mut self, target: f32, now: Instant)`, `snap(&mut self, value: f32)`, `value(&self) -> f32`, `target(&self) -> f32`, `is_active(&self) -> bool`, `step(&mut self, now: Instant) -> bool`.

In `crates/tema-shell/src/ui/layout.rs`:
- Add `pub fn fade_rgba(c: Rgba, factor: f32) -> Rgba`.
- Add `pub fn apply_motion_transform(&mut self, phys_w: f32, phys_h: f32, offset_x: f32, offset_y: f32, scale_factor: f32, opacity: f32)` on `LayoutOutput`:
  - Scales all `DrawOp::RoundedRect`, `DrawOp::Gradient`, `DrawOp::Text` positions/glyph quads, and `hit_rects` around `(phys_w * 0.5, phys_h * 0.5)` by `scale_factor`, translates by `(offset_x, offset_y)`, and multiplies all RGBA alpha channels (including `GradientKind::Linear` / `Radial` colors) by `opacity.clamp(0.0, 1.0)`.

In `crates/tema-shell/src/ui/mod.rs`:
- Re-export `MotionFloat` and `fade_rgba`.

In `crates/tema-shell/src/ui/bar.rs`:
- Store `anim_style: AnimationStyle` on `BarView` (updated from `config.animations.style` in `layout()`) and switch `hover_anims: HashMap<HitId, MotionFloat>` (keeping `set_hovered(&mut self, hit: Option<HitId>, now: Instant) -> bool` signature unchanged!).
- Store `last_focused_window: Option<(u64, String)>` on `BarView`:
  - In `layout()`, if `tema.focused_window` is `Some(w)` with non-empty `title` or `app_id`, update `last_focused_window = Some((w.id, label))`; else if `last_focused_window` is `Some((id, _))` and `tema.windows.iter().all(|w| w.id != *id)`, clear it.
  - `BarModule::Title` uses `tema.focused_window`, then `self.last_focused_window`, then `"Desktop"`.
- Nerd Font icons on bar labels:
  - `Stats`: ` {cpu}%`, ` {ram}%`, ` {temp}°C`, `󰓅 {net}` (joined with `"  "`).
  - `Audio`: `󰖁 --%` when no default sink, `󰖁 Muted` when muted, ` {vol}%` otherwise.
  - `Battery`: formatted directly from `dbus.battery` in `ui/bar.rs` (do not alter `battery.rs`): ` {pct}%` when `Charging | Full`, ` {pct}%` otherwise.
  - `Clock`: `󰥔 {formatted}`.
  - `ControlCenter`: `󰍜`.
- `BarModule::Media`: return `None` from `module_text_spec` when `dbus.media.player_name.is_none() || dbus.media.title.is_empty() || matches!(dbus.media.status, PlaybackStatus::Stopped)` so the center pill auto-hides completely when idle.
- Add `pub fn is_stats_hit(&self, id: HitId) -> bool` on `BarView`.

### Tests

- `motion_float_converges_in_both_smooth_and_spring_modes`
- `layout_output_apply_motion_transform_scales_translates_and_fades`
- Update existing `ui::bar::` tests (including the 5 tests affected by hidden idle `Media` pill) and verify Nerd Font icons, `last_focused_window` fallback, and `is_stats_hit`.

### Done when

- `cargo fmt -- --check`, `cargo test --offline -p tema-shell ui::anim::`, `cargo test --offline -p tema-shell ui::layout::`, `cargo test --offline -p tema-shell ui::bar::`, and `cargo check --offline --workspace --bins` pass with 0 warnings.

### Commit

`Add MotionFloat animator, shared layout motion transform, and bar visual polish`

---

## Phase 3: Bento Monitor Polish & Unified Open/Close Animations on All Popup Views

- **Goal:** Polish `BentoMonitorView` (`Pin` button, CPU/GPU model labels, RAM MB/GB, horizontal process bars, brighter sparklines) and add `MotionFloat` open/close animations (`Smooth` & `Spring`) across `BentoMonitorView`, `ControlCenterView`, `WorkspacePreviewView`, `TrayMenuView`, and `NotificationStackView`.
- **Edit:**
  - `crates/tema-shell/src/ui/monitor.rs`
  - `crates/tema-shell/src/ui/control_center.rs`
  - `crates/tema-shell/src/ui/preview.rs`
  - `crates/tema-shell/src/ui/tray_menu.rs`
  - `crates/tema-shell/src/ui/notifications.rs`
  - `crates/tema-shell/src/bin/tema-shell.rs` (ONLY add temporary `MonitorAction::TogglePin => continue,` arm so workspace compiles)

### Contracts

**Shared `opened` + `open_anim` contract** (for `BentoMonitorView`, `ControlCenterView`, `TrayMenuView`, `NotificationStackView`, `WorkspacePreviewView`):
- `new()` initializes `opened: false` and `open_anim = MotionFloat::new(1.0, AnimationStyle::Smooth, Duration::from_millis(180), Duration::from_millis(130))` so standalone layout tests without `set_open` render at full opacity (`1.0`).
- `set_open(&mut self, open: bool, style: AnimationStyle, now: Instant)`:
  - Calls `self.open_anim.set_style(style)`.
  - If `open && !self.opened`: sets `self.opened = true`, `self.open_anim.snap(0.0)`, then `self.open_anim.set_target(1.0, now)`.
  - Else if `open`: `self.open_anim.set_target(1.0, now)` (smoothly reverses mid-close!).
  - Else: `self.opened = true; self.open_anim.set_target(0.0, now)`.
- `step_animations(&mut self, now: Instant) -> bool`, `has_active_animations(&self) -> bool`, `open_progress(&self) -> f32` (`self.open_anim.value().clamp(0.0, 1.0)`), and `is_fully_closed(&self) -> bool` (`self.opened && !self.open_anim.is_active() && self.open_anim.target() <= 0.0 && self.open_anim.value() <= 0.001`).

In `crates/tema-shell/src/ui/monitor.rs`:
- Extend `MonitorAction` with `TogglePin`.
- Add `pinned: bool` (`set_pinned`, `is_pinned`) and clickable `Pin` / `Pinned` pill button in the header (`MonitorAction::TogglePin`).
- CPU card shows `snap.cpu_model`; GPU strip shows `gpu.name` even when `busy_pct` is `None`.
- Top Processes: omit raw PID, show process name + horizontal usage bar (normalized to max visible RAM/CPU) + `format_bytes_mb_gb(p.rss_bytes)`.
- Brighten sparkline area fill alpha (`0x90` top → `0x10` bottom) and fade sparkline stroke/fill colors by `open_progress()`.
- Apply `LayoutOutput::apply_motion_transform` with slide `dir * 12.0 * s * (1.0 - p)` (`dir = -1.0` when `BarPosition::Top`, `+1.0` when `Bottom`), scale `0.95 + 0.05 * p`, opacity `p.clamp(0.0, 1.0)` (transforming `sparkline_rects` to match).

In `crates/tema-shell/src/ui/control_center.rs` & `ui/tray_menu.rs`:
- Add `opened` + `open_anim: MotionFloat` applying `LayoutOutput::apply_motion_transform` (slide `dir * 12.0 * s * (1.0 - p)` based on `config.bar.position`, scale `0.95 + 0.05 * p`, opacity `p.clamp(0.0, 1.0)`).

In `crates/tema-shell/src/ui/preview.rs`:
- Upgrade `open_anim` and `glide_x` to `MotionFloat`.
- Keep `open_or_glide(&mut self, target_x: f32, now: Instant)` compiling (using stored `anim_style`), add `set_animation_style(&mut self, style: AnimationStyle)` and `set_open(&mut self, open: bool, style: AnimationStyle, now: Instant)` + `is_fully_closed(&self) -> bool`.
- When `open_or_glide` is called while `open_anim.target() <= 0.0` (mid-close), re-target `open_anim` back to `1.0`.
- Use `LayoutOutput::apply_motion_transform` (sliding from bar edge per `config.bar.position`) and transform `thumb_rects` to match. Update `preview_view_open_and_glide_animations_settle` if slide offset extends slightly beyond `log_h`.

In `crates/tema-shell/src/ui/notifications.rs`:
- Add `opened` + `open_anim: MotionFloat` sliding from right (`offset_x = 20.0 * s * (1.0 - p)`, `offset_y = 0.0`, `scale = 0.97 + 0.03 * p`, `opacity = p.clamp(0.0, 1.0)`), translating `icon_rects` by the same transform and exposing `open_progress(&self) -> f32` for icon texture tint fading.

### Tests

- Update/add unit tests in `ui::monitor::`, `ui::control_center::`, `ui::preview::`, `ui::tray_menu::`, and `ui::notifications::` covering `TogglePin`, MB/GB process formatting, and `MotionFloat` open/close progression (`is_fully_closed()`).

### Done when

- `cargo fmt -- --check`, `cargo test --offline -p tema-shell ui::`, and `cargo check --offline --workspace --bins` pass with 0 warnings.

### Commit

`Polish BentoMonitorView and add unified MotionFloat open/close animations to all popups`

---

## Phase 4: Hover System Monitor (Grace Timer + Pin) & `FrameDone`-Paced Animations in `tema-shell`

- **Goal:** Trigger Bento System Monitor on `Stats` pill hover with a 180 ms grace timer and `Pin` toggle, and drive smooth `FrameDone`-paced open and close animations across all popups before unmapping surfaces.
- **Edit:**
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Steps

1. Add `frame_pending: bool` to `MonitorSurface`, `ControlCenterSurface`, and `TrayMenuSurface` (matching `PreviewSurface` and `NotificationSurface`), and pass `request_frame: bool` to `present_monitor`, `present_control_center`, and `present_tray_menu` (requesting `wl_surface.frame` in **both** GPU and `wl_shm` paths!).
2. Add `MONITOR_GRACE_DURATION = Duration::from_millis(180)` and track `monitor_hover_grace: Option<Instant>`, `monitor_hovered_pill: bool`, `monitor_hovered_popup: bool`, `monitor_pinned: bool`.
3. When hovering `Stats` pill (`bar.view.is_stats_hit(hit)`): cancel `monitor_hover_grace`, set `monitor_hovered_pill = true`, and open `monitor_popup` (unpinned, **backdrop-free** so hovering away works naturally) with `view.set_open(true, config.animations.style, now)` + request `FrameDone`.
4. When pointer enters `monitor_popup`: set `monitor_hovered_popup = true`, cancel `monitor_hover_grace`. When pointer leaves `Stats` pill or `monitor_popup`: if `!monitor_pinned && !monitor_hovered_pill && !monitor_hovered_popup`, set `monitor_hover_grace = Some(now + MONITOR_GRACE_DURATION)` (included in `poll` timeout!).
5. When `monitor_hover_grace` expires: call `request_close_monitor(...)` which starts `view.set_open(false, config.animations.style, now)` + requests `FrameDone` (or destroys immediately if `configured.is_none()`).
6. Clicking `Stats` pill or `MonitorAction::TogglePin` toggles `monitor_pinned` (and calls `view.set_pinned(monitor_pinned)`); pinned monitor stays **backdrop-free** so other windows remain interactive; `Escape` or clicking `Stats`/`Pin` while pinned unpins and starts the smooth close animation. (`CtlRequest::ToggleStats` toggles pinned monitor open/closed.)
7. For `monitor_popup`, `control_center`, `preview_popup`, `tray_menu_popup`, and `notif_surface`:
   - Start `view.set_open(true, config.animations.style, now)` on open and `view.set_open(false, config.animations.style, now)` on normal dismiss (backdrop click, `Escape`, toggle off, grace timeout). If `configured.is_none()`, destroy immediately instead of waiting for `FrameDone`.
   - For `notif_surface`: cache `last_toasts: Vec<Notification>` while `active` becomes empty so the close animation renders the outgoing toasts instead of blanking out, and fade icon texture tint by `notif.view.open_progress()`.
   - On `FrameDone` for each popup surface: set `frame_pending = false`, call `view.step_animations(now)`. If `view.is_fully_closed()`, destroy/cleanup the surface (and close `backdrop` if no other backdrop popup is open); else re-render and request the next `FrameDone` while `view.has_active_animations()`.
   - On `LayerClosed`, `OutputRemoved`, or daemon shutdown: destroy immediately and preserve GPU drop order (`drop(...)` before `drop(gpu)`).
   - Preserve `polkit_modal` at the very top of `ShellEvent::Key` before `log::info!("key: ...")`.
8. Run full `cargo fmt -- --check`, `cargo test --offline -p tema-ipc`, `cargo test --offline -p tema-shell`, and `cargo build --offline --workspace --bins`.

### Done when

- All tests and workspace binaries pass with 0 warnings.

### Commit

`Add hover System Monitor with pin toggle and FrameDone-paced open/close animations`
