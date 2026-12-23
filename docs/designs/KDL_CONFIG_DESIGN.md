# Idiomatic KDL v2 Configuration (`config.kdl`) Design

## Goals
- Replace `tema`'s TOML configuration (`config.toml`) with idiomatic **KDL v2** (`config.kdl`), matching `tema-shell`'s KDL v2 style and `kdl = "6.7.1"` crate.
- Remove the `toml` dependency (along with `toml_datetime` and `toml_edit`) from `Cargo.toml` and `Cargo.lock`.
- Preserve 100% of existing configuration semantics, defaults, validation rules, live `inotify` reload behavior, and restart-only warnings (`general.renderer`, `color_management.enabled`).
- Keep `RuntimeConfig::compile` as the single source of truth for validation and sanitization so behavioral parity is guaranteed by construction.

## Non-Goals
- Supporting dual TOML + KDL formats at runtime (this is a clean KDL-only cutover).
- Changing any runtime behavior, default value, or validation rule of `RuntimeConfig`.
- Adding new compositor features or new config knobs during the format migration.
- Modifying `config.toml.example` (which the user's `~/.config/tema/config.toml` currently symlinks to with local live edits) without explicit user approval.

---

## Architecture

```
~/.config/tema/config.kdl  ──▶  src/kdl_config.rs (kdl v6.7.1)
                                   │  parses KdlDocument into existing
                                   ▼  ConfigFile + AnimationsConfigFile
                                RuntimeConfig::compile(path, ConfigFile, xkb)
                                   │  existing validation, sanitization & defaults
                                   ▼
                                RuntimeConfig  (unchanged)
```

### Public Contracts

1. **Parser Module (`src/kdl_config.rs`)**:
   - Exposes `pub(crate) fn parse_config_file(input: &str) -> anyhow::Result<ConfigFile>` and `pub(crate) fn parse_animations_config_file(input: &str) -> anyhow::Result<AnimationsConfigFile>`.
   - Uses `kdl = "6.7.1"` (`KdlDocument::parse_v2` / `input.parse::<KdlDocument>()`).
   - `ConfigFile`, its nested `*File` structs/enums in `src/config.rs`, and `AnimationsConfigFile`/`BezierFile`/`AnimationNodeFile` in `src/animation_config.rs` have their visibility widened to `pub(crate)` in Milestone 1 so `src/kdl_config.rs` constructs them directly without refactoring `RuntimeConfig::compile`.
   - Enforces strict schema checking equivalent to `#[serde(deny_unknown_fields)]`:
     - Unknown node names, unknown properties, unexpected positional arguments, missing required arguments, and wrong value types return a descriptive `anyhow::Error` naming the section and node.
     - **KDL v2 booleans:** Booleans use KDL v2 `#true` and `#false` (bare `true`/`false` are rejected by KDL v2).
     - **Numeric coercion:** Float-typed fields (`scale`, `speed`, `bezier` control points, `dim`, `night-brightness`, `accel-speed`, `sdr-white`, `min-luminance`, `max-luminance`, `max-fall`, `rounding-power`, `shadow.power`, `split-ratio`, `preview-scale`) accept both `KdlValue::Float` and `KdlValue::Integer` (converted to `f64`/`f32`). Integer-typed fields reject `KdlValue::Float` and out-of-range integers.
     - **Duplicate rejection:**
       - Singleton top-level sections (`general`, `xwayland`, `session-management`, `color-management`, `night-light`, `tiling`, `decorations`, `effects`, `animations`, `binds`, `mouse-binds`, `gestures`, `idle`, `input`) and singleton child keys reject duplicates.
       - Repeatable `output "<name>"` blocks reject duplicate connector names (matching TOML's `BTreeMap` semantics).
       - `binds`, `mouse-binds`, `gestures`, and `bezier "<name>"` reject duplicate keys/names (preventing silent `BTreeMap::insert` overwrites).
       - Animation nodes reject specifying the same field (`enabled`, `speed`, `bezier`, `style`) both as a property and as a child node.
       - `exec-once` is a repeatable node; each `exec-once` takes 1 or more string positional arguments (0 arguments is an error), appended in declaration order.

2. **File Path & Live Reload (`src/config.rs`)**:
   - `CONFIG_FILE_NAME` changes from `"config.toml"` to `"config.kdl"`.
   - `default_config_path()` resolves `$XDG_CONFIG_HOME/tema/config.kdl` → `$HOME/.config/tema/config.kdl` → `./config.kdl`.
   - `ConfigWatcher` already derives watched filenames from `state.config.path()` and requires no structural changes.
   - `load_from_path`, `reload_from_path`, and `parse_for_test` call `crate::kdl_config::parse_config_file`.

---

## Idiomatic KDL v2 Schema (Style 1)

All node names and enum string values use **`kebab-case`** (matching `tema-shell` and Niri). Booleans use KDL v2 `#true` / `#false`. Comments use `//` or `/* ... */`. Scalar values are positional arguments on child nodes (e.g. `outer-gap 10`), and repeatable named entities use positional identifiers (e.g. `output "DP-1" { ... }`, `timeout 180 { ... }`, `seat "seat1" { ... }`).

### Top-Level Sections (all optional)

```kdl
general {
    cursor-theme "default"
    cursor-size 24
    outer-gap 10
    inner-gap 10
    renderer "amdgpu"               // "opengl" | "auto" | "vulkan" | "amdgpu"
    import-environment #true
    allow-tearing #true
    send-content-type #true
    fullscreen-hides-top-layer #true
    vrr "auto"                      // "off" | "on" | "auto"
    exec-once "quickshell"          // repeatable; >=1 string arg per node
}

xwayland {
    enabled #true
    scaling-mode "default"          // "default" | "downscaled"
}

session-management {
    enabled #true
}

color-management {
    enabled #true
}

night-light {
    enabled #true
    temperature 4050                // 1000..=10000
    night-brightness 1.0            // 0.1..=1.0
}

tiling {
    drag {
        threshold 0
        precise-mouse-move #false
        split-ratio 1.0
        preview-scale 0.85
    }
}

decorations {
    rounding 10
    rounding-power 2.0
    resize-grab-extent 10
    border {
        size 2
        active-start-color "#5078c8ff"
        active-end-color "#6b9df6ff"
        inactive-start-color "#333844ff"
        inactive-end-color "#434854ff"
        gradient-angle-degrees 0
    }
    shadow {
        radius 0
        offset-x 0
        offset-y 8
        color "#00000090"
        power 2.0
    }
}

effects {
    blur {
        enabled #true
        radius 12
        passes 2
    }
    opacity {
        active-alpha 255
        inactive-alpha 230
        inactive-dim 24
    }
}

animations {
    bezier "easeOutQuint" 0.23 1.0 0.32 1.0
    global enabled=#true speed=1.0 bezier="default"
    windows enabled=#true speed=1.5 bezier="easeOutQuint" style="popin 87%"
    windows-in enabled=#true speed=4.1 bezier="easeOutQuint" style="popin 87%"
    windows-out enabled=#true speed=1.49 bezier="linear" style="popin 87%"
    windows-move enabled=#true speed=4.0 bezier="easeOutQuint"
    fade enabled=#true speed=3.03 bezier="quick"
    fade-in enabled=#true speed=1.73 bezier="almostLinear"
    fade-out enabled=#true speed=1.46 bezier="almostLinear"
    workspaces enabled=#true speed=1.94 bezier="almostLinear" style="fade"
    workspaces-in enabled=#true speed=1.21 bezier="almostLinear" style="fade"
    workspaces-out enabled=#true speed=1.94 bezier="almostLinear" style="fade"
}

// Repeatable per-output block (duplicate connector names rejected)
output "DP-1" {
    scale 1.5                       // "auto" or positive number
    tearing #true
    vrr "auto"                      // "off" | "on" | "auto"
    color {
        tf "gamma22"                // "gamma22" | "srgb"
        primaries "srgb"            // "srgb" | "edid"
        mode "sdr"                  // "sdr" | "hdr"
        sdr-white 203.0
        bitdepth 10                 // 8 | 10
        min-luminance 0.0
        max-luminance 1000.0
        max-fall 400.0
    }
}

binds {
    "Super+Return" { spawn "alacritty"; }
    "Super+Shift+C" { reload-config; }
    "Super+1" { workspace-index 1; }
    "Super+Shift+1" { move-to-workspace 1; }
    "Super+N" { toggle-night-light; }
    "Super+D" { dim 0.3; }          // brightness arg optional (defaults to 0.3)
    "Super+U" { undim; }
    "Super+Q" { close; }
}

mouse-binds {
    "Super+mouse:left" { move-window; }
    "Super+mouse:right" { resize-window; }
}

gestures {
    "swipe:3:left" { workspace-next; }
    "swipe:3:right" { workspace-previous; }
}

idle {
    before-sleep { spawn "swaylock -f"; }
    after-sleep { power-on-outputs; }
    on-lock { dim 0.3; }
    on-unlock { undim; }
    timeout 180 {
        on-timeout { dim 0.3; }
        on-resume { undim; }
    }
    timeout 300 ignore-inhibitors=#false {   // ignore-inhibitors is a property on timeout
        on-timeout { power-off-outputs; }
        on-resume { power-on-outputs; }
    }
}

input {
    touchpad {
        tap #true                   // default: #true
        tap-button-map "lrm"        // "lrm" | "lmr"
        tap-and-drag #true
        drag-lock #false
        natural-scroll #true
        dwt #true
        dwtp #true
        click-method "clickfinger"  // "button-areas" | "clickfinger"
        scroll-method "two-finger"  // "no-scroll" | "two-finger" | "edge" | "on-button-down"
        accel-speed 0.0             // -1.0..=1.0
        accel-profile "adaptive"    // "adaptive" | "flat"
        left-handed #false
        middle-emulation #false
    }
    mouse {
        natural-scroll #false
        accel-speed 0.0
        accel-profile "flat"
        left-handed #false
        middle-emulation #false
        scroll-method "no-scroll"
        scroll-button 274
        scroll-button-lock #false
    }
    device name="Logitech G Pro" {  // match properties: name=, sysname=, id-path=
        accel-speed -0.4
    }
}

// Repeatable seat block (replaces [[seat]])
seat "seat1" {
    device name="Logitech USB Receiver" sysname="event7" id-path="pci-0000:00:14.0-usb-0:2"
}
```

### Action Block Grammar (shared by `binds`, `gestures`, and `idle`)
Every action block `{ <action-node>; }` contains exactly one child node matching one of the 18 `CompositorAction` variants:
- Unit actions (0 args, 0 properties): `quit`, `reload-config`, `workspace-next`, `workspace-previous`, `close`, `focus-next`, `focus-previous`, `toggle-floating`, `toggle-fullscreen`, `toggle-shortcuts-inhibit`, `power-off-outputs`, `power-on-outputs`, `toggle-night-light`, `undim`.
- Parameterized actions:
  - `spawn "<command>"` (1 required string positional arg)
  - `workspace-index <u32>` (1 required integer positional arg, `>= 1`)
  - `move-to-workspace <u32>` (1 required integer positional arg, `>= 1`)
  - `dim [<f32>]` (0 or 1 optional float/int positional arg; omitted defaults to `0.3`)

### Animation Node Grammar
- `bezier "<name>" <x1> <y1> <x2> <y2>` (1 string + 4 numeric args).
- Each of the 11 animation nodes (`global`, `windows`, `windows-in`, `windows-out`, `windows-move`, `fade`, `fade-in`, `fade-out`, `workspaces`, `workspaces-in`, `workspaces-out`) accepts properties (`enabled=`, `speed=`, `bezier=`, `style=`) and/or a child block with those same keys (`enabled #true`, `speed 1.5`, `bezier "easeOutQuint"`, `style "popin 87%"`), rejecting duplicate specifications of the same field.

---

## Decisions & Trade-offs

| Decision | Choice | Alternative Rejected & Why |
|---|---|---|
| **KDL library** | `kdl = "6.7.1"` (KDL v2, `#true`/`#false`) with direct `KdlDocument` / `KdlNode` parsing | `knuffel` (KDL v1 only, incompatible with `tema-shell`'s KDL v2) or `serde` KDL bridge (cannot express idiomatic KDL positional args + child blocks cleanly). |
| **Intermediate AST** | Parse KDL into existing `ConfigFile` / `AnimationsConfigFile` (widened to `pub(crate)`), keeping `RuntimeConfig::compile` unchanged | Rewriting validation directly inside the KDL parser: duplicates ~1,000 LOC of carefully tested validation/sanitization logic and risks behavioral drift. |
| **Per-output syntax** | Repeatable `output "<name>" { scale ...; vrr ...; tearing ...; color { ... } }` (duplicate names rejected) | Mirroring TOML's split `output { scales { ... } vrr { ... } }`: splits one monitor's settings across 4 places and loses KDL's main readability advantage. |
| **Enum & node spelling** | Strict `kebab-case` everywhere (node names and pointer enum values `"button-areas"`, `"two-finger"`, `"no-scroll"`, `"on-button-down"`) | Mixed `snake_case`/`camelCase`: inconsistent with `tema-shell` and standard KDL conventions. |
| **User's live config** | Add `config.kdl.example` and leave `config.toml.example` untouched until user switches their symlink | Overwriting `config.toml.example`: would disturb the user's uncommitted local edits and live symlink. |

---

## Open Questions

None unless you want any tweaks to the KDL syntax above (e.g., `bindings` vs `binds`, or `camelCase` animation names like `windowsIn` vs `windows-in`).

---

## Milestones

Each milestone is sized for one cohesive 3–5 phase plan with fast, clean cold reviews (1–2 rounds). Milestones run in order (M1 → M2 → M3).

### Milestone 1 — Greenfield `src/kdl_config.rs` Parser & Unit Tests
- **Delivers:** `kdl = "6.7.1"` added to `Cargo.toml`; intermediate `*File` structs/fields in `src/config.rs` and `src/animation_config.rs` widened to `pub(crate)`; complete, strict KDL v2 parser in `src/kdl_config.rs` covering all 16 `ConfigFile` sections, all 18 actions, `AnimationsConfigFile`, and thorough unit tests verifying every section, default, numeric coercion, duplicate rejection, and error path.
- **Depends on:** Nothing.
- **Leaves out:** Switching `RuntimeConfig` from TOML to KDL, editing existing tests, or removing `toml`.

### Milestone 2 — Cutover `RuntimeConfig` to KDL & Migrate All Tests
- **Delivers:** `CONFIG_FILE_NAME = "config.kdl"`, `load_from_path`/`reload_from_path`/`parse_for_test` switched to `kdl_config::parse_config_file`; `config.kdl.example` added (and `example_config_*` tests switched to `config.kdl.example`); all 4 TOML-backed tests in `src/animation_config.rs`, all 33 call sites across the 7 non-`config.rs` test files (`drm.rs`, `idle_policy.rs`, `output_management.rs`, `output_power.rs`, `seat.rs`, `state.rs`, `wp_content_type_v1.rs`), and all 85 TOML tests in `src/config.rs` migrated to KDL; full test suite passing.
- **Depends on:** Milestone 1.
- **Leaves out:** Removing `toml` from `Cargo.toml` / removing unused `Deserialize` derives, and docs/live-config cleanup.

### Milestone 3 — Drop `toml` Dependency, Clean Up `serde` Derives & Docs
- **Delivers:** `toml` removed from `Cargo.toml` and `Cargo.lock` (dropping `toml`, `toml_datetime`, `toml_edit`); unused `Deserialize` derives and `#[serde(...)]` attributes removed from `*ConfigFile` structs in `src/config.rs` and `src/animation_config.rs`; `README.md` and `ARCHITECTURE.md` updated to KDL; user's `~/.config/tema/config.kdl` generated from their live settings (on user confirmation).
- **Depends on:** Milestone 2.
- **Leaves out:** New config options or runtime changes.
