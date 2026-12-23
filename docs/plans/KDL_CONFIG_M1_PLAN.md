# Idiomatic KDL v2 Configuration — Milestone 1 Plan

Milestone 1 adds `kdl = "6.7.1"` to `Cargo.toml`, widens the intermediate `*File` AST structs/fields in `src/config.rs` and `src/animation_config.rs` to `pub(crate)` (visibility-only, zero behavioral change), and builds the complete greenfield KDL v2 parser in `src/kdl_config.rs` covering all 16 `ConfigFile` sections, all 18 actions, and `AnimationsConfigFile`, backed by comprehensive unit tests including a full-document `RuntimeConfig::compile` test. Existing TOML loading and tests remain untouched until Milestone 2.

## Prerequisites
- Approved Design Doc: `docs/designs/KDL_CONFIG_DESIGN.md` (Cold Review R2: 0 Blockers, 0 Majors).
- Base commit: current `wip` (`ab59df4` or newer).

## Read First
- `docs/designs/KDL_CONFIG_DESIGN.md` (§Architecture, §Idiomatic KDL v2 Schema, §Milestones — Milestone 1)
- `src/config.rs`: `SeatConfigFile`/`DeviceMatchFile` (L371–383), `ActionFile`/`MouseBindingAction` (L794–809), `ConfigFile` and all nested `*File` structs (L844–1207), `TapButtonMapConfig`/`ClickMethodConfig`/`ScrollMethodConfig`/`AccelProfileConfig` (L180–210)
- `src/animation_config.rs`: `AnimationsConfigFile`, `BezierFile`, `AnimationNodeFile` (L280–318)
- `src/main.rs`: `mod` declarations (L170–200)

## What It Is, and What It Is Not
- **Is:** Greenfield `src/kdl_config.rs` parser (`parse_config_file` and `parse_animations_config_file`) + `kdl = "6.7.1"` + `pub(crate)` visibility widening of `*File` AST types + unit tests.
- **Is not:** Switching `RuntimeConfig` from TOML to KDL (Milestone 2), adding `config.kdl.example` (Milestone 2), migrating existing TOML tests (Milestone 2), or removing `toml` / `serde::Deserialize` (Milestone 3).

## Decisions This Plan Relies On
| ID | Summary |
|---|---|
| Design §Public Contracts #1 | `kdl = "6.7.1"` KDL v2 (`#true`/`#false`), strict unknown-node/property/arg rejection, float fields accept `KdlValue::Float` or `KdlValue::Integer`, integer fields reject floats, duplicate singleton sections/keys/outputs/beziers/animation-fields rejected. |
| Design §Idiomatic KDL v2 Schema | Strict `kebab-case` for all node names, properties, and pointer enum string values (`"button-areas"`, `"two-finger"`, `"no-scroll"`, `"on-button-down"`). |
| Design §Milestones M1 | Widen `*File` structs/fields in `src/config.rs` and `src/animation_config.rs` to `pub(crate)` so `src/kdl_config.rs` constructs them directly without changing `RuntimeConfig::compile`. |

## Versions
| Crate | Version | Where | Why |
|---|---|---|---|
| `kdl` | `6.7.1` (verified via `cargo info kdl` & `tema-shell`) | `Cargo.toml` `[dependencies]` | KDL v2 parser (`KdlDocument`, `KdlNode`, `KdlValue`), matching `tema-shell`. |

---

## Dependency Graph

All 3 phases are strictly sequential (all build on `src/kdl_config.rs`):

```
Phase 1 (kdl dep + *File visibility + core helpers + 8 scalar/visual sections)
   │
   ▼
Phase 2 (animations, output, input, seat parsers + unit tests)
   │
   ▼
Phase 3 (action blocks, binds, mouse-binds, gestures, idle + full compile tests)
```

| Phase | Files Edited / Created |
|---|---|
| Phase 1 | `Cargo.toml`, `Cargo.lock`, `src/config.rs`, `src/animation_config.rs`, `src/main.rs`, `src/kdl_config.rs` (new) |
| Phase 2 | `src/kdl_config.rs` |
| Phase 3 | `src/kdl_config.rs` |

---

## Phase 1: `kdl` Dependency, `*File` Visibility, Core Helpers & 8 Scalar/Visual Sections

**Goal:** Add `kdl = "6.7.1"`, widen all `*File` intermediate structs/fields to `pub(crate)`, and create `src/kdl_config.rs` with strict KDL v2 helper primitives, the top-level dispatcher, and parsers for `general`, `xwayland`, `session-management`, `color-management`, `night-light`, `tiling`, `decorations`, and `effects`.

**Edit:**
- `Cargo.toml`
- `Cargo.lock`
- `src/config.rs`
- `src/animation_config.rs`
- `src/main.rs`
- `src/kdl_config.rs` (new)

### Contracts

Public entry point in `src/kdl_config.rs`:
```rust
#![allow(dead_code)] // Removed in Milestone 2 when RuntimeConfig calls parse_config_file.

pub(crate) fn parse_config_file(input: &str) -> anyhow::Result<crate::config::ConfigFile>
```

Exact visibility widening (visibility-only, zero field/type/default changes):
- In `src/config.rs`, change `struct` / `enum` and every field to `pub(crate)` on all 25 intermediate types, and widen `RuntimeConfig::compile` (L1257) to `pub(crate) fn compile`:
  - `SeatConfigFile`, `DeviceMatchFile` (L371–383)
  - `ActionFile` (L794–802)
  - `ConfigFile`, `InputConfigFile`, `PointerDeviceConfigFile`, `InputDeviceConfigFile`, `IdleConfigFile`, `IdleTimeoutFile`, `NightLightConfigFile`, `ColorManagementConfigFile`, `TilingConfigFile`, `TilingDragConfigFile`, `DecorationsConfigFile`, `BorderDecorationConfigFile`, `ShadowDecorationConfigFile`, `EffectsConfigFile`, `BlurConfigFile`, `OpacityConfigFile`, `OutputConfigFile`, `OutputColorFile`, `OutputScaleSettingFile` (and its variants are automatically `pub(crate)`), `XwaylandConfigFile`, `SessionManagementConfigFile`, `GeneralConfigFile` (L846–1207).
  - `RuntimeConfig::compile` (L1257) → `pub(crate) fn compile(path: PathBuf, parsed: ConfigFile, xkb: &Xkb) -> anyhow::Result<Self>`.
- In `src/animation_config.rs`, widen `AnimationsConfigFile` fields (L283–301), `BezierFile` + `points` (L306–308), and `AnimationNodeFile` + all 4 fields (L312–317) to `pub(crate)`.

Core helper invariants in `src/kdl_config.rs`:
- `parse_doc(input: &str) -> anyhow::Result<KdlDocument>`: calls `KdlDocument::parse_v2(input)` (note: `kdl::KdlDocument::parse_v2` rejects KDL v1 bare `true`/`false` and enforces KDL v2 `#true`/`#false`).
- `reject_properties(node, ctx)`: error if `node.entries().iter().any(|e| e.name().is_some())`.
- `reject_args(node, ctx)`: error if `node.entries().iter().any(|e| e.name().is_none())`.
- `reject_children(node, ctx)`: error if `node.children().is_some()`.
- `require_children<'a>(node: &'a KdlNode, ctx: &str) -> anyhow::Result<&'a KdlDocument>`: returns `node.children()` or errors if missing.
- `positional_values(node) -> Vec<&KdlValue>`: returns all entries where `entry.name().is_none()` in order.
- Single-value scalar extractors (all reject properties, reject children, require exact positional arg count = 1):
  - `single_string(node, ctx) -> anyhow::Result<String>` (`value.as_string()`)
  - `single_bool(node, ctx) -> anyhow::Result<bool>` (`value.as_bool()`)
  - `single_i32(node, ctx) -> anyhow::Result<i32>` (`value.as_integer()` + `i32::try_from`, rejecting floats)
  - `single_u32(node, ctx) -> anyhow::Result<u32>` (`value.as_integer()` + `u32::try_from`, rejecting floats & negatives)
  - `single_u8(node, ctx) -> anyhow::Result<u8>` (`value.as_integer()` + `u8::try_from`)
  - `single_u64(node, ctx) -> anyhow::Result<u64>` (`value.as_integer()` + `u64::try_from`)
  - `single_f64(node, ctx) -> anyhow::Result<f64>`: accepts `KdlValue::Float(f)` OR `KdlValue::Integer(i) => i as f64`; rejects strings/bools/null.
  - `single_f32(node, ctx) -> anyhow::Result<f32>`: calls `single_f64` and casts `as f32` (checking `is_finite()` if the input was finite so huge `f64` doesn't silently overflow to `inf` — or note: `KdlValue::Float` / `Integer` cast to `f32`, and `RuntimeConfig::compile` handles finite checks).
- `mark_seen(seen: &mut BTreeSet<String>, key: &str, ctx: &str) -> anyhow::Result<()>`: returns `Err` if `!seen.insert(key.to_string())` (used for every singleton top-level section and singleton child key).

### Steps
1. Add `kdl = "6.7.1"` to `[dependencies]` in `Cargo.toml` (alphabetical order between `input` and `libc`).
2. Widen all 25 `*File` structs/enum, their fields, and `RuntimeConfig::compile` in `src/config.rs` plus `AnimationsConfigFile`/`BezierFile`/`AnimationNodeFile` in `src/animation_config.rs` to `pub(crate)`.
3. Add `mod kdl_config;` in `src/main.rs` between `mod ipc;` and `mod kms;` (alphabetical).
4. Create `src/kdl_config.rs` with:
   - Core helper functions above.
   - `parse_config_file(input: &str) -> anyhow::Result<ConfigFile>`:
     - Starts from `ConfigFile::default()`.
     - Tracks `seen_sections: BTreeSet<String>` for singleton sections (`general`, `xwayland`, `session-management`, `color-management`, `night-light`, `tiling`, `decorations`, `effects`, `animations`, `binds`, `mouse-binds`, `gestures`, `idle`, `input`).
     - Dispatches the 8 Phase 1 sections:
       - `general`: `cursor-theme`, `cursor-size`, `outer-gap`, `inner-gap`, `renderer`, `import-environment`, `allow-tearing`, `send-content-type`, `fullscreen-hides-top-layer`, `vrr`, and repeatable `exec-once` (rejects properties/children, requires `>= 1` string positional args, appends each to `general.exec_once`).
       - `xwayland`: `enabled`, `scaling-mode`.
       - `session-management`: `enabled`.
       - `color-management`: `enabled`.
       - `night-light`: `enabled`, `temperature`, `night-brightness`.
       - `tiling`: child block `drag` (`threshold`, `precise-mouse-move`, `split-ratio`, `preview-scale`).
       - `decorations`: `rounding`, `rounding-power`, `resize-grab-extent`, child block `border` (`size`, `active-start-color`, `active-end-color`, `inactive-start-color`, `inactive-end-color`, `gradient-angle-degrees`), child block `shadow` (`radius`, `offset-x`, `offset-y`, `color`, `power`).
       - `effects`: child block `blur` (`enabled`, `radius`, `passes`), child block `opacity` (`active-alpha`, `inactive-alpha`, `inactive-dim`).
     - Any unknown top-level section returns an error. (Phases 2 and 3 will add the remaining section arms.)
5. Add unit tests in `src/kdl_config.rs`:
   - `empty_document_produces_default_config_file`
   - `parses_general_xwayland_session_color_and_night_light` (including integer-to-float coercion on `night-brightness 1` and multiple `exec-once` nodes)
   - `parses_tiling_decorations_and_effects` (including integer-to-float coercion on `rounding-power 2`, `split-ratio 1`, `shadow { power 2 }`)
   - `rejects_unknown_nodes_duplicate_sections_bare_booleans_and_wrong_types` (verifies bare `true` is rejected, float in integer field `outer-gap 1.5` is rejected, duplicate `general` or duplicate `outer-gap` is rejected, `exec-once` with 0 args is rejected)

### Tests
- `kdl_config::tests::empty_document_produces_default_config_file`
- `kdl_config::tests::parses_general_xwayland_session_color_and_night_light`
- `kdl_config::tests::parses_tiling_decorations_and_effects`
- `kdl_config::tests::rejects_unknown_nodes_duplicate_sections_bare_booleans_and_wrong_types`

### Done when
```sh
cargo test --bin tema -- kdl_config:: && cargo fmt -- --check
```

**Commit:** `Add kdl_config core helpers and scalar/visual section parsers`

---

## Phase 2: Add `animations`, `output`, `input`, and `seat` Parsers

**Goal:** Implement KDL v2 parsers for `animations` (plus `parse_animations_config_file`), repeatable `output "<name>"`, `input` (`touchpad`, `mouse`, repeatable `device`), and repeatable `seat "<name>"` in `src/kdl_config.rs`, with unit tests covering all fields, defaults, coercion, and error paths.

**Edit:**
- `src/kdl_config.rs`

### Contracts

Additional entry point in `src/kdl_config.rs`:
```rust
pub(crate) fn parse_animations_config_file(
    input: &str,
) -> anyhow::Result<crate::animation_config::AnimationsConfigFile>
```
*(Parses a KDL document whose top-level children are the contents of an `animations { ... }` block, for `src/animation_config.rs` unit tests in M2.)*

### Steps
1. **`animations` section & `parse_animations_config_file`:**
   - Top-level `animations` node rejects args/properties, requires children, and delegates to `parse_animations_doc(children)`.
   - `parse_animations_doc(doc: &KdlDocument) -> anyhow::Result<AnimationsConfigFile>`:
     - `bezier "<name>" <x1> <y1> <x2> <y2>`: rejects properties/children, requires 5 positional args (1 string + 4 numeric `f64`), rejects duplicate bezier names (`seen_beziers`), inserts `BezierFile { points: Some([x1, y1, x2, y2]) }`.
     - 11 animation nodes (`global`, `windows`, `windows-in`, `windows-out`, `windows-move`, `fade`, `fade-in`, `fade-out`, `workspaces`, `workspaces-in`, `workspaces-out`):
       - Reject duplicate animation node names (`seen_nodes`) and reject positional arguments.
       - Accept properties (`enabled=`, `speed=`, `bezier=`, `style=`) AND/OR child nodes (`enabled #true`, `speed 1.5`, `bezier "..."`, `style "..."`).
       - Reject unknown properties/children AND reject setting the same field both as a property and as a child node (or twice as child nodes).
       - Map `speed` via float/int coercion (`f64`).
2. **Repeatable `output "<name>"` section:**
   - Rejects properties, requires 1 string positional arg (`connector_name`), requires children.
   - Rejects duplicate connector names across `output` blocks (`seen_outputs: BTreeSet<String>` in `parse_config_file`).
   - Child nodes (each singleton within that `output` block):
     - `scale`: accepts either `KdlValue::String(s)` → `OutputScaleSettingFile::Text(s)` or `Float`/`Integer` → `OutputScaleSettingFile::Number(f64)` (inserted into `output.scales`).
     - `tearing`: `single_bool` → `output.tearing`.
     - `vrr`: `single_string` → `output.vrr`.
     - `color`: child block with singleton keys `tf` (string), `primaries` (string), `mode` (string), `sdr-white` (f64), `bitdepth` (u8), `min-luminance` (f64), `max-luminance` (f64), `max-fall` (f64) → `output.color` (starting from `OutputColorFile::default()`).
3. **`input` section:**
   - Rejects args/properties, requires children.
   - Singleton child blocks `touchpad` and `mouse`, and repeatable child block `device` (`name=`, `sysname=`, `id-path=` string properties on `device`, no positional args, optional children — if omitted or empty, uses `PointerDeviceConfigFile::default()`; reject unknown or duplicate properties on `device` via `mark_seen`).
   - Shared `parse_pointer_device_children(doc, ctx) -> anyhow::Result<PointerDeviceConfigFile>` handling all 15 singleton child keys:
     - `tap` (bool), `tap-button-map` (`"lrm"` → `Lrm`, `"lmr"` → `Lmr`), `tap-and-drag` (bool), `drag-lock` (bool), `natural-scroll` (bool), `dwt` (bool), `dwtp` (bool), `click-method` (`"button-areas"` → `ButtonAreas`, `"clickfinger"` → `Clickfinger`), `scroll-method` (`"no-scroll"` → `NoScroll`, `"two-finger"` → `TwoFinger`, `"edge"` → `Edge`, `"on-button-down"` → `OnButtonDown`), `scroll-button` (u32), `scroll-button-lock` (bool), `accel-speed` (f64), `accel-profile` (`"adaptive"` → `Adaptive`, `"flat"` → `Flat`), `left-handed` (bool), `middle-emulation` (bool).
4. **Repeatable `seat "<name>"` section:**
   - Rejects properties, requires 1 string positional arg (`name`), optional children (if omitted, `devices: Vec::new()`).
   - Child nodes must be repeatable `device` nodes (no positional args, no children, properties `name=`, `sysname=`, `id-path=` as strings; reject unknown or duplicate properties via `mark_seen`) → `SeatConfigFile { name, devices }`.
5. Add unit tests in `src/kdl_config.rs`:
   - `parses_animations_with_properties_and_child_blocks_and_rejects_duplicates`
   - `parses_repeatable_outputs_and_rejects_duplicate_connector_names`
   - `parses_input_touchpad_mouse_and_device_overrides`
   - `parses_repeatable_seats_and_device_match_properties`

### Tests
- `kdl_config::tests::parses_animations_with_properties_and_child_blocks_and_rejects_duplicates`
- `kdl_config::tests::parses_repeatable_outputs_and_rejects_duplicate_connector_names`
- `kdl_config::tests::parses_input_touchpad_mouse_and_device_overrides`
- `kdl_config::tests::parses_repeatable_seats_and_device_match_properties`

### Done when
```sh
cargo test --bin tema -- kdl_config:: && cargo fmt -- --check
```

**Commit:** `Add animations, output, input, and seat KDL parsers`

---

## Phase 3: Add Action Blocks, `binds`, `mouse-binds`, `gestures`, `idle` & Full Compile Tests

**Goal:** Implement the shared 18-variant KDL action block parser and the `binds`, `mouse-binds`, `gestures`, and `idle` sections in `src/kdl_config.rs`, verified by unit tests and a full-document `RuntimeConfig::compile` round-trip test.

**Edit:**
- `src/kdl_config.rs`

### Steps
1. **Shared `parse_action_block(node: &KdlNode, ctx: &str) -> anyhow::Result<ActionFile>`:**
   - Calls `reject_args(node, ctx)` and `reject_properties(node, ctx)`, then requires `node.children()` containing **exact count = 1** child node (`action_node`), which itself must have no properties and no children.
   - Match `action_node.name().value()`:
     - 14 unit actions (0 positional args): `"quit"`, `"reload-config"`, `"workspace-next"`, `"workspace-previous"`, `"close"`, `"focus-next"`, `"focus-previous"`, `"toggle-floating"`, `"toggle-fullscreen"`, `"toggle-shortcuts-inhibit"`, `"power-off-outputs"`, `"power-on-outputs"`, `"toggle-night-light"`, `"undim"` → `ActionFile { action, command: None, index: None, brightness: None }`.
     - `"spawn"`: 1 string positional arg → `ActionFile { action: "spawn".into(), command: Some(cmd), index: None, brightness: None }`.
     - `"workspace-index"` | `"move-to-workspace"`: 1 `u32` positional arg → `ActionFile { action, command: None, index: Some(idx), brightness: None }`.
     - `"dim"`: 0 or 1 numeric (`f32`) positional arg → `ActionFile { action: "dim".into(), command: None, index: None, brightness }`.
     - Anything else → `Err` naming `ctx` and unknown action.
2. **`binds` & `gestures` sections:**
   - Reject args/properties, require children.
   - Each child node's name (`child.name().value()`) is the binding/gesture key (e.g. `"Super+Return"`, `"swipe:3:left"`). Reject args/properties on the key node, reject duplicate keys (`seen`), parse value via `parse_action_block(child, ...)`, and insert into `config.bindings` / `config.gestures`.
3. **`mouse-binds` section:**
   - Reject args/properties, require children.
   - Each child node's name is the mouse trigger (e.g. `"Super+mouse:left"`). Reject args/properties on the key node, reject duplicate keys (`seen`), require children with exact count = 1 child node (no args, no properties, no children):
     - `"move-window"` → `MouseBindingAction::MoveWindow`
     - `"resize-window"` → `MouseBindingAction::ResizeWindow`
     - Anything else → `Err`.
4. **`idle` section:**
   - Reject args/properties, require children.
   - Singleton action children: `before-sleep`, `after-sleep`, `on-lock`, `on-unlock` (each rejects args/properties and parses via `parse_action_block`).
   - Repeatable `timeout <u64> [ignore-inhibitors=#bool] { on-timeout { ... }; [on-resume { ... };] }`:
     - Requires 1 `u64` positional arg (`timeout`), optional `ignore-inhibitors` bool property (default `false`; reject any other or duplicate property via `mark_seen`), requires children.
     - Child nodes: required singleton `on-timeout` (`parse_action_block`), optional singleton `on-resume` (`parse_action_block`); reject unknown children.
     - Push `IdleTimeoutFile { timeout, on_timeout, on_resume, ignore_inhibitors }` into `config.idle.timeouts`.
5. Add unit tests in `src/kdl_config.rs`:
   - `parses_binds_mouse_binds_gestures_and_all_18_actions` (including `dim` with and without brightness arg, duplicate key rejection, unknown action rejection, extra arg rejection)
   - `parses_idle_hooks_and_timeouts_and_rejects_missing_on_timeout`
   - `full_kdl_document_compiles_through_runtime_config_compile` (parses a complete KDL document exercising all 16 sections, compiles via `RuntimeConfig::compile(PathBuf::from("config.kdl"), file, &Xkb::new())`, and asserts every compiled field!)

### Tests
- `kdl_config::tests::parses_binds_mouse_binds_gestures_and_all_18_actions`
- `kdl_config::tests::parses_idle_hooks_and_timeouts_and_rejects_missing_on_timeout`
- `kdl_config::tests::full_kdl_document_compiles_through_runtime_config_compile`

### Done when
```sh
cargo test --bin tema -- kdl_config:: && cargo fmt -- --check
```

**Commit:** `Add binds, mouse-binds, gestures, and idle KDL parsers`
