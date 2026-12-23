# `tema-shell` M4 Plan — Native Telemetry Collector & GPU Bento System Monitor

Build the direct Rust `/proc` & `/sys` telemetry collector (two-tier: lightweight 1 s bar metrics always, full per-thread/GPU/storage/process stats only while the Bento monitor is open), add a GPU triangle-strip area sparkline primitive to `GlesRenderer`, implement the Bento Telemetry Dashboard overlay (`ui/monitor.rs`), and wire live `Stats` bar metrics + click/toggle Bento popup + `CtlRequest::ToggleStats` into `tema-shell`.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.1, 2.3, D4, D8, and M4).
- Base branch & commit: `tema-shell` (`c8a545f`, M2b complete; independent of M3a/M9).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (M4)
- `crates/tema-shell/src/lib.rs`
- `crates/tema-shell/src/render/scene.rs` (`GlesRenderer`, `RectF`, `RoundedRectStyle`, `rgba_to_premul_f32`)
- `crates/tema-shell/src/ui/{layout,anim,backdrop,bar}.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M4 is done:**
- Zero-subprocess Rust `/proc` & `/sys` telemetry collector (`telemetry.rs`):
  - **Bar tier (1 s):** total CPU%, RAM used/total & %, package/CPU temperature °C (hwmon/thermal_zone), network RX/TX bytes/s, plus 60-sample ring-buffer histories for CPU% and RAM%.
  - **Full Bento tier (collected ONLY when `full_mode = true`):** per-logical-core CPU% (up to all threads), load averages & uptime, swap used/total, GPU utilization / VRAM / temp (from `/sys/class/drm/card*/device` amdgpu/hwmon when available), `/` and `/home` mount usage (`libc::statvfs`, deduplicated by `dev()`), and top 6 processes sortable by CPU% or RAM%.
- GPU area sparkline primitive (`GlesRenderer::draw_sparkline`) rendering a smooth filled area (`GL_TRIANGLE_STRIP`) + crisp top stroke (`GL_LINE_STRIP`) for CPU/RAM history directly in GLES3 (premultiplied alpha, top-left pixel coordinates matching `scene.rs`).
- Bento Telemetry Dashboard view (`ui/monitor.rs`) with 4 KPI cards (`CPU`, `RAM`, `TEMP`, `NET`), CPU & RAM GPU sparklines, per-thread micro-bar heatmap, GPU/mount/load footer, and clickable `CPU` / `RAM` sort toggle for top processes.
- Live `Stats` bar pill (`14%  32%  47°C`, honoring `show_cpu`/`show_memory`/`show_temp`/`show_net`) + on-demand overlay popup surface mapped only while open (opened via clicking the `Stats` pill or `tema-shell ctl toggle-stats`, dismissed via clicking outside on `PopupBackdrop`, pressing Escape, or toggling again).

**What is out of scope:**
- Hover-to-open morphing animation and NVMe SMART/temperature sensors (can be added as follow-ups; M4 delivers click/`ctl toggle-stats` + pin-compatible `PopupBackdrop` dismissal).
- Audio (M5a), Battery/MPRIS (M5b), Tray (M6), Notifications (M7), Control Center (M8a/M8b).

## Versions

No new crate dependencies. Uses `std::fs`, `libc::statvfs`, `libc::sysconf`, and existing `GlesRenderer`/`taffy`/`cosmic-text`/`nix 0.31.3`.

## Dependency graph

- **Phase 1** (Native `/proc` & `/sys` `TelemetryCollector` in `telemetry.rs`)
  - Touches: `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/telemetry.rs`
- **Phase 2** (GPU `draw_sparkline` in `render/scene.rs` + `BentoMonitorView` in `ui/monitor.rs`) — depends on Phase 1
  - Touches: `crates/tema-shell/src/render/scene.rs`, `crates/tema-shell/src/ui/monitor.rs`, `crates/tema-shell/src/ui/mod.rs`
- **Phase 3** (Live `Stats` bar pill + on-demand Bento popup surface & `ToggleStats` in `ui/bar.rs` and `bin/tema-shell.rs`) — depends on Phase 2
  - Touches: `crates/tema-shell/src/ui/bar.rs`, `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: Native `/proc` & `/sys` two-tier telemetry collector (`telemetry.rs`)

- **Goal:** Implement `TelemetryCollector` and its pure parsing helpers for `/proc/stat`, `/proc/meminfo`, `/proc/loadavg`, `/proc/uptime`, `/proc/net/dev`, `/sys/class/hwmon` / `thermal_zone`, `/sys/class/drm`, `statvfs`, and `/proc/<pid>/stat` top processes.
- **Edit:**
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/telemetry.rs` (create)

### Contracts

In `crates/tema-shell/src/lib.rs`:
- Export `pub mod telemetry;`.

In `crates/tema-shell/src/telemetry.rs`:
```rust
pub const HISTORY_LEN: usize = 60;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CpuTicks {
    pub total: u64,
    pub idle: u64,
}

impl CpuTicks {
    /// Percentage CPU utilization (0.0..=100.0) between `prev` and `self`.
    pub fn usage_pct_since(self, prev: CpuTicks) -> f32 {
        let d_total = self.total.saturating_sub(prev.total);
        if d_total == 0 {
            return 0.0;
        }
        let d_idle = self.idle.saturating_sub(prev.idle);
        let busy = d_total.saturating_sub(d_idle) as f32;
        ((busy / d_total as f32) * 100.0).clamp(0.0, 100.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub enum ProcessSort {
    #[default]
    Cpu,
    Memory,
}

#[derive(Clone, Debug, Default)]
pub struct ProcessEntry {
    pub pid: u32,
    pub name: String,
    pub cpu_pct: f32,
    pub mem_pct: f32,
}

#[derive(Clone, Debug, Default)]
pub struct GpuMetrics {
    pub name: String,
    pub busy_pct: Option<f32>,
    pub temp_c: Option<f32>,
    pub vram_used_mb: Option<u64>,
    pub vram_total_mb: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct MountMetrics {
    pub mount_point: String,
    pub used_gb: f32,
    pub total_gb: f32,
}

#[derive(Clone, Debug, Default)]
pub struct TelemetrySnapshot {
    pub cpu_pct: f32,
    pub ram_pct: f32,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub swap_pct: f32,
    pub temp_c: Option<f32>,
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
    pub cpu_history: Vec<f32>,
    pub ram_history: Vec<f32>,
    // Full-tier fields (populated only when full_mode = true):
    pub per_core_pct: Vec<f32>,
    pub load_avg: [f32; 3],
    pub uptime_secs: u64,
    pub gpu: Option<GpuMetrics>,
    pub mounts: Vec<MountMetrics>,
    pub top_processes: Vec<ProcessEntry>,
}
```
Exact parsing & formula contracts:
- `pub fn parse_proc_stat_totals(content: &str) -> Option<(CpuTicks, Vec<CpuTicks>)>`:
  - Parses `"cpu "` (aggregate) and `"cpu0"`, `"cpu1"`, ... (per-core). Columns: `user(0) nice(1) system(2) idle(3) iowait(4) irq(5) softirq(6) steal(7)` (ignoring `guest`/`guest_nice` which are already included in `user`/`nice`). `idle = cols[3] + cols[4]`, `total = sum(cols[0..8])`. First sample (no prior `CpuTicks`) yields `0.0%`.
- `pub fn parse_proc_meminfo(content: &str) -> (f32, f32, f32, f32)`:
  - Returns `(used_gib, total_gib, ram_pct, swap_pct)` using GiB divisor `1024.0 * 1024.0` KiB. Uses `MemAvailable` (falling back to `MemFree + Buffers + Cached` if absent); `used = total.saturating_sub(avail)`. Guards `MemTotal == 0` and `SwapTotal == 0` (`0.0%`).
- `pub fn parse_proc_net_dev(content: &str) -> (u64, u64)`: sums RX (col 0 after `:`) and TX (col 8 after `:`) bytes for all interfaces except `lo`.
- `pub fn parse_proc_pid_stat(content: &str) -> Option<(String, u64, u64)>`:
  - Finds first `'('` and **last** `')'` (`rfind(')')`) so `comm` containing spaces or nested parentheses (e.g. `(Web Content)`, `(foo (bar))`) parses cleanly. Splits fields after `')'`: `utime` = index 11, `stime` = index 12, `rss_pages` = index 21. Returns `(comm, utime + stime, rss_pages)`.
- Per-process `cpu_pct`: tracks `prev_proc_ticks: HashMap<u32, u64>` across samples (`delta_proc / delta_total_cpu * 100.0 * num_cores` or normalized against aggregate `delta_total_cpu * 100.0`), and `mem_pct = (rss_pages * page_size_bytes) / ram_total_bytes * 100.0` where `page_size_bytes = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64`.
- `libc::statvfs`: uses `CString`, zeroed `libc::statvfs`, checks return `== 0`, uses `let bsize = if st.f_frsize > 0 { st.f_frsize } else { st.f_bsize };`, and deduplicates `"/"` and `"/home"` by `std::os::unix::fs::MetadataExt::dev()`.
- `/sys/class/hwmon` & `/sys/class/drm`:
  - CPU temp: scans `/sys/class/hwmon/hwmon*` preferring sensor `name` in `["k10temp", "coretemp", "zenpower", "apple_smc"]` (`temp1_input` / 1000.0), falling back to first readable `/sys/class/thermal/thermal_zone*/temp` (/ 1000.0).
  - GPU: scans `/sys/class/drm/card*/device` for `gpu_busy_percent`, `mem_info_vram_used` / `mem_info_vram_total` (bytes → MB `/ (1024 * 1024)`), and `hwmon/hwmon*/temp1_input` (/ 1000.0).
- `pub fn format_rate_bps(bps: u64) -> String` (`B/s`, `KB/s`, `MB/s`) and `pub fn format_uptime(secs: u64) -> String` (e.g. `"6h 14m"`).
- `impl Default for TelemetryCollector` + `pub fn new() -> Self`, `set_full_mode`, `set_process_sort`, `process_sort`, `snapshot`, `sample(&mut self, now: Instant)`.

### Steps

1. Export `pub mod telemetry;` in `crates/tema-shell/src/lib.rs`.
2. Implement `crates/tema-shell/src/telemetry.rs` with zero subprocesses and graceful fallback when any `/sys` file is absent.
3. Add unit tests for all parsers (including `parse_proc_pid_stat` with spaces & nested parens), delta calculations, ring-buffer capping, and `full_mode = false`.

### Tests

- `telemetry_parses_proc_stat_meminfo_net_dev_and_pid_stat_with_parens`
- `telemetry_formats_rates_and_uptime`
- `telemetry_history_caps_at_60_samples_and_respects_full_mode`

### Done when

- `cargo fmt -- --check` and `cargo test -p tema-shell telemetry::` pass with 0 warnings.

### Commit

`Add two-tier native /proc and /sys telemetry collector`

---

## Phase 2: GPU sparkline shader & Bento System Monitor view (`ui/monitor.rs`)

- **Goal:** Add `GlesRenderer::draw_sparkline` (triangle-strip area fill + top stroke in `scene.rs` coordinates) and implement the `BentoMonitorView` layout & renderer (`ui/monitor.rs`).
- **Edit:**
  - `crates/tema-shell/src/render/scene.rs`
  - `crates/tema-shell/src/ui/monitor.rs` (create)
  - `crates/tema-shell/src/ui/mod.rs`

### Contracts

In `crates/tema-shell/src/render/scene.rs`:
- Add dedicated `sparkline_prog: u32`, `sparkline_vao: u32`, `sparkline_vbo: u32`, `u_sparkline_viewport: i32` to `GlesRenderer` (allocated in `GlesRenderer::new`, cleaned up on init error and in `Drop`).
- Shader (`GLSL ES 3.00`, matching `scene.rs` top-left pixel coordinates with **no Y-flip**):
  - Vertex: `layout(location = 0) in vec2 a_pos; layout(location = 1) in vec4 a_color; uniform vec2 u_viewport; out vec4 v_color;` with `vec2 ndc = (a_pos / u_viewport) * 2.0 - 1.0; gl_Position = vec4(ndc, 0.0, 1.0);`
  - Fragment: `in vec4 v_color; out vec4 frag_color; void main() { frag_color = v_color; }`
- `pub fn draw_sparkline(&mut self, rect: RectF, samples: &[f32], max_value: f32, line_color: Rgba, fill_top: Rgba, fill_bottom: Rgba)`:
  - Guards: returns immediately if `samples.len() < 2 || rect.width <= 0.0 || rect.height <= 0.0 || !max_value.is_finite() || max_value <= 0.0 || self.viewport_w == 0 || self.viewport_h == 0`.
  - Converts `line_color`, `fill_top`, `fill_bottom` via `rgba_to_premul_f32(...)` (matching `begin_frame`'s `GL_ONE, GL_ONE_MINUS_SRC_ALPHA` blend mode).
  - Computes `norm = if s.is_finite() { (s / max_value).clamp(0.0, 1.0) } else { 0.0 }`, `x_i = rect.x + rect.width * (i as f32 / (samples.len() - 1) as f32)`, `y_i = rect.y + rect.height * (1.0 - norm)`, `bottom = rect.y + rect.height`.
  - Uploads interleaved `[x, y, r, g, b, a]` vertices (`stride = 6 * size_of::<f32>()`) via `gl::BufferData(..., gl::STREAM_DRAW)` and draws `gl::TRIANGLE_STRIP` (area fill) then `gl::LINE_STRIP` (1 px top stroke).

In `crates/tema-shell/src/ui/monitor.rs`:
```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MonitorAction {
    SortCpu,
    SortRam,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SparklineKind {
    Cpu,
    Ram,
}

pub const BENTO_LOGICAL_W: u32 = 540;
pub const BENTO_LOGICAL_H: u32 = 440;
```
- `impl Default for BentoMonitorView` + `pub fn new() -> Self`
- `pub fn layout(&mut self, config: &ShellConfig, snap: &TelemetrySnapshot, sort: ProcessSort, phys_w: f32, phys_h: f32, scale: f32, text: &mut TextEngine)`:
  - Builds the Bento Telemetry Dashboard via `taffy`:
    - Header row: `"System Monitor"`, load avg (`load 0.42 0.38`) + uptime (`up 6h 14m`).
    - 4 KPI cards row (`CPU %`, `RAM %`, `TEMP °C`, `NET rate`).
    - Sparklines panel with two placeholder `UiNode`s assigned reserved sentinel `HitId`s (`HIT_SPARKLINE_CPU = HitId(u64::MAX - 1)`, `HIT_SPARKLINE_RAM = HitId(u64::MAX - 2)`). After `compute_layout`, extract those two rects into `self.sparkline_rects: Vec<(RectF, SparklineKind)>` and remove the sentinel `HitRect`s from `self.last_layout.hit_rects` so they never shadow clickable nodes.
    - Per-core micro-bar heatmap strip (up to 32 bars colored by load).
    - Compact GPU / Mounts summary row (displays `snap.gpu` busy%/VRAM/temp when `Some`, and `snap.mounts` `used/total GB`).
    - Top processes panel with clickable `CPU` (`MonitorAction::SortCpu`) / `RAM` (`MonitorAction::SortRam`) sort headers and top 6 rows.
- `pub fn build_and_render(&mut self, config: &ShellConfig, snap: &TelemetrySnapshot, sort: ProcessSort, phys_w: f32, phys_h: f32, scale: f32, renderer: &mut GlesRenderer, text: &mut TextEngine)`: calls `layout`, paints `last_layout`, then paints each `(rect, kind)` in `self.sparkline_rects` via `renderer.draw_sparkline`.
- `pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<MonitorAction>`

In `crates/tema-shell/src/ui/mod.rs`:
- Export `pub mod monitor;` and re-export `BentoMonitorView`, `MonitorAction`, `BENTO_LOGICAL_W`, `BENTO_LOGICAL_H`.

### Steps

1. Add the colored-vertex sparkline shader and `GlesRenderer::draw_sparkline` to `crates/tema-shell/src/render/scene.rs`.
2. Implement `crates/tema-shell/src/ui/monitor.rs` and export in `ui/mod.rs`.
3. Add headless unit tests for `BentoMonitorView::layout` & `hit_test` (verifying sentinel sparkline rects are extracted and filtered out) and sparkline shader headers.

### Tests

- `bento_monitor_layouts_kpi_cards_extracts_sparklines_and_hit_tests_sort_buttons`
- `sparkline_shader_headers_are_valid_gles3`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell render::`, and `cargo test -p tema-shell ui::monitor::` pass with 0 warnings.

### Commit

`Add GLES3 sparkline renderer and Bento System Monitor view`

---

## Phase 3: Live `Stats` bar pill & on-demand Bento popup in `tema-shell`

- **Goal:** Display live telemetry in the `Stats` bar pill and map the on-demand Bento System Monitor overlay surface on click or `CtlRequest::ToggleStats`, destroying it completely when closed (0% idle overhead).
- **Edit:**
  - `crates/tema-shell/src/ui/bar.rs`
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Contracts & Behavior

1. In `crates/tema-shell/src/ui/bar.rs`:
   - Add `stats_hit_ids: HashSet<HitId>` on `BarView`, populated whenever a pill contains `BarModule::Stats` (direct or nested inside `BarModule::Pill`), cleared at the start of `layout()`.
   - Add `pub fn hovered(&self) -> Option<HitId>` and `pub fn is_stats_hit(&self, id: HitId) -> bool`.
   - Update `BarView::layout` and `BarView::build_and_render` to take `stats: &TelemetrySnapshot`.
   - Format `BarModule::Stats { show_cpu, show_memory, show_temp, show_net, .. }`: join enabled segments with `"  "`:
     - `show_cpu`: `format!("{:.0}%", stats.cpu_pct)`
     - `show_memory`: `format!("{:.0}%", stats.ram_pct)`
     - `show_temp`: if `let Some(t) = stats.temp_c`, `format!("{:.0}°C", t)` (omitted if `None`)
     - `show_net`: `format_rate_bps(stats.net_rx_bps.saturating_add(stats.net_tx_bps))`
     - Fallback `"Stats"` if all enabled segments are empty.
2. In `crates/tema-shell/src/bin/tema-shell.rs`:
   - Own `TelemetryCollector::new()` + `next_sample_at: Instant`; determine `stats_interval_ms(config)` from the minimum configured `BarModule::Stats::interval_ms` (clamped to `250..=60_000`, default `1000`). Compute `poll()` timeout as `next_sample_at.saturating_duration_since(Instant::now())` via `PollTimeout::try_from(...).unwrap_or(PollTimeout::MAX)`; after `poll()`, re-read `let now = Instant::now();`, and when `now >= next_sample_at`, call `collector.sample(now)`, advance `next_sample_at = now + Duration::from_millis(interval_ms)`, and redraw all configured bars + `monitor_popup` (if open).
   - Maintain `monitor_popup: Option<MonitorSurface>` (declaring `targets` before `swapchain`, plus `pointer_pos: Option<(f64, f64)>` updated on `PointerEnter`/`PointerMotion` and cleared on `PointerLeave`).
   - **Opening** (on `CtlRequest::ToggleStats` or `BTN_LEFT` (`0x110`) click on a bar where `bar.view.hovered().is_some_and(|h| bar.view.is_stats_hit(h))`):
     - If already open, close it; else:
     - Call `collector.set_full_mode(true)` and `collector.sample(Instant::now())`.
     - Open `backdrop.open(&mut client, output_id)` **first** so `MonitorSurface` stacks above the backdrop on `LAYER_OVERLAY`.
     - Create `MonitorSurface` (`LAYER_OVERLAY`, `BENTO_LOGICAL_W × BENTO_LOGICAL_H`, anchored `Anchor::RIGHT | Anchor::BOTTOM` if bar is `Bottom` else `Anchor::RIGHT | Anchor::TOP`, `exclusive_zone = 0`, `KB_NONE`), call `client.set_layer_margins(ids.layer_surface_id, ...)` to clear `bar_height + 12` px and `12` px right margin (applied on configure commit).
   - **Full `MonitorSurface` event handling:** handle `LayerConfigured`, `LayerClosed`, `OutputRemoved`, `FractionalScale`, `BufferReleased`, `PointerEnter`/`Motion`/`Leave`, `PointerButton` (`BTN_LEFT` → `hit_test` → `SortCpu`/`SortRam` updates `collector.set_process_sort(...)`, re-samples, and redraws), `wl_shm` fallback when `gpu.is_none()`, and shutdown cleanup.
   - **Escape key behavior:** if `monitor_popup.is_some() || backdrop.is_open()`, pressing Escape (`0xff1b`) closes `monitor_popup` + `backdrop` and sets `collector.set_full_mode(false)` instead of exiting `tema-shell` (leaving Escape when nothing is open as a no-op; `tema-shell ctl quit` / `SIGINT` / `SIGTERM` exit cleanly).

### Steps

1. Update `crates/tema-shell/src/ui/bar.rs` with `stats: &TelemetrySnapshot`, `hovered()`, `is_stats_hit()`, live `Stats` formatting, and updated unit tests.
2. Wire `TelemetryCollector`, `next_sample_at` `poll()` timer, on-demand `MonitorSurface` + `PopupBackdrop`, `BTN_LEFT` click handling, Escape dismissal, and `CtlRequest::ToggleStats` into `crates/tema-shell/src/bin/tema-shell.rs`.
3. Run full checks (`cargo fmt -- --check`, `cargo test -p tema-shell`, `cargo build --workspace --bins`).

### Tests

- `bar_view_formats_live_stats_pill_according_to_flags`
- Full `cargo test -p tema-shell` and `cargo build --workspace --bins` with 0 warnings.

### Commit

`Wire live telemetry stats pill and on-demand Bento System Monitor overlay`
