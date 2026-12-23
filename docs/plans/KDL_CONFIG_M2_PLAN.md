# Idiomatic KDL v2 Configuration — Milestone 2 Plan

Milestone 2 cuts `RuntimeConfig` over from TOML (`config.toml`) to KDL v2 (`config.kdl`), adds `config.kdl.example`, and migrates all TOML-backed tests across `src/animation_config.rs`, all 7 non-`config.rs` test files (`drm.rs`, `idle_policy.rs`, `output_management.rs`, `output_power.rs`, `seat.rs`, `state.rs`, `wp_content_type_v1.rs`), and all 85 TOML tests in `src/config.rs` to KDL v2. After Milestone 2, zero `toml::` or `config.toml` references remain anywhere in `src/`, and the full test suite passes.

## Prerequisites
- Milestone 1 is merged into branch `kdl` (`8338159`: `src/kdl_config.rs` compiled and verified with 11 passing unit tests).
- All M2 worktrees MUST be cut from branch `kdl` (not `wip`).

## Read First
- `docs/designs/KDL_CONFIG_DESIGN.md` (§Idiomatic KDL v2 Schema, §Action Block Grammar, §Animation Node Grammar, §Milestones — Milestone 2)
- `src/kdl_config.rs` (on branch `kdl`)
- `config.toml.example` (committed version on branch `kdl` via `git show kdl:config.toml.example` — NEVER modify `config.toml.example`)

## What It Is, and What It Is Not
- **Is:** Production cutover of `RuntimeConfig` (`CONFIG_FILE_NAME = "config.kdl"`, `load_from_path`, `reload_from_path`, `parse_for_test`), new `config.kdl.example`, and full KDL migration of every TOML test in `src/`.
- **Is not:** Removing `toml` from `Cargo.toml` / `Cargo.lock` (Milestone 3), removing `#[derive(Deserialize)]` / `#[serde(...)]` from `*ConfigFile` structs (Milestone 3), updating `README.md` / `ARCHITECTURE.md` (Milestone 3), or modifying `config.toml.example` / `~/.config/tema/config.kdl`.

## Decisions This Plan Relies On
| ID | Summary |
|---|---|
| Design §Public Contracts #1–#2 | KDL v2 (`#true`/`#false`, `kebab-case` nodes & pointer enums, repeatable `output "<name>"` / `seat "<name>"` / `timeout <u64>`, `{ <action>; }` blocks), `CONFIG_FILE_NAME = "config.kdl"`. |
| Design §Non-Goals | Never modify `config.toml.example`. |
| KDL M1 Review Minors | Clean up unused `single_u64`, check property name before `as_string()` in `parse_device_match_properties`, add `f64 -> f32` overflow & `dim 1` tests, and drop `#![allow(dead_code)]` from `src/kdl_config.rs`. |

## Versions
No new dependencies.

---

## Dependency Graph

```
Phase 1 (config.kdl.example + animation_config.rs tests + kdl_config.rs polish)
   │
   │   [parallel with Phase 1]
   │   Phase 2 (RuntimeConfig KDL cutover + 7 non-config.rs test files)
   │      │
   └──────┴───▶ Phase 3 (src/config.rs tests Chunk A: L3360–L4152, 31 tests)
                   │
                   ▼
                Phase 4 (src/config.rs tests Chunk B: L4153–L5171, 30 tests)
                   │
                   ▼
                Phase 5 (src/config.rs tests Chunk C: L5172–L6757, 24 tests + drop dead_code allow)
```

- **Phase 1** and **Phase 2** have zero overlapping files and can run in parallel from branch `kdl`.
- **Phases 3 → 4 → 5** run sequentially after Phases 1 and 2 are merged (all edit `src/config.rs`, and Phase 3 & Phase 5 test `config.kdl.example` from Phase 1).

| Phase | Files Edited / Created |
|---|---|
| Phase 1 | `config.kdl.example` (new), `src/animation_config.rs`, `src/kdl_config.rs` |
| Phase 2 | `src/config.rs` (production cutover only), `src/drm.rs`, `src/idle_policy.rs`, `src/output_management.rs`, `src/output_power.rs`, `src/seat.rs`, `src/state.rs`, `src/wayland_objects/wp_content_type_v1.rs` |
| Phase 3 | `src/config.rs` (`mod tests` L3360–L4152) |
| Phase 4 | `src/config.rs` (`mod tests` L4153–L5171) |
| Phase 5 | `src/config.rs` (`mod tests` L5172–L6757), `src/kdl_config.rs` |

---

## Phase 1: `config.kdl.example`, `src/animation_config.rs` Tests & `src/kdl_config.rs` Polish

**Goal:** Add `config.kdl.example` matching all defaults and bindings asserted by the example-config tests, migrate `src/animation_config.rs`'s 4 TOML tests to `crate::kdl_config::parse_animations_config_file`, and address the 3 minor M1 review items in `src/kdl_config.rs`.

**Edit:**
- `config.kdl.example` (new)
- `src/animation_config.rs`
- `src/kdl_config.rs`

### Steps
1. **Create `config.kdl.example`:**
   - Translate the committed `config.toml.example` (from `git show HEAD:config.toml.example`, NOT any uncommitted working-tree edits) into idiomatic KDL v2 (`#true`/`#false`, `kebab-case`, `//` comments):
     - `general`: `cursor-theme "default"`, `cursor-size 24`, `renderer "opengl"`, `import-environment #false`, `allow-tearing #true`, `send-content-type #true`, `vrr "on"`, `fullscreen-hides-top-layer #true`, `outer-gap 10`, `inner-gap 10`, plus a commented `// exec-once "quickshell"` noting each arg is a separate shell command.
     - `color-management { enabled #true }`, `xwayland { enabled #true; scaling-mode "default" }`, `session-management { enabled #true }`.
     - `tiling { drag { threshold 0; precise-mouse-move #false; split-ratio 1.0; preview-scale 0.85 } }` *(must equal `TilingDragConfig::default()`)*.
     - `decorations`: `rounding 20`, `rounding-power 2.0`, `resize-grab-extent 10`, `border { size 1; ... }`, `shadow { radius 0; offset-x 0; offset-y 8; color "#00000090"; power 2.0 }`.
     - `effects`: `blur { enabled #false; radius 12; passes 2 }`, `opacity { active-alpha 255; inactive-alpha 230; inactive-dim 24 }`.
     - `animations`: `bezier` (`easeOutQuint`, `almostLinear`, `quick`) + `global`, `windows`, `windows-in`, `windows-out`, `fade`, `fade-in`, `fade-out`, `workspaces`, `workspaces-in`, `workspaces-out`.
     - `binds` — exact 19 active bindings asserted by `example_config_keeps_the_daily_bindings`:
       - `"Super+Escape" { quit; }`, `"Super+Shift+C" { reload-config; }`, `"Super+Return" { spawn "alacritty"; }`, `"Super+Q" { close; }`, `"Super+Left" { focus-previous; }`, `"Super+Right" { focus-next; }`, `"Super+Space" { toggle-floating; }`, `"Super+F" { toggle-fullscreen; }`, `"Super+Shift+Escape" { toggle-shortcuts-inhibit; }`, `"Super+Page_Up" { workspace-next; }`, `"Super+Page_Down" { workspace-previous; }`, `"Super+1"`..`"Super+4"` `{ workspace-index 1..4; }`, `"Super+Shift+1"`..`"Super+Shift+4"` `{ move-to-workspace 1..4; }` (plus commented `"Super+Shift+P" { power-off-outputs; }`).
     - `mouse-binds` — exact 2 active bindings: `"Ctrl+mouse:left" { move-window; }`, `"Ctrl+mouse:right" { resize-window; }`.
     - `gestures` — exact 2 active bindings: `"swipe:3:left" { workspace-next; }`, `"swipe:3:right" { workspace-previous; }`.
     - Commented-out examples for `output "DP-1" { ... }`, `night-light { ... }`, `idle { ... }`, `input { ... }`, and `seat "seat1" { ... }`.
2. **Migrate `src/animation_config.rs` tests (L614–L714):**
   - Replace helper `fn toml(input: &str) -> AnimationsConfigFile` (L677–L679) with `fn kdl(input: &str) -> AnimationsConfigFile { crate::kdl_config::parse_animations_config_file(input).unwrap() }`.
   - Convert all 4 TOML-backed tests (`user_field_replaces_only_that_example_field`, `unknown_bezier_and_malformed_controls_fail`, `invalid_speed_style_and_unknown_node_fail`, `speed_above_max_is_rejected_and_duration_is_clamped`) to KDL v2 syntax (including replacing `toml::from_str::<AnimationsConfigFile>(...)` at L668 with `crate::kdl_config::parse_animations_config_file(...)`).
3. **Polish `src/kdl_config.rs` (M1 minor review items):**
   - Delete unused `fn single_u64` helper.
   - In `parse_device_match_properties`, match `key` against `"name" | "sysname" | "id-path"` BEFORE calling `entry.value().as_string()` so unknown non-string properties report `"unknown property"` instead of `"expected string"`.
   - Add a unit test verifying `f64 -> f32` overflow rejection (`night-brightness 1e300`, `dim 1e300`) and integer-to-float coercion on `dim 1`, plus a unit test parsing `include_str!("../config.kdl.example")` through `parse_config_file` and `RuntimeConfig::compile`.

### Tests
- `animation_config::tests::` (all 6 tests)
- `kdl_config::tests::` (all 13 tests, including `example_kdl_config_parses_and_compiles`)

### Done when
```sh
cargo test --bin tema -- animation_config:: && cargo test --bin tema -- kdl_config:: && cargo fmt -- --check
```

**Commit:** `Add config.kdl.example and migrate animation_config tests to KDL`

---

## Phase 2: `RuntimeConfig` KDL Cutover & Migrate 7 Non-`config.rs` Test Files *(parallelizable with Phase 1)*

**Goal:** Switch `RuntimeConfig` (`CONFIG_FILE_NAME`, `load_from_path`, `reload_from_path`, `parse_for_test`) from `toml::from_str` to `crate::kdl_config::parse_config_file`, and migrate all 33 TOML test call sites across the 7 non-`config.rs` files to KDL v2.

**Edit:**
- `src/config.rs` *(production cutover sites ONLY: L36, L789, L1239, L1253, L1566–1567 — do NOT touch `mod tests` in this phase!)*
- `src/drm.rs`
- `src/idle_policy.rs`
- `src/output_management.rs`
- `src/output_power.rs`
- `src/seat.rs`
- `src/state.rs`
- `src/wayland_objects/wp_content_type_v1.rs`

### Steps
1. **`src/config.rs` production cutover:**
   - L36: `const CONFIG_FILE_NAME: &str = "config.kdl";`
   - L1239 (`load_from_path`) & L1253 (`reload_from_path`): replace `toml::from_str(&file)` with `crate::kdl_config::parse_config_file(&file)`.
   - L1566–L1567 (`parse_for_test`): replace `toml::from_str(input)?` with `crate::kdl_config::parse_config_file(input)?` and `PathBuf::from("config.toml")` with `PathBuf::from("config.kdl")`.
   - L789: update stale TOML doc comment on `ActionFile`.
2. **Migrate all 7 non-`config.rs` test files to KDL v2 (`#true`/`#false`, `kebab-case`, `output "<name>"`, `binds`/`mouse-binds`, `idle`):**
   - `src/drm.rs`: L23308 (`a_per_output_override_of_false_does_not_tear`).
   - `src/idle_policy.rs`: L418, L438, L470 (`config_reload_replaces_deadlines_and_clears_removed_entries`; write `config.kdl` instead of `config.toml`).
   - `src/output_management.rs`: L942, L994, L1045, L1055, L1062, L1063 (3 tests).
   - `src/output_power.rs`: L190 (`a_bound_power_key_is_ignored_while_the_session_is_locked`).
   - `src/seat.rs`: all 16 `parse_for_test` sites (L5058, L5284, L6665, L6724, L6802, L6879, L6941, L8554, L8661, L8718, L8792, L8891, L8985, L9096, L9312, L9434).
   - `src/state.rs`: all 7 `parse_for_test` sites (L6581, L6623, L6791, L6849, L6872, L6892, L6915).
   - `src/wayland_objects/wp_content_type_v1.rs`: L382 (`vrr_on_and_off_ignore_the_content_type`).

### Tests
- `drm::tearing_policy_tests::a_per_output_override_of_false_does_not_tear`
- `idle_policy::tests::`
- `output_management::tests::`
- `output_power::tests::`
- `seat::xdg_seat_tests::`
- `state::tests::`
- `wayland_objects::wp_content_type_v1::tests::`

### Done when
```sh
cargo test --bin tema -- a_per_output_override_of_false_does_not_tear && cargo test --bin tema -- idle_policy:: && cargo test --bin tema -- output_management:: && cargo test --bin tema -- output_power:: && cargo test --bin tema -- seat:: && cargo test --bin tema -- state:: && cargo test --bin tema -- wp_content_type_v1:: && cargo fmt -- --check
```

**Commit:** `Switch RuntimeConfig to KDL and migrate non-config.rs tests`

---

## Phase 3: Migrate `src/config.rs` Tests — Chunk A (L3360–L4152, 31 tests)

**Goal:** Migrate the first 31 TOML tests in `src/config.rs::tests` (L3360–L4152: bindings, decorations, mouse, gestures, seats, renderer, `import_environment`, `exec_once`, and `example_config_ships_three_finger_workspace_swipes`) to KDL v2.

**Edit:**
- `src/config.rs`

### Steps
1. Migrate all 31 TOML tests in `src/config.rs` L3360–L4152 to KDL v2:
   - Update the 3 direct `toml::from_str` + `RuntimeConfig::compile(PathBuf::from("config.toml"), ...)` tests (`parses_toml_binding_with_aliases` L3360, `rejects_duplicate_compiled_bindings` L3550, `seat_rules_reject_reserved_transient_names` L3566) to call `crate::kdl_config::parse_config_file(...)` + `PathBuf::from("config.kdl")`.
   - Update `example_config_ships_three_finger_workspace_swipes` (L3759) to load `config.kdl.example` instead of `config.toml.example`.
   - Update the 6 temp-file `load_from_path` / `reload_from_disk` tests (L3910, L3948, L4042, L4068, L4094, L4121) to write KDL v2 into `config.kdl`.
   - Update all 21 `parse_for_test` calls in L3360–L4152 to KDL v2.
   - *(Preserve all behavioral assertions; update only these 2 TOML-specific error-substring assertions to match `kdl_config.rs`'s error wording:)*
     - `rejects_removed_decoration_config_keys` (L3502): `"unknown field"` → `"unknown node"`.
     - `import_environment` invalid-type test (L3992): `"import_environment"` → `"import-environment"`.

### Done when
```sh
cargo test --bin tema -- config::tests::example_config_ships_three_finger_workspace_swipes && cargo test --bin tema -- config::tests::parses_toml_binding_with_aliases && cargo test --bin tema -- config::tests::seat_rules_ && cargo test --bin tema -- config::tests::exec_once && cargo fmt -- --check
```
*(Verify every migrated test in Chunk A passes by running `cargo test --bin tema -- config::tests::` and confirming zero failures in Chunk A tests.)*

**Commit:** `Migrate config.rs tests (chunk A) to KDL`

---

## Phase 4: Migrate `src/config.rs` Tests — Chunk B (L4153–L5171, 30 tests)

**Goal:** Migrate the middle 30 TOML tests in `src/config.rs::tests` (L4153–L5171: xwayland, session_management, output scales/tearing/color/vrr, color_management, send_content_type, fullscreen_hides_top_layer, workspace reload) to KDL v2.

**Edit:**
- `src/config.rs`

### Steps
1. Migrate all 30 TOML tests in `src/config.rs` L4153–L5171 to KDL v2:
   - Update all 18 temp-file `load_from_path` / `reload_from_disk` tests (L4253, L4300, L4348, L4380, L4461, L4488, L4536, L4603, L4785, L4813, L4844, L4886, L4910, L4984, L5008, L5032, L5053, L5100) to write KDL v2 into `config.kdl`.
   - Update all 12 `parse_for_test` tests in L4153–L5171 to KDL v2 (using `output "<name>" { scale ...; tearing ...; vrr ...; color { ... } }`).
   - Preserve all behavioral assertions; update only these 2 TOML-specific error-substring assertions to match `kdl_config.rs`:
     - `rejects_unknown_xwayland_keys` (L4223): `"unknown field"` → `"unknown node"`.
     - `session_management_defaults_to_enabled_and_rejects_unknown_keys` (L4250): `"unknown field"` → `"unknown node"`.

### Done when
```sh
cargo test --bin tema -- config::tests::output_ && cargo test --bin tema -- config::tests::xwayland && cargo test --bin tema -- config::tests::vrr && cargo fmt -- --check
```
*(Verify every migrated test in Chunk B passes with zero failures in Chunks A–B.)*

**Commit:** `Migrate config.rs tests (chunk B) to KDL`

---

## Phase 5: Migrate `src/config.rs` Tests — Chunk C (L5172–L6757, 24 tests) & Clean Up `kdl_config`

**Goal:** Migrate the final 24 TOML tests in `src/config.rs::tests` (L5172–L6757: `ConfigWatcher`, animations, `example_config_keeps_the_daily_bindings`, tiling drag, actions, `night_light`, `idle`, `input`), remove `#![allow(dead_code)]` from `src/kdl_config.rs`, and verify all 104 `config::tests::` pass with zero remaining `toml::` or `config.toml` references in `src/`.

**Edit:**
- `src/config.rs`
- `src/kdl_config.rs`

### Steps
1. Migrate all 24 TOML tests in `src/config.rs` L5172–L6757 to KDL v2:
   - Update the 5 `ConfigWatcher` temp-file tests (L5172, L5182, L5207, L5229, L5295) to use `.kdl` filenames (`missing.kdl`, `config.kdl`, `real.kdl`, `config.kdl.example` temp symlink target) and KDL v2 contents.
   - Update `example_config_keeps_the_daily_bindings` (L5355) to load `config.kdl.example`.
   - Update the 3 temp-file `load_from_path` / `reload_from_disk` tests (L5253, L6417, L6617) to write KDL v2 into `config.kdl`.
   - Update all 15 `parse_for_test` tests (tiling drag, actions, `night_light`, `idle`, `input`) to KDL v2:
     - In `input_config_defaults_and_device_override_resolution`, use strict `kebab-case` pointer enum spellings (`"button-areas"`, `"two-finger"`, `"no-scroll"`, `"on-button-down"`).
     - In `rejects_fields_that_do_not_belong_to_the_action` (L5638, L5648), pass `close index=1` / `close extra="x"` as KDL properties and update the 2 TOML-specific error substrings: `"does not take \`index\`"` → `"unexpected property \`index\`"` and `"unknown field"` → `"unexpected property \`extra\`"`.
     - In `idle_config_rejects_zero_timeout_and_invalid_dim_brightness` (L6605–6614), pass `brightness=0.5` as a KDL property on the 3 `non_dim` actions (`undim brightness=0.5`, `spawn "true" brightness=0.5`, `workspace-index 1 brightness=0.5`) so `parse_action_block` emits `"unexpected property \`brightness\`"` and the existing `contains("brightness")` assertion passes unchanged.
2. Remove `#![allow(dead_code)]` from `src/kdl_config.rs:1`, gate `pub(crate) fn parse_animations_config_file` with `#[cfg(test)]` (it is only called by `animation_config::tests` and `kdl_config::tests`), and confirm `cargo check --bin tema` has 0 warnings.
3. Verify zero `toml::` or `config.toml` references remain anywhere in `src/`.

### Tests
- `config::tests::` (all 104 tests)
- `kdl_config::tests::` (all 13 tests)
- `animation_config::tests::` (all 6 tests)

### Done when
```sh
! rg 'toml::|config\.toml' src/ && cargo check --bin tema && cargo test --bin tema -- config::tests:: && cargo fmt -- --check
```

**Commit:** `Migrate remaining config.rs tests (chunk C) to KDL`
