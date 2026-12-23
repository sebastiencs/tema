# `tema-shell` M5a Plan — Native PipeWire Audio (`pipewire-rs`) & Bar Audio Pill

Build the native `pipewire` (`0.10.1`) audio backend running on a dedicated PipeWire `MainLoopRc` thread (real-time sink/source discovery, default-sink tracking, cubic volume/mute updates, command channel, wakeup pipe for `poll()`), expose existing `wl_pointer.axis` decoding as `ShellEvent::PointerAxis`, and wire the interactive bar audio pill (scroll volume, click mute) into `tema-shell`.

## Prerequisites

- Design doc: `docs/plans/TEMA_SHELL_DESIGN.md` (Sections 2.3, D6, and M5a).
- Base branch & commit: `tema-shell` (`c8a545f`, M2b complete).
- System library: `libpipewire-0.3` (`1.6.12` verified on host).

## Read first

- `docs/plans/TEMA_SHELL_DESIGN.md` (M5a)
- `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`
- `crates/tema-shell/src/wayland/{proto,client}.rs`
- `crates/tema-shell/src/ui/{mod,bar}.rs`
- `crates/tema-shell/src/bin/tema-shell.rs`

## What it is, and what it is not

**What works when M5a is done:**
- Dedicated `pipewire` (`0.10.1`) thread (`audio.rs`) using `MainLoopRc` + `ContextRc` + `Registry` + `Metadata` (`"default"`):
  - Discovers `ObjectType::Node` with `"media.class"` equal to `"Audio/Sink"` or `"Audio/Source"`, tracks default sink/source names from `"default"` metadata JSON (`{"name":"..."}`), subscribes to `ParamType::Props` for `SPA_PROP_channelVolumes` (cubic `cbrt` perceptual conversion matching WirePlumber/PulseAudio, taking max channel volume) and `SPA_PROP_mute`.
  - Accepts `AudioCommand::{SetVolume, StepDefaultSinkVolume, ToggleDefaultSinkMute, SetDefaultSink, SetDefaultSource, Shutdown}` over `pipewire::channel::channel()`, guarded by an `AtomicBool` alive flag so sends never block if the PipeWire thread exited.
  - Publishes immutable `AudioState` snapshots via `Arc<Mutex<AudioState>>` + non-blocking wakeup pipe (`libc::pipe2(O_CLOEXEC | O_NONBLOCK)` wrapped in `OwnedFd`) for `tema-shell`'s `poll()` loop.
  - Graceful fallback if PipeWire daemon is unavailable (logs warning, leaves `AudioState::available = false`, zero panic).
- `ShellEvent::PointerAxis { surface_id: u32, axis: u32, value: f64 }` emitted from existing `wl_pointer::Event::Axis`.
- Interactive bar Audio pill: shows live volume % (`"68%"` or `"Muted"`), left-click (`BTN_LEFT = 0x110`) toggles mute, vertical scroll adjusts volume by `BarModule::Audio { step }` (clamped to `1..=100`).

**What is out of scope:**
- Control Center multi-device switcher & sliders (M8a — reuses `AudioState` & `AudioCommand` directly).
- D-Bus / UPower / MPRIS (M5b).

## Versions

| Crate | Exact Version | Where | Why |
|---|---|---|---|
| `pipewire` | `0.10.1` | `crates/tema-shell/Cargo.toml` | Native PipeWire main-loop & SPA pod bindings (replaces `wpctl` subprocesses) |

## Dependency graph

- **Phase 1** (`pipewire 0.10.1` dep + `audio.rs` backend thread + `ShellEvent::PointerAxis`)
  - Touches: `Cargo.lock`, `crates/tema-shell/Cargo.toml`, `crates/tema-shell/src/lib.rs`, `crates/tema-shell/src/audio.rs`, `crates/tema-shell/src/wayland/proto.rs`, `crates/tema-shell/src/wayland/client.rs`, `crates/tema-shell/src/bin/tema-shell.rs` (adding `ShellEvent::PointerAxis { .. } => {}` arm so all bins compile cleanly)
- **Phase 2** (`BarView` live audio pill + `BarAudioAction` hit mapping) — depends on Phase 1
  - Touches: `crates/tema-shell/src/ui/bar.rs`, `crates/tema-shell/src/ui/mod.rs`
- **Phase 3** (`tema-shell` integration: `AudioBackend` wakeup fd, click-to-mute, scroll-to-step volume) — depends on Phase 2
  - Touches: `crates/tema-shell/src/bin/tema-shell.rs`

---

## Phase 1: Native PipeWire backend (`audio.rs`) & `wl_pointer.axis`

- **Goal:** Add `pipewire = "0.10.1"`, implement `AudioBackend` on a dedicated `MainLoopRc` thread with SPA `Props` pod read/write & wakeup pipe, and emit `ShellEvent::PointerAxis`.
- **Edit:**
  - `Cargo.lock`
  - `crates/tema-shell/Cargo.toml`
  - `crates/tema-shell/src/lib.rs`
  - `crates/tema-shell/src/audio.rs` (create)
  - `crates/tema-shell/src/wayland/proto.rs`
  - `crates/tema-shell/src/wayland/client.rs`
  - `crates/tema-shell/src/bin/tema-shell.rs` (add `ShellEvent::PointerAxis { .. } => {}` stub arm)

### Contracts

In `crates/tema-shell/src/audio.rs`:
```rust
#[derive(Clone, Debug, PartialEq)]
pub struct AudioDevice {
    pub id: u32,
    pub name: String,
    pub description: String,
    pub is_sink: bool,
    pub volume_pct: u8, // 0..=150
    pub muted: bool,
    pub channels: usize, // tracked from channelVolumes, defaults to 2
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioState {
    pub available: bool,
    pub default_sink_name: Option<String>,
    pub default_source_name: Option<String>,
    pub sinks: Vec<AudioDevice>,
    pub sources: Vec<AudioDevice>,
}

#[derive(Clone, Debug)]
pub enum AudioCommand {
    SetVolume { node_id: u32, volume_pct: u8 },
    StepDefaultSinkVolume { delta_pct: i8 },
    ToggleDefaultSinkMute,
    SetDefaultSink { name: String },
    SetDefaultSource { name: String },
    Shutdown,
}
```
Pure helpers (unit-tested without a PipeWire daemon):
- `pub fn linear_to_pct(linear: f32) -> u8`: `(linear.max(0.0).cbrt() * 100.0).round().clamp(0.0, 150.0) as u8`.
- `pub fn pct_to_linear(pct: u8) -> f32`: `let x = (pct.min(150) as f32) / 100.0; x * x * x`.
- `pub fn parse_metadata_node_name(json_val: &str) -> Option<String>`: parses WirePlumber `"default"` metadata JSON (`{"name":"..."}`) via `serde_json::from_str::<serde_json::Value>` and extracts `.get("name")?.as_str()`.
- `pub fn parse_props_pod(pod: &pipewire::spa::pod::Pod) -> (Option<bool>, Option<Vec<f32>>)`: deserializes `pipewire::spa::pod::Value::Object(obj)` (`SPA_TYPE_OBJECT_Props`), reading `SPA_PROP_mute` (`Value::Bool`) and `SPA_PROP_channelVolumes` (`Value::ValueArray(ValueArray::Float(vols))`).
- `pub fn build_props_pod(mute: Option<bool>, channel_volumes: Option<&[f32]>) -> Vec<u8>`: serializes a `SPA_TYPE_OBJECT_Props` (`ParamType::Props`) pod using `pipewire::spa::pod::serialize::PodSerializer` with `SPA_PROP_mute` and/or `SPA_PROP_channelVolumes` so `node.set_param(ParamType::Props, 0, Pod::from_bytes(&bytes))` updates mute/volume while preserving channel count.
- `impl AudioState`: `pub fn default_sink(&self) -> Option<&AudioDevice>` (matches `default_sink_name`, else `sinks.first()`).

PipeWire thread architecture (`AudioBackend`):
- Creates non-blocking wakeup pipe via `libc::pipe2(&mut fds, libc::O_CLOEXEC | libc::O_NONBLOCK)`, wrapping both ends in `OwnedFd` (read end kept in `AudioBackend`, write end moved into the PipeWire thread).
- Tracks `alive: Arc<AtomicBool>` (set `true` while connected/running, cleared to `false` on connect failure, `core` error with `id == 0` → `mainloop.quit()`, or thread exit). `AudioBackend::send` is a no-op if `!alive.load(Ordering::Acquire)` (prevents blocking on `pipewire::channel::channel()`'s blocking pipe after thread exit).
- Inside the spawned thread:
  - `MainLoopRc::new(None)` → `ContextRc::new(&mainloop, None)` → `context.connect_rc(None)` → `core.get_registry_rc()`.
  - Stores bound `Node` + `NodeListener` in `Rc<RefCell<HashMap<u32, (Node, NodeListener)>>>` and bound `"default"` `Metadata` + `MetadataListener` in `Rc<RefCell<Option<(u32, Metadata, MetadataListener)>>>` so listeners remain alive; removes entries on `registry.global_remove(id)`.
  - On `ObjectType::Node` with `"media.class"` in `["Audio/Sink", "Audio/Source"]`: extracts `"node.name"` and `"node.description"` (fallback `"node.nick"` → `"node.name"`), binds `Node`, attaches `NodeListener` handling `param` (`ParamType::Props`) via `parse_props_pod`, calls `node.subscribe_params(&[ParamType::Props])` and `node.enum_params(0, Some(ParamType::Props), 0, u32::MAX)`.
  - On `ObjectType::Metadata` with `"metadata.name" == "default"`: binds `Metadata`, listens for `property` on keys `"default.audio.sink"`, `"default.configured.audio.sink"`, `"default.audio.source"`, `"default.configured.audio.source"` using `parse_metadata_node_name`.
  - Attaches `rx.attach(mainloop.loop_(), ...)` handling `AudioCommand`:
    - `SetVolume` / `StepDefaultSinkVolume`: builds `vec![pct_to_linear(new_pct); dev.channels.max(1)]`, calls `node.set_param(ParamType::Props, 0, pod)`.
    - `ToggleDefaultSinkMute`: builds `build_props_pod(Some(!dev.muted), None)`, calls `node.set_param(ParamType::Props, 0, pod)`.
    - `SetDefaultSink` / `SetDefaultSource`: calls `metadata.set_property(0, "default.configured.audio.sink" | "...source", Some("Spa:String:JSON"), Some(&json))`.
    - `Shutdown`: calls `mainloop.quit()`.
  - On any state mutation: updates `Arc<Mutex<AudioState>>` and writes `&[1u8]` to wakeup pipe (ignoring `WouldBlock`).
- Public methods on `AudioBackend`:
  - `pub fn start() -> Self`
  - `pub fn wakeup_fd(&self) -> Option<RawFd>`
  - `pub fn drain_wakeup(&self) -> bool` (loops `read` until `WouldBlock`, returning `true` if any bytes were drained)
  - `pub fn state(&self) -> AudioState`
  - `pub fn send(&self, cmd: AudioCommand)`
  - `impl Drop for AudioBackend`: sends `AudioCommand::Shutdown` (if alive) and joins thread cleanly.

In `crates/tema-shell/src/wayland/{proto,client}.rs`:
- `wl_pointer::evt::AXIS` and `wl_pointer::Event::Axis` already exist in `proto.rs`; add `pub const AXIS_VERTICAL_SCROLL: u32 = 0;` and `pub const BTN_LEFT: u32 = 0x110;` in `proto::wl_pointer`.
- Add `ShellEvent::PointerAxis { surface_id: u32, axis: u32, value: f64 }` in `client.rs` and emit it in `wl_pointer::Event::Axis` when `self.pointer_surface_id` is `Some(surface_id)`.

### Steps

1. Add `pipewire = "0.10.1"` to `crates/tema-shell/Cargo.toml` and export `pub mod audio;` in `lib.rs`.
2. Add `AXIS_VERTICAL_SCROLL` / `BTN_LEFT` to `proto::wl_pointer`, emit `ShellEvent::PointerAxis` in `client.rs`, and add a stub arm in `bin/tema-shell.rs`.
3. Implement `crates/tema-shell/src/audio.rs` with the exact `pipewire 0.10.1` contracts above.
4. Add unit tests for cubic conversion, `default_sink`, metadata JSON parsing, SPA `Props` pod round-trip, and `wl_pointer.axis` decoding.

### Tests

- `audio_cubic_volume_conversion_round_trips_and_clamps`
- `audio_state_default_sink_prefers_named_sink_and_falls_back_to_first`
- `audio_parses_metadata_json_and_round_trips_props_pod`
- `client_decodes_wl_pointer_axis_event`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell audio::`, `cargo test -p tema-shell wayland::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Add native PipeWire audio backend and wl_pointer axis support`

---

## Phase 2: Live Audio pill in `BarView`

- **Goal:** Store `AudioState` on `BarView` via a setter (keeping `layout`/`build_and_render` signatures backwards-compatible!), display live sink volume / mute state in `BarModule::Audio`, and expose `hovered()` + `audio_step_for_hit(HitId)` for standalone and nested-in-`Pill` audio modules.
- **Edit:**
  - `crates/tema-shell/src/ui/bar.rs`
  - `crates/tema-shell/src/ui/mod.rs`

### Contracts

In `crates/tema-shell/src/ui/bar.rs`:
- Add fields on `BarView`:
  - `audio: AudioState` (defaults to `AudioState::default()`)
  - `audio_hit_steps: HashMap<HitId, u8>` (cleared at the start of `layout()`)
- Add public methods on `BarView`:
  - `pub fn set_audio_state(&mut self, state: AudioState)`
  - `pub fn hovered(&self) -> Option<HitId>`
  - `pub fn audio_step_for_hit(&self, id: HitId) -> Option<u8>` (returns clamped `step.clamp(1, 100) as u8` if `id` is an audio hit target)
- **Nested-in-`Pill` handling:** In `BarConfig::default()`, `BarModule::Audio { step: 3 }` is inside `BarModule::Pill { children: [Audio, Battery] }`. Keep the single outer `HitId` on `BarModule::Pill` (preserving the outer pill hover-border animation AND keeping `bar_view_builds_left_center_right_pills_and_hit_tests_hover`'s `hit_rects.len() == 8` intact!), and if a pill is `BarModule::Audio { step }` OR a `BarModule::Pill` containing `BarModule::Audio { step }`, register `self.audio_hit_steps.insert(hit_id, (*step).clamp(1, 100) as u8)`.
- Formatting `BarModule::Audio { .. }`:
  - When `self.audio.default_sink()` is `Some(sink)`: `"Muted"` (in `config.theme.muted`) if `sink.muted`, else `format!("{}%", sink.volume_pct)` (in `config.theme.text`).
  - When unavailable: `"--%"` in `config.theme.muted`.

### Steps

1. Update `crates/tema-shell/src/ui/bar.rs` with `audio: AudioState`, `set_audio_state`, `hovered`, `audio_hit_steps`, `audio_step_for_hit`, and live audio label formatting.
2. Add unit test `bar_view_formats_audio_volume_and_muted_state`.

### Tests

- `bar_view_formats_audio_volume_and_muted_state`

### Done when

- `cargo fmt -- --check`, `cargo test -p tema-shell ui::bar::`, and `cargo check --workspace --bins` pass with 0 warnings.

### Commit

`Wire live PipeWire volume and mute state into BarView audio pill`

---

## Phase 3: Integrate `AudioBackend` & scroll/click controls in `tema-shell`

- **Goal:** Poll `AudioBackend`'s wakeup fd in `tema-shell`, redraw bars on audio changes, toggle mute on left-click, and step volume on vertical pointer scroll.
- **Edit:**
  - `crates/tema-shell/src/bin/tema-shell.rs`

### Steps

1. Start `let audio = AudioBackend::start();` at daemon startup, initialize each `BarSurface`'s `bar.view.set_audio_state(audio.state())`, and switch the fixed `[PollFd; 3]` array to `Vec<PollFd>` pushing `audio.wakeup_fd()` when `Some(fd)`.
2. After `poll()`, if `audio.drain_wakeup()` returns `true`, clone `let state = audio.state();`, update `bar.view.set_audio_state(state.clone())` on all bars, and redraw all configured bars.
3. On `ShellEvent::PointerButton { surface_id, button, pressed }`: when `pressed && button == wl_pointer::BTN_LEFT` (after the existing `backdrop` check), if matching `bar` has `let Some(hit) = bar.view.hovered()` and `bar.view.audio_step_for_hit(hit).is_some()`, call `audio.send(AudioCommand::ToggleDefaultSinkMute)`.
4. On `ShellEvent::PointerAxis { surface_id, axis, value }`: when `axis == wl_pointer::AXIS_VERTICAL_SCROLL && value != 0.0`, if matching `bar` has `let Some(hit) = bar.view.hovered()` and `let Some(step) = bar.view.audio_step_for_hit(hit)`, compute `let delta_pct = if value < 0.0 { step as i8 } else { -(step as i8) };` and call `audio.send(AudioCommand::StepDefaultSinkVolume { delta_pct })`.
5. Run full `cargo fmt -- --check`, `cargo test -p tema-shell`, and `cargo build --workspace --bins`.

### Done when

- All tests and workspace binary builds pass with 0 warnings.

### Commit

`Integrate PipeWire audio wakeup, click mute, and scroll volume in tema-shell`
