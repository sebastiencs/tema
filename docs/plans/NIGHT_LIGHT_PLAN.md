# Built-in Night Light Plan (Option 1C)

Add a built-in blue-light filter (`Night Light`) to `tema` with configurable color temperature and night brightness, hot-reloadable `[night_light]` configuration, a `toggle-night-light` keybind action, and full IPC + `temactl` support. On DRM outputs that support hardware `CTM`, Night Light applies a linear-light 3×3 `ColorTransformMatrix` composed cleanly with `hyprland-ctm-control-v1` (zero GPU cost, warms the hardware cursor, and keeps direct scanout working). On outputs without hardware `CTM` (such as nested backends or older/virtual GPUs), Night Light automatically falls back to composing the exact same 3×3 linear-light matrix into `ColorTransform` across all renderers (`vulkan`, `gles`, `amdgpu`), automatically tinting textures, borders, shadows, clear color, and software cursors while disabling direct scanout and hardware cursor planes on those outputs.

## Prerequisites

- Base branch: `wip` (at or after `22f99b2`).
- Working tree must be clean for all files listed in this plan (**never** modify or commit `config.toml.example`, which holds the user's local settings).
- All existing unit tests pass (`cargo test --bin tema` and `cargo test --bin temactl`).

## Read first

- `src/state.rs` — `ColorTransformMatrix` (lines 295–304), `Output` (lines 306–340), `State` (lines 1218–1500), `State::insert_output` (line 5408), `State::set_output_ctm` (lines 5753–5770), `State::force_output_redraw` (line 6102).
- `src/wayland_objects/hyprland_ctm_control_manager_v1.rs` — `apply_pending` (lines 146–174) and `reset_applied_outputs` (lines 176–199).
- `src/color/transform.rs` — `Matrix3x4`, `ColorTransform`, `ColorTransformResult`, `ColorTransform::between`, `ColorTransform::map_rgb` (lines 13–129).
- `src/drm.rs` — `output_supports_ctm` (line 3935), `set_output_ctm` (lines 4040–4060), `surface_output_color`, `srgb_output_color`, `effect_color_transform` (lines 14790–14920), `build_cursor_plane_request` (lines 13560–13607), `build_surface_cursor_plane_request` (lines 13484–13558), `push_scene_items_from_snapshots` (lines 13110–13135).
- `src/config.rs` — `RuntimeConfig` (lines 157–176), `CompositorAction` (lines 601–629), `ConfigFile` (lines 684–700), `RuntimeConfig::compile` (lines 1025–1160), `reload_from_disk` (lines 1869–1970), `execute_action` (lines 2015–2121), `compositor_action_from_file` (lines 2123–2192).
- `src/ipc/proto.rs`, `src/ipc/snapshot.rs`, `src/ipc/connection.rs`, `src/ipc/server.rs`, and `src/bin/temactl.rs`.

## What it is, and what it is not

- **What works when done:**
  - `src/night_light.rs` provides `NightLightConfig`, `NightBrightness` (`0.1..=1.0` stored as `u16` per-mille `100..=1000` so `RuntimeConfig` stays `Eq`), `NightLightState`, linear-light Kelvin → RGB conversion (`1000K..=10000K`, `6500K` = identity), diagonal 3×3 matrix generation, and 3×3 `ColorTransformMatrix` composition.
  - `State` tracks `night_light: NightLightState` and per-output `external_ctm: Option<ColorTransformMatrix>` so `hyprland-ctm-control-v1` and Night Light compose cleanly without overwriting each other.
  - Hardware `CTM` outputs apply the composed `ColorTransformMatrix` via `drm.set_output_ctm`; outputs with `!output.ctm_supported` compose the Night Light 3×3 linear matrix into `ColorTransform` in `src/drm.rs` (automatically tinting textures, borders, shadows, clear color, and software cursors, and automatically declining direct scanout + hardware cursor planes).
  - Hotplugging a new enabled output (`State::insert_output`) applies the active Night Light CTM immediately.
  - `[night_light]` in `config.toml` (`enabled`, `temperature`, `night_brightness`) is validated, hot-reloadable, and updates outputs immediately on reload.
  - `"toggle-night-light"` keybind (`CompositorAction::ToggleNightLight`) toggles Night Light on/off at runtime and notifies IPC subscribers.
  - IPC (`get_night_light`, `set_night_light`, `toggle_night_light`, `Topic::NightLight`, `Event::NightLight`) and `temactl night-light` allow querying, toggling, subscribing, and adjusting temperature/brightness live.
- **What is out of scope:**
  - Time-of-day / solar (lat/lon) scheduling and timerfd transitions (deferred; can layer directly on top of `NightLightState` later).
  - Modifying `config.toml.example` (kept untouched because it holds local user config).
  - Per-window exemptions or per-output temperatures.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | `temperature` bounds: `1000..=10000` Kelvin (default `3500` when enabled; `6500` produces identity white-point multipliers `[1.0, 1.0, 1.0]`). `night_brightness` bounds: `0.1..=1.0` (default `1.0`, stored as `NightBrightness(u16)` per-mille `100..=1000` so `RuntimeConfig` keeps `Eq`). |
| D2 | Linear-light color math: compute Tanner Helland sRGB whitepoint for `kelvin` (`6500K` exact `[1.0, 1.0, 1.0]`), convert each channel from sRGB to linear light (`srgb_to_linear`), normalize so `max(r, g, b) == 1.0`, and scale by `brightness.as_f64()`. Produce a diagonal 3×3 linear matrix `diag(r, g, b)`. |
| D3 | CTM arbitration: `Output.external_ctm: Option<ColorTransformMatrix>` stores the CTM set by `hyprland-ctm-control-v1` (via `State::set_output_ctm`). The effective hardware CTM sent to DRM is `compose_ctm(output.external_ctm, state.night_light.ctm())` (matrix multiply `night_light * external`, where `None` acts as identity; if both are `None`, sends `None`). |
| D4 | Shader fallback triggers on an output **only** when `state.night_light.linear_matrix()` is `Some(m)` AND `!output.ctm_supported`. Hardware CTM outputs keep `ColorTransformResult::Identity` so direct scanout and hardware cursors remain active. |
| D5 | When `reload_from_disk` detects `next.night_light != state.config.night_light`, it updates `state.night_light` from `next.night_light` (including `enabled`, `temperature`, `night_brightness`), syncs all outputs, and calls `ipc::mark_dirty`. If `next.night_light == state.config.night_light`, runtime toggle/IPC overrides are preserved across unrelated config reloads. |
| D6 | `ColorTransform::with_post_linear_matrix(m)` multiplies `m * self.matrix` (3×3 applied to the 3×4 matrix columns including offset column) in linear light before `tonemap` / `dst_tf.encode`. When starting from `ColorTransformResult::Identity` on an output with `dst_tf`, construct `ColorTransform { matrix: mat3_to_3x4(m), src_tf: dst_tf, dst_tf, tonemap: None }`. |

## Versions

No new dependencies.

## Dependency graph

```
Phase 1 (src/night_light.rs + State night_light/external_ctm + DRM CTM sync)
   │
   ├──► Phase 2 (Shader fallback in src/color/transform.rs + src/drm.rs)
   │
   ├──► Phase 3 (Config [night_light], hot reload, ToggleNightLight keybind in src/config.rs + src/state.rs)
   │
   └──► Phase 4 (IPC proto/snapshot/connection/server + temactl CLI)
```

Phase 1 runs first; Phases 2, 3, and 4 have completely disjoint **Edit** lists (except Phase 3 & 4 don't overlap at all, and Phase 2 only touches `src/color/transform.rs` + `src/drm.rs`), so Phases 2, 3, and 4 can run in parallel after Phase 1!

---

## Phase 1: Core `src/night_light.rs`, `State` tracking, and DRM CTM composition

**Goal:** Implement Kelvin-to-linear-RGB math and `NightLightConfig`/`NightLightState` in `src/night_light.rs`, wire `State::night_light` and `Output::external_ctm` composition into DRM CTM updates, and ensure hotplugged outputs receive the active Night Light CTM.

**Edit:**
- `src/main.rs` (declare `mod night_light;`)
- `src/night_light.rs` (new file)
- `src/state.rs`
- `src/test_support.rs`

**Contracts:**

In `src/night_light.rs`:

```rust
use crate::state::ColorTransformMatrix;

pub const MIN_TEMPERATURE_KELVIN: u32 = 1_000;
pub const MAX_TEMPERATURE_KELVIN: u32 = 10_000;
pub const NEUTRAL_TEMPERATURE_KELVIN: u32 = 6_500;
pub const DEFAULT_NIGHT_TEMPERATURE_KELVIN: u32 = 3_500;
pub const MIN_BRIGHTNESS_PER_MILLE: u16 = 100;
pub const MAX_BRIGHTNESS_PER_MILLE: u16 = 1_000;

/// Night brightness scale in `0.1..=1.0`, stored as per-mille `100..=1000`
/// so `RuntimeConfig` preserves `Eq`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NightBrightness(u16);

impl Default for NightBrightness {
    fn default() -> Self {
        Self(MAX_BRIGHTNESS_PER_MILLE)
    }
}

impl NightBrightness {
    pub fn from_f32(value: f32) -> Result<Self, String> {
        if !value.is_finite() || !(0.1..=1.0).contains(&value) {
            return Err(format!("night_brightness must be between 0.1 and 1.0, got {value}"));
        }
        let per_mille = (f64::from(value) * 1000.0).round() as u16;
        Ok(Self(per_mille.clamp(MIN_BRIGHTNESS_PER_MILLE, MAX_BRIGHTNESS_PER_MILLE)))
    }

    pub const fn as_per_mille(self) -> u16 {
        self.0
    }

    pub fn as_f32(self) -> f32 {
        f32::from(self.0) / 1000.0
    }

    pub fn as_f64(self) -> f64 {
        f64::from(self.0) / 1000.0
    }
}

pub fn validate_temperature(temperature: u32) -> Result<u32, String> {
    if !(MIN_TEMPERATURE_KELVIN..=MAX_TEMPERATURE_KELVIN).contains(&temperature) {
        return Err(format!(
            "temperature must be between {MIN_TEMPERATURE_KELVIN} and {MAX_TEMPERATURE_KELVIN}, got {temperature}"
        ));
    }
    Ok(temperature)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NightLightConfig {
    pub enabled: bool,
    pub temperature: u32,
    pub night_brightness: NightBrightness,
}

impl Default for NightLightConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            temperature: DEFAULT_NIGHT_TEMPERATURE_KELVIN,
            night_brightness: NightBrightness::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NightLightState {
    pub enabled: bool,
    pub temperature: u32,
    pub brightness: NightBrightness,
}

impl Default for NightLightState {
    fn default() -> Self {
        Self::from_config(NightLightConfig::default())
    }
}

impl NightLightState {
    pub const fn from_config(config: NightLightConfig) -> Self {
        Self {
            enabled: config.enabled,
            temperature: config.temperature,
            brightness: config.night_brightness,
        }
    }

    /// Diagonal 3×3 linear-light matrix when Night Light is enabled and non-identity.
    pub fn linear_matrix(self) -> Option<[[f64; 3]; 3]> {
        if !self.enabled {
            return None;
        }
        if self.temperature == NEUTRAL_TEMPERATURE_KELVIN
            && self.brightness.as_per_mille() == MAX_BRIGHTNESS_PER_MILLE
        {
            return None;
        }
        let rgb = kelvin_to_linear_rgb(self.temperature);
        let scale = self.brightness.as_f64();
        Some([
            [rgb[0] * scale, 0.0, 0.0],
            [0.0, rgb[1] * scale, 0.0],
            [0.0, 0.0, rgb[2] * scale],
        ])
    }

    pub fn ctm(self) -> Option<ColorTransformMatrix> {
        let m = self.linear_matrix()?;
        Some(ColorTransformMatrix {
            values: [
                m[0][0] as f32, m[0][1] as f32, m[0][2] as f32,
                m[1][0] as f32, m[1][1] as f32, m[1][2] as f32,
                m[2][0] as f32, m[2][1] as f32, m[2][2] as f32,
            ],
        })
    }
}
```

Color math in `src/night_light.rs`:
- `srgb_to_linear(c: f64) -> f64`: standard IEC 61966-2-1 (`if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }`).
- `kelvin_to_linear_rgb(kelvin: u32) -> [f64; 3]`:
  - Clamp `kelvin` to `MIN_TEMPERATURE_KELVIN..=MAX_TEMPERATURE_KELVIN`.
  - If `kelvin == NEUTRAL_TEMPERATURE_KELVIN`, return `[1.0, 1.0, 1.0]`.
  - Compute Tanner Helland sRGB channels in `0.0..=1.0` (`temp = kelvin as f64 / 100.0`):
    - Red: if `temp <= 66.0` → `1.0`, else `((329.698727446 * (temp - 60.0).powf(-0.1332047592)) / 255.0).clamp(0.0, 1.0)`.
    - Green: if `temp <= 66.0` → `((99.4708025861 * temp.ln() - 161.1195681661) / 255.0).clamp(0.0, 1.0)`, else `((288.1221695283 * (temp - 60.0).powf(-0.0755148492)) / 255.0).clamp(0.0, 1.0)`.
    - Blue: if `temp >= 66.0` → `1.0`, else if `temp <= 19.0` → `0.0`, else `((138.5177312231 * (temp - 10.0).ln() - 305.0447927307) / 255.0).clamp(0.0, 1.0)`.
  - Convert `[r, g, b]` with `srgb_to_linear`, then normalize by `max(r_lin, g_lin, b_lin)` (guarding `> 0.0`) so white luminance stays normalized at `1.0`.
- `compose_ctm(external: Option<ColorTransformMatrix>, night_light: Option<ColorTransformMatrix>) -> Option<ColorTransformMatrix>`:
  - `(None, None) => None`
  - `(Some(a), None) => Some(a)`
  - `(None, Some(b)) => Some(b)`
  - `(Some(ext), Some(nl))` => standard row-major 3×3 matrix product `nl * ext`.

In `src/state.rs`:
- Add `pub external_ctm: Option<ColorTransformMatrix>` to `Output` (initialized to `None` in `Output::new` at `src/state.rs:418`, the 8 test `Output { .. }` literals at `src/state.rs:7392-7639`, and `src/test_support.rs:124`).
- Add `pub night_light: crate::night_light::NightLightState` to `State` (initialized to `NightLightState::default()` in `State::new` at `src/state.rs:1475`).
- Update `State::set_output_ctm(&mut self, output_id: OutputId, ctm: Option<ColorTransformMatrix>) -> Result<(), std::io::Error>`:
  - Compute `effective = crate::night_light::compose_ctm(ctm, self.night_light.ctm())`, call `drm.set_output_ctm(drm_crtc_id, effective)?`, and **only on `Ok(())`** store `output.external_ctm = ctm` (so `external_ctm` is never left dirty if DRM returns an error).
- Add `apply_effective_output_ctm(&mut self, output_id: OutputId) -> Result<(), std::io::Error>`: reads `output.external_ctm` and `self.night_light.ctm()`, computes `compose_ctm(output.external_ctm, self.night_light.ctm())`, and calls `drm.set_output_ctm(drm_crtc_id, effective)`.
- Add `State::sync_night_light_outputs(&mut self, dispatcher: &mut crate::runner::Dispatcher)`:
  - Collect all enabled `output_id`s.
  - For each `output_id`:
    - If `output.ctm_supported`: call `let _ = self.apply_effective_output_ctm(output_id);` (updating hardware CTM).
    - Else: call `self.force_output_redraw(output_id);` (so shader fallback repaints).
  - Call `crate::drm::request_outputs(self, enabled_outputs, dispatcher);`.
- Add helper methods on `State`:
  - `pub(crate) fn apply_night_light_config(&mut self, config: NightLightConfig, dispatcher: &mut crate::runner::Dispatcher)`
  - `pub(crate) fn toggle_night_light(&mut self, dispatcher: &mut crate::runner::Dispatcher) -> bool` (returns new `enabled` state)
  - `pub(crate) fn set_night_light(&mut self, enabled: Option<bool>, temperature: Option<u32>, brightness: Option<NightBrightness>, dispatcher: &mut crate::runner::Dispatcher)` (clamps `temperature` to `MIN_TEMPERATURE_KELVIN..=MAX_TEMPERATURE_KELVIN` defensively)
  - Each updates `self.night_light`, calls `self.sync_night_light_outputs(dispatcher)`, and calls `crate::ipc::mark_dirty(self, dispatcher)`.
- In `State::insert_output`: if `self.night_light.ctm().is_some()` and the inserted output has `output.enabled && output.ctm_supported`, call `let _ = self.apply_effective_output_ctm(output_id);`.

**Steps:**
1. Create `src/night_light.rs` and declare `mod night_light;` in `src/main.rs`.
2. Add `external_ctm: Option<ColorTransformMatrix>` to `Output` (updating `Output::new`, the 8 test literals in `src/state.rs:7392-7639`, and `src/test_support.rs:124`) and `night_light: NightLightState` to `State` (`State::new`).
3. Update `State::set_output_ctm` to compose `external_ctm` with `night_light.ctm()` (committing `external_ctm` only on `Ok(())`), add `apply_effective_output_ctm`, `sync_night_light_outputs`, `apply_night_light_config`, `toggle_night_light`, `set_night_light`, and apply active Night Light CTM on `State::insert_output`.
4. Add unit tests in `src/night_light.rs` and `src/state.rs`.

**Tests:**
- `src/night_light.rs`:
  - `kelvin_6500_is_identity_and_warmer_reduces_blue_more_than_green`: `6500K` → `[1.0, 1.0, 1.0]`, `3500K` → `r == 1.0 > g > b > 0.0`, `1900K` → `b == 0.0`.
  - `night_light_state_matrix_respects_enabled_and_brightness`: disabled → `None`; enabled at `6500K` + `1.0` → `None`; enabled at `6500K` + `0.5` → `diag(0.5, 0.5, 0.5)`; enabled at `3500K` + `0.8` → scaled warm diagonal.
  - `compose_ctm_multiplies_night_light_over_external`: identity/None combinations and non-trivial 3×3 multiply.
  - `validation_rejects_out_of_range_temperature_and_brightness`: `999`, `10001`, `0.05`, `1.1`, `f32::NAN`.
- `src/state.rs`:
  - `night_light_toggle_forces_redraw_on_non_ctm_output_and_requests_frame`: set `state.ipc_enabled = true`, verify `toggle_night_light` flips `state.night_light.enabled`, queues `OutputSchedulerAction::RequestFrame` and `IpcServerAction::Refresh`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema night_light::`
- `cargo test --bin tema`

**Commit:** `Add core night_light color math, State tracking, and CTM composition`

---

## Phase 2: Shader fallback for non-CTM outputs in `src/color/transform.rs` and `src/drm.rs`

**Goal:** Compose the Night Light 3×3 linear-light matrix into `ColorTransform` on outputs where `!output.ctm_supported`, automatically tinting textures, borders, shadows, clear color, and software cursors across Vulkan, GLES, and AMDGPU while declining direct scanout and hardware cursor planes.

**Edit:**
- `src/color/transform.rs`
- `src/drm.rs`

**Contracts:**

In `src/color/transform.rs`:

```rust
impl ColorTransform {
    /// Construct a linear-light 3×3 matrix transform in the given transfer function.
    pub fn from_linear_matrix(tf: TransferFunction, m: [[f64; 3]; 3]) -> Self {
        Self {
            matrix: [
                [m[0][0], m[0][1], m[0][2], 0.0],
                [m[1][0], m[1][1], m[1][2], 0.0],
                [m[2][0], m[2][1], m[2][2], 0.0],
            ],
            src_tf: tf,
            dst_tf: tf,
            tonemap: None,
        }
    }

    /// Left-multiply `self.matrix` by a 3×3 linear-light matrix `m` (`m * self.matrix`).
    pub fn with_post_linear_matrix(self, m: [[f64; 3]; 3]) -> Self {
        let mut out = [[0.0; 4]; 3];
        for row in 0..3 {
            for col in 0..4 {
                out[row][col] = m[row][0] * self.matrix[0][col]
                    + m[row][1] * self.matrix[1][col]
                    + m[row][2] * self.matrix[2][col];
            }
        }
        Self { matrix: out, ..self }
    }
}

impl ColorTransformResult {
    /// Compose a post-linear 3×3 matrix (e.g. Night Light shader fallback) onto this result.
    /// Leaves `Singular` untouched; promotes `Identity` using `dst_tf`.
    pub fn with_post_linear_matrix(
        self,
        dst_tf: TransferFunction,
        m: Option<[[f64; 3]; 3]>,
    ) -> Self {
        let Some(m) = m else {
            return self;
        };
        match self {
            Self::Identity => Self::Transform(ColorTransform::from_linear_matrix(dst_tf, m)),
            Self::Transform(t) => Self::Transform(t.with_post_linear_matrix(m)),
            Self::Singular => Self::Singular,
        }
    }
}
```

In `src/drm.rs`:
- Add helper:
  ```rust
  fn output_shader_night_light_matrix(state: &State, output_id: OutputId) -> Option<[[f64; 3]; 3]> {
      let output = state.outputs.try_get(output_id)?;
      if output.ctm_supported {
          return None;
      }
      state.night_light.linear_matrix()
  }
  ```
- Add `night_light: Option<[[f64; 3]; 3]>` parameter to `surface_output_color` (`src/drm.rs:14792`) and `srgb_output_color` (`src/drm.rs:14803`):
  - In `surface_output_color`: after the existing `let Some(output) = output else { return ColorTransformResult::Identity; };` early return, call `.with_post_linear_matrix(output.transfer_function(), night_light)`.
  - In `srgb_output_color`: simply forward `night_light` to `surface_output_color(&state.color_manager.srgb_gamma22(), Some(output_color), RenderIntent::Perceptual, night_light)` (do **not** call `.with_post_linear_matrix` a second time, since `surface_output_color` already applies it!).
  - In `effect_color_transform(state, output_id)` (`14825`): pass `output_shader_night_light_matrix(state, output_id)` to `srgb_output_color` (so `build_output_frame_recipe` tints borders/shadows and `output_clear_color` tints the background clear color).
- Helpers that already take `output_id: OutputId` (`collect_protected_scene`, `render_workspace_content`, `collect_input_popup_render_items`, `collect_dnd_render_items`, `collect_seat0_lock_cursor`, `build_cursor_plane_request`, `effect_color_transform`) compute `let night_light = output_shader_night_light_matrix(state, output_id);` internally (no extra parameter on them). Thread `night_light: Option<[[f64; 3]; 3]>` only into helpers that do not take `output_id`:
  - `render_composed_entry` (`15142`, called at `14484`, `15081`, `15117`; calls `push_scene_items_from_snapshots` at `15199`)
  - `append_closing_snapshots` (`14333`)
  - `push_scene_items_from_snapshots` (`12975`) & `push_scene_items_from_snapshots_with` (`13022`)
  - `append_secondary_seat_cursors` (`12754`, called at `14519` → `collect_software_cursor_items` at `12767`)
  - `collect_software_cursor_items` (`13401`, called by `collect_seat0_lock_cursor` at `12730`, `append_secondary_seat_cursors` at `12767`, and `14557`) & `collect_named_cursor_render_item` (`12494`)
  - `build_surface_cursor_plane_request` (`13484`)
- **Offscreen capture sites MUST pass `None`** to avoid double-tinting:
  - `closing_capture_elements` (`src/drm.rs:14278`, tinted later in `append_closing_snapshots` at `14373`)
  - offscreen toplevel capture (`src/drm.rs:10183`, where `output_color` is `None`)
- Update existing unit tests in `src/drm.rs` calling these helpers directly (`16786`, `17321`, `17538`, `17677`, `17811`, `17840`, `17861`, `18369–18394`, `18921`, `18969`, `20540`, `20619`, `20638`, `20710`, `21115`, `21226–21394`) to pass `None` for `night_light`.

**Steps:**
1. Add `ColorTransform::from_linear_matrix`, `ColorTransform::with_post_linear_matrix`, and `ColorTransformResult::with_post_linear_matrix` in `src/color/transform.rs`.
2. Add `output_shader_night_light_matrix` in `src/drm.rs` and thread it into `surface_output_color`, `srgb_output_color`, and `effect_color_transform` (and their call sites).
3. Add unit tests in `src/color/transform.rs` and `src/drm.rs`.

**Tests:**
- `src/color/transform.rs`:
  - `post_linear_matrix_promotes_identity_and_composes_with_transform`: verify `Identity` becomes a warm `Transform` reducing blue/green in `map_rgb([1.0, 1.0, 1.0])`, and composing onto an existing `Transform` matches sequential application.
- `src/drm.rs`:
  - `shader_night_light_fallback_applies_only_when_ctm_unsupported`: verify `output_shader_night_light_matrix` returns `None` when `ctm_supported == true` and `Some(_)` when `ctm_supported == false`; verify `effect_color_transform` returns `Some(_)` on non-CTM outputs (tinting `output_clear_color`) and `None` on CTM-supported SDR outputs.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema color::`
- `cargo test --bin tema drm::`
- `cargo test --bin tema`

**Commit:** `Add Night Light shader fallback in ColorTransform for non-CTM outputs`

---

## Phase 3: `[night_light]` config, hot reload, and `toggle-night-light` keybind

**Goal:** Add `[night_light]` to `config.toml` parsing/validation, apply changes live on hot reload, and add the `"toggle-night-light"` `CompositorAction` keybind.

**Edit:**
- `src/config.rs`
- `src/state.rs`

**Contracts:**

In `src/config.rs`:
- `ConfigFile` gains `night_light: NightLightConfigFile`:
  ```rust
  #[derive(Debug, Default, Deserialize)]
  #[serde(default, deny_unknown_fields)]
  struct NightLightConfigFile {
      enabled: Option<bool>,
      temperature: Option<u32>,
      night_brightness: Option<f32>,
  }
  ```
- `RuntimeConfig` gains `pub night_light: crate::night_light::NightLightConfig` (initialize with `NightLightConfig::default()` in `RuntimeConfig::defaults_with_path` at `src/config.rs:1190-1221`).
- `RuntimeConfig::compile`:
  - Validates `temperature` via `crate::night_light::validate_temperature` (default `DEFAULT_NIGHT_TEMPERATURE_KELVIN`).
  - Validates `night_brightness` via `crate::night_light::NightBrightness::from_f32` (default `NightBrightness::default()`).
  - `enabled` defaults to `false`.
- `CompositorAction` gains `ToggleNightLight`.
- `compositor_action_from_file`:
  ```rust
  "toggle-night-light" => {
      unit_action(description, &action, command, index, CompositorAction::ToggleNightLight)
  }
  ```
- `execute_action`:
  ```rust
  CompositorAction::ToggleNightLight => {
      let enabled = state.toggle_night_light(dispatcher);
      log::info!("night-light toggled: enabled={enabled}");
  }
  ```
- `reload_from_disk`:
  - Record `let night_light_changed = next.night_light != state.config.night_light;` before assigning `state.config = next`.
  - If `night_light_changed`, call `state.apply_night_light_config(state.config.night_light, dispatcher);`.
- Startup initialization: in `State::new` (`src/state.rs:1469`), bind `let night_light = crate::night_light::NightLightState::from_config(config.night_light);` **before** `Self { ..., config, ... }` moves `config`, and initialize `night_light` in `Self { ... }` (replacing `NightLightState::default()` from Phase 1).

**Steps:**
1. Add `NightLightConfigFile`, `RuntimeConfig::night_light`, compilation/validation, and `CompositorAction::ToggleNightLight` in `src/config.rs`.
2. Wire `reload_from_disk` in `src/config.rs` to call `state.apply_night_light_config` only when `next.night_light != state.config.night_light`, and initialize `night_light: crate::night_light::NightLightState::from_config(config.night_light)` in `State::new` (`src/state.rs`).
3. Add unit tests in `src/config.rs`.

**Tests (in `src/config.rs`):**
- `night_light_config_parses_defaults_and_rejects_invalid_values`: empty config → `enabled: false, temperature: 3500, night_brightness: 1.0`; valid `[night_light]` parses; invalid temperature (`500`, `15000`) and brightness (`0.0`, `1.5`) return config errors.
- `toggle_night_light_binding_parses_and_toggles_state`: `"Super+N" = { action = "toggle-night-light" }` parses and `execute_action` toggles `state.night_light.enabled` and requests output redraw + IPC refresh.
- `reload_applies_night_light_changes_and_preserves_runtime_toggle_when_unchanged`: changing `[night_light]` in `config.toml` updates `state.night_light`; reloading an unrelated config key preserves a runtime `toggle_night_light()`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema config::`
- `cargo test --bin tema`

**Commit:** `Add [night_light] config, hot reload, and toggle-night-light keybind`

---

## Phase 4: IPC protocol, server/connection handlers, snapshot, and `temactl` CLI

**Goal:** Expose Night Light state and live controls over `tema`'s IPC socket and `temactl` CLI.

**Edit:**
- `src/ipc/proto.rs`
- `src/ipc/snapshot.rs`
- `src/ipc/connection.rs`
- `src/ipc/server.rs`
- `src/bin/temactl.rs`

**Contracts:**

In `src/ipc/proto.rs`:
- Struct (manual `Default` so `IpcSnapshot::default()` matches `snapshot::build(&state_for_tests())`):
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
  pub struct NightLightInfo {
      pub enabled: bool,
      pub temperature: u32,
      pub brightness: f32,
  }

  impl Default for NightLightInfo {
      fn default() -> Self {
          Self { enabled: false, temperature: 3_500, brightness: 1.0 }
      }
  }
  ```
- `Request` variants:
  - `GetNightLight`
  - `SetNightLight { #[serde(default)] enabled: Option<bool>, #[serde(default)] temperature: Option<u32>, #[serde(default)] brightness: Option<f32> }`
  - `ToggleNightLight`
- `Topic` variant: `NightLight` (serde `night_light`).
- `Response` variant: `NightLight(NightLightInfo)`.
- `Event` variant: `NightLight(NightLightInfo)` (serde `night_light`).

In `src/ipc/snapshot.rs`:
- Add `pub(crate) fn night_light(state: &State) -> proto::NightLightInfo` returning `proto::NightLightInfo { enabled: state.night_light.enabled, temperature: state.night_light.temperature, brightness: state.night_light.brightness.as_f32() }`.
- Add `pub night_light: proto::NightLightInfo` to `IpcSnapshot`, populated in `build(state)` via `night_light(state)`, and mapped in `topic(snapshot, Topic::NightLight)` → `Some(proto::Event::NightLight(snapshot.night_light))`.

In `src/ipc/connection.rs`:
- `handle_line`: handle `Request::GetNightLight` → `Reply::Ok(Response::NightLight(snapshot::night_light(state)))`; for `SetNightLight` / `ToggleNightLight` return `Reply::Error("... needs a connection")`.
- `IpcConnection::answer`:
  - `Request::SetNightLight { enabled, temperature, brightness }`: validate `temperature` (if `Some`, `1000..=10000`) and `brightness` (if `Some`, `0.1..=1.0` via `NightBrightness::from_f32`); on invalid value reply `Reply::Error(...)`; otherwise dispatch `IpcServerAction::SetNightLight { enabled, temperature, brightness }` and reply `Reply::Ok(Response::Done)`.
  - `Request::ToggleNightLight`: dispatch `IpcServerAction::ToggleNightLight` and reply `Reply::Ok(Response::Done)`.
- Add `"get_night_light"`, `"set_night_light"`, `"toggle_night_light"` to `request_error` allowlist and `Topic::NightLight` to `initial_topics`.
- Update `subscribe_sends_initial_events_and_rejects_later_requests` (`src/ipc/connection.rs:698-704`) to expect the initial `night_light` event line (`{"event":"night_light","enabled":false,"temperature":3500,"brightness":1.0}`).

In `src/ipc/server.rs`:
- Add `IpcServerAction::SetNightLight { enabled: Option<bool>, temperature: Option<u32>, brightness: Option<NightBrightness> }` and `IpcServerAction::ToggleNightLight`, calling `state.set_night_light(...)` / `state.toggle_night_light(...)`.
- In `changed_topics`: compare `prev.night_light != next.night_light` and emit `Topic::NightLight` when changed.
- Update test helper `initial_bytes` (`src/ipc/server.rs:627-635`) to include `proto::Topic::NightLight`.

In `src/bin/temactl.rs`:
- Remove `Eq` from `#[derive(Debug, Clone, PartialEq)] enum Command` (since `Option<f32>` is `PartialEq` but not `Eq`), and add:
  - `NightLightStatus { json: bool }`
  - `NightLightToggle`
  - `NightLightSet { enabled: Option<bool>, temperature: Option<u32>, brightness: Option<f32> }`
- Parse `night-light` subcommand:
  - `temactl night-light [-j]` (status — `Request::GetNightLight`; human-readable output with trailing newline for `show()`'s `print!`: `format!("enabled={enabled} temperature={temperature}K brightness={brightness:.2}\n")`)
  - `temactl night-light toggle` (`Request::ToggleNightLight`)
  - `temactl night-light on|off` (`Request::SetNightLight { enabled: Some(true|false), temperature: None, brightness: None }`)
  - `temactl night-light set [--temp K] [--brightness B]` (`Request::SetNightLight`, validating at least one flag is given and rejecting non-finite `--brightness` values such as `NaN`/`inf`)
- Add `night_light` to `USAGE` (`parse_topic` already deserializes `proto::Topic` via serde), add `proto::Topic::NightLight => "night_light"` to `protocol_name` (`src/bin/temactl.rs:985-992`), and add `proto::Topic::NightLight` to `subscribe_accepts_every_topic_name` (`src/bin/temactl.rs:1339-1344`).

**Steps:**
1. Update `src/ipc/proto.rs` with `NightLightInfo`, `Request`, `Response`, `Topic`, and `Event` variants + serde round-trip tests.
2. Update `src/ipc/snapshot.rs`, `src/ipc/connection.rs`, and `src/ipc/server.rs` + unit tests.
3. Update `src/bin/temactl.rs` with `night-light` CLI parsing, formatting, and unit tests.

**Tests:**
- `src/ipc/proto.rs`: JSON round-trip for `GetNightLight`, `SetNightLight`, `ToggleNightLight`, `Response::NightLight`, `Event::NightLight`, `Topic::NightLight`.
- `src/ipc/connection.rs`: `GetNightLight` returns current state; `SetNightLight` validates invalid temp/brightness with `Reply::Error` and dispatches `IpcServerAction::SetNightLight` on valid input; `ToggleNightLight` dispatches `IpcServerAction::ToggleNightLight`.
- `src/ipc/server.rs`: `SetNightLight` / `ToggleNightLight` update `state.night_light` and publish `Event::NightLight` to subscribers.
- `src/bin/temactl.rs`: CLI argument parsing tests for `night-light`, `night-light -j`, `night-light toggle`, `night-light on`, `night-light off`, `night-light set --temp 3200 --brightness 0.8`.

**Done when:**
- `cargo fmt -- --check`
- `cargo test --bin tema ipc::`
- `cargo test --bin temactl`
- `cargo test --bin tema`

**Commit:** `Add IPC and temactl support for Night Light`
