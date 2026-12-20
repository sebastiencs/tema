# `xdg-foreign-unstable-v1` + `v2` — implementation plan

## Goal

Implement both versions of xdg-foreign, as version-1 globals:

| XML | Interfaces |
|---|---|
| `/usr/share/wayland-protocols/unstable/xdg-foreign/xdg-foreign-unstable-v1.xml` | `zxdg_exporter_v1`, `zxdg_importer_v1`, `zxdg_exported_v1`, `zxdg_imported_v1` |
| `/usr/share/wayland-protocols/unstable/xdg-foreign/xdg-foreign-unstable-v2.xml` | `zxdg_exporter_v2`, `zxdg_importer_v2`, `zxdg_exported_v2`, `zxdg_imported_v2` |

(Inside the toolbox the XMLs are under `/run/host/usr/share/…`.)

Main use: an app (often a Flatpak) exports its window and passes the handle over
D-Bus to a portal (`xdg-desktop-portal-gtk` = GTK3 = **v1**,
`xdg-desktop-portal-gnome` = GTK4 = **v2**). The portal imports the handle and
calls `set_parent_of(its_dialog)`. The dialog then has exactly the parent a
dialog gets from `xdg_toplevel.set_parent`: taskbars see the parent, and IPC
`modal` and the xdg-dialog rule use it. The xdg-dialog rule (float, then center
over the parent) applies only when the dialog also has an `xdg_dialog_v1` and the
link exists at its **first initial commit** — true for GTK4 portals (they create
`xdg_dialog_v1` and call `set_parent_of` before the first commit), not for the
GTK3 portal (no `xdg_dialog_v1`), whose dialog tiles like any parented toplevel
without one. A `set_parent_of` after the first initial commit never floats a window.
GTK3 apps export with v1 and GTK4 portals import with v2 (and the reverse), so
**both versions share one handle registry**.

What tema does:
1. Phase 1 — the shared registry (`State::xdg_foreign`), handle generation,
   cross-client parent links on `XdgToplevel`, lifetime rules, the
   `destroyed` event delivery. No global yet.
2. Phase 2 — v2 objects and globals; sandbox: exporter and importer both visible.
3. Phase 3 — v1 objects and globals; ARCHITECTURE.md.

**Prerequisite:** Phase 0 of `PROTOCOLS_ROUND2_PLAN.md` is done (generated types,
and the eight `fake_obj!` stubs `{ zxdg_exporter_v1, ZxdgExporterV1 }` …
`{ zxdg_imported_v2, ZxdgImportedV2 }` exist in `src/wayland_objects/mod.rs`).
This plan runs after `VIRTUAL_POINTER_PLAN.md`; those plans also touch
`src/globals.rs`, `src/security_context.rs`, `mod.rs`, and ARCHITECTURE.md, so
search for the named anchors, never trust line numbers.

Do the phases **in order**, one commit each. After each: `cargo build` with no
new warnings, `cargo test` green (known toolbox failures listed in
`PROTOCOLS_ROUND2_PLAN.md`). Every design choice is made below; `DEFAULT:` marks
a judgement call that the user may revisit later — implement it as written. If
the code differs from this plan (a symbol is gone, a signature differs), **stop
and report**. Line numbers are hints taken at `69d73c8`.

Reference implementations (behavior only):
- wlroots `~/github/wlroots/types/wlr_xdg_foreign_registry.c`, `wlr_xdg_foreign_v1.c`,
  `wlr_xdg_foreign_v2.c`: one registry shared by v1 and v2; handle = 128 random
  bits as 32 hex chars (`util/token.c`); the child's own `xdg_toplevel.set_parent`
  cancels the import's link (`handle_child_xdg_toplevel_set_parent`); import
  destroy unsets the parent; export lives until the toplevel is destroyed; v1
  errors use code `-1`; `set_parent_of` while the exported toplevel is unmapped
  sets a null parent.
- mutter `~/github/mutter/src/wayland/meta-wayland-xdg-foreign.c` and
  `meta-wayland-legacy-xdg-foreign.c`: one registry for both versions; handle =
  32 printable-ASCII chars from `GRand` (not a CSPRNG); the export is destroyed
  when the exported surface **unmaps**; the child's unmap drops the link
  (`imported_parent_of_unmapped`); errors on the v1 objects use
  `WL_DISPLAY_ERROR_INVALID_OBJECT`; parent = `meta_window_set_transient_for`
  (one field, last writer wins).
- Hyprland `~/github/Hyprland/src/protocols/XDGForeignV2.cpp`: v2 only; handle =
  random UUID (36 chars); export lives until the toplevel is destroyed; an
  invalidated import ignores `set_parent_of` before validating the surface;
  `setNewParent` = last writer wins. Its security-context allow-list
  (`ProtocolManager.cpp` `isGlobalPrivileged`) allows **both** exporter and importer.
- sway `sway/server.c:422-425`: v1 + v2 on one registry; its security-context
  filter is a deny-list (`is_privileged`) without xdg-foreign, so both are visible.
- jay (`~/github/jay/src/ifs`): **no xdg-foreign implementation** (nothing to compare).

---

## Generated names (from Phase 0; verify in `src/protocol_generated.rs`)

Modules `protocol_generated::{zxdg_exporter_v1, zxdg_importer_v1, zxdg_exported_v1,
zxdg_imported_v1, zxdg_exporter_v2, zxdg_importer_v2, zxdg_exported_v2, zxdg_imported_v2}`.
Ids `ZxdgExporterV1Id`, `ZxdgImporterV1Id`, `ZxdgExportedV1Id`, `ZxdgImportedV1Id`,
and the same with `V2`. Every interface: `INTERFACE_VERSION == 1`.

| Interface | Requests (opcode) | Events (opcode) | Error enum |
|---|---|---|---|
| `zxdg_exporter_v1` | `Destroy` (0), `Export { id: ZxdgExportedV1Id, surface: WlSurfaceId }` (1) | – | none |
| `zxdg_importer_v1` | `Destroy` (0), `Import { id: ZxdgImportedV1Id, handle: String }` (1) | – | none |
| `zxdg_exported_v1` | `Destroy` (0) | `Handle { handle: String }` (0) | none |
| `zxdg_imported_v1` | `Destroy` (0), `SetParentOf { surface: WlSurfaceId }` (1) | `Destroyed` (0) | none |
| `zxdg_exporter_v2` | `Destroy` (0), `ExportToplevel { id: ZxdgExportedV2Id, surface: WlSurfaceId }` (1) | – | `Error::InvalidSurface = 0` |
| `zxdg_importer_v2` | `Destroy` (0), `ImportToplevel { id: ZxdgImportedV2Id, handle: String }` (1) | – | none |
| `zxdg_exported_v2` | `Destroy` (0) | `Handle { handle: String }` (0) | none |
| `zxdg_imported_v2` | `Destroy` (0), `SetParentOf { surface: WlSurfaceId }` (1) | `Destroyed` (0) | `Error::InvalidSurface = 0` |

Generated code names the objects `crate::wayland_objects::<interface>::<Type>`
(e.g. `crate::wayland_objects::zxdg_exported_v2::ZxdgExportedV2`). If any name
differs or is missing, stop and report.

---

## Decisions (settled)

**Handles**
- A handle is 128 bits from `OsRng`, as 32 lowercase hex digits — the same
  shape as wlroots and as tema's activation tokens. Reuse
  `ActivationTokenStore::random_hex_token` (`src/state.rs:884`), made `pub(crate)`.
  Regenerate on the (astronomically unlikely) collision with a live handle.
- Handles are capabilities: never log them (not even at debug).
- One registry for v1 and v2 (`XdgForeignRegistry`, field `State::xdg_foreign`):
  a v1 import may name a v2 export and the reverse (wlroots, mutter).
- A surface may be exported many times; each export has its own handle. A
  handle may be imported many times.

**Export**
- The surface must be the root of a live **xdg toplevel** (`window_for_root` →
  role object downcasts to `XdgToplevel`). Anything else (no role, popup,
  layer surface, subsurface, X11 window, toplevel already destroyed) is:
  v2 → `zxdg_exporter_v2::Error::InvalidSurface` on the exporter;
  v1 → `DEFAULT:` `wl_display::Error::InvalidObject` (code 0) on the
  `zxdg_exporter_v1` object (v1 has no error enum; mutter does this; wlroots'
  `-1` is forbidden by the implementer rules). v1's XML says "xdg_surface",
  but every implementation requires a toplevel; so do we.
- Mapped state does not matter (an unmapped toplevel may be exported).
- `handle` is sent immediately after the object is created.
- The export ends when (a) the client destroys the `zxdg_exported`, (b) the
  exported `xdg_toplevel` is destroyed (`xdg_toplevel.destroy`), or (c) the
  exporting client disconnects. Each ending invalidates every import of that
  handle (see Lifetime).
- `DEFAULT:` the exported toplevel **unmapping** does not end the export and does
  not drop links (wlroots, Hyprland; mutter differs). Reason: tema keeps a
  same-client parent link when the parent unmaps, and the cross-client link must
  behave the same. The xdg-shell "unmapped parent → grandparent" rule is not
  implemented for either.

**Import**
- `import(_toplevel)` always creates the object. A handle that names no live
  export makes an **inert** import, and `destroyed` is sent to it (spec: "if the
  handle used for importing was invalid").
- Requests on an inert import: `set_parent_of` resolves the surface id (an unknown
  id disconnects, as for every object argument) and then does nothing — no
  validation, no error (Hyprland). `destroy` works.

**`set_parent_of(surface)`**
- `surface` must be the root of a live xdg toplevel of the importing client
  (object ids are per client, so it is always the importer's own surface).
  Otherwise: v2 → `zxdg_imported_v2::Error::InvalidSurface` on the imported object;
  v1 → `DEFAULT:` `wl_display::Error::InvalidObject` on the `zxdg_imported_v1` object.
- It writes the **same fields** as `xdg_toplevel.set_parent`:
  `XdgToplevel::parent = Some(exported toplevel)`, `parent_window = Some(its window)`,
  plus a new marker `foreign_parent = Some(this import)`. A `Resolved<XdgToplevelId>`
  carries its own client id, so a parent from another client fits the existing
  field.
- **Last request wins**, in both directions (wlroots, mutter, Hyprland):
  the child's own `xdg_toplevel.set_parent` (null or not) replaces the import's
  link and clears `foreign_parent`, so a later import destroy leaves the child's
  own parent alone; a later `set_parent_of` replaces the child's own parent. (GTK
  calls `set_parent(NULL)` then `set_parent_of` at toplevel creation; this order
  works.) A second `set_parent_of` from another import replaces the first.
- A link that would create a cycle (the child is the exported toplevel or one of
  its ancestors) is **ignored** with a `log::debug!`, no error: the importer
  cannot see the exporter's tree, so disconnecting it would punish the wrong
  client. (wlroots raises `xdg_toplevel.invalid_parent` on the exporter's toplevel;
  Hyprland on the child.)
- `DEFAULT:` the exported toplevel need not be mapped (Hyprland; tema's own
  `set_parent` also accepts an unmapped parent). wlroots sets a null parent instead.
- `validate_parent` (`xdg_surface.rs:2179`) compares wire ids only; across clients
  wire ids collide. It now compares `client_id` too. Same-client behavior is
  unchanged.

**Lifetime**
- `zxdg_imported.destroy`: the links this import still owns (child's
  `foreign_parent == this import`) are removed: `parent = None`,
  `parent_window = None`, `foreign_parent = None`; foreign-toplevel parent and IPC
  are updated. No event.
- Export ends (destroy, toplevel destroy, exporter disconnect): every live import
  of the handle becomes inert, its owned links are removed as above, and
  `destroyed` is queued to the importing client through
  `ClientAction::XdgImportedDestroyed` (events to another client must go through
  its model). The importer's later `set_parent_of` does nothing.
- `destroyed` is sent at most once per import, and only if the import object still
  exists and is still inert when the action runs.
- The child unmaps: nothing new. `reset_on_unmap` already clears `parent` and keeps
  `parent_window` for every parent; `foreign_parent` is kept too, so a later import
  destroy or export end still clears `parent_window`. Same as a same-client parent,
  and as wlroots and Hyprland (mutter drops the link). Adding an unmap rule would
  also race with the commit queue, since `reset_on_unmap` runs at apply time.
- The importing client disconnects: its imports are dropped from the registry
  silently (its toplevels are going away). The exporting client disconnects: its
  `zxdg_exported` objects end their exports (case (c) above).
- Destroying an exporter or importer manager does not affect objects made from it.

**Limits** (decision)
- At most `MAX_EXPORTS_PER_CLIENT = 1024` live exports (registry entries) and
  `MAX_IMPORTS_PER_CLIENT = 1024` import objects (live or inert) per client, both
  versions together. A request that would exceed one disconnects the client with
  `wl_display::Error::NoMemory` on the exporter / importer, like the commit-queue
  cap (`src/wayland_objects/wl_surface/commit_queue.rs:218-235`). The check runs
  before the new object is created.

**Effects of a cross-client parent** — identical to a same-client parent, because
both live in the same fields. Today that parent affects:
- zwlr foreign-toplevel `parent` event (`crate::capture::note_window_parent`,
  `capture::map_window`, `adopt_children_of`), so taskbars group the portal dialog
  under the app.
- xdg-dialog: a never-mapped toplevel with an `xdg_dialog_v1` and a parent floats
  at its first initial commit (`XdgToplevel::floats_as_dialog`, `xdg_surface.rs:1802`)
  and is centered over the parent on map (`xdg_dialog_v1::place_on_map`). GTK4
  portal file choosers use `xdg_dialog_v1` and link before the first commit, so
  they float and center over the app window. A dialog without `xdg_dialog_v1`
  (the GTK3 portal), or linked only after its first initial commit, does not
  float. The dialog is not moved to the parent's workspace (XDG_DIALOG_PLAN Q5).
- IPC `Window.modal` (`dialog_modal_parent`).
- Session restore (`has_parent` → `crate::session::apply_restore`).
- Not affected, for either kind: stacking (tema has no "stay above parent" for
  xdg children) and focus (`should_focus_new_toplevel_on_map` does not look at
  parents). No IPC field is added (`DEFAULT:` IPC has no parent field today).

**Sandbox** (`src/security_context.rs`, fails closed)
- `zxdg_exporter_v1` and `zxdg_exporter_v2`: **allowed**. A Flatpak app must
  export its window so the (host) portal can parent dialogs to it; this is the
  protocol's stated use case.
- `zxdg_importer_v1` and `zxdg_importer_v2`: **allowed** (user decision; same as
  Hyprland's allow-list and sway's deny-list). Import only lets a client parent
  its *own* windows, and only to a window whose 128-bit handle it was given.
  Accepted risk: with a leaked handle a sandboxed app can make its windows float
  and center over another app's window, appear as its child in taskbars, and
  report `modal` against it.

---

## What already exists (reuse, do not rebuild)

- Template global + objects: `src/wayland_objects/xdg_dialog_v1.rs` (global
  `:17-42`, manager `:44-95`, test fixture `:250-477`: `Opened`, `open_toplevel`,
  `destroy_request`, `dispatch`, `closed`, `set_parent`). Disconnect hook template:
  `zwp_idle_inhibitor_v1.rs:84` (`on_client_disconnect`).
- Re-export pattern in `src/wayland_objects/mod.rs`:
  `pub mod xdg_wm_dialog_v1 { pub use super::xdg_dialog_v1::XdgWmDialogV1; }`.
  `mod.rs` starts with `#![allow(unused)]` (inherited by its submodules).
- `XdgToplevel` (`src/wayland_objects/xdg_surface.rs`, module `xdg_toplevel`):
  struct `:1161-1212` (`client_id` `:1165`, `parent` `:1185`, `parent_window`
  `:1186`), `new` `:1235-1280`, `toplevel_id` `:1646`, `window` `:1650`, private
  `resolved()` `:1666`, `has_parent` `:1770`, `dialog_modal_parent` `:1793`,
  `parent_toplevel` `:1873`, `reset_on_unmap` `:2143`, `validate_parent` `:2179`,
  `impl Toplevel` `parent_window` `:2298`, `Destroy` arm `:2425-2495`,
  `SetParent` arm `:2496-2525`, `on_client_disconnect` `:2713-2725`.
- `Resolved::try_ref`/`try_ref_mut` → `IndexMap::try_ref_object(_mut)`
  (`src/indexmap.rs:427-435`) → `try_get(_mut)` (`:347-364`): `None` for a missing
  or removed slot, **panic** for a grabbed one.
- Per-client cap precedent: `src/wayland_objects/wl_surface/commit_queue.rs:218-235`
  (`wl_display::Error::NoMemory` via `protocol_violation_disconnect`).
- Windows: `state.window_for_root`, `state.window_role_object`, `state.toplevel(window)`
  (`src/window.rs:172-202`); `state.objects.try_ref_object::<XdgToplevel>(role)`.
- `crate::capture::note_window_parent(state, dispatcher, window, Option<WindowId>)`
  (`src/capture.rs:2348`), `crate::ipc::mark_dirty(state, dispatcher)` (`src/ipc/mod.rs:20`).
- Cross-client delivery pattern: `ClientAction::ShortcutsInhibitorState`
  (`src/clients.rs:1058`, handled `:4026`), queued with
  `dispatcher.dispatch_to(client_id, ClientAction::…)`.
- `Resolved` (`src/clients.rs:77`): `client_id()`, `object_id()`, `wayland_id()`,
  `exists`, `try_ref`, `rref`, `try_ref_mut`, `ref_mut`.
- Client helpers: `resolve_or_disconnect`, `resolve`, `insert_object` (returns
  `(Resolved<Id>, &mut O)`), `delete_id`, `protocol_violation_disconnect`,
  `contains_object`, `test_dispatcher`.
- Test dispatcher helpers (`src/runner.rs:318-443`): `test_has_queued_action`,
  `test_has_queued_action_for`, `test_matching_actions_for`,
  `test_take_actions_for`, `test_for_each_queued_action`. Sent bytes:
  `crate::io_uring::model::IoUringAction::Sendmsg { buffer, .. }` (see `sent` in
  `zwp_keyboard_shortcuts_inhibit_manager_v1.rs:204`). Strings on the wire:
  `u32` length including the NUL, then the bytes padded to 4 (`RawEvent::string`,
  `src/clients.rs:4388`).

---

## Phase 1 — Registry, handles and cross-client parent links

**Goal:** the shared registry and every lifetime rule exist and are tested with
real toplevels in two clients. No global is advertised; behavior unchanged
(the `validate_parent` change only matters across clients, which nothing can
reach yet).

### 1a. `src/state.rs`

1. `ActivationTokenStore::random_hex_token` (`:884`): change `fn random_hex_token()`
   to `pub(crate) fn random_hex_token()`. Nothing else in that impl changes.
2. `struct State`: after `pub activation_tokens: ActivationTokenStore,` add
   ```rust
   /// xdg-foreign v1/v2 exports and imports, shared by both versions.
   pub(crate) xdg_foreign: crate::wayland_objects::xdg_foreign::XdgForeignRegistry,
   ```
   and in `State::new` after `activation_tokens: Default::default(),` add
   `xdg_foreign: Default::default(),`.

### 1b. `src/wayland_objects/mod.rs`

Add `pub(crate) mod xdg_foreign;` in the alphabetical module list, right after
`pub mod xdg_dialog_v1;`. Do not touch the stubs yet.

### 1c. `XdgToplevel` (`src/wayland_objects/xdg_surface.rs`)

1. Struct field, right after `parent_window: Option<WindowId>,`:
   ```rust
   /// Import whose `set_parent_of` set `parent`. `None` when the client's own
   /// `set_parent` set it, or there is no parent.
   foreign_parent: Option<crate::wayland_objects::xdg_foreign::ImportedRef>,
   ```
   In `new`, after `parent_window: None,`: `foreign_parent: None,`.
2. Inherent methods, right after `has_parent` (`:1770`):
   ```rust
   pub(crate) fn foreign_parent(&self) -> Option<crate::wayland_objects::xdg_foreign::ImportedRef> {
       self.foreign_parent
   }

   /// Parent from another client's export, set by `zxdg_imported_*.set_parent_of`.
   pub(crate) fn set_foreign_parent(
       &mut self,
       parent: Resolved<XdgToplevelId>,
       parent_window: WindowId,
       imported: crate::wayland_objects::xdg_foreign::ImportedRef,
   ) {
       self.parent = Some(parent);
       self.parent_window = Some(parent_window);
       self.foreign_parent = Some(imported);
   }

   /// Drop the parent when `imported` set it. Returns whether it did.
   pub(crate) fn clear_foreign_parent(
       &mut self,
       imported: crate::wayland_objects::xdg_foreign::ImportedRef,
   ) -> bool {
       if self.foreign_parent != Some(imported) {
           return false;
       }
       self.parent = None;
       self.parent_window = None;
       self.foreign_parent = None;
       true
   }
   ```
3. `reset_on_unmap` (`:2143`) is **not** changed (decision: an unmap keeps the
   imported link exactly as it keeps a same-client `parent_window`).
4. Replace the whole `validate_parent` (`:2179-2199`) with (now `pub(crate)`):
   ```rust
   pub(crate) fn validate_parent(
       &self,
       parent: Option<Resolved<XdgToplevelId>>,
       state: &State,
   ) -> bool {
       let Some(mut current) = parent else {
           return true;
       };
       loop {
           // Wire ids repeat across clients; an xdg-foreign parent is another client's.
           if current.client_id() == self.client_id && current.wayland_id() == self.id {
               return false;
           }
           let Some(toplevel) = current.try_ref(state) else {
               return true;
           };
           let Some(next) = toplevel.parent else {
               return true;
           };
           current = next;
       }
   }
   ```
   (Same result as before for one client. `Resolved::try_ref` returns `None` for a
   missing object but **panics** on a grabbed slot (`IndexMap::try_get`,
   `src/indexmap.rs:347-353`). The walk is safe only because the self check runs
   before `try_ref`: in the `SetParent` arm the only grabbed toplevel is `self`, and
   in `xdg_foreign::set_parent_of` the grabbed object is the `zxdg_imported`, not a
   toplevel.)
5. `SetParent` arm (`:2496`): right after `self.parent = parent;` insert
   `self.foreign_parent = None;` (the client's own request replaces an import's link).
6. `Destroy` arm (`:2425`): right after the line
   `crate::ipc::mark_dirty(state, dispatcher);` that follows the dialog block, and
   before `crate::capture::unmap_window(state, dispatcher, self.window);`, insert
   ```rust
   // Exports of this toplevel end; importers get `destroyed`. `self` is grabbed,
   // but this only touches children of this toplevel's exports, and `self` can
   // never be one (set_parent_of refuses a cycle), so no grabbed slot is read.
   if let Some(this) = self.resolved() {
       crate::wayland_objects::xdg_foreign::toplevel_destroyed(state, dispatcher, this);
   }
   ```
7. `fn on_client_disconnect` of `impl Object for XdgToplevel` (`:2713`): insert as
   its first statement
   ```rust
   // Same as the Destroy arm. Idempotent: the exported object's own disconnect
   // hook may already have ended the export, and then nothing is found.
   if let Some(this) = self.resolved() {
       crate::wayland_objects::xdg_foreign::toplevel_destroyed(state, dispatcher, this);
   }
   ```

### 1d. `src/clients.rs`

1. `enum ClientAction`: after the `ShortcutsInhibitorState { … },` variant add
   ```rust
   /// `zxdg_imported_v1/v2.destroyed`: the export behind the import is gone,
   /// or its handle named no export.
   XdgImportedDestroyed {
       imported: crate::wayland_objects::xdg_foreign::ImportedRef,
   },
   ```
2. In `process`, after the `ShortcutsInhibitorState { inhibitor, active } => { … }` arm:
   ```rust
   XdgImportedDestroyed { imported } => {
       crate::wayland_objects::xdg_foreign::send_destroyed(imported, state, &mut dispatcher);
   }
   ```

### 1e. New file `src/wayland_objects/xdg_foreign.rs`

```rust
//! xdg-foreign v1 and v2: the handle registry shared by both versions, and the
//! parent links that imports set on toplevels of the importing client.
//! See `XDG_FOREIGN_PLAN.md`.

use std::collections::BTreeMap;

use crate::{
    clients::{ClientAction, ClientDispatcher, ClientId, EventWriter, Resolved},
    protocol_generated::{
        zxdg_imported_v1, zxdg_imported_v2, WlSurfaceId, XdgToplevelId, ZxdgExportedV1Id,
        ZxdgExportedV2Id, ZxdgImportedV1Id, ZxdgImportedV2Id,
    },
    runner::Dispatcher,
    state::State,
    wayland_objects::xdg_surface::xdg_toplevel::XdgToplevel,
    window::WindowId,
};

/// One `zxdg_exported_v1` / `zxdg_exported_v2` object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExportedRef {
    V1(Resolved<ZxdgExportedV1Id>),
    V2(Resolved<ZxdgExportedV2Id>),
}

/// One `zxdg_imported_v1` / `zxdg_imported_v2` object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ImportedRef {
    V1(Resolved<ZxdgImportedV1Id>),
    V2(Resolved<ZxdgImportedV2Id>),
}

impl ExportedRef {
    pub(crate) fn client_id(self) -> ClientId {
        match self {
            ExportedRef::V1(exported) => exported.client_id(),
            ExportedRef::V2(exported) => exported.client_id(),
        }
    }
}

impl ImportedRef {
    pub(crate) fn client_id(self) -> ClientId {
        match self {
            ImportedRef::V1(imported) => imported.client_id(),
            ImportedRef::V2(imported) => imported.client_id(),
        }
    }
}

/// Live exports one client may hold, v1 and v2 together.
pub(crate) const MAX_EXPORTS_PER_CLIENT: usize = 1024;
/// Import objects (live or inert) one client may hold, v1 and v2 together.
pub(crate) const MAX_IMPORTS_PER_CLIENT: usize = 1024;

/// Live exports of `client`.
pub(crate) fn exports_of(state: &State, client: ClientId) -> usize {
    state
        .xdg_foreign
        .exports
        .values()
        .filter(|export| export.exported.client_id() == client)
        .count()
}

/// Import objects of `client`.
pub(crate) fn imports_of(state: &State, client: ClientId) -> usize {
    state
        .xdg_foreign
        .imports
        .keys()
        .filter(|imported| imported.client_id() == client)
        .count()
}

#[derive(Debug)]
struct ExportEntry {
    exported: ExportedRef,
    toplevel: Resolved<XdgToplevelId>,
    window: WindowId,
    /// Live imports of this handle.
    imports: Vec<ImportedRef>,
}

#[derive(Debug)]
struct ImportEntry {
    /// `None` once inert: the handle named no export, or the export ended.
    handle: Option<String>,
    /// Toplevels this import parented. A child's `foreign_parent` says whether
    /// the link is still this import's.
    children: Vec<Resolved<XdgToplevelId>>,
}

/// Live exports by handle, and every import object.
#[derive(Debug, Default)]
pub(crate) struct XdgForeignRegistry {
    exports: BTreeMap<String, ExportEntry>,
    imports: BTreeMap<ImportedRef, ImportEntry>,
}

impl XdgForeignRegistry {
    /// The import exists and its export is still live.
    pub(crate) fn is_live_import(&self, imported: ImportedRef) -> bool {
        self.imports
            .get(&imported)
            .is_some_and(|entry| entry.handle.is_some())
    }
}

/// The xdg toplevel whose root surface is `surface`, with its window.
pub(crate) fn toplevel_for_surface(
    state: &State,
    surface: Resolved<WlSurfaceId>,
) -> Option<(Resolved<XdgToplevelId>, WindowId)> {
    let window = state.window_for_root(surface)?;
    let role = state.window_role_object(window)?;
    let toplevel = state.objects.try_ref_object::<XdgToplevel>(role)?;
    Some((Resolved::new(surface.client_id(), toplevel.toplevel_id(), role), window))
}

/// Register a new export. Returns its handle (never log it).
pub(crate) fn export(
    state: &mut State,
    exported: ExportedRef,
    toplevel: Resolved<XdgToplevelId>,
    window: WindowId,
) -> String {
    let registry = &mut state.xdg_foreign;
    let handle = loop {
        let handle = crate::state::ActivationTokenStore::random_hex_token();
        if !registry.exports.contains_key(&handle) {
            break handle;
        }
    };
    registry
        .exports
        .insert(handle.clone(), ExportEntry { exported, toplevel, window, imports: Vec::new() });
    handle
}

/// Register an import object. `false`: the handle names no live export, the
/// import is inert, and the caller queues `destroyed`.
pub(crate) fn import(state: &mut State, imported: ImportedRef, handle: &str) -> bool {
    let live = state
        .xdg_foreign
        .exports
        .get(handle)
        .is_some_and(|export| export.toplevel.exists(state));
    if live {
        if let Some(export) = state.xdg_foreign.exports.get_mut(handle) {
            export.imports.push(imported);
        }
    }
    state.xdg_foreign.imports.insert(
        imported,
        ImportEntry { handle: live.then(|| handle.to_string()), children: Vec::new() },
    );
    live
}

/// `set_parent_of(child)`. An inert import, a dead export, and a cycle do nothing.
pub(crate) fn set_parent_of(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    imported: ImportedRef,
    child: Resolved<XdgToplevelId>,
) {
    let Some(handle) = state
        .xdg_foreign
        .imports
        .get(&imported)
        .and_then(|entry| entry.handle.clone())
    else {
        return;
    };
    let Some((parent, parent_window)) = state
        .xdg_foreign
        .exports
        .get(&handle)
        .map(|export| (export.toplevel, export.window))
    else {
        return;
    };
    if !parent.exists(state) {
        return;
    }
    // No toplevel is grabbed here (the grabbed object is the `zxdg_imported`), so
    // `try_ref` / `try_ref_mut` / `validate_parent` cannot hit a grabbed slot.
    let Some(child_toplevel) = child.try_ref(state) else {
        return;
    };
    if !child_toplevel.validate_parent(Some(parent), state) {
        log::debug!("xdg-foreign: set_parent_of ignored, the link would make a cycle");
        return;
    }
    let child_window = child_toplevel.window();
    let modal_before = child_toplevel.dialog_modal_parent();
    let Some(child_toplevel) = child.try_ref_mut(state) else {
        return;
    };
    child_toplevel.set_foreign_parent(parent, parent_window, imported);
    let modal_after = child_toplevel.dialog_modal_parent();
    // Prune children that no longer exist, then record this one.
    let mut children: Vec<Resolved<XdgToplevelId>> = state
        .xdg_foreign
        .imports
        .get(&imported)
        .map(|entry| {
            entry
                .children
                .iter()
                .copied()
                .filter(|other| other.exists(state))
                .collect()
        })
        .unwrap_or_default();
    if !children.contains(&child) {
        children.push(child);
    }
    if let Some(entry) = state.xdg_foreign.imports.get_mut(&imported) {
        entry.children = children;
    }
    crate::capture::note_window_parent(state, dispatcher, child_window, Some(parent_window));
    if modal_after != modal_before {
        crate::ipc::mark_dirty(state, dispatcher);
    }
}

/// Remove the links `imported` still owns on `children`.
///
/// `try_ref_mut` panics on a grabbed slot. Callers: an import/export request
/// (the grabbed object is not a toplevel), a disconnect hook of a
/// `zxdg_exported`/`zxdg_imported` (same), and `toplevel_destroyed` from the
/// grabbed exported toplevel, which is never a child of its own export.
fn clear_links(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    imported: ImportedRef,
    children: Vec<Resolved<XdgToplevelId>>,
) {
    for child in children {
        let Some(toplevel) = child.try_ref_mut(state) else {
            continue;
        };
        let modal_before = toplevel.dialog_modal_parent();
        if !toplevel.clear_foreign_parent(imported) {
            continue;
        }
        let modal_after = toplevel.dialog_modal_parent();
        let window = toplevel.window();
        crate::capture::note_window_parent(state, dispatcher, window, None);
        if modal_after != modal_before {
            crate::ipc::mark_dirty(state, dispatcher);
        }
    }
}

/// Drop `imported` from the registry without touching its links (client disconnect).
pub(crate) fn forget_import(state: &mut State, imported: ImportedRef) {
    let Some(entry) = state.xdg_foreign.imports.remove(&imported) else {
        return;
    };
    if let Some(handle) = entry.handle {
        if let Some(export) = state.xdg_foreign.exports.get_mut(&handle) {
            export.imports.retain(|other| *other != imported);
        }
    }
}

/// `zxdg_imported_*.destroy`: drop the import and the links it still owns.
pub(crate) fn destroy_import(state: &mut State, dispatcher: &mut Dispatcher, imported: ImportedRef) {
    let children = state
        .xdg_foreign
        .imports
        .get(&imported)
        .map(|entry| entry.children.clone())
        .unwrap_or_default();
    forget_import(state, imported);
    clear_links(state, dispatcher, imported, children);
}

/// Make each import inert, drop its links, and queue `destroyed` to its client.
fn invalidate_imports(state: &mut State, dispatcher: &mut Dispatcher, imports: Vec<ImportedRef>) {
    for imported in imports {
        let Some(entry) = state.xdg_foreign.imports.get_mut(&imported) else {
            continue;
        };
        if entry.handle.take().is_none() {
            continue;
        }
        let children = std::mem::take(&mut entry.children);
        clear_links(state, dispatcher, imported, children);
        dispatcher.dispatch_to(imported.client_id(), ClientAction::XdgImportedDestroyed { imported });
    }
}

/// `zxdg_exported_*.destroy`, or the exporting client disconnects.
pub(crate) fn destroy_export(state: &mut State, dispatcher: &mut Dispatcher, exported: ExportedRef) {
    let Some(handle) = state
        .xdg_foreign
        .exports
        .iter()
        .find(|(_, export)| export.exported == exported)
        .map(|(handle, _)| handle.clone())
    else {
        return;
    };
    if let Some(export) = state.xdg_foreign.exports.remove(&handle) {
        invalidate_imports(state, dispatcher, export.imports);
    }
}

/// The exported `xdg_toplevel` is being destroyed: end all its exports. The
/// `zxdg_exported` objects stay until the client destroys them, inert.
pub(crate) fn toplevel_destroyed(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    toplevel: Resolved<XdgToplevelId>,
) {
    let handles: Vec<String> = state
        .xdg_foreign
        .exports
        .iter()
        .filter(|(_, export)| export.toplevel == toplevel)
        .map(|(handle, _)| handle.clone())
        .collect();
    for handle in handles {
        if let Some(export) = state.xdg_foreign.exports.remove(&handle) {
            invalidate_imports(state, dispatcher, export.imports);
        }
    }
}

/// `ClientAction::XdgImportedDestroyed`: send `destroyed` if the import still
/// exists and is still inert.
pub(crate) fn send_destroyed(imported: ImportedRef, state: &State, dispatcher: &mut ClientDispatcher) {
    let inert = state
        .xdg_foreign
        .imports
        .get(&imported)
        .is_some_and(|entry| entry.handle.is_none());
    if !inert {
        return;
    }
    match imported {
        ImportedRef::V1(imported) => {
            if let Some(imported) = imported.try_ref(state) {
                imported.send_event(zxdg_imported_v1::Event::Destroyed, dispatcher);
            }
        }
        ImportedRef::V2(imported) => {
            if let Some(imported) = imported.try_ref(state) {
                imported.send_event(zxdg_imported_v2::Event::Destroyed, dispatcher);
            }
        }
    }
}

#[cfg(test)]
impl XdgForeignRegistry {
    pub(crate) fn test_handle_of(&self, exported: ExportedRef) -> Option<String> {
        self.exports
            .iter()
            .find(|(_, export)| export.exported == exported)
            .map(|(handle, _)| handle.clone())
    }

    /// `None`: no such import. `Some(None)`: inert.
    pub(crate) fn test_import_handle(&self, imported: ImportedRef) -> Option<Option<String>> {
        self.imports.get(&imported).map(|entry| entry.handle.clone())
    }

    pub(crate) fn test_export_imports(&self, handle: &str) -> Vec<ImportedRef> {
        self.exports
            .get(handle)
            .map(|export| export.imports.clone())
            .unwrap_or_default()
    }
}
```

In phase 1 the `zxdg_imported_v1/v2` types are still the Phase-0 stubs; the
generated `EventWriter` impls for them exist, so `send_destroyed` compiles, and no
stub object can exist at runtime. Phases 2 and 3 replace the stubs under the same
paths; this file does not change.

### 1f. Shared test helpers (same file, after the code above)

```rust
#[cfg(test)]
pub(crate) mod testing {
    //! The app (client 1) and the portal (client 2) deliberately use the **same
    //! wire ids** for their first toplevel (20/21/22). Never look an object up by
    //! wire id in the other client: always go through `self.app` or `self.portal`.

    use super::{export, import, set_parent_of, ExportedRef, ImportedRef};
    use crate::{
        clients::{
            Client, ClientAction, ClientDispatcher, ClientId, ClientManagerAction, RawEvent,
            RawRequest, Resolved,
        },
        io_uring::model::IoUringAction,
        object::{Object, RequestResult},
        protocol_generated::{
            WaylandId, WlSurfaceId, XdgSurfaceId, XdgToplevelId, XdgWmBaseId, ZxdgExportedV1Id,
            ZxdgExportedV2Id, ZxdgImportedV1Id, ZxdgImportedV2Id,
        },
        runner::{Dispatcher, Model},
        state::{ObjectId, State},
        test_support::{get_toplevel_request, raw_request_from_event, state_for_tests},
        wayland_objects::{
            wl_surface::{Role, WlSurface},
            xdg_surface::XdgSurface,
        },
        window::{Toplevel, WindowId},
    };

    pub(crate) const APP: u64 = 1;
    pub(crate) const PORTAL: u64 = 2;

    /// Protocol version of an exported / imported object, for the builders.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Ver {
        V1,
        V2,
    }

    /// A ref with no object behind it (phase 1 core tests, and cap tests).
    pub(crate) fn fake_exported(client: u64, wire: u32) -> ExportedRef {
        ExportedRef::V2(Resolved::new(
            ClientId::from_raw(client),
            ZxdgExportedV2Id::from(wire),
            ObjectId::from(900_000usize + wire as usize),
        ))
    }

    /// A ref with no object behind it (phase 1 core tests, and cap tests).
    pub(crate) fn fake_imported(client: u64, wire: u32) -> ImportedRef {
        ImportedRef::V2(Resolved::new(
            ClientId::from_raw(client),
            ZxdgImportedV2Id::from(wire),
            ObjectId::from(910_000usize + wire as usize),
        ))
    }

    pub(crate) struct Opened {
        pub(crate) window: WindowId,
        pub(crate) root: Resolved<WlSurfaceId>,
        pub(crate) toplevel: Resolved<XdgToplevelId>,
    }

    /// `window.rs` tests `open_toplevel`, returning the resolved toplevel.
    pub(crate) fn open_toplevel(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher<'_>,
        wl_surface_id: u32,
        xdg_surface_id: u32,
        toplevel_id: u32,
    ) -> Opened {
        let wl_surface_id = WlSurfaceId::from(wl_surface_id);
        let xdg_surface_id = XdgSurfaceId::from(xdg_surface_id);
        let toplevel_id = XdgToplevelId::from(toplevel_id);
        let (root, _) =
            client.insert_object(state, WlSurface::new(wl_surface_id, client.client_id(), 6));
        {
            let mut surface = state.objects.grab_object::<WlSurface>(root.object_id());
            assert!(surface.set_role(Role::XdgSurface, dispatcher).is_ok());
        }
        state.register_root_surface(root);
        let (xdg_surface, _) = client.insert_object(
            state,
            XdgSurface::new(
                xdg_surface_id,
                Resolved::new(
                    client.client_id(),
                    XdgWmBaseId::from(1),
                    ObjectId::from(1_000_000usize),
                ),
                root,
                7,
            ),
        );
        {
            let mut surface = state.objects.grab_object::<WlSurface>(root.object_id());
            surface.set_xdg_surface_impl(xdg_surface);
        }
        {
            let xdg_surface = state
                .objects
                .grab_object::<XdgSurface>(xdg_surface.object_id());
            xdg_surface
                .on(client, state, get_toplevel_request(xdg_surface_id, toplevel_id), dispatcher)
                .unwrap();
        }
        let window = state.window_for_root(root).unwrap();
        let toplevel = client.resolve(toplevel_id, state).unwrap();
        Opened { window, root, toplevel }
    }

    pub(crate) struct Fixture {
        pub(crate) state: State,
        pub(crate) app: Client,
        pub(crate) portal: Client,
        pub(crate) dispatcher: Dispatcher,
        /// App toplevel: wl_surface 20, xdg_surface 21, xdg_toplevel 22.
        pub(crate) a: Opened,
        /// Portal toplevel with the same wire ids as `a`, on purpose.
        pub(crate) p: Opened,
        /// Second portal toplevel: 33, 34, 35.
        pub(crate) q: Opened,
    }

    impl Fixture {
        pub(crate) fn new() -> Self {
            let mut state = state_for_tests();
            let mut dispatcher = Dispatcher::default();
            let mut app = Client::new_for_tests(ClientId::from_raw(APP));
            let mut portal = Client::new_for_tests(ClientId::from_raw(PORTAL));
            let a = {
                let mut cd = app.test_dispatcher(&mut dispatcher);
                open_toplevel(&mut state, &mut app, &mut cd, 20, 21, 22)
            };
            let (p, q) = {
                let mut cd = portal.test_dispatcher(&mut dispatcher);
                let p = open_toplevel(&mut state, &mut portal, &mut cd, 20, 21, 22);
                let q = open_toplevel(&mut state, &mut portal, &mut cd, 33, 34, 35);
                (p, q)
            };
            Self { state, app, portal, dispatcher, a, p, q }
        }

        /// Run one request as the app (`portal == false`) or the portal.
        pub(crate) fn dispatch(
            &mut self,
            portal: bool,
            object: ObjectId,
            wire: u32,
            request: RawRequest<'static>,
        ) -> RequestResult {
            let client = if portal { &mut self.portal } else { &mut self.app };
            let mut client_dispatcher = client.test_dispatcher(&mut self.dispatcher);
            client_dispatcher.set_requester_object_id_for_tests(WaylandId::from(wire));
            self.state
                .objects
                .grab(object)
                .on(client, &mut self.state, request, &mut client_dispatcher)
        }

        pub(crate) fn closed(&self, client: u64) -> bool {
            self.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
                matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(client))
            })
        }

        pub(crate) fn parent_of(&self, window: WindowId) -> Option<WindowId> {
            self.state.toplevel(window).unwrap().parent_window()
        }

        pub(crate) fn foreign_parent_of(&self, toplevel: Resolved<XdgToplevelId>) -> Option<ImportedRef> {
            toplevel.rref(&self.state).foreign_parent()
        }

        /// `xdg_toplevel.set_parent` on a portal toplevel; `parent_wire` 0 is null.
        pub(crate) fn portal_set_parent(&mut self, child_wire: u32, parent_wire: u32) -> RequestResult {
            let mut event = RawEvent::new(WaylandId::from(child_wire), 1, 1);
            event.id(XdgToplevelId::from(parent_wire));
            let object = self
                .portal
                .resolve(XdgToplevelId::from(child_wire), &self.state)
                .unwrap()
                .object_id();
            self.dispatch(true, object, child_wire, raw_request_from_event(event))
        }

        /// `xdg_toplevel.destroy` on the app toplevel 22.
        pub(crate) fn destroy_app_toplevel(&mut self) -> RequestResult {
            let object = self.a.toplevel.object_id();
            let event = RawEvent::new(WaylandId::from(22), 0, 0);
            self.dispatch(false, object, 22, raw_request_from_event(event))
        }

        /// `XdgImportedDestroyed` actions queued for the portal, in order.
        pub(crate) fn queued_destroyed(&self) -> Vec<ImportedRef> {
            let mut queued = Vec::new();
            self.dispatcher.test_matching_actions_for::<ClientAction, ClientId>(
                ClientId::from_raw(PORTAL),
                |action| {
                    if let ClientAction::XdgImportedDestroyed { imported } = action {
                        queued.push(*imported);
                    }
                },
            );
            queued
        }

        /// Run every queued `XdgImportedDestroyed` for the portal. Other queued
        /// portal `ClientAction`s are dropped.
        pub(crate) fn deliver_destroyed(&mut self) {
            let actions = self
                .dispatcher
                .test_take_actions_for::<ClientAction, ClientId>(ClientId::from_raw(PORTAL));
            for action in actions {
                if matches!(action, ClientAction::XdgImportedDestroyed { .. }) {
                    self.portal
                        .process(&mut self.state, action, &mut self.dispatcher)
                        .unwrap();
                }
            }
        }

        /// Core-only link (fake refs): export `a` as app ref 40, import it as
        /// portal ref 50, parent `p` under `a`.
        pub(crate) fn linked(&mut self) -> (ExportedRef, String, ImportedRef) {
            let exported = fake_exported(APP, 40);
            let handle = export(&mut self.state, exported, self.a.toplevel, self.a.window);
            let imported = fake_imported(PORTAL, 50);
            assert!(import(&mut self.state, imported, &handle));
            set_parent_of(&mut self.state, &mut self.dispatcher, imported, self.p.toplevel);
            (exported, handle, imported)
        }

        // ---- Request builders for phases 2 and 3. The wire format of every
        // xdg-foreign request is the same in v1 and v2 (same opcodes, same
        // argument kinds), so only the object lookups depend on `Ver`.

        /// `export` / `export_toplevel` (opcode 1) on the app's exporter object.
        pub(crate) fn export_req(
            &mut self,
            exporter: ObjectId,
            exporter_wire: u32,
            exported_wire: u32,
            surface_wire: u32,
        ) -> RequestResult {
            let mut event = RawEvent::new(WaylandId::from(exporter_wire), 1, 2);
            event.id(exported_wire);
            event.id(surface_wire);
            self.dispatch(false, exporter, exporter_wire, raw_request_from_event(event))
        }

        /// `import` / `import_toplevel` (opcode 1) on the portal's importer object.
        pub(crate) fn import_req(
            &mut self,
            importer: ObjectId,
            importer_wire: u32,
            imported_wire: u32,
            handle: &str,
        ) -> RequestResult {
            let mut event = RawEvent::new(WaylandId::from(importer_wire), 1, 2);
            event.id(imported_wire);
            event.string(handle);
            self.dispatch(true, importer, importer_wire, raw_request_from_event(event))
        }

        /// `set_parent_of(surface)` (opcode 1) on the portal's imported object.
        pub(crate) fn set_parent_of_req(
            &mut self,
            ver: Ver,
            imported_wire: u32,
            surface_wire: u32,
        ) -> RequestResult {
            let object = self.imported_object(ver, imported_wire);
            let mut event = RawEvent::new(WaylandId::from(imported_wire), 1, 1);
            event.id(surface_wire);
            self.dispatch(true, object, imported_wire, raw_request_from_event(event))
        }

        /// `destroy` (opcode 0) on the app's exported object.
        pub(crate) fn destroy_exported_req(&mut self, ver: Ver, exported_wire: u32) -> RequestResult {
            let object = self.exported_object(ver, exported_wire);
            let event = RawEvent::new(WaylandId::from(exported_wire), 0, 0);
            self.dispatch(false, object, exported_wire, raw_request_from_event(event))
        }

        /// `destroy` (opcode 0) on the portal's imported object.
        pub(crate) fn destroy_imported_req(&mut self, ver: Ver, imported_wire: u32) -> RequestResult {
            let object = self.imported_object(ver, imported_wire);
            let event = RawEvent::new(WaylandId::from(imported_wire), 0, 0);
            self.dispatch(true, object, imported_wire, raw_request_from_event(event))
        }

        /// The app's exported object `wire`, as a registry ref.
        pub(crate) fn exported_ref(&self, ver: Ver, wire: u32) -> ExportedRef {
            match ver {
                Ver::V1 => ExportedRef::V1(
                    self.app.resolve(ZxdgExportedV1Id::from(wire), &self.state).unwrap(),
                ),
                Ver::V2 => ExportedRef::V2(
                    self.app.resolve(ZxdgExportedV2Id::from(wire), &self.state).unwrap(),
                ),
            }
        }

        /// The portal's imported object `wire`, as a registry ref.
        pub(crate) fn imported_ref(&self, ver: Ver, wire: u32) -> ImportedRef {
            match ver {
                Ver::V1 => ImportedRef::V1(
                    self.portal.resolve(ZxdgImportedV1Id::from(wire), &self.state).unwrap(),
                ),
                Ver::V2 => ImportedRef::V2(
                    self.portal.resolve(ZxdgImportedV2Id::from(wire), &self.state).unwrap(),
                ),
            }
        }

        fn exported_object(&self, ver: Ver, wire: u32) -> ObjectId {
            match self.exported_ref(ver, wire) {
                ExportedRef::V1(exported) => exported.object_id(),
                ExportedRef::V2(exported) => exported.object_id(),
            }
        }

        fn imported_object(&self, ver: Ver, wire: u32) -> ObjectId {
            match self.imported_ref(ver, wire) {
                ImportedRef::V1(imported) => imported.object_id(),
                ImportedRef::V2(imported) => imported.object_id(),
            }
        }

        /// Last handle sent on the app's exported object `exported_wire`.
        pub(crate) fn handle(&self, exported_wire: u32) -> String {
            sent_strings(&self.dispatcher, exported_wire, 0)
                .pop()
                .expect("no handle event")
        }
    }

    /// Queued events `(object, opcode)` whose first argument is a string, decoded.
    pub(crate) fn sent_strings(dispatcher: &Dispatcher, object: u32, opcode: u32) -> Vec<String> {
        let mut strings = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            let IoUringAction::Sendmsg { buffer, .. } = action else {
                return;
            };
            if buffer.len() < 12 {
                return;
            }
            let id = u32::from_ne_bytes(buffer[0..4].try_into().unwrap());
            let op = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff;
            if id != object || op != opcode {
                return;
            }
            let len = u32::from_ne_bytes(buffer[8..12].try_into().unwrap()) as usize;
            strings.push(String::from_utf8(buffer[12..12 + len - 1].to_vec()).unwrap());
        });
        strings
    }

    /// Number of queued events `(object, opcode)`.
    pub(crate) fn sent_count(dispatcher: &Dispatcher, object: u32, opcode: u32) -> usize {
        let mut count = 0;
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            let IoUringAction::Sendmsg { buffer, .. } = action else {
                return;
            };
            if buffer.len() >= 8
                && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == object
                && u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff == opcode
            {
                count += 1;
            }
        });
        count
    }
}
```
`open_toplevel` is the `xdg_dialog_v1.rs` test helper (`:291-342`) returning the
resolved toplevel. **Keep all imports** written in this plan, even ones the
compiler would not need (`mod.rs` has `#![allow(unused)]`, so they cause no
warning). In phase 1 the v1/v2 `zxdg_*` types are stubs; the builders compile
against them and are first called in phase 2. Private `use`s of `testing` are not
re-exported: each test module below has its own explicit `use` header.

### Tests (`src/wayland_objects/xdg_foreign.rs`, `#[cfg(test)] mod tests`)

Header (keep all of it):
```rust
#[cfg(test)]
mod tests {
    use super::{testing::*, *};
    use crate::{
        clients::{ClientAction, ClientId, Resolved},
        protocol_generated::{WlSurfaceId, ZxdgExportedV2Id, ZxdgImportedV2Id},
        runner::Model,
        state::ObjectId,
        wayland_objects::wl_surface::WlSurface,
        window::Toplevel,
    };
    // tests …
}
```
Fake refs are `fake_exported(client, wire)` / `fake_imported(client, wire)` from
`testing` (no object behind them; the core never dereferences them except in
`send_destroyed`). `f.linked()` returns `(e, h, i)` = (`fake_exported(APP, 40)`,
its handle, `fake_imported(PORTAL, 50)`) with `p` parented under `a`. Below,
`exported(..)` / `imported(..)` mean `fake_exported(..)` / `fake_imported(..)`.

1. `a_handle_is_32_lowercase_hex_digits_and_unique` — export `a` twice (refs 40, 41):
   handles differ, both `len() == 32`, all chars in `0-9a-f`.
2. `only_the_root_of_an_xdg_toplevel_is_found` — `toplevel_for_surface(&state, a.root)
   == Some((a.toplevel, a.window))`; a role-less surface
   (`f.app.insert_object(&mut f.state, WlSurface::new(WlSurfaceId::from(60), f.app.client_id(), 6)).0`)
   → `None`.
3. `set_parent_of_links_a_child_of_another_client` — `f.linked()`; `parent_of(p.window)
   == Some(a.window)`; `foreign_parent_of(p.toplevel) == Some(i)`;
   `test_export_imports(&h) == vec![i]`. (Also proves `validate_parent` no longer
   confuses `a` and `p`, which share wire id 22.)
4. `an_unknown_handle_gives_an_inert_import` — `import(…, imported(PORTAL, 50), "nope")`
   is false; `test_import_handle == Some(None)`; `set_parent_of` → `parent_of(p.window) == None`.
5. `destroying_the_import_drops_its_link` — `f.linked()`; `destroy_import(i)` →
   `parent_of(p.window) == None`, `foreign_parent_of(p.toplevel) == None`,
   `test_import_handle(i) == None`, `test_export_imports(&h)` empty,
   `queued_destroyed()` empty.
6. `the_childs_own_set_parent_replaces_the_link_and_survives_the_import` — `f.linked()`;
   `portal_set_parent(22, 35)` ok → `parent_of(p.window) == Some(q.window)`, foreign
   `None`; `destroy_import(i)` → still `Some(q.window)`.
7. `set_parent_of_replaces_the_childs_own_parent` — `portal_set_parent(22, 35)`, then
   `f.linked()` → `parent_of(p.window) == Some(a.window)`, foreign `Some(i)`.
8. `ending_the_export_invalidates_its_imports` — `f.linked()`; `destroy_export(e)` →
   `parent_of(p.window) == None`; `test_import_handle(i) == Some(None)`;
   `queued_destroyed() == vec![i]`; `import(imported(PORTAL, 51), &h)` false;
   `set_parent_of(i, p)` → still `None`; `destroy_export(e)` again → nothing new
   queued: `queued_destroyed() == vec![i]` (`import` itself never queues).
9. `destroying_the_exported_toplevel_invalidates_its_imports` — `f.linked()`;
   `destroy_app_toplevel()` ok → `parent_of(p.window) == None`,
   `queued_destroyed() == vec![i]`, `test_handle_of(e) == None`.
10. `a_link_that_would_make_a_cycle_is_ignored` — `f.linked()` (p under a); then
    `let h2 = export(&mut f.state, exported(PORTAL, 41), f.p.toplevel, f.p.window);`
    `let i2 = imported(APP, 60); assert!(import(.., i2, &h2));`
    `set_parent_of(.., i2, f.a.toplevel)` → `parent_of(a.window) == None` and
    `parent_of(p.window) == Some(a.window)`.
11. `unmapping_the_child_keeps_the_imported_parent_window` — `f.linked()`;
    `f.p.toplevel.ref_mut(&mut f.state).reset_on_unmap();` → `parent_of(p.window) ==
    Some(a.window)` and `foreign_parent_of(p.toplevel) == Some(i)` (only `parent` is
    cleared, as for a same-client parent); then `destroy_import(i)` →
    `parent_of(p.window) == None`.
12. `the_destroyed_action_sends_nothing_for_a_live_import` — `f.linked()`; run
    `f.portal.process(&mut f.state, ClientAction::XdgImportedDestroyed { imported: i }, &mut f.dispatcher)`
    (needs `use crate::runner::Model;`) → `sent_count(&f.dispatcher, 50, 0) == 0`.
13. `client_counts_follow_the_registry` — `exports_of(&f.state, ClientId::from_raw(APP))
    == 0`; after `f.linked()` it is 1 and `imports_of(.., PORTAL) == 1`;
    `import(.., fake_imported(PORTAL, 51), "nope")` → `imports_of(.., PORTAL) == 2`
    (inert imports count); `destroy_export(e)` → `exports_of(.., APP) == 0`,
    `imports_of(.., PORTAL) == 2`; `destroy_import(i)` → 1.
14. `the_own_set_parent_still_rejects_a_same_client_cycle` — `portal_set_parent(35, 22)`
    ok (q under p); `portal_set_parent(22, 35)` returns `Ok` and is refused with
    `invalid_parent` (`send_error`, which queues no `Close`): assert
    `parent_of(p.window) == None` and `parent_of(q.window) == Some(p.window)`.

**Done when:** build with no new warnings, tests green; the diff touches
`src/state.rs`, `src/clients.rs`, `src/wayland_objects/mod.rs`,
`src/wayland_objects/xdg_surface.rs`, `src/wayland_objects/xdg_foreign.rs`.

**Commit** (stage only this phase's files by name; message exactly):
```
Add the xdg-foreign registry and cross-client parent links

One handle registry for xdg-foreign v1 and v2, with 128-bit hex handles,
and parent links that an import sets on the importer's toplevel. Ending an
export queues destroyed to its importers. validate_parent now compares the
client id too. No global is advertised yet, so behavior is unchanged.
```

---

## Phase 2 — v2 objects, globals, sandbox

**Goal:** `zxdg_exporter_v2` and `zxdg_importer_v2` are advertised, to sandboxed
clients too.

### 2a. `src/wayland_objects/mod.rs`

- Add `pub mod xdg_foreign_v2;` right after `pub(crate) mod xdg_foreign;`.
- Delete the four `fake_obj!` lines `{ zxdg_exporter_v2, ZxdgExporterV2 },`,
  `{ zxdg_importer_v2, ZxdgImporterV2 },`, `{ zxdg_exported_v2, ZxdgExportedV2 },`,
  `{ zxdg_imported_v2, ZxdgImportedV2 },`.
- Append at the end of the file:
  ```rust
  pub mod zxdg_exporter_v2 {
      pub use super::xdg_foreign_v2::ZxdgExporterV2;
  }
  pub mod zxdg_importer_v2 {
      pub use super::xdg_foreign_v2::ZxdgImporterV2;
  }
  pub mod zxdg_exported_v2 {
      pub use super::xdg_foreign_v2::ZxdgExportedV2;
  }
  pub mod zxdg_imported_v2 {
      pub use super::xdg_foreign_v2::ZxdgImportedV2;
  }
  ```

### 2b. New file `src/wayland_objects/xdg_foreign_v2.rs`

```rust
//! `zxdg_exporter_v2`, `zxdg_importer_v2`, `zxdg_exported_v2`, `zxdg_imported_v2`.
//! Shared registry and rules: `super::xdg_foreign`. See `XDG_FOREIGN_PLAN.md`.

use crate::{
    clients::{Client, ClientAction, ClientDispatcher, EventWriter, RawRequest},
    globals::Global,
    object::{Object, RequestResult},
    protocol_generated::{
        zxdg_exported_v2, zxdg_exporter_v2, zxdg_imported_v2, zxdg_importer_v2, Constants, NewId,
        WaylandId, ZxdgExportedV2Id, ZxdgExporterV2Id, ZxdgImportedV2Id, ZxdgImporterV2Id,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        wl_display::WlDisplay,
        xdg_foreign::{self, ExportedRef, ImportedRef},
    },
};

/// Advertised at version 1. Visible to sandboxed clients.
#[derive(Debug)]
pub struct ZxdgExporterV2Global;

impl ZxdgExporterV2Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZxdgExporterV2Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZxdgExporterV2::INTERFACE_NAME, ZxdgExporterV2::INTERFACE_VERSION)
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, ZxdgExporterV2::new(ZxdgExporterV2Id::from(id)));
    }
}

/// Advertised at version 1. Visible to sandboxed clients.
#[derive(Debug)]
pub struct ZxdgImporterV2Global;

impl ZxdgImporterV2Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZxdgImporterV2Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZxdgImporterV2::INTERFACE_NAME, ZxdgImporterV2::INTERFACE_VERSION)
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, ZxdgImporterV2::new(ZxdgImporterV2Id::from(id)));
    }
}

#[derive(Debug)]
pub struct ZxdgExporterV2 {
    id: ZxdgExporterV2Id,
}

impl ZxdgExporterV2 {
    pub(crate) fn new(id: ZxdgExporterV2Id) -> Self {
        Self { id }
    }
}

impl Object for ZxdgExporterV2 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zxdg_exporter_v2::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            ExportToplevel { id, surface } => {
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                if xdg_foreign::exports_of(state, client.client_id())
                    >= xdg_foreign::MAX_EXPORTS_PER_CLIENT
                {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        crate::protocol_generated::wl_display::Error::NoMemory as u32,
                        "too many xdg-foreign exports",
                    );
                    return Ok(());
                }
                let Some((toplevel, window)) = xdg_foreign::toplevel_for_surface(state, surface)
                else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        zxdg_exporter_v2::Error::InvalidSurface as u32,
                        "export_toplevel surface is not an xdg_toplevel",
                    );
                    return Ok(());
                };
                let (exported, _) = client.insert_object(state, ZxdgExportedV2::new(id));
                let handle = xdg_foreign::export(state, ExportedRef::V2(exported), toplevel, window);
                exported
                    .rref(state)
                    .send_event(zxdg_exported_v2::Event::Handle { handle }, dispatcher);
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct ZxdgImporterV2 {
    id: ZxdgImporterV2Id,
}

impl ZxdgImporterV2 {
    pub(crate) fn new(id: ZxdgImporterV2Id) -> Self {
        Self { id }
    }
}

impl Object for ZxdgImporterV2 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zxdg_importer_v2::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            ImportToplevel { id, handle } => {
                if xdg_foreign::imports_of(state, client.client_id())
                    >= xdg_foreign::MAX_IMPORTS_PER_CLIENT
                {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        crate::protocol_generated::wl_display::Error::NoMemory as u32,
                        "too many xdg-foreign imports",
                    );
                    return Ok(());
                }
                let (imported, _) = client.insert_object(state, ZxdgImportedV2::new(id));
                let imported = ImportedRef::V2(imported);
                if !xdg_foreign::import(state, imported, &handle) {
                    dispatcher.dispatch_to(
                        client.client_id(),
                        ClientAction::XdgImportedDestroyed { imported },
                    );
                }
            }
        }
        Ok(())
    }
}

/// Live while its export lives; inert afterwards.
#[derive(Debug)]
pub struct ZxdgExportedV2 {
    id: ZxdgExportedV2Id,
}

impl ZxdgExportedV2 {
    pub(crate) fn new(id: ZxdgExportedV2Id) -> Self {
        Self { id }
    }
}

impl Object for ZxdgExportedV2 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zxdg_exported_v2::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                if let Some(this) = client.resolve(self.id, state) {
                    xdg_foreign::destroy_export(state, dispatcher, ExportedRef::V2(this));
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        if let Some(this) = client.resolve(self.id, state) {
            xdg_foreign::destroy_export(state, dispatcher, ExportedRef::V2(this));
        }
    }
}

#[derive(Debug)]
pub struct ZxdgImportedV2 {
    id: ZxdgImportedV2Id,
}

impl ZxdgImportedV2 {
    pub(crate) fn new(id: ZxdgImportedV2Id) -> Self {
        Self { id }
    }
}

impl Object for ZxdgImportedV2 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zxdg_imported_v2::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                if let Some(this) = client.resolve(self.id, state) {
                    xdg_foreign::destroy_import(state, dispatcher, ImportedRef::V2(this));
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            SetParentOf { surface } => {
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                let Some(this) = client.resolve(self.id, state) else {
                    return Ok(());
                };
                let this = ImportedRef::V2(this);
                if !state.xdg_foreign.is_live_import(this) {
                    return Ok(());
                }
                let Some((child, _)) = xdg_foreign::toplevel_for_surface(state, surface) else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        zxdg_imported_v2::Error::InvalidSurface as u32,
                        "set_parent_of surface is not an xdg_toplevel",
                    );
                    return Ok(());
                };
                xdg_foreign::set_parent_of(state, dispatcher, this, child);
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        if let Some(this) = client.resolve(self.id, state) {
            xdg_foreign::forget_import(state, ImportedRef::V2(this));
        }
    }
}
```
Notes: `&mut ClientDispatcher` coerces to `&mut Dispatcher` (as in
`xdg_dialog_v1.rs`); `dispatch_to` is reached through that deref.
`client.resolve(self.id, state)` works while `self` is grabbed (the `xdg_toplevel`
`Destroy` arm does the same).

### 2c. `src/globals.rs`

Add `xdg_foreign_v2::{ZxdgExporterV2Global, ZxdgImporterV2Global},` to the
`wayland_objects::{…}` import list, and append
`ZxdgExporterV2Global::new, ZxdgImporterV2Global::new,` at the **end** of the
`for fun in [ … ]` array in `Globals::initialize`, after its current last entry
(appending keeps every existing global's wire name).

### 2d. `src/security_context.rs`

- `SANDBOX_ALLOWED_INTERFACES`: insert these two lines, in this order, right after
  the line `"xdg_session_manager_v1",`:
  ```rust
  "zxdg_exporter_v2",
  "zxdg_importer_v2",
  ```
- Test `the_allow_list_uses_generated_interface_names`: insert, in the same order,
  right after the `XdgSessionManagerV1` line (the test is an `assert_eq!` on order):
  ```rust
  <crate::wayland_objects::zxdg_exporter_v2::ZxdgExporterV2 as Constants>::INTERFACE_NAME,
  <crate::wayland_objects::zxdg_importer_v2::ZxdgImporterV2 as Constants>::INTERFACE_NAME,
  ```
- Test `hidden_globals_from_the_decision_table_are_hidden`: unchanged (no
  xdg-foreign entry). Test `allowed_globals_are_visible`: add
  `assert!(sandbox_may_see("zxdg_exporter_v2"));` and
  `assert!(sandbox_may_see("zxdg_importer_v2"));`.

### Tests (`src/wayland_objects/xdg_foreign_v2.rs`, `#[cfg(test)] mod tests`)

Header (keep all of it):
```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        clients::{ClientAction, ClientId},
        globals::{ClientClass, Global, Globals},
        protocol_generated::{
            Constants, NewId, WlSurfaceId, ZxdgExportedV2Id, ZxdgExporterV2Id,
            ZxdgImportedV2Id, ZxdgImporterV2Id,
        },
        runner::Model,
        state::ObjectId,
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{
            wl_surface::WlSurface,
            xdg_foreign::{
                exports_of, imports_of, testing::*, ExportedRef, ImportedRef,
                MAX_EXPORTS_PER_CLIENT, MAX_IMPORTS_PER_CLIENT,
            },
        },
        window::Toplevel,
    };
    use crate::wayland_objects::xdg_foreign::{export, import};
    // helpers and tests …
}
```
Helper `fn setup() -> (Fixture, ObjectId, ObjectId)`: `let mut f = Fixture::new();`
`let exporter = f.app.insert_object(&mut f.state, ZxdgExporterV2::new(ZxdgExporterV2Id::from(6))).0.object_id();`
`let importer = f.portal.insert_object(&mut f.state, ZxdgImporterV2::new(ZxdgImporterV2Id::from(7))).0.object_id();`
→ `(f, exporter, importer)`. All requests use the `testing` builders:
`f.export_req(exporter, 6, exported_wire, surface_wire)`,
`f.import_req(importer, 7, imported_wire, &handle)`,
`f.set_parent_of_req(Ver::V2, imported_wire, surface_wire)`,
`f.destroy_exported_req(Ver::V2, w)`, `f.destroy_imported_req(Ver::V2, w)`,
`f.handle(exported_wire)`, `f.exported_ref(Ver::V2, w)`. "link" below means
`export_req(.., 40, 20)`, `let h = f.handle(40)`, `import_req(.., 50, &h)`,
`set_parent_of_req(Ver::V2, 50, 20)`. Wires: exported 40, imported 50 (and 51).
Surface wire 20 is the app's root in `export_req` and the portal's root in
`set_parent_of_req` (same wire id, different clients, on purpose).

1. `both_globals_are_advertised_at_version_one` — `Globals::new()` +
   `initialize()` contains `ZxdgExporterV2::INTERFACE_NAME` and
   `ZxdgImporterV2::INTERFACE_NAME`; binding each (`state_for_tests`,
   `test_client_and_dispatcher(1)`, `global.bind(.., NewId::from(6), 1, ..)`) creates
   its object; `interface()` = `("zxdg_exporter_v2", 1)` / `("zxdg_importer_v2", 1)`.
2. `export_toplevel_sends_one_handle` — `export_req(.., 40, 20)` ok;
   `sent_strings(&f.dispatcher, 40, 0)` has one 32-char entry equal to
   `f.state.xdg_foreign.test_handle_of(f.exported_ref(Ver::V2, 40)).unwrap()`.
3. `exporting_a_surface_that_is_not_a_toplevel_is_invalid_surface` — the app inserts a
   role-less `WlSurface::new(WlSurfaceId::from(60), f.app.client_id(), 6)`;
   `export_req(.., 40, 60)` → `f.closed(APP)`, and
   `!f.app.contains_object(ZxdgExportedV2Id::from(40), &f.state)`.
4. `an_import_parents_the_portal_dialog` — link → `f.parent_of(f.p.window) ==
   Some(f.a.window)`; `queued_destroyed()` empty; neither client closed.
5. `an_unknown_handle_sends_destroyed` — `import_req(.., 50, "0123")`;
   `queued_destroyed().len() == 1`; `deliver_destroyed()` →
   `sent_count(&f.dispatcher, 50, 0) == 1`; `set_parent_of_req(Ver::V2, 50, 20)` ok,
   `!f.closed(PORTAL)`, `parent_of(p.window) == None`.
6. `set_parent_of_a_surface_that_is_not_a_toplevel_is_invalid_surface` — export,
   import (live); the portal inserts a role-less `WlSurface` 60;
   `set_parent_of_req(Ver::V2, 50, 60)` → `f.closed(PORTAL)`.
7. `destroying_the_exported_object_sends_destroyed_and_drops_the_link` — link;
   `destroy_exported_req(Ver::V2, 40)` → `parent_of(p.window) == None`;
   `deliver_destroyed()` → `sent_count(.., 50, 0) == 1`;
   `!f.app.contains_object(ZxdgExportedV2Id::from(40), &f.state)`.
8. `destroying_the_imported_object_keeps_the_export` — link;
   `destroy_imported_req(Ver::V2, 50)` → parent `None`, `queued_destroyed()` empty;
   `import_req(.., 51, &h)`, `set_parent_of_req(Ver::V2, 51, 20)` → parent `Some(a.window)`.
9. `destroying_the_exported_toplevel_sends_destroyed` — link; `f.destroy_app_toplevel()`
   → parent `None`; `deliver_destroyed()` → `sent_count(.., 50, 0) == 1`; then
   `destroy_exported_req(Ver::V2, 40)` ok and `!f.closed(APP)`.
10. `the_exporting_client_disconnecting_invalidates_imports` — link;
    `f.app.process(&mut f.state, ClientAction::Close, &mut f.dispatcher).unwrap()` →
    parent `None`; `deliver_destroyed()` → `sent_count(.., 50, 0) == 1` (exactly one,
    although both the toplevel and the exported disconnect hooks run).
11. `the_importing_client_disconnecting_forgets_its_imports` — link;
    `f.portal.process(&mut f.state, ClientAction::Close, &mut f.dispatcher).unwrap()` →
    `f.state.xdg_foreign.test_export_imports(&h)` empty and
    `imports_of(&f.state, ClientId::from_raw(PORTAL)) == 0`.
12. `sandboxed_clients_may_export_and_import` —
    `let class = ClientClass { xwayland: false, sandboxed: true };`
    `class.may_see(&ZxdgExporterV2Global)` and `class.may_see(&ZxdgImporterV2Global)` both true.
13. `too_many_exports_disconnect_with_no_memory` — fill with fake entries:
    `for wire in 0..MAX_EXPORTS_PER_CLIENT as u32 { export(&mut f.state, fake_exported(APP, 1000 + wire), f.a.toplevel, f.a.window); }`
    (`export` is imported by the header); `exports_of(.., APP) == MAX_EXPORTS_PER_CLIENT`;
    `export_req(.., 40, 20)` → `f.closed(APP)` and
    `!f.app.contains_object(ZxdgExportedV2Id::from(40), &f.state)`.
14. `too_many_imports_disconnect_with_no_memory` — `for wire in 0..MAX_IMPORTS_PER_CLIENT as u32 {
    import(&mut f.state, fake_imported(PORTAL, 1000 + wire), "nope"); }`; `import_req(.., 50, "nope")` → `f.closed(PORTAL)` and
    `!f.portal.contains_object(ZxdgImportedV2Id::from(50), &f.state)`.

**Done when:** build with no new warnings, tests green (including the updated
`security_context` tests); diff touches `src/wayland_objects/mod.rs`,
`src/wayland_objects/xdg_foreign_v2.rs`, `src/globals.rs`, `src/security_context.rs`.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise xdg-foreign v2 exporter and importer

Add zxdg_exporter_v2 and zxdg_importer_v2 on the shared registry. A portal
can import an app's handle and parent its dialog to the app's window; with
xdg_dialog_v1 and a link before the first commit, the dialog floats and is
centered there. A client may hold 1024 exports and 1024 imports. Both
globals are visible to sandboxed clients, as in Hyprland and sway.
```

---

## Phase 3 — v1 objects, globals, sandbox, ARCHITECTURE.md

**Goal:** `zxdg_exporter_v1` and `zxdg_importer_v1` are advertised and share
handles with v2.

### 3a. `src/wayland_objects/mod.rs`

- Add `pub mod xdg_foreign_v1;` right before `pub mod xdg_foreign_v2;`.
- Delete the four v1 `fake_obj!` lines (`zxdg_exporter_v1`, `zxdg_importer_v1`,
  `zxdg_exported_v1`, `zxdg_imported_v1`).
- Append four re-export modules exactly like phase 2a, with `v1` names, pointing at
  `super::xdg_foreign_v1::{ZxdgExporterV1, ZxdgImporterV1, ZxdgExportedV1, ZxdgImportedV1}`.

### 3b. New file `src/wayland_objects/xdg_foreign_v1.rs`

Copy `xdg_foreign_v2.rs` (code only, not tests) and apply exactly these changes:
- Every `V2` / `v2` in type, id, module and global names becomes `V1` / `v1`;
  `ExportedRef::V2` / `ImportedRef::V2` become `::V1`. Module doc: "`zxdg_exporter_v1` …".
- Request variants: `ExportToplevel { id, surface }` → `Export { id, surface }`;
  `ImportToplevel { id, handle }` → `Import { id, handle }`.
- v1 has no error enums. Both `protocol_violation_disconnect` calls use
  `crate::protocol_generated::wl_display::Error::InvalidObject as u32` (code 0,
  as mutter does on these objects); messages: `"export surface is not an xdg_toplevel"`
  and `"set_parent_of surface is not an xdg_toplevel"`. The two `NoMemory` cap
  checks stay exactly as in v2 (same constants, same `wl_display::Error::NoMemory`),
  messages unchanged. Keep every import (`zxdg_exporter_v1::Request` and
  `zxdg_imported_v1::Request` are still used).
- Check: `grep -n "V2\|v2" src/wayland_objects/xdg_foreign_v1.rs` prints nothing.
  (No line is meant to keep a v2 name; the cross-version tests below build v2
  objects through `crate::wayland_objects::xdg_foreign_v2::…` paths, so run the
  grep **before** adding the tests, or exclude the `mod tests` block.)

### 3c. `src/globals.rs`

Import `xdg_foreign_v1::{ZxdgExporterV1Global, ZxdgImporterV1Global},` and insert
`ZxdgExporterV1Global::new, ZxdgImporterV1Global::new,` at the end of the
`initialize` array (after the v2 entries).

### 3d. `src/security_context.rs`

- `SANDBOX_ALLOWED_INTERFACES`: insert, in this order, right after
  `"xdg_session_manager_v1",` (so before `"zxdg_exporter_v2",`):
  ```rust
  "zxdg_exporter_v1",
  "zxdg_importer_v1",
  ```
  The block then reads `xdg_session_manager_v1`, `zxdg_exporter_v1`,
  `zxdg_importer_v1`, `zxdg_exporter_v2`, `zxdg_importer_v2`.
- `the_allow_list_uses_generated_interface_names`: insert the matching two lines at
  the same position (before the v2 lines), same order:
  ```rust
  <crate::wayland_objects::zxdg_exporter_v1::ZxdgExporterV1 as Constants>::INTERFACE_NAME,
  <crate::wayland_objects::zxdg_importer_v1::ZxdgImporterV1 as Constants>::INTERFACE_NAME,
  ```
- `hidden_globals_from_the_decision_table_are_hidden`: unchanged.
  `allowed_globals_are_visible`: add `assert!(sandbox_may_see("zxdg_exporter_v1"));`
  and `assert!(sandbox_may_see("zxdg_importer_v1"));`.

### 3e. `ARCHITECTURE.md`

Append a **new top-level section** at the end of the file, numbered one more than
the highest `## N.` heading present at that time (do not renumber anything),
titled `## N. xdg-foreign`, with this content:

> `zxdg_exporter_v1`/`v2` and `zxdg_importer_v1`/`v2` are version-1 globals
> (`src/wayland_objects/xdg_foreign_v1.rs`, `xdg_foreign_v2.rs`); the registry and
> rules are `src/wayland_objects/xdg_foreign.rs`, held in `State::xdg_foreign`.
> Both versions share one registry, so a GTK3 (v1) handle can be imported by a
> GTK4 (v2) portal and the reverse.
>
> A handle is 128 bits from the OS RNG as 32 lowercase hex digits, unique among
> live exports, and never logged. Only the root of an `xdg_toplevel` may be
> exported; anything else is `invalid_surface` (v2) or `wl_display.invalid_object`
> on the v1 object. An unknown handle gives an inert import that is sent
> `destroyed`.
>
> `set_parent_of` writes the same `parent` / `parent_window` fields as
> `xdg_toplevel.set_parent`, marked with the import that set them. The last
> request wins: the child's own `set_parent` replaces the link, and a later
> `set_parent_of` replaces the child's own parent. A link that would make a cycle
> is ignored. Because the fields are shared, a cross-client parent has every
> effect of a same-client one: the zwlr foreign-toplevel `parent`, the xdg-dialog
> float-and-center rule (only for a toplevel that also has an `xdg_dialog_v1` and
> is linked before its first initial commit), IPC `Window.modal`, session restore.
> Neither kind affects stacking or focus.
>
> Destroying the `zxdg_exported`, destroying its `xdg_toplevel`, or the exporting
> client disconnecting ends the export: every import becomes inert, the links it
> set are removed, and `destroyed` is delivered through
> `ClientAction::XdgImportedDestroyed`. Destroying an import removes its links.
> Unmapping the child or the exported window changes nothing beyond what an unmap
> already does to a same-client parent. A client may hold 1024 exports and 1024
> imports; one more is `wl_display.no_memory`.
>
> Sandboxed clients see both exporters and importers, as in Hyprland and sway:
> portals must parent dialogs to Flatpak windows, and an importer can only parent
> its own windows to a window whose handle it was given.
>
> ### Manual check
>
> 1. `wayland-info` lists all four globals, also under `flatpak run`.
> 2. In a Flatpak app, open a file chooser through a GTK4 portal. The dialog
>    floats centered over the app window, and a zwlr taskbar shows it as the app
>    window's child. Close the app window: the dialog loses its parent.

### Tests (`xdg_foreign_v1.rs`, `#[cfg(test)] mod tests`)

Header (keep all of it):
```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        globals::{ClientClass, Global, Globals},
        protocol_generated::{
            Constants, NewId, WlSurfaceId, ZxdgExportedV1Id, ZxdgExporterV1Id,
            ZxdgImportedV1Id, ZxdgImporterV1Id, ZxdgExporterV2Id, ZxdgImporterV2Id,
        },
        state::ObjectId,
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{
            wl_surface::WlSurface,
            xdg_foreign::testing::*,
            xdg_foreign_v2::{ZxdgExporterV2, ZxdgImporterV2},
        },
        window::Toplevel,
    };
    // helpers and tests …
}
```
Helper `fn setup() -> (Fixture, [ObjectId; 4])`: `Fixture::new()`, then insert
`ZxdgExporterV1::new(ZxdgExporterV1Id::from(6))` (app), `ZxdgImporterV1::new(ZxdgImporterV1Id::from(7))`
(portal), `ZxdgExporterV2::new(ZxdgExporterV2Id::from(8))` (app),
`ZxdgImporterV2::new(ZxdgImporterV2Id::from(9))` (portal), each with
`client.insert_object(&mut f.state, …).0.object_id()`; return
`[exp_v1, imp_v1, exp_v2, imp_v2]`. Requests use the `testing` builders: e.g. a
v1 export is `f.export_req(exp_v1, 6, 40, 20)`, a v2 import is
`f.import_req(imp_v2, 9, 51, &h)`, a v1 `set_parent_of` is
`f.set_parent_of_req(Ver::V1, 50, 20)`, a v1 exported destroy is
`f.destroy_exported_req(Ver::V1, 40)`.
1. `both_v1_globals_are_advertised_at_version_one` — as phase 2 test 1, v1 names.
2. `export_sends_a_handle` — `sent_strings(.., 40, 0)` has one 32-char handle.
3. `exporting_a_surface_that_is_not_a_toplevel_disconnects` — role-less surface 60 → `closed(APP)`.
4. `a_v1_import_of_a_v2_handle_parents_the_dialog` — v2 export (wire 8) of surface 20
   as 40, v1 import (wire 7) as 50, v1 `set_parent_of(50, 20)` → `parent_of(p.window) == Some(a.window)`.
5. `a_v2_import_of_a_v1_handle_parents_the_dialog` — v1 export, v2 import (wire 9) as 51,
   v2 `set_parent_of(51, 20)` → linked.
6. `an_unknown_handle_sends_destroyed_on_v1` — `deliver_destroyed()` → `sent_count(.., 50, 0) == 1`.
7. `set_parent_of_a_surface_that_is_not_a_toplevel_disconnects` — `closed(PORTAL)`.
8. `destroying_a_v1_export_sends_destroyed_to_a_v2_import` — v1 export 40, v2 import 51,
   link; `destroy_exported(40)` (v1) → parent `None`; `deliver_destroyed()` →
   `sent_count(.., 51, 0) == 1`.
9. `sandboxed_clients_see_both_v1_globals` — as phase 2 test 12, v1 globals: both true.

**Done when:** build with no new warnings, tests green; diff touches
`src/wayland_objects/mod.rs`, `src/wayland_objects/xdg_foreign_v1.rs`,
`src/globals.rs`, `src/security_context.rs`, `ARCHITECTURE.md`.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise xdg-foreign v1 and document xdg-foreign

Add zxdg_exporter_v1 and zxdg_importer_v1 on the registry v2 uses, so GTK3
apps and portals interoperate with GTK4 ones. Sandboxed clients see both
globals. ARCHITECTURE.md describes handles, parent links and lifetimes.
```

---

## Open questions (implement the DEFAULT; answers may change it later)

- **Q1 — sandboxed import.** Settled by the user: importers are visible to
  sandboxed clients (Hyprland, sway). Accepted risk: a leaked handle lets a
  sandboxed app parent its own windows to another app's window.
- **Q2 — exported window unmaps.** DEFAULT: the export and its links stay
  (wlroots, Hyprland). Alternative: end the export and send `destroyed` (mutter).
- **Q3 — unmapped exported window at `set_parent_of`.** DEFAULT: link anyway
  (Hyprland; tema's own `set_parent` accepts unmapped parents). Alternative:
  treat it as a null parent (xdg-shell text, wlroots).
- **Q4 — v1 error code.** DEFAULT: `wl_display.invalid_object` (0) on the v1
  object (mutter). wlroots uses `-1`.
- **Q5 — cycle.** DEFAULT: ignored silently. Alternative: an error on the
  importer (its fault is unclear) or on the exporter's toplevel (wlroots).
- Not done, for same- and cross-client parents alike: stacking children above
  their parent, and the xdg-shell rule that an unmapped parent's children move to
  the grandparent.
