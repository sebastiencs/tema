# Round 4: Hyprland protocols and KDE server-decoration (index and shared Phase 0)

## Goal

| Work | Interfaces (XML under `protocols/`) | Version | Plan | Track |
|---|---|---|---|---|
| toplevel-mapping | `hyprland_toplevel_mapping_manager_v1`, `hyprland_toplevel_window_mapping_handle_v1` (`hyprland-protocols/protocols/hyprland-toplevel-mapping-v1.xml`) | 1 | `TOPLEVEL_MAPPING_PLAN.md` | A |
| toplevel-export | `hyprland_toplevel_export_manager_v1`, `hyprland_toplevel_export_frame_v1` (`hyprland-protocols/protocols/hyprland-toplevel-export-v1.xml`) | 2 | `TOPLEVEL_EXPORT_PLAN.md` | A |
| lock-notify | `hyprland_lock_notifier_v1`, `hyprland_lock_notification_v1` (`hyprland-protocols/protocols/hyprland-lock-notify-v1.xml`) | 1 | `LOCK_NOTIFY_PLAN.md` | B |
| focus-grab | `hyprland_focus_grab_manager_v1`, `hyprland_focus_grab_v1` (`hyprland-protocols/protocols/hyprland-focus-grab-v1.xml`) | 1 | `FOCUS_GRAB_PLAN.md` | B |
| global-shortcuts | `hyprland_global_shortcuts_manager_v1`, `hyprland_global_shortcut_v1` (`hyprland-protocols/protocols/hyprland-global-shortcuts-v1.xml`) | 1 | `GLOBAL_SHORTCUTS_PLAN.md` | B |
| KDE server-decoration | `org_kde_kwin_server_decoration_manager`, `org_kde_kwin_server_decoration` (`wlr-protocols/unstable/server-decoration.xml`) | 1 | `SERVER_DECORATION_PLAN.md` | C |
| hyprland-surface | `hyprland_surface_manager_v1`, `hyprland_surface_v1` (`hyprland-protocols/protocols/hyprland-surface-v1.xml`) | 2 | `HYPRLAND_SURFACE_PLAN.md` | C |

Out of scope this round (decided with the user): `hyprland-input-capture-v1`
(later; needs an EIS server), `wlr-export-dmabuf-unstable-v1`, `drm.xml`
(`wl_drm`). Already implemented before this round: `hyprland-ctm-control-v1`
and every other XML under `wlr-protocols/unstable/`.

## Decisions taken with the user (do not revisit)

- Scope: the seven protocols above, at the versions in the table.
- Sandboxed (security-context) clients: follow Hyprland's whitelist
  (`CProtocolManager::isGlobalPrivileged`). **Visible** to sandboxed clients:
  `org_kde_kwin_server_decoration_manager`, `hyprland_surface_manager_v1`.
  **Hidden**: the other five managers. Hidden is tema's default (fail closed,
  `src/security_context.rs` `SANDBOX_ALLOWED_INTERFACES`), so only the two
  visible ones are added to that list (by their own plans), and each hidden
  one gets an assertion in the existing hidden-globals test.
- Seats: `hyprland_focus_grab_v1` acts on **seat0 only** (the protocol carries
  no seat; same precedent as Xwayland following seat0). Other seats are not
  affected by a grab.
- Global shortcuts fire **only from a config keybinding** (Hyprland's model:
  `bind = …, global, appid:id`). No IPC command triggers them. A binding fires
  from whichever seat's keyboard pressed it.
- Decided after the plan reviews:
  - A second registration of a taken `(app_id, id)` is not a protocol error
    (Hyprland effectively never rejects one): the duplicate object stays
    inert, the first owner keeps the shortcut, a warning is logged.
  - A read-only IPC/`temactl` command lists registered global shortcuts. It
    cannot trigger them.
  - hyprland-toplevel-export frames match Hyprland and the spec: no
    server-side decorations, rounding or blur, buffer = window geometry at
    the output scale, popups and subsurfaces clipped to that box.
  - KDE server-decoration always answers `Server` (default mode and every
    `request_mode`) and a window with a KDE object is server-side, GTK3
    header-bar apps included.
  - hyprland-surface `visible_region` clips client blur only; the surface
    texture itself is not scissored (the XML makes that optional).
  - focus-grab follows Hyprland's observable behaviour in the edge cases
    (pointer outside the whitelist, press outside, pointer constraints,
    commit while locked, empty whitelist).
  - The session-lock replacement bug is fixed first, on `wip`, by
    `SESSION_LOCK_REPLACEMENT_FIX_PLAN.md`, first plan of track B.

## Cross-plan contracts

- **Window address.** Hyprland identifies a window by a 64-bit "address".
  In tema it is `WindowId::as_u64()` (`src/window.rs`), the same number IPC
  already reports as a window's `id` (`src/ipc/proto.rs`).
  - `hyprland_toplevel_window_mapping_handle_v1.window_address` sends it as
    `address_hi = (id >> 32) as u32`, `address = id as u32`.
  - `hyprland_toplevel_export_manager_v1.capture_toplevel(handle: uint)`
    resolves `handle` to the live window whose `WindowId::as_u64() as u32 == handle`
    (Hyprland compares the low 32 bits of the window pointer the same way).
  - `TOPLEVEL_MAPPING_PLAN.md` (lands first in track A) adds, in its Phase 1,
    to `impl WindowId` in `src/window.rs`, exactly:
    ```rust
    /// Hyprland's 64-bit window "address" (hyprland-toplevel-mapping,
    /// hyprland-toplevel-export). Same number IPC reports as `id`.
    pub(crate) const fn hyprland_address(self) -> u64 {
        self.as_u64()
    }

    /// The 32-bit `handle` of `hyprland_toplevel_export_manager_v1.capture_toplevel`:
    /// the low 32 bits of [`Self::hyprland_address`].
    pub(crate) const fn hyprland_handle32(self) -> u32 {
        self.as_u64() as u32
    }
    ```
    `TOPLEVEL_EXPORT_PLAN.md` uses `hyprland_handle32()` and owns the lookup
    from a `u32` handle to a live window (only it needs that direction).
- **ARCHITECTURE.md sections.** Each plan adds one section, inserted right
  before `## 6.`: 5.11 toplevel mapping, 5.12 toplevel export (track A),
  5.13 lock notify, 5.14 focus grab, 5.15 global shortcuts (track B),
  5.16 KDE server decoration, 5.17 hyprland surface (track C).
- **Where each plan registers its global.** Phase 0 leaves three marker
  comments at the end of the list in `Globals::initialize` (`src/globals.rs`):
  `// Round 4, track A: …`, `// Round 4, track B: …`, `// Round 4, track C: …`.
  A plan inserts its `…Global::new,` line(s) on the line(s) directly above the
  NEXT track's marker (track C: directly above the list's closing `] {`), so
  each track writes only between its own marker and the next one.
- **Stubs.** Phase 0 adds `fake_obj!` stubs grouped by track under a
  `// Round 4, track X (…)` comment in `src/wayland_objects/mod.rs`. Each plan
  deletes exactly its own two stub lines (never the comment) when it adds the
  real modules, and adds its `pub mod` lines in the alphabetical module list
  at the top of that file.

## Order and parallelism

Three independent **tracks**, run **at the same time in three git worktrees**.
Inside a track, plans run **one at a time, in the order listed**.

**Phase 0 below runs first, once, on `wip`.** All three worktrees branch from
the commit it creates. The pre-existing session-lock bug fix
(`SESSION_LOCK_REPLACEMENT_FIX_PLAN.md`) is the first plan of track B, because
only `LOCK_NOTIFY_PLAN.md`'s tests depend on it.

### Track A: capture (worktree `../tema-wt-r4-capture`, branch `plan/r4-capture`)
1. `TOPLEVEL_MAPPING_PLAN.md`: small. Defines the window-address helper.
2. `TOPLEVEL_EXPORT_PLAN.md`: large. Toplevel capture on top of the existing
   capture core (`src/capture.rs`, `src/capture_dmabuf.rs`), SHM and DMA-BUF.

### Track B: input and session (worktree `../tema-wt-r4-input`, branch `plan/r4-input`)
0. `SESSION_LOCK_REPLACEMENT_FIX_PLAN.md`: tiny. A cancelled replacement lock
   returns to `Abandoned` (still covered) instead of `Unlocked`.
3. `LOCK_NOTIFY_PLAN.md`: small. Hooks the session-lock state.
4. `FOCUS_GRAB_PLAN.md`: medium. seat0 keyboard/pointer focus.
5. `GLOBAL_SHORTCUTS_PLAN.md`: medium. Config bind action + key dispatch.

### Track C: surface and decoration (worktree `../tema-wt-r4-surface`, branch `plan/r4-surface`)
6. `SERVER_DECORATION_PLAN.md`: small/medium. Shares tema's decoration policy
   with xdg-decoration.
7. `HYPRLAND_SURFACE_PLAN.md`: medium. Per-surface opacity and visible region
   in the renderer.

Why these tracks: A touches capture and rendering-to-buffer, B touches the
seat/keyboard/session code, C touches surface state, decoration policy and
the scene. Shared files are only the registration points above, which are
arranged so the merges are mechanical.

### Merging the tracks

After all three tracks are finished, merge them into `wip` in the order A, B, C
(`git merge --no-ff plan/r4-capture`, then `plan/r4-input`, then `plan/r4-surface`).
Expected conflicts, all mechanical:
- `ARCHITECTURE.md`: keep every new section, in numeric order 5.11 … 5.17,
  all before `## 6.`;
- `src/wayland_objects/mod.rs` `pub mod` list: keep every line, alphabetical;
- `src/globals.rs` if git still sees the marker-separated insertions as
  adjacent: keep every line, each under its track's marker;
- `config.toml.example` / `src/config.rs` if two plans added config: keep both.
After each merge: `cargo fmt -- --check`, `cargo build` (no warnings),
`cargo test`.

## Rules for the implementer (all plans)

- Read `R3_EXECUTOR_RULES.md` first; it applies to this round unchanged,
  except that the plans to read are this file and the plan named in your task.
- Every design choice is made in the plans. If a plan is wrong against the
  code (a function moved, a type differs, the described code is not near the
  hinted line), **stop and report** instead of improvising. Line numbers are
  hints; search for the quoted anchor.
- Inside a plan, do the phases **in order**. Keep the tree green after each
  one: `cargo fmt`, `cargo build` with no new warnings, then `cargo test`.
  Commit as soon as a phase's "Done when" holds, with the exact message from
  its **Commit** block (`git commit -F <file>`; no attribution lines). Stage
  only the files the phase lists, by name, never `git add -A`. Never
  `--no-verify`.
- Protocol errors use the spec's enum codes through
  `client.protocol_violation_disconnect(dispatcher, object_id, code as u32, msg)`
  (`src/clients.rs`). Never `-1`, never `IMPLEMENTATION` unless a plan says so.
- Known failing tests that are not caused by you: the 10
  `x11::gen::xml::tests` (no `/usr/share/xcb`) and the flakes listed in
  `R3_EXECUTOR_RULES.md`.

---

## Phase 0: codegen for the seven XMLs

**Goal:** the generated types exist and everything compiles with stubs. No
behaviour changes and no global is advertised. (This phase was dry-run on
`wip` at `9796077`: it builds with no warnings and `cargo test` shows only the
10 known `x11::gen::xml::tests` failures.)

1. `src/protocol.rs`, function `gen()`, the `paths` list:
   1. Uncomment exactly these six lines (remove the leading `// `), keeping
      their position:
      - `"hyprland-protocols/protocols/hyprland-global-shortcuts-v1.xml",`
      - `"hyprland-protocols/protocols/hyprland-lock-notify-v1.xml",`
      - `"hyprland-protocols/protocols/hyprland-toplevel-export-v1.xml",`
      - `"hyprland-protocols/protocols/hyprland-focus-grab-v1.xml",`
      - `"hyprland-protocols/protocols/hyprland-surface-v1.xml",`
      - `"hyprland-protocols/protocols/hyprland-toplevel-mapping-v1.xml",`
      Leave `// "hyprland-protocols/protocols/hyprland-input-capture-v1.xml",`
      commented.
   2. Directly after the line
      `"wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml",`
      insert the line (same 8-space indentation):
      `"wlr-protocols/unstable/server-decoration.xml",`
   `git diff src/protocol.rs` must show exactly 7 added and 6 removed lines.
2. Regenerate and format:
   ```
   cargo test regenerate_protocol_generated -- --ignored
   rustfmt --edition 2021 src/protocol_generated.rs
   ```
   The paths in `gen()` are relative to `protocols/`, so no path rewriting is
   needed. After rustfmt, `git diff --stat src/protocol_generated.rs` shows
   about 1245 insertions and **0 deletions**. If it shows thousands of
   deletions, rustfmt did not run on it: run it again. If it still shows
   deletions, stop and report.
3. `src/wayland_objects/mod.rs`, inside the `fake_obj! { … }` block, directly
   after the line `    { zwp_tablet_seat_v2, ZwpTabletSeatV2 },` insert:
   ```rust
       // Round 4, track A (TOPLEVEL_MAPPING_PLAN.md, TOPLEVEL_EXPORT_PLAN.md)
       { hyprland_toplevel_mapping_manager_v1, HyprlandToplevelMappingManagerV1 },
       { hyprland_toplevel_window_mapping_handle_v1, HyprlandToplevelWindowMappingHandleV1 },
       { hyprland_toplevel_export_manager_v1, HyprlandToplevelExportManagerV1 },
       { hyprland_toplevel_export_frame_v1, HyprlandToplevelExportFrameV1 },
       // Round 4, track B (LOCK_NOTIFY_PLAN.md, FOCUS_GRAB_PLAN.md, GLOBAL_SHORTCUTS_PLAN.md)
       { hyprland_lock_notifier_v1, HyprlandLockNotifierV1 },
       { hyprland_lock_notification_v1, HyprlandLockNotificationV1 },
       { hyprland_focus_grab_manager_v1, HyprlandFocusGrabManagerV1 },
       { hyprland_focus_grab_v1, HyprlandFocusGrabV1 },
       { hyprland_global_shortcuts_manager_v1, HyprlandGlobalShortcutsManagerV1 },
       { hyprland_global_shortcut_v1, HyprlandGlobalShortcutV1 },
       // Round 4, track C (SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md)
       { org_kde_kwin_server_decoration_manager, OrgKdeKwinServerDecorationManager },
       { org_kde_kwin_server_decoration, OrgKdeKwinServerDecoration },
       { hyprland_surface_manager_v1, HyprlandSurfaceManagerV1 },
       { hyprland_surface_v1, HyprlandSurfaceV1 },
   ```
4. `src/globals.rs`, `Globals::initialize`, directly after the line
   `            ExtTransientSeatManagerV1Global::new,` insert (12-space indentation):
   ```rust
               // Round 4, track A: TOPLEVEL_MAPPING_PLAN.md, TOPLEVEL_EXPORT_PLAN.md
               // Round 4, track B: LOCK_NOTIFY_PLAN.md, FOCUS_GRAB_PLAN.md, GLOBAL_SHORTCUTS_PLAN.md
               // Round 4, track C: SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md
   ```
5. If the build reports `cannot find type … in module wayland_objects::…`
   for a type the stubs do not cover, stop and report.

**Done when:** `cargo fmt -- --check` passes, `cargo build` has no warnings,
`cargo test` shows only the known failures, and `git status --short | grep -v '^??'`
lists exactly `src/globals.rs`, `src/protocol.rs`, `src/protocol_generated.rs`,
`src/wayland_objects/mod.rs`.

**Commit** (stage exactly those four files by name; use this message exactly):
```
Generate Hyprland round 4 protocols and KDE server-decoration

Uncomment six hyprland-protocols XMLs in gen() and add
server-decoration.xml, regenerate protocol_generated.rs and format it
with rustfmt. Add fake_obj! stubs for their fourteen interfaces and
per-track markers in Globals::initialize. No global is advertised yet,
so behavior is unchanged.
```

After this commit, create the three worktrees from it:
```
git worktree add ../tema-wt-r4-capture -b plan/r4-capture
git worktree add ../tema-wt-r4-input -b plan/r4-input
git worktree add ../tema-wt-r4-surface -b plan/r4-surface
```
