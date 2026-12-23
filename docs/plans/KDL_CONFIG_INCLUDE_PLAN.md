# KDL Config `include` & Live Reload Plan

Adds top-level `include "<path>"` (with `optional=#true`, `~/` expansion, relative-to-including-file resolution, cycle detection, and depth limit) to `src/kdl_config.rs` using field-level deep overlay across files while keeping strict same-file duplicate rejection, and extends `ConfigWatcher` in `src/config.rs` to watch all included files for automatic live reload.

## Prerequisites
- KDL Config M1–M3 merged into branch `kdl` (`bbf3f3d`).
- Worktree cut from branch `kdl`.

## Read First
- `src/kdl_config.rs` (on branch `kdl`)
- `src/config.rs` (`ConfigWatcher` L797–830, `load_from_path` L1178–1208, `ConfigWatcher` impl L1838–2085, `reload_from_disk` L2091–2205, `ConfigWatcher` tests L5227–5384)
- `config.kdl.example`

## What It Is, and What It Is Not
- **Is:** Top-level `include` directive with field-level overlay across files, `#null` unbind in `binds`/`mouse-binds`/`gestures`, cycle/depth-16 protection, and `ConfigWatcher` watching all included files + resyncing on reload.
- **Is not:** Glob patterns (`include "*.kdl"`), conditional/expression-based includes, or nested `include` inside child blocks.

## Decisions This Plan Relies On
| Decision | Choice |
|---|---|
| **Directive syntax** | Top-level `include "<path>"` with optional `optional=#true` property; supports `~/...`, relative paths (to the including file's directory), and absolute paths. |
| **Merge semantics (Style A)** | Field-level deep overlay across files; strict duplicate rejection preserved *within* each single file. |
| **List & map rules** | `binds`/`mouse-binds`/`gestures` & `animations.bezier` merge by key (later wins; `"Key" #null` removes an inherited binding). `output "<name>"` merges fields per connector. `animations.<node>` merges `Option` fields. `idle` hooks overlay individually; if a file specifies any `timeout`, it replaces inherited `timeouts`. `general.exec-once` & `input.device` append in load order. `seat "<name>"` replaces any earlier `seat` with the same name. |
| **Live reload (Option 2)** | `ConfigWatcher` watches root `config.kdl` + all resolved/optional included paths and resyncs watches after both automatic and manual reloads. |

## Versions
No new dependencies.

---

## Dependency Graph

```
Phase 1 (src/kdl_config.rs: include loader, field-level overlay, #null unbind, unit tests)
   │
   ▼
Phase 2 (src/config.rs & config.kdl.example: wire loader + ConfigWatcher multi-file watching & tests)
```

| Phase | Files Edited |
|---|---|
| Phase 1 | `src/kdl_config.rs` |
| Phase 2 | `src/config.rs`, `config.kdl.example` |

---

## Phase 1: `include` Directive, Field-Level Overlay & `#null` Unbind in `src/kdl_config.rs`

**Goal:** Convert all section/sub-block parsers in `src/kdl_config.rs` to mutate `&mut out` for true field-level deep overlay, add `#null` unbind in `binds`/`mouse-binds`/`gestures`, and implement `parse_config_file_from_path(path: &Path, input: &str) -> anyhow::Result<(ConfigFile, Vec<PathBuf>)>` with `include [optional=#true] "<path>"` and cycle/depth-16 guards.

**Edit:**
- `src/kdl_config.rs`

### Contracts

In `src/kdl_config.rs`:
```rust
const MAX_INCLUDE_DEPTH: usize = 16;

/// Parse a root config file's already-read `input` with `path` as the base for
/// resolving relative `include` paths. Returns the merged `ConfigFile` and the
/// deduplicated list of all included paths (including missing `optional=#true`
/// paths so `ConfigWatcher` can watch for their creation).
pub(crate) fn parse_config_file_from_path(
    path: &std::path::Path,
    input: &str,
) -> anyhow::Result<(crate::config::ConfigFile, Vec<std::path::PathBuf>)>
```
- `parse_config_file(input: &str) -> anyhow::Result<ConfigFile>` remains for in-memory tests (`parse_for_test`): if `include` appears in `parse_config_file` (no base path), return an `Err` explaining that `include` requires loading from a file path.

### Steps
1. **Convert ALL section and nested sub-block parsers in `src/kdl_config.rs` from returning fresh `Default::default()` to mutating `&mut out` in place:**
   - Convert every section and nested sub-block parser to take `&mut out`: `parse_general`, `parse_xwayland`, `parse_session_management`, `parse_color_management`, `parse_night_light`, `parse_tiling`, `parse_tiling_drag`, `parse_decorations`, `parse_border`, `parse_shadow`, `parse_effects`, `parse_blur`, `parse_opacity`, `parse_animations_doc`, `parse_output`, `parse_output_color`, `parse_input`, `parse_pointer_device_children`, `parse_action_bindings_map`, `parse_mouse_binds`, `parse_idle` (with `parse_animations_config_file` and `input.device` passing a fresh `Default::default()`).
   - Keep all per-file `seen_*` sets (`seen_sections`, `seen_outputs`, `seen_seats`, per-section `seen` key sets, `seen_beziers`, `seen_nodes`, `seen_binds`, etc.) **local to a single file** so duplicate sections/keys inside one file are still rejected.
   - Exact cross-file merge rules for the 4 special sections:
     - **`output "<name>"`:** when parsing `color { ... }`, pass `config.output.color.entry(connector).or_default()` into `parse_output_color` so a later `output "DP-1" { color { bitdepth 10 } }` preserves inherited `mode`/`tf`/`primaries`; `scale`, `tearing`, and `vrr` overwrite only if present in the later file.
     - **`animations.<node>`:** overlay each present `Option` field (`enabled`, `speed`, `bezier`, `style`) onto the existing `Option<AnimationNodeFile>` (`slot.get_or_insert_with(Default::default)`), preserving inherited fields on the same animation node.
     - **`idle`:** collect `timeout` nodes from the current file into a local `file_timeouts: Vec<IdleTimeoutFile>`; only if `!file_timeouts.is_empty()` replace `out.timeouts = file_timeouts` (so a file with no `timeout` nodes preserves inherited timeouts, while a file defining `timeout`s replaces them).
     - **`seat "<name>"`:** reject duplicate `seat "<name>"` within the **same** file with the exact existing error message `bail!("duplicate [[seat]] \`{name}\`")` (preserving `config::tests::seat_rules_reject_bad_names_empty_rules_and_duplicates`); across files, if `config.seat` already has an entry with the same `name`, replace it in place, otherwise push it.
   - **`#null` unbind in `binds`, `mouse-binds`, `gestures`:**
     - If a key node has no children, no properties, and exactly 1 positional argument equal to `KdlValue::Null` (e.g. `"Super+Escape" #null`), remove that key from `out` (`out.remove(key)`, idempotent if not present).
     - Otherwise parse the action block as before (overwriting any inherited key from an earlier file).
2. **Implement `include` directive parsing & recursive loader:**
   - Top-level node `"include"` (repeatable, NOT in `seen_sections`):
     - Reject children.
     - Require exactly 1 string positional arg (`raw_path`, non-empty).
     - Accept optional `optional` bool property (default `false`; reject unknown or duplicate properties via `mark_seen`).
   - Path resolution via testable helper `resolve_include_path_with_home(base_file: &Path, raw: &str, home: Option<&OsStr>) -> anyhow::Result<PathBuf>` (with wrapper `resolve_include_path` reading `std::env::var_os("HOME")`):
     - If `raw == "~"` or `raw.starts_with("~/")`: expand `home` (error if `None` or empty).
     - Else if `Path::new(raw).is_absolute()`: use as-is.
     - Else: join onto `base_file.parent().unwrap_or_else(|| Path::new("."))`.
   - Recursive loader `apply_file_recursive(path, input, depth, active_stack, included_paths, config)`:
     - Check `depth <= MAX_INCLUDE_DEPTH` (else error `"include depth exceeded maximum (16)"`).
     - Compute canonical key `fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())`; if `active_stack` already contains it, error `"circular config include detected: ..."`.
     - Push key onto `active_stack`, parse `KdlDocument::parse_v2(input)`, and walk top-level nodes **in order** (so an `include` at the top is overridden by nodes below it, and an `include` at the bottom overrides nodes above it).
     - For each `include` node:
       - Resolve `target_path`.
       - Record `target_path` in `included_paths` (deduplicated, preserving order) — even when `optional=#true` and the file doesn't exist yet, so `ConfigWatcher` watches for its creation.
       - Read `fs::read_to_string(&target_path)`: on `ErrorKind::NotFound`, if `optional` is true skip it, else return error naming both the including file and missing target. (Empty included files are valid and apply zero changes.)
       - Recurse with `depth + 1`.
     - Always pop key from `active_stack` on exit (use a helper/closure so error returns also pop).
3. **Add unit tests in `src/kdl_config.rs`:**
   - `include_overlays_scalars_maps_outputs_animations_idle_and_seats` (base file + override file: verifies scalar override preserves sibling fields in `general`, `decorations.border`, `input.touchpad`, `binds` override + `#null` unbind, `output "DP-1"` color field merge, `animations.windows` field merge, `idle` timeout replacement vs hook preservation, `exec-once` append, `seat` same-name replacement)
   - `include_optional_missing_file_is_skipped_and_recorded_for_watching`
   - `include_rejects_missing_required_file_cycles_depth_limit_and_same_file_duplicates`
   - `include_resolves_relative_and_tilde_paths` (using `resolve_include_path_with_home` without mutating process-wide `HOME`)

### Tests
- `kdl_config::tests::include_overlays_scalars_maps_outputs_animations_idle_and_seats`
- `kdl_config::tests::include_optional_missing_file_is_skipped_and_recorded_for_watching`
- `kdl_config::tests::include_rejects_missing_required_file_cycles_depth_limit_and_same_file_duplicates`
- `kdl_config::tests::include_resolves_relative_and_tilde_paths`

### Done when
```sh
cargo test --bin tema -- kdl_config:: && cargo test --bin tema -- seat_rules_reject_bad_names_empty_rules_and_duplicates && cargo fmt -- --check
```

**Commit:** `Add KDL config include directive with field-level overlay and null unbind`

---

## Phase 2: Wire `include` Loader & Multi-File `ConfigWatcher` Live Reload

**Goal:** Switch `RuntimeConfig::load_from_path` and `reload_from_path` to `parse_config_file_from_path`, store `included_paths` on `RuntimeConfig`, extend `ConfigWatcher` to watch all included files (including missing optional subdirectories and canonicalized directory deduplication) and resync on manual reload, document `include` in `config.kdl.example`, and add live-reload tests.

**Edit:**
- `src/config.rs`
- `config.kdl.example`

### Contracts

In `src/config.rs`:
```rust
// On RuntimeConfig:
included_paths: Vec<PathBuf>,

impl RuntimeConfig {
    pub fn included_paths(&self) -> &[PathBuf] {
        &self.included_paths
    }
}

// On ConfigWatcherAction:
pub enum ConfigWatcherAction {
    Start,
    Event,
    Resync,
    Failed { error: std::io::Error },
    Stop,
}
```

### Steps
1. **`RuntimeConfig` (`src/config.rs`):**
   - Add `included_paths: Vec<PathBuf>` to `RuntimeConfig` (initialized to `Vec::new()` in `defaults_with_path` and `compile`).
   - Update `load_from_path(path, xkb)` and `reload_from_path(path, xkb)`:
     - Keep single `fs::read_to_string(path)` (preserving `NotFound` -> defaults in `load_from_path`, and `file.trim().is_empty()` error in `reload_from_path`).
     - Call `crate::kdl_config::parse_config_file_from_path(path, &file)` to get `(parsed, included_paths)`, compile via `Self::compile(path.to_path_buf(), parsed, xkb)?`, and set `config.included_paths = included_paths`.
   - In `reload_from_disk`: when `matches!(trigger, ReloadTrigger::ManualBinding)` and `previous_config.included_paths != state.config.included_paths`, dispatch `ConfigWatcherAction::Resync` (automatic reloads resync inline inside `ConfigWatcher::on_event` so we avoid a redundant double-resync).
2. **`ConfigWatcher` multi-file watching (`src/config.rs`):**
   - Add helper `nearest_existing_directory_and_entry(path: &Path) -> Option<(PathBuf, OsString)>`:
     - Walks up `entry = path`: for `let Some(raw_parent) = entry.parent()`, normalize `let parent = if raw_parent.as_os_str().is_empty() { Path::new(".") } else { raw_parent };`. If `parent.is_dir()`, return `Some((fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf()), entry.file_name()?.to_os_string()))`; otherwise advance `entry = parent` and continue (stopping if `parent == Path::new(".")`).
     - Example: `"config.kdl"` returns `(canonical("."), "config.kdl")`, and if `/cfg/sub/local.kdl` does not exist and `/cfg/sub` does not exist yet, returns `(canonical("/cfg"), "sub")` so creating `sub/` triggers reload + resync onto `/cfg/sub`!
   - Generalize `ConfigWatchSlot`:
     ```rust
     #[derive(Clone, Debug, Eq, PartialEq)]
     enum ConfigWatchSlot {
         /// Direct file watch (root or included file, logical or symlink target).
         File,
         /// Directory watch; reloads when an event matches any tracked filename
         /// (or when the directory itself is deleted/moved/unmounted).
         Directory { file_names: BTreeSet<OsString> },
     }
     ```
   - Update `ConfigWatcher::try_new` to call `watcher.sync_watches(initial_state.path(), initial_state.included_paths())?`.
   - Update `sync_watches(&mut self, config_path: &Path, included_paths: &[PathBuf]) -> std::io::Result<()>`:
     - Clear existing watches.
     - Group directory watches into `BTreeMap<PathBuf, (bool /* is_root */, BTreeSet<OsString>)>` keyed by canonicalized `existing_dir` from `nearest_existing_directory_and_entry`:
       - For each watched path `(path, is_root)` (`(config_path, true)` + each `included_paths` with `is_root = false`):
         - Record `(dir, name)` from `nearest_existing_directory_and_entry(path)`.
         - If `fs::symlink_metadata(path)` succeeds and is a symlink, also record `(target_dir, target_name)` from `symlink_target_path(path)` via `nearest_existing_directory_and_entry` (so dangling or cross-directory symlinks watch their target parent directory too).
     - Register ONE `inotify` watch per unique directory key in the `BTreeMap`; if `self.watches` already holds a `Directory` slot for the returned `WatchDescriptor`, **merge** `file_names` instead of overwriting! Propagate errors if `is_root`, otherwise log `warn!`.
     - For each existing path (`fs::symlink_metadata(path)` succeeds), add a `File` watch (`DONT_FOLLOW`), and if it's a symlink with a distinct `fs::canonicalize(path)`, add a `File` watch on the canonical target too (only insert if `descriptor` is not already in `self.watches`, propagating errors for `is_root` and logging `warn!` for included files).
   - Update `on_event`:
     - `ConfigWatchSlot::File`: `MODIFY | CLOSE_WRITE | ATTRIB | DELETE_SELF | MOVE_SELF` sets `should_reload = true`; `DELETE_SELF | MOVE_SELF` sets `should_resync = true`.
     - `ConfigWatchSlot::Directory { file_names }`: `DELETE_SELF | MOVE_SELF` sets `should_resync = true`; `ATTRIB` with `event.name.is_none()` sets `should_reload = true` and `should_resync = true`; otherwise if `event.name` is in `file_names` and mask has `CREATE | DELETE | MODIFY | CLOSE_WRITE | MOVED_FROM | MOVED_TO | ATTRIB`, sets `should_reload = true` and `should_resync = true`.
     - On `should_reload`: record `prev_included = state.config.included_paths().to_vec()`, call `reload_from_disk(state, dispatcher, ReloadTrigger::AutomaticWatch)`, and if `state.config.included_paths() != prev_included` set `should_resync = true`.
     - On `should_resync`: call `self.sync_watches(state.config.path(), state.config.included_paths())`.
   - Handle `ConfigWatcherAction::Resync if !self.stopped` in `Model::process` by calling `self.sync_watches(state.config.path(), state.config.included_paths())` (and include `| ConfigWatcherAction::Resync` in the `self.stopped` ignore arm).
3. **Document `include` in `config.kdl.example`:**
   - Add a brief commented example at the top of `config.kdl.example` showing `// include "/path/to/base.kdl"` and `// include optional=#true "local.kdl"`.
4. **Update & add `ConfigWatcher` unit tests in `src/config.rs` (`L5227–5384`):**
   - Update `config_watcher_symlink_in_another_directory_watches_target_parent_across_unlink` (`L5382`) from `watcher.sync_watches(&logical).unwrap();` to `watcher.sync_watches(&logical, &[]).unwrap();`.
   - Add `config_watcher_watches_included_file_and_reloads_on_save`: creates `base.kdl` and `config.kdl` (`include "base.kdl"`), starts `ConfigWatcher`, edits `base.kdl`, triggers `ConfigWatcherAction::Event`, and asserts `state.config` reloaded with the new value from `base.kdl`.
   - Add `config_watcher_resyncs_when_included_files_change_and_optional_subdir_appears`: edits `config.kdl` to add `include optional=#true "sub/extra.kdl"`, creates `sub/` and `sub/extra.kdl`, triggers `ConfigWatcherAction::Event`, and verifies `state.config` reloads with `sub/extra.kdl`'s settings.

### Tests
- `config::tests::config_watcher_` (all existing + 2 new `ConfigWatcher` tests)
- `kdl_config::tests::`

### Done when
```sh
cargo check --bin tema && cargo test --bin tema -- config::tests:: && cargo test --bin tema -- kdl_config:: && cargo fmt -- --check
```

**Commit:** `Watch included KDL config files for live reload`
