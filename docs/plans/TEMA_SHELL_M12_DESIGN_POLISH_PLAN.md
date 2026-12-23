# `tema-shell` M12 Plan — Premium 2+3+1 Bento Monitor, True-Aspect Workspace Previews & Snug Bar Alignment

Upgrade `BentoMonitorView` to the refined **2 + 3 + 1** Quickshell-inspired Bento Telemetry Dashboard (hero CPU & GPU cards with embedded per-core & VRAM bars, 3 compact Memory / NVMe I/O / Network sparkline cards, and sleek thin-track Top Processes), upgrade `WorkspacePreviewView` to **Option 1 — True-Aspect Adaptive Cards** (zero black letterbox bars), fix the double-counted bar clearance on all popups so they sit a crisp `8 px` from the bar, align the System Monitor horizontally under the `Stats` pill, fix Btrfs mount deduplication and Apple M4 CPU/GPU naming, and eliminate the remaining `SansSerif` debug log.

## Prerequisites

- Base branch: `tema-shell` (`80a3c69`), worktree `.claude/worktrees/tema-shell-m12` (branch `tema-shell-m12`).

## Read first

- `crates/tema-shell/src/telemetry.rs` (`TelemetrySnapshot`, `TelemetryCollector`, `read_mounts`, `read_gpu_metrics`, `clean_cpu_model`, `detect_apple_gpu_name_from_model`)
- `crates/tema-shell/src/render/text.rs` (`TextEngine`, `FALLBACK_FONT_FAMILIES`, `FontSystem`)
- `crates/tema-shell/src/ui/monitor.rs` (`BentoMonitorView`, `BENTO_LOGICAL_W`, `BENTO_LOGICAL_H`)
- `crates/tema-shell/src/ui/preview.rs` (`WorkspacePreviewView`, `PreviewCardData`, `preferred_size`)
- `crates/tema-shell/src/ui/bar.rs` (`BarView`, `last_layout`)
- `crates/tema-shell/src/bin/tema-shell.rs` (`notification_anchor_and_margins`, `tray_menu_margins`, `open_monitor_popup`, `handle_bar_hover`, `sync_preview_margins`, `collect_preview_cards`, `StderrLogger`)

## Dependency graph

- **Phase 1:** Telemetry enrichment + `/proc/self/mountinfo` Btrfs dedup + clean Apple M4 naming + `TextEngine` default `SansSerif`/`Monospace` DB registration + `StderrLogger` `cosmic_text` filter (`telemetry.rs`, `render/text.rs`, `ui/monitor.rs` test literal update only, `bin/tema-shell.rs` logger only)
- **Phase 2A (parallel):** Redesign `BentoMonitorView` to the **2 + 3 + 1** Bento Dashboard (`ui/monitor.rs`) — depends on Phase 1
- **Phase 2B (parallel):** Redesign `WorkspacePreviewView` to **Option 1 — True-Aspect Adaptive Cards** + `BarView::stats_pill_center_x` (`ui/preview.rs`, `ui/bar.rs`, `bin/tema-shell.rs` temporary `aspect_ratio: None` field only) — depends on Phase 1
- **Phase 3:** Fix double-counted popup bar clearance (`8 px`), align `monitor_popup` horizontally under the `Stats` pill, wire captured texture `aspect_ratio` into `WorkspacePreviewView` with dynamic resize (`bin/tema-shell.rs`) — depends on Phases 2A & 2B

---

## Phase 1: Telemetry Enrichment, Btrfs Dedup, Apple M4 Naming & Zero `SansSerif` Spam

- **Goal:** Populate all fields needed by the 2+3+1 Bento Monitor (`cpu_freq_ghz`, `ram_cache_gb`, `zram_used_gb`, `zram_total_gb`, `disk_read_mb_s`, `disk_write_mb_s`, `net_iface`, `net_history`, `gpu_history`), deduplicate Btrfs mounts via `/proc/self/mountinfo` device source, clean Apple M4 CPU/GPU names, and set default `SansSerif`/`Monospace` in `FontSystem::db_mut()` so `cosmic_text` never logs missing `SansSerif`.
- **Edit:**
  - `crates/tema-shell/src/telemetry.rs`
  - `crates/tema-shell/src/render/text.rs`
  - `crates/tema-shell/src/ui/monitor.rs` (ONLY update `tests::sample_snapshot()` struct literal for new `TelemetrySnapshot` fields)
  - `crates/tema-shell/src/bin/tema-shell.rs` (ONLY `StderrLogger`)

### Contracts

In `crates/tema-shell/src/telemetry.rs`:
- Add fields to `TelemetrySnapshot` (all have sensible `Default` values):
  - **Light-tier (always sampled):**
    - `pub ram_cache_gb: f32` (from `/proc/meminfo` `Cached + Buffers + SReclaimable` KiB → GiB)
    - `pub net_iface: String` (first active non-loopback interface from `/proc/net/dev` with highest byte total, or first non-`lo` name, e.g. `wlo0`)
    - `pub net_history: Vec<f32>` (rolling `HISTORY_LEN` KB/s samples of `(net_rx_bps + net_tx_bps) as f32 / 1024.0`)
  - **Full-tier (sampled only when `full_mode == true`; cleared/reset in `set_full_mode(false)`):**
    - `pub cpu_freq_ghz: Option<f32>` (read from `/sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq` kHz → GHz, fallback `/proc/cpuinfo` `cpu MHz` → GHz)
    - `pub zram_used_gb: f32` and `pub zram_total_gb: f32` (from `/sys/block/zram0/mm_stat` col 0 `orig_data_size` and `/sys/block/zram0/disksize`, `0.0` when absent)
    - `pub disk_read_mb_s: f32` and `pub disk_write_mb_s: f32` (delta sectors × 512 bytes/s → MB/s from `/proc/diskstats` summing whole-disk `nvme*n*` without `p` partition / `sd[a-z]` / `vd[a-z]`, tracked via `prev_disk: Option<(Instant, u64, u64)>` on `TelemetryCollector`, cleared in `set_full_mode(false)`)
    - `pub gpu_history: Vec<f32>` (rolling `HISTORY_LEN` samples of `gpu.busy_pct.unwrap_or(0.0)`, cleared in `set_full_mode(false)`)
- Btrfs mount dedup:
  - Add pure helper `pub fn parse_mountinfo_sources(content: &str) -> HashMap<String, String>` parsing `/proc/self/mountinfo` (splitting on `" - "`, mount point is field 4 of left half, mount source device is field 1 of right half).
  - In `read_mounts()`: read `/proc/self/mountinfo` sources; deduplicate `["/", "/home"]` by mount source string (when non-empty) OR `(fs_id, total_blocks)` so Btrfs `/` and `/home` on the same `/dev/nvme0n1p*` device emit `/` only.
- Clean Apple M4 naming:
  - Update `clean_cpu_model(raw: &str) -> String`: if `raw` contains `"Apple"` and a chip token (`M1`/`M2`/`M3`/`M4` + optional `Pro`/`Max`/`Ultra`), return uppercase compact form e.g. `"APPLE M4"` (or `"APPLE M4 PRO"`); otherwise keep existing cleanup.
  - Update `detect_apple_gpu_name_from_model(raw: &str) -> Option<String>`: return `Some(format!("{} GPU", clean_cpu_model(raw)))` (e.g. `Some("APPLE M4 GPU")`) when `raw` contains `"Apple"`.
  - In `read_gpu_metrics()`: include `"drm_aurora"` alongside `"asahi"` / `"apple"` when mapping `fallback_driver` to `apple_name`.
  - Update existing assertions in `telemetry_formats_mb_gb_and_dedups_identical_mounts` for `"APPLE M4"` / `"APPLE M4 GPU"`.

In `crates/tema-shell/src/render/text.rs`:
- In `TextEngine::new()`: after `let mut font_system = FontSystem::new();`, pick the best installed font from the existing `FALLBACK_FONT_FAMILIES` constant present in `font_system.db().faces()` and call `font_system.db_mut().set_monospace_family(&best)` and `font_system.db_mut().set_sans_serif_family(&best)` so `cosmic-text` never logs missing `SansSerif` even under `RUST_LOG=debug`.

In `crates/tema-shell/src/bin/tema-shell.rs`:
- In `StderrLogger::enabled`: suppress `cosmic_text` and `fontdb` logs below `Warn` unless `self.max_level == log::LevelFilter::Trace`.

### Tests

- `telemetry_parses_mountinfo_diskstats_and_apple_m4_model` (plus updated existing assertions in `telemetry_formats_mb_gb_and_dedups_identical_mounts`)

### Done when

- `cargo fmt -- --check`, `cargo test --offline -p tema-shell telemetry::`, `cargo test --offline -p tema-shell render::text::`, and `cargo check --offline --workspace --bins` pass with 0 warnings.

### Commit

`Enrich telemetry for 2+3+1 Bento Monitor, fix Btrfs dedup, and eliminate SansSerif log spam`

---

## Phase 2A (parallel): Premium 2 + 3 + 1 `BentoMonitorView` Redesign

- **Goal:** Redesign `BentoMonitorView` (`580×450`) to match the refined Quickshell 2 + 3 + 1 Bento Telemetry Dashboard aesthetic while keeping `Pin`, `CPU`/`RAM` sort, and `MotionFloat` animations.
- **Edit:**
  - `crates/tema-shell/src/ui/monitor.rs`

### Contracts & Layout

- Set `pub const BENTO_LOGICAL_W: u32 = 580;` and `pub const BENTO_LOGICAL_H: u32 = 450;`.
- Define `pub enum SparklineKind { Cpu, Gpu, Net }` (with `HIT_SPARKLINE_CPU`, `HIT_SPARKLINE_GPU`, `HIT_SPARKLINE_NET`).
- **Exact 2 + 3 + 1 Bento structure (ClearNavy palette, subtle `1 px` `#2E3E59` borders, generous padding):**
  1. **Header row (`26 px`):**
     - Left: `7 px` circular green dot (`theme.success`) + bold `13 px` `"System Monitor"` + compact rounded `Pin` / `Pinned` pill (`MonitorAction::TogglePin`).
     - Right: muted `10.5 px` `"load {l1:.2} {l2:.2} {l3:.2}  ·  up {uptime}"`.
  2. **Top Row — 2 Equal Hero Cards (`height: 128 px`, side-by-side `flex_grow: 1`):**
     - **CPU Card:**
       - Top meta row: muted uppercase `10 px` `"CPU  ·  {cpu_model}"` on left, `"{n}t"` on right.
       - Hero stat row: bold `20 px` `"{cpu_pct:.0}%"` + `11 px` `"{freq:.2} GHz"` (`theme.highlight`, if present) + `11 px` `"{temp:.0}°C"` (`theme.success`, if present).
       - Tall crisp **CPU sparkline** (`HIT_SPARKLINE_CPU`, `flex_grow: 1`; in `build_and_render` draw 2 faint `1 px` horizontal gridlines with `draw_rounded_rect` before `draw_sparkline` using `max_value = 100.0`).
       - Bottom strip inside CPU card: thin `3.5 px` per-core load mini-bars tucked along the bottom.
     - **GPU Card:**
       - Top meta row: muted uppercase `10 px` `"GPU  ·  {gpu_name}"` (or `"GPU"`).
       - Hero stat row: bold `20 px` `"{busy:.0}%"` (or `"0%"` if `busy_pct` is `None`) + temp if present.
       - Tall crisp **GPU sparkline** (`HIT_SPARKLINE_GPU`, `theme.success`, `flex_grow: 1`, `max_value = 100.0`, with faint horizontal gridlines).
       - Bottom strip inside GPU card: `"VRAM"` + `"{used}/{total} MB"` (or `"--"`) + thin `3.5 px` VRAM bar.
  3. **Middle Row — 3 Equal Compact Cards (`height: 86 px`, side-by-side `flex_grow: 1`):**
     - **MEMORY Card:** `"MEMORY"` + bold `"{ram_pct:.0}%"` top-right; `"{used:.1} / {total:.1} GB"`; `4 px` segmented fill bar (used `theme.highlight` + cache `theme.accent`); footer `"cache {cache:.1}G"` + `"zram {zu:.1}/{zt:.0}G"`.
     - **NVME I/O Card:** `"NVME I/O"` + `"R {r:.1}  W {w:.1}"` (`theme.highlight`); deduplicated `/` row `"/ ({used:.1}/{total:.0}G)"` + `"{pct:.0}%"` + `4 px` usage bar.
     - **NETWORK Card:** `"NETWORK"` + `"{net_iface}"` muted; `"↓ {rx}"` (`theme.highlight`) + `"↑ {tx}"` (`theme.success`); live **Network sparkline** (`HIT_SPARKLINE_NET`, `theme.success`, `flex_grow: 1`, dynamic `max_value = snap.net_history.iter().copied().fold(10.0_f32, f32::max)`).
  4. **Bottom Row — Top Processes Card (`flex_grow: 1`):**
     - Header: muted uppercase `"TOP PROCESSES"` on left, compact pill `CPU` / `RAM` toggle (`MonitorAction::SortCpu` / `SortRam`) on right.
     - Up to **5** process rows:
       - Left: fixed-width process name (`130 px`, clean, no PID).
       - Middle (`flex_grow: 1`): sleek **`3 px` dark track** (`theme.background`) with a **`4 px` accent dot** (`theme.highlight`) + subtle filled bar.
       - Right: `"{cpu_pct:.1}%"` (`theme.highlight`) + `"{format_bytes_mb_gb(rss_bytes)}"` (`theme.secondary_text`).
- Keep `MotionFloat` open/close animation (`(p - 1.0).abs() > 1e-4`), sparkline color fading by `open_progress()`, and update all `ui::monitor::` tests.

### Done when

- `cargo fmt -- --check`, `cargo test --offline -p tema-shell ui::monitor::`, and `cargo check --offline --workspace --bins` pass with 0 warnings.

### Commit

`Redesign BentoMonitorView into 2+3+1 Quickshell-inspired Bento Telemetry Dashboard`

---

## Phase 2B (parallel): True-Aspect Adaptive `WorkspacePreviewView` + `BarView::stats_pill_center_x`

- **Goal:** Upgrade `WorkspacePreviewView` to Option 1 (True-Aspect Adaptive Cards with zero letterbox sidebars) and expose `BarView::stats_pill_center_x()` so `monitor_popup` can align directly under the `Stats` pill.
- **Edit:**
  - `crates/tema-shell/src/ui/preview.rs`
  - `crates/tema-shell/src/ui/bar.rs`
  - `crates/tema-shell/src/bin/tema-shell.rs` (ONLY add `aspect_ratio: None` to `PreviewCardData` literal in `collect_preview_cards` so workspace compiles)

### Contracts

In `crates/tema-shell/src/ui/preview.rs`:
- Add `pub aspect_ratio: Option<f32>` to `PreviewCardData`.
- Constants:
  - `const THUMB_HEIGHT_LOGICAL: u32 = 156;`
  - `const MIN_THUMB_WIDTH_LOGICAL: u32 = 112;`
  - `const MAX_THUMB_WIDTH_LOGICAL: u32 = 280;`
  - `const DEFAULT_THUMB_WIDTH_LOGICAL: u32 = 210;`
- Helper `pub fn card_thumb_width_logical(aspect_ratio: Option<f32>, fallback_card_width: u32) -> u32`:
  - If `Some(r)` with `r.is_finite() && r > 0.1`: `((THUMB_HEIGHT_LOGICAL as f32) * r).round().clamp(MIN_THUMB_WIDTH_LOGICAL as f32, MAX_THUMB_WIDTH_LOGICAL as f32) as u32`.
  - Else: `fallback_card_width.saturating_sub(CARD_PAD_LOGICAL * 2).clamp(MIN_THUMB_WIDTH_LOGICAL, MAX_THUMB_WIDTH_LOGICAL).min(DEFAULT_THUMB_WIDTH_LOGICAL)`.
- Add `pub fn preferred_size_for_cards(cards: &[PreviewCardData], card_width: u32) -> (u32, u32)` computing exact summed card widths (`thumb_w + CARD_PAD_LOGICAL * 2`) + gaps + outer padding, and keep existing `pub fn preferred_size(card_count: usize, card_width: u32) -> (u32, u32)` as a thin wrapper (so existing callers compile untouched in Phase 2B).
- Each card uses `width = thumb_w + CARD_PAD_LOGICAL * 2` and `thumb_h = THUMB_HEIGHT_LOGICAL`; in `build_and_render`, draw the texture aspect-fitted inside `*rect` (which is now edge-to-edge with zero letterboxing!) with `thumb_radius = 8.0 * scale`, crisp `1 px` border, and compact title + muted app_id footer.

In `crates/tema-shell/src/ui/bar.rs`:
- Add `pub fn stats_pill_center_x(&self) -> Option<f32>` returning the physical center X (`rect.x + rect.width * 0.5`) of the `BarAction::ToggleStats` hit rect from `self.last_layout.hit_rects`.

### Done when

- `cargo fmt -- --check`, `cargo test --offline -p tema-shell ui::preview::`, `cargo test --offline -p tema-shell ui::bar::`, and `cargo check --offline --workspace --bins` pass with 0 warnings.

### Commit

`Upgrade WorkspacePreviewView to true-aspect adaptive cards and expose stats pill center X`

---

## Phase 3: Snug Bar Gap (`8 px`), Horizontal Monitor Alignment & Live Texture Aspect Ratios

- **Goal:** Fix double-counted bar clearance on all popups (`8 px` gap), align `monitor_popup` horizontally under the `Stats` pill, and feed captured texture aspect ratios into `WorkspacePreviewView` so cards resize cleanly to each window's true proportions.
- **Edit:**
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Steps

1. Fix double-counted bar clearance across all `LAYER_OVERLAY` (`exclusive_zone = 0`) popups:
   - Define `const POPUP_BAR_GAP: i32 = 8;`.
   - Update `notification_anchor_and_margins`, `tray_menu_margins`, `handle_bar_hover` (preview creation), and the config-reload preview margin branch to use `POPUP_BAR_GAP` (`8`) instead of `bar_cfg.height + 10/12`.
   - Update the unit test in `bin/tema-shell.rs` asserting `notification_anchor_and_margins` values (`top_m == 8`, `bottom_m == 8`).
2. Align `monitor_popup` horizontally under the `Stats` pill:
   - When opening `monitor_popup` from a bar (or finding the primary bar matching `output_id`), read `bar.view.stats_pill_center_x()` and `scale = effective_scale(&bar.ids, bar.scale_120)` and `output_logical_w = bar.configured.map(|(w, _)| w)`.
   - Compute `center_logical = (center_phys / scale).round() as i32`, `max_left = (output_logical_w as i32 - BENTO_LOGICAL_W as i32 - 12).max(12)`, and `left_margin = (center_logical - (BENTO_LOGICAL_W as i32 / 2)).clamp(12, max_left)`.
   - Anchor `monitor_popup` to `Anchor::TOP | Anchor::LEFT` (or `Anchor::BOTTOM | Anchor::LEFT`) with `set_layer_margins(id, top_margin, 0, bottom_margin, left_margin)`. Fall back to `Anchor::RIGHT` with `right_margin = 12` if `stats_pill_center_x()` or `bar.configured` is `None`.
3. Wire live texture aspect ratios into `WorkspacePreviewView`:
   - Maintain `preview_aspect_ratios: HashMap<String, f32>` in `run_daemon`.
   - In `collect_preview_cards`, populate `aspect_ratio` from `preview_aspect_ratios.get(toplevel_id).copied()`.
   - Replace all `WorkspacePreviewView::preferred_size(...)` calls with `WorkspacePreviewView::preferred_size_for_cards(&cards, card_width)`.
   - In `ShellEvent::CaptureFrameReady`: compute `aspect = buf.width as f32 / buf.height.max(1) as f32`, store in `preview_aspect_ratios`, update `card.aspect_ratio = Some(aspect)` in-place on `preview.cards` for matching `card.foreign_toplevel_id.as_deref() == Some(job.toplevel_id.as_str())`, recompute `(new_w, new_h) = WorkspacePreviewView::preferred_size_for_cards(&preview.cards, preview.card_width)`, and if `(new_w, new_h) != preview.logical_size`, follow the existing resize pattern (`preview.logical_size = (new_w, new_h)`, `client.set_layer_size(preview.ids.layer_surface_id, new_w, new_h)`, update `preview.configured = Some((new_w, new_h))` if `Some`) before the existing `present_preview(...)` call!
4. Run full `cargo fmt -- --check`, `cargo test --offline -p tema-ipc`, `cargo test --offline -p tema-shell`, and `cargo build --offline --workspace --bins` (0 warnings).

### Done when

- All tests and workspace binaries pass with 0 warnings.

### Commit

`Fix popup bar clearance, align System Monitor under Stats pill, and size previews by window aspect ratio`
