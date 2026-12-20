# `xdg-dialog-v1` — implementation plan

## Goal

Implement `xdg-dialog-v1` (`/usr/share/wayland-protocols/staging/xdg-dialog/xdg-dialog-v1.xml`)
as a version 1 global:

| Interface | Requests (opcode) | Errors |
|---|---|---|
| `xdg_wm_dialog_v1` | `destroy` (0), `get_xdg_dialog(id: new_id<xdg_dialog_v1>, toplevel: object<xdg_toplevel>)` (1) | `already_used` = 0 |
| `xdg_dialog_v1` | `destroy` (0), `set_modal` (1), `unset_modal` (2) | none |

No events in either interface.

What tema does with it:

1. The protocol objects exist, and the modal hint is stored on the toplevel (phase 1).
2. A toplevel that has an `xdg_dialog_v1` **and** a parent when it makes its first
   initial commit floats, and is centered over its parent when it first maps (phase 2).
3. IPC `Window` gets a `modal` field; `temactl focused-window` prints it; ARCHITECTURE.md
   documents the protocol (phase 3).

Modal is a **hint only**: tema never redirects focus, raises, blocks or dims for it.

**Prerequisite:** Phase 0 of `PROTOCOLS_PLAN.md` is done (generated types
`XdgWmDialogV1Id`, `XdgDialogV1Id`, modules `protocol_generated::xdg_wm_dialog_v1` /
`xdg_dialog_v1`, and the two `fake_obj!` stubs exist).

Do the phases **in order**, one commit per phase. After each: `cargo build` and
`cargo test` pass, with **no new compiler warnings**. Every design choice is made
below. Decisions marked **DEFAULT — Qn** are still open questions for the user:
**implement the DEFAULT; do not wait for an answer.** If the code differs from what
this plan says (a function is gone, a signature differs, a described block is not
near the given line), **stop and report** instead of improvising. Line numbers are
hints taken at commit `87edeac`; search for the quoted code.

Reference implementations (behavior only):
- mutter `~/github/mutter/src/wayland/meta-wayland-xdg-dialog.c`: dialog destroy
  frees the toplevel's dialog slot, so a new dialog may be created after.
- jay `~/github/jay/src/ifs/xdg_wm_dialog_v1.rs`, `.../xdg_toplevel/xdg_dialog_v1.rs`:
  stores the object only; `already_used` only while a dialog is attached.
- Hyprland `~/github/Hyprland/src/protocols/XDGDialog.cpp`: modal is a window property.
- sway `~/github/sway/sway/desktop/xdg_shell.c:228` floats every toplevel that has a
  parent (no xdg-dialog support).

---

## Decisions (settled, do not revisit)

**Protocol**
- `already_used` is raised on the `xdg_wm_dialog_v1` object (the spec lists it there)
  through `client.protocol_violation_disconnect(dispatcher, self.id.into(), xdg_wm_dialog_v1::Error::AlreadyUsed as u32, msg)`.
  It is raised only while the toplevel **currently** has a live `xdg_dialog_v1`.
  After the dialog object is destroyed a new one may be created (mutter, jay).
- `set_modal` / `unset_modal` apply immediately (not double-buffered; the spec ties
  them to no commit).
- `set_modal` without a parent is stored; it counts only while a parent is set
  (spec: "no effect on toplevels that are not attached to a parent").
- Destroying `xdg_dialog_v1` before the toplevel unapplies modal (spec). It does
  **not** re-tile a window that floated because it was a dialog.
- Destroying the toplevel makes the `xdg_dialog_v1` inert: later `set_modal` /
  `unset_modal` are ignored; its `destroy` only deletes the id.
- Destroying `xdg_wm_dialog_v1` does not affect dialogs created through it.

**Modal** (user answer to Q2)
- Modal is a hint only. It is stored on `XdgToplevel` and exposed through IPC.
  No focus redirect, no raise-with-parent, no input blocking, no dimming, no
  `State`-level index of modal windows.
- "Modal" as exposed = live `xdg_dialog_v1` + last request `set_modal` + parent set
  + the parent window still exists (`state.windows.contains_key(&parent)`).
- A parent that unmaps or is destroyed is **not** replaced by the grandparent; the
  dialog simply has no live parent (modal reads false while the parent is destroyed).

**Layout** — DEFAULT — Q1
- A toplevel floats at its initial commit when **all** hold:
  it has a live `xdg_dialog_v1` (modal or not); it has a parent
  (`parent.is_some()` and `parent_window.is_some()`); it has **never been mapped**
  (`mapped_once` false — `reset_configure_state`, `xdg_surface.rs:428`, re-runs the
  initial-commit branch after every unmap, so this guard is what makes the decision
  happen once); it did not request fullscreen (`XdgToplevel::is_fullscreen()` false);
  and its managed state is still `ManagedWindowMode::Tiled` and not fullscreen (a
  session restore or a toplevel drag that already floated / fullscreened it wins).
- A toplevel with a parent but **no** `xdg_dialog_v1` keeps today's behavior (tiles).
- `set_parent`, `set_modal`, dialog creation or destruction after that first initial
  commit never change floating/tiled; neither does a remap.
- A window floated by this rule is centered on the map that follows: over its
  parent's frame when the parent is mapped on the same workspace, otherwise over the
  usable bounds of its workspace's output; clamped into the usable bounds with the
  X11 `clamp_origin` rule. It keeps its client-chosen size (initial configure `0×0`).
  This mirrors X11 `place_floating` (`src/xwayland/xwm/window.rs:752-837`).
- A window tracked by a toplevel drag (`crate::input::toplevel_drag::tracks_root`) is
  never centered; the drag places it.

**Workspace** — DEFAULT — Q5
- The dialog is **not** moved to its parent's workspace (X11 parity). If the parent
  is on another workspace, the dialog is centered on its own workspace's output.

**X11** — DEFAULT — Q4
- X windows are untouched. `Toplevel::is_modal` defaults to `false`; only
  `XdgToplevel` overrides it.

**IPC** — DEFAULT — Q3
- `proto::Window` gets `#[serde(default)] pub modal: bool` (last field).
  `temactl focused-window` prints `  Modal: yes` after `Fullscreen:` only when true.
- `crate::ipc::mark_dirty` is called when a request changes the exposed modal value
  of a window (set_modal, unset_modal, dialog destroy, set_parent) and from every
  `xdg_toplevel.destroy` (a destroyed parent flips its dialog's modal to false; the
  call is coalesced and cheap).

---

## What already exists (reuse, do not rebuild)

- Global + manager template: `src/wayland_objects/xdg_toplevel_tag_manager_v1.rs`
  (global `:16-43`, manager `:45-113`, tests `closed` `:267`, `take_refreshes` `:254`,
  pattern test `a_tag_change_after_map_marks_dirty_and_a_repeat_does_not` `:302`).
  Destructor-object template: `src/wayland_objects/zwp_idle_inhibitor_v1.rs`.
- `client.resolve_or_disconnect(id, state, dispatcher)?` (`src/clients.rs:1092`),
  `client.insert_object(state, obj) -> (Resolved<Id>, ObjectId)`,
  `client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into())`,
  `client.protocol_violation_disconnect(...)` (`src/clients.rs:951`).
- Generated request shapes (after Phase 0): `xdg_wm_dialog_v1::Request::{Destroy, GetXdgDialog { id: XdgDialogV1Id, toplevel: XdgToplevelId }}`,
  `xdg_wm_dialog_v1::Error::AlreadyUsed`, `xdg_dialog_v1::Request::{Destroy, SetModal, UnsetModal}`
  (same shape as `zwp_idle_inhibit_manager_v1::Request::CreateInhibitor { id, surface }`).
  If the generated names differ, stop and report.
- Generated code resolves objects as `crate::wayland_objects::<interface>::<Type>`
  (that is what each `fake_obj!` entry provides). Re-export pattern: the
  `pub mod wp_color_manager_v1 { pub use … }` blocks in `src/wayland_objects/mod.rs`.
- `Toplevel` trait (`src/window.rs:83-126`), defaulted methods like `tag()` `:93`.
  `XdgToplevel`'s `impl Toplevel` (`src/wayland_objects/xdg_surface.rs:2063-2142`).
- `XdgToplevel` (`src/wayland_objects/xdg_surface.rs`, inside `pub mod xdg_toplevel`,
  path `crate::wayland_objects::xdg_surface::xdg_toplevel::XdgToplevel`):
  struct `:1004-1049` (`toplevel_drag` `:1021`, `parent` `:1022`, `parent_window`
  `:1023`, `mapped_once` `:1029`), `new` `:1072-1114`, `has_parent` `:1604`,
  `note_mapped` `:1768` (sets `mapped_once`), `is_fullscreen` `:1772`,
  `reset_on_unmap` `:1921` (clears `parent`, keeps `mapped_once`), `Destroy` handler
  `:2199-2261` (`release_toplevel_drag(...)` `:2230-2235`), `SetParent` `:2262-2287`.
- `XdgSurface::reset_configure_state` `:427-436` (sets `initial_commit_complete = false`
  on unmap). `XdgSurface::on_commit` initial toplevel branch `:653-741`: session
  restore `:677-701`, `initial_tiled_geometry` `:702-712` (`None` when not `Tiled`),
  `send_initial_configure` `:729-738` (`schedule_configure` = configure `0×0` for a
  fresh window). Calling `state.set_window_floating` there is already done by session
  restore (`src/session.rs:265`, comment `src/state.rs:3751`).
- `wl_surface` xdg map edge: `src/wayland_objects/wl_surface.rs:3123-3171`
  (`note_mapped` `:3134-3138`, `FocusNewToplevel` post action `:3163`,
  `ToplevelDragMapped` `:3166`). `PostWlSurface` enum `:87-105`, `execute` `:107-151`.
  Post actions run FIFO with nothing grabbed (`src/clients.rs:3221`).
- `crate::input::grab::place_grabbed_root(state, dispatcher, root, root_pos) -> bool`
  (`src/input/grab.rs:820`), used the same way by `toplevel_drag::on_mapped`
  (`src/input/toplevel_drag.rs:336`).
- Geometry: `state.committed_root_geometry(root)` (`src/state.rs:2210`), fields
  `layout_rect_global` / `root_pos` (`src/root_geometry.rs:39-46`). Usable bounds:
  `crate::wayland_objects::zwlr_layer_surface_v1::output_usable_bounds(state, output_id)`
  `.or_else(|| state.output_bounds(output_id))`; `state.workspace_output_id(ws)`.
- Windows: `state.windows` (`src/state.rs:1109`), `window_for_root`,
  `window_root_surface`, `window_role_object`, `window_is_mapped` (`:1558`),
  `managed_window_state(_mut)` (`:1384`, `:1388`), `crate::state::ManagedWindowMode`,
  `state.create_workspace`, `state.assign_window_to_workspace`, `state.set_window_floating`.
  Role downcast: `state.objects.try_get_mut(role).and_then(|object| object.downcast_mut::<T>())`
  (`src/xwayland/xwm/window.rs:915-919`).
- IPC: `proto::Window` (`src/ipc/proto.rs:97-114`), fixture `window()` `:345-358`,
  JSON expectations `:433`, `:455`, `:483`; `snapshot::focused_window`
  (`src/ipc/snapshot.rs:41-65`); `crate::ipc::mark_dirty` (`src/ipc/mod.rs:19`).
  `temactl`: `format_focused_window` (`src/bin/temactl.rs:338-358`), fixture
  `window()` `:902-915`, format test `:1220-1271`.
- Test fixtures to copy:
  - real toplevels through `xdg_surface.get_toplevel`: `open_toplevel` +
    `Opened` (`src/window.rs:241-300`) and `destroy_request` (`:302`).
  - a real map through the commit path with post actions drained:
    `Fixture` in `src/wayland_objects/xdg_toplevel_drag_v1.rs:258-645`
    (`new` `:271`, `dispatch` `:322`, `xdg` `:361`, `root_pos` `:365`,
    `bind_managed_window` `:370`, `link_xdg` `:384`, `refresh_geometry` `:482`,
    `add_mapped_toplevel` `:545-596`, `initial_configure_size` `:615-643`) and the
    test `a_new_window_maps_under_the_pointer_and_starts_floating` `:1295-1356`.
  - `crate::wayland_objects::wl_surface::test_commit_new_buffer` (`:4187-4217`):
    commit a new buffer and drain post actions.

---

## Phase 1 — Objects, modal hint, global

**Goal:** the global is advertised, dialogs attach to toplevels, `already_used` works,
the modal hint is stored. No layout or IPC change.

### 1a. `Toplevel` trait (`src/window.rs`)

After `fn icon(…)` (`:101-103`), add:
```rust
/// Parent window while this toplevel is a modal dialog (`xdg_dialog_v1`).
/// The parent may already be destroyed; callers check `State::windows`.
fn modal_parent(&self) -> Option<WindowId> {
    None
}
```

### 1b. `XdgToplevel` (`src/wayland_objects/xdg_surface.rs`)

1. Import `XdgDialogV1Id` from `crate::protocol_generated` in the `xdg_toplevel`
   module's `use` list (where `XdgToplevelDragV1Id` is imported).
2. Struct fields after `toplevel_drag` (`:1021`):
   ```rust
   /// Live `xdg_dialog_v1` for this toplevel.
   dialog: Option<Resolved<XdgDialogV1Id>>,
   /// The last request on that dialog was `set_modal`.
   dialog_modal: bool,
   ```
   and in `new` after `toplevel_drag: None,`: `dialog: None, dialog_modal: false,`.
3. Inherent methods, next to `has_parent` (`:1604`):
   ```rust
   pub(crate) fn dialog(&self) -> Option<Resolved<XdgDialogV1Id>> {
       self.dialog
   }

   pub(crate) fn attach_dialog(&mut self, dialog: Resolved<XdgDialogV1Id>) {
       self.dialog = Some(dialog);
       self.dialog_modal = false;
   }

   pub(crate) fn detach_dialog(&mut self) {
       self.dialog = None;
       self.dialog_modal = false;
   }

   pub(crate) fn set_dialog_modal(&mut self, modal: bool) {
       self.dialog_modal = modal;
   }

   /// Parent window while this toplevel is a modal dialog.
   pub(crate) fn dialog_modal_parent(&self) -> Option<WindowId> {
       if self.dialog.is_some() && self.dialog_modal && self.parent.is_some() {
           self.parent_window
       } else {
           None
       }
   }
   ```
4. In `impl Toplevel for XdgToplevel` (`:2063`), after `fn icon`:
   ```rust
   fn modal_parent(&self) -> Option<WindowId> {
       self.dialog_modal_parent()
   }
   ```
5. `Destroy` handler (`:2199`): right after the `release_toplevel_drag(...)` call
   (`:2230-2235`) insert:
   ```rust
   if let Some(dialog) = self.dialog.take() {
       if let Some(dialog) = dialog.try_ref_mut(state) {
           dialog.toplevel_destroyed();
       }
   }
   self.dialog_modal = false;
   // A dialog of this window may have been modal; IPC re-reads it.
   crate::ipc::mark_dirty(state, dispatcher);
   ```
6. `SetParent` handler (`:2262`): capture `let modal_before = self.dialog_modal_parent();`
   as the first statement of the arm (before `let parent = match …`), and after the
   `crate::capture::note_window_parent(...)` call append:
   ```rust
   if self.dialog_modal_parent() != modal_before {
       crate::ipc::mark_dirty(state, dispatcher);
   }
   ```

### 1c. New module `src/wayland_objects/xdg_dialog_v1.rs`

`src/wayland_objects/mod.rs`: add `pub mod xdg_dialog_v1;` in the alphabetical
`pub mod` list (between `xdg_activation_v1` and `xdg_popup`); delete the stub lines
`{ xdg_wm_dialog_v1, XdgWmDialogV1 },` and `{ xdg_dialog_v1, XdgDialogV1 },` from
`fake_obj!`; add at the end of `mod.rs`:
```rust
pub mod xdg_wm_dialog_v1 {
    pub use super::xdg_dialog_v1::XdgWmDialogV1;
}
```

File content:
```rust
//! `xdg_wm_dialog_v1` / `xdg_dialog_v1`. Modal is a stored hint. A dialog with a
//! parent floats at its first initial commit. See `XDG_DIALOG_PLAN.md`.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    globals::Global,
    object::{Object, RequestResult},
    protocol_generated::{
        xdg_dialog_v1, xdg_wm_dialog_v1, Constants, NewId, WaylandId, XdgDialogV1Id,
        XdgToplevelId, XdgWmDialogV1Id,
    },
    runner::Dispatcher,
    state::{GrabbedObject, State},
    wayland_objects::{wl_display::WlDisplay, xdg_surface::xdg_toplevel::XdgToplevel},
};

/// Advertised at version 1.
#[derive(Debug)]
pub struct XdgWmDialogV1Global;

impl XdgWmDialogV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for XdgWmDialogV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (XdgWmDialogV1::INTERFACE_NAME, XdgWmDialogV1::INTERFACE_VERSION)
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, XdgWmDialogV1::new(XdgWmDialogV1Id::from(id)));
    }
}

#[derive(Debug)]
pub struct XdgWmDialogV1 {
    id: XdgWmDialogV1Id,
}

impl XdgWmDialogV1 {
    pub(crate) fn new(id: XdgWmDialogV1Id) -> Self {
        Self { id }
    }
}

impl Object for XdgWmDialogV1 {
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
        use xdg_wm_dialog_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            GetXdgDialog { id, toplevel } => {
                let toplevel = client.resolve_or_disconnect(toplevel, state, dispatcher)?;
                if toplevel
                    .try_ref(state)
                    .is_some_and(|toplevel| toplevel.dialog().is_some())
                {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        xdg_wm_dialog_v1::Error::AlreadyUsed as u32,
                        "xdg_toplevel already has an xdg_dialog_v1",
                    );
                    return Ok(());
                }
                let (dialog, _) = client.insert_object(state, XdgDialogV1::new(id, toplevel));
                if let Some(toplevel) = toplevel.try_ref_mut(state) {
                    toplevel.attach_dialog(dialog);
                }
            }
        }
        Ok(())
    }
}

/// Ancillary object of one toplevel. Inert once that toplevel is destroyed.
#[derive(Debug)]
pub struct XdgDialogV1 {
    id: XdgDialogV1Id,
    toplevel: Option<Resolved<XdgToplevelId>>,
}

impl XdgDialogV1 {
    pub(crate) fn new(id: XdgDialogV1Id, toplevel: Resolved<XdgToplevelId>) -> Self {
        Self { id, toplevel: Some(toplevel) }
    }

    /// The toplevel is being destroyed; later requests do nothing.
    pub(crate) fn toplevel_destroyed(&mut self) {
        self.toplevel = None;
    }

    /// Apply `change` to the live toplevel; mark IPC dirty when the modal value changed.
    fn update_toplevel(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        change: impl FnOnce(&mut XdgToplevel),
    ) {
        let Some(toplevel) = self.toplevel else {
            return;
        };
        let Some(changed) = toplevel.try_ref_mut(state).map(|toplevel| {
            let before = toplevel.dialog_modal_parent();
            change(toplevel);
            toplevel.dialog_modal_parent() != before
        }) else {
            self.toplevel = None;
            return;
        };
        if changed {
            crate::ipc::mark_dirty(state, dispatcher);
        }
    }
}

impl Object for XdgDialogV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use xdg_dialog_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                self.update_toplevel(state, dispatcher, |toplevel| toplevel.detach_dialog());
                self.toplevel = None;
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            SetModal => {
                self.update_toplevel(state, dispatcher, |toplevel| {
                    toplevel.set_dialog_modal(true)
                });
            }
            UnsetModal => {
                self.update_toplevel(state, dispatcher, |toplevel| {
                    toplevel.set_dialog_modal(false)
                });
            }
        }
        Ok(())
    }
}
```
Notes: `Resolved::try_ref_mut` returns `Option<&mut XdgToplevel>` (tag manager:
`toplevel.try_ref_mut(state).map(|toplevel| toplevel.set_tag(value))`). Passing
`&mut ClientDispatcher` where `&mut Dispatcher` is expected works by deref coercion
(the tag manager passes it to `note_window_metadata`).

### 1d. Global

`src/globals.rs`: import `xdg_dialog_v1::XdgWmDialogV1Global` in the
`wayland_objects::{…}` list and add `XdgWmDialogV1Global::new,` to
`Globals::initialize` right after `XdgToplevelTagManagerV1Global::new,` (`:153`).

### Tests (`src/wayland_objects/xdg_dialog_v1.rs`, `#[cfg(test)] mod tests`)

Fixture `Fixture { state, client, dispatcher, manager: ObjectId, parent: Opened, child: Opened }`:
- `state_for_tests()`, `test_client_and_dispatcher(1)`.
- Copy `Opened` and `open_toplevel` from `src/window.rs:241-300` verbatim (with its
  imports). Open the parent with `(20, 21, 22)` and the child with `(30, 31, 32)`.
- Insert the manager: `client.insert_object(&mut state, XdgWmDialogV1::new(XdgWmDialogV1Id::from(6)))`.
- `dispatch(&mut self, object: ObjectId, wire: u32, request)`: copy
  `xdg_toplevel_drag_v1.rs` `Fixture::dispatch` (`:322-336`).
- `closed(&self)`: copy from `xdg_toplevel_tag_manager_v1.rs:267`.
- `toplevel_object(&self, wire: u32) -> ObjectId`:
  `self.client.resolve(XdgToplevelId::from(wire), &self.state).unwrap().object_id()`.
- `child_modal_parent(&self) -> Option<WindowId>`:
  `self.state.toplevel(self.child.window).unwrap().modal_parent()`.

Request builders (`RawEvent::new(object, opcode, arg_count)` + `raw_request_from_event`):
- `get_dialog(dialog, toplevel)`: object 6, opcode 1, 2 args,
  `event.id(XdgDialogV1Id::from(dialog)); event.id(XdgToplevelId::from(toplevel));`
  — dispatched on `manager`, wire 6.
- `set_modal(dialog)` opcode 1 / `unset_modal(dialog)` opcode 2 / `destroy(object)`
  opcode 0, no args — dispatched on the dialog's object id
  (`client.resolve(XdgDialogV1Id::from(dialog), &state).unwrap().object_id()`).
- `set_parent(child_wire, parent_wire)`: object `child_wire`, opcode 1, 1 arg,
  `event.id(XdgToplevelId::from(parent_wire))` (`0` = null), dispatched on
  `toplevel_object(child_wire)`.
- toplevel destroy: `destroy_request(XdgToplevelId::from(32))` copied from
  `src/window.rs:302`, dispatched on `toplevel_object(32)`.

Dialog wire id `40` (and `41`).

1. `the_dialog_global_is_advertised_at_version_one` — `Globals::initialize` contains
   `xdg_wm_dialog_v1`; binding creates the manager;
   `XdgWmDialogV1Global.interface() == ("xdg_wm_dialog_v1", 1)`.
2. `a_second_dialog_for_the_same_toplevel_is_already_used` — get 40 for 32 ok;
   get 41 for 32 returns `Ok(())` and `closed()` is true.
3. `a_new_dialog_is_allowed_after_the_old_one_is_destroyed` — get 40, destroy 40,
   get 41 → not closed; child toplevel's `dialog()` is the resolved 41.
4. `modal_counts_only_with_a_parent` — get 40; `set_modal(40)` →
   `child_modal_parent() == None`; `set_parent(32, 22)` → `Some(parent.window)`;
   `unset_modal(40)` → `None`; `set_modal(40)` → `Some`; `set_parent(32, 0)` → `None`.
5. `destroying_the_dialog_unapplies_modal` — set_parent, get, set_modal, destroy 40 →
   `None`, `dialog()` is `None`, not closed.
6. `destroying_the_toplevel_makes_the_dialog_inert` — set_parent, get, set_modal;
   destroy toplevel 32 → `Ok`; `set_modal(40)` → `Ok`, not closed; `destroy(40)` →
   `Ok`, not closed.
7. `destroying_the_manager_keeps_the_dialog` — get 40, destroy manager (object 6,
   opcode 0), set_parent, `set_modal(40)` → `Some(parent.window)`.
8. `an_unknown_toplevel_disconnects` — `get_dialog(40, 99)` is `Err`, closed.

**Done when:** build + tests green, no new warnings; diff touches `src/window.rs`,
`src/wayland_objects/xdg_surface.rs`, `src/wayland_objects/xdg_dialog_v1.rs`,
`src/wayland_objects/mod.rs`, `src/globals.rs`.

**Commit** (stage only this phase's files by name; message exactly):
```
Advertise xdg_wm_dialog_v1 and record the modal hint

Add the xdg_wm_dialog_v1 global and xdg_dialog_v1 objects. A dialog object
attaches to an xdg_toplevel, a second one fails with already_used, and
set_modal / unset_modal are stored on the window. Nothing acts on the hint
yet: placement and IPC come in the next commits.
```

---

## Phase 2 — Dialogs float at the first initial commit and center on map

### 2a. `XdgToplevel` additions (`src/wayland_objects/xdg_surface.rs`)

1. Field after `dialog_modal`: `/// Floated as a dialog; center on the next map.`
   `center_on_map: bool,` and `center_on_map: false,` in `new`.
2. Inherent methods, next to the phase 1 ones:
   ```rust
   /// A live `xdg_dialog_v1` and a parent: floats at the first initial commit.
   pub(crate) fn floats_as_dialog(&self) -> bool {
       self.dialog.is_some() && self.parent.is_some() && self.parent_window.is_some()
   }

   /// Parent window, `None` once `set_parent(null)` or an unmap cleared `parent`.
   pub(crate) fn dialog_parent_window(&self) -> Option<WindowId> {
       self.parent.and(self.parent_window)
   }

   pub(crate) fn has_mapped_once(&self) -> bool {
       self.mapped_once
   }

   pub(crate) fn set_center_on_map(&mut self, center: bool) {
       self.center_on_map = center;
   }

   pub(crate) fn take_center_on_map(&mut self) -> bool {
       std::mem::take(&mut self.center_on_map)
   }

   #[cfg(test)]
   pub(crate) fn test_center_on_map(&self) -> bool {
       self.center_on_map
   }
   ```

### 2b. Float decision (`XdgSurface::on_commit`)

In the `RoleObject::Toplevel(id)` initial-commit branch, insert **after** the
`let restored = restore.and_then(...);` statement (`:690-701`) and **before**
`let initial_tiled_geometry = ...` (`:702`):
```rust
// xdg-dialog: a never-mapped dialog with a parent floats. This branch runs
// again after every unmap; `has_mapped_once` keeps the decision to the first
// map. A session restore or toplevel drag that already placed it wins.
let dialog_window = id
    .try_ref(state)
    .filter(|toplevel| {
        toplevel.floats_as_dialog()
            && !toplevel.has_mapped_once()
            && !toplevel.is_fullscreen()
    })
    .map(|toplevel| toplevel.window())
    .filter(|window| {
        state.managed_window_state(*window).is_some_and(|managed| {
            managed.mode == crate::state::ManagedWindowMode::Tiled && !managed.fullscreen
        })
    });
if let Some(window) = dialog_window {
    state.set_window_floating(window, true);
    if let Some(toplevel) = id.try_ref_mut(state) {
        toplevel.set_center_on_map(true);
    }
}
```
Effect: `initial_root_geometry_for_surface` returns `None`, `take_window_floating_restore`
returns `None`, and `send_initial_configure` sends `0×0` via `schedule_configure`.
Nothing else in that branch changes.

### 2c. Centering on map

1. `src/wayland_objects/wl_surface.rs` `PostWlSurface` (`:87`): add
   ```rust
   PlaceDialog {
       root: Resolved<WlSurfaceId>,
   },
   ```
   and in `execute` the arm:
   ```rust
   PostWlSurface::PlaceDialog { root } => {
       crate::wayland_objects::xdg_dialog_v1::place_on_map(state, dispatcher, root);
   }
   ```
2. In the xdg map edge, insert immediately **before**
   `dispatcher.dispatch_post_action(PostWlSurface::FocusNewToplevel {` (`:3163`):
   ```rust
   dispatcher.dispatch_post_action(PostWlSurface::PlaceDialog {
       root: resolved_surface,
   });
   ```
   It is queued for every xdg toplevel map; `place_on_map` returns at once unless the
   toplevel's `center_on_map` is set. FIFO order puts it before focus and before
   `ToplevelDragMapped`.
3. `src/wayland_objects/xdg_dialog_v1.rs`: add `WlSurfaceId` to the
   `protocol_generated::{…}` import, then:
   ```rust
   /// Center a window floated as a dialog, once, on the map after that decision.
   pub(crate) fn place_on_map(
       state: &mut State,
       dispatcher: &mut Dispatcher,
       root: Resolved<WlSurfaceId>,
   ) {
       let Some(window) = state.window_for_root(root) else {
           return;
       };
       let Some(role) = state.window_role_object(window) else {
           return;
       };
       let Some((center, parent)) = state
           .objects
           .try_get_mut(role)
           .and_then(|object| object.downcast_mut::<XdgToplevel>())
           .map(|toplevel| (toplevel.take_center_on_map(), toplevel.dialog_parent_window()))
       else {
           return;
       };
       if !center || crate::input::toplevel_drag::tracks_root(state, root) {
           return;
       }
       let Some(managed) = state.managed_window_state(window) else {
           return;
       };
       if managed.mode != crate::state::ManagedWindowMode::Floating || managed.fullscreen {
           return;
       }
       let workspace_id = managed.workspace_id;
       let Some(output_id) = state.workspace_output_id(workspace_id) else {
           return;
       };
       let Some(bounds) =
           crate::wayland_objects::zwlr_layer_surface_v1::output_usable_bounds(state, output_id)
               .or_else(|| state.output_bounds(output_id))
       else {
           return;
       };
       let Some(geometry) = state.committed_root_geometry(root) else {
           return;
       };
       let anchor = parent
           .filter(|parent| {
               state.window_is_mapped(*parent)
                   && state
                       .managed_window_state(*parent)
                       .is_some_and(|managed| managed.workspace_id == workspace_id)
           })
           .and_then(|parent| state.window_root_surface(parent))
           .and_then(|parent_root| state.committed_root_geometry(parent_root))
           .map(|parent| parent.layout_rect_global)
           .unwrap_or(bounds);
       let frame = geometry.layout_rect_global;
       let x = clamp_origin(
           anchor.x + (anchor.width - frame.width) / 2,
           frame.width,
           bounds.x,
           bounds.width,
       );
       let y = clamp_origin(
           anchor.y + (anchor.height - frame.height) / 2,
           frame.height,
           bounds.y,
           bounds.height,
       );
       let root_pos = (geometry.root_pos.0 + x - frame.x, geometry.root_pos.1 + y - frame.y);
       crate::input::grab::place_grabbed_root(state, dispatcher, root, root_pos);
   }

   /// Same rule as X11 placement (`src/xwayland/xwm/window.rs` `clamp_origin`).
   fn clamp_origin(origin: i32, size: i32, bounds_origin: i32, bounds_size: i32) -> i32 {
       if bounds_size <= size {
           return bounds_origin;
       }
       origin.clamp(bounds_origin, bounds_origin + bounds_size - size)
   }
   ```
   The post action passes `&mut ClientDispatcher`; deref coercion gives `&mut Dispatcher`
   (same as `toplevel_drag::on_mapped`).

### Tests (append to `xdg_dialog_v1.rs` tests; second fixture `MapFixture`)

`MapFixture` is a trimmed copy of `xdg_toplevel_drag_v1.rs` `Fixture` (`:258-645`):
fields `state`, `client`, `dispatcher`, `manager: ObjectId`, `surface` (wl 12),
`window`, `toplevel` (xdg_toplevel 13 on xdg_surface 80); methods `new` (drop the
drag manager, data source and data device; insert `XdgWmDialogV1::new(XdgWmDialogV1Id::from(10))`
as `manager`), `dispatch`, `xdg`, `root_pos`, `bind_managed_window` (800×600 output),
`link_xdg`, `refresh_geometry`, `add_mapped_toplevel`, `initial_configure_size`.
Add:
- `make_dialog(&mut self)`: `get_dialog` on `manager` (wire 10): dialog 20, toplevel 13.
- `set_parent(&mut self, parent_wire: u32)`: request on `self.toplevel.object_id()`
  (wire 13), opcode 1, `event.id(XdgToplevelId::from(parent_wire))`.
- `map_child(&mut self)`: ack — `RawEvent::new(WaylandId::from(80), 4, 1)`,
  `uint(serial)` where `serial` is the last configure serial (use `1` for the first
  map, as the drag test does; for a later map read it as in `src/session.rs:671-684`
  `ack_initial_configure`, filtering object 80 opcode 0) — dispatched on
  `self.xdg().object_id()` wire 80; then
  `crate::wayland_objects::wl_surface::test_commit_new_buffer(&mut self.client, &mut self.state, &mut self.dispatcher, self.surface, 80, 60)`;
  then `self.refresh_geometry(self.surface)`.
- `unmap_child(&mut self)`: a null-buffer commit, written like `test_commit_new_buffer`:
  ```rust
  {
      let mut wl_surface = self.surface.grab(&mut self.state);
      wl_surface.pending.buffer = Some(None);
  }
  let mut client_dispatcher = self.client.test_dispatcher(&mut self.dispatcher);
  {
      let mut wl_surface = self.surface.grab(&mut self.state);
      wl_surface.on_commit(&mut self.client, &mut self.state, &mut client_dispatcher);
  }
  client_dispatcher.drain_post_actions(&mut self.client, &mut self.state);
  ```
  If `pending.buffer` is not `Option<Option<AttachedBuffer>>`, stop and report.
Setup order in each test: `new()` → `bind_managed_window()` → `link_xdg()` →
`let (parent, parent_window) = add_mapped_toplevel(40, 81, 41)` → as listed.
`ws` always means `state.managed_window_state(parent_window).unwrap().workspace_id`.
`c` means `state.committed_root_geometry(self.surface).unwrap().layout_rect_global`
after `map_child`.

1. `a_dialog_with_a_parent_floats_and_gets_a_zero_configure` — `set_parent(41)`,
   `make_dialog()`; `initial_configure_size() == Some((0, 0))`; child mode
   `Floating`; `test_center_on_map()` true.
2. `a_dialog_without_a_parent_tiles` — `make_dialog()` only; mode `Tiled`;
   `initial_configure_size() != Some((0, 0))`.
3. `a_parented_toplevel_without_a_dialog_tiles` — `set_parent(41)` only; mode `Tiled`.
4. `a_dialog_is_centered_over_its_parent_on_first_map` — first float and move the
   parent so "over the parent" differs from "over the output":
   `state.set_window_floating(parent_window, true)`;
   `crate::input::grab::place_grabbed_root(&mut state, &mut dispatcher, parent, (40, 50))`;
   `refresh_geometry(parent)`. Then `set_parent(41)`, `make_dialog()`,
   `initial_configure_size()`, `map_child()`. With
   `p = committed_root_geometry(parent).layout_rect_global` and
   `b = output_usable_bounds(&state, output).unwrap()` (output = the only output):
   `c.x == p.x + (p.width - c.width) / 2`, `c.y == p.y + (p.height - c.height) / 2`,
   and `c.x != b.x + (b.width - c.width) / 2` (assert the parent placement makes these
   differ; if the parent's size makes them equal, move it to `(10, 10)` instead and
   keep the assertion); `test_center_on_map()` is now false.
5. `a_dialog_whose_parent_is_elsewhere_is_centered_on_the_output` — before the child's
   initial commit: `let group = state.workspaces.try_get(ws).unwrap().group.unwrap();`
   `let other = state.create_workspace(Some(group), Some("other".to_string()));`
   `state.assign_window_to_workspace(parent_window, other);`. Then set_parent, dialog,
   initial commit, map. With `b` as above: `c.x == b.x + (b.width - c.width) / 2`,
   same for y.
6. `a_window_already_floating_is_not_recentered` — `set_parent(41)`, `make_dialog()`,
   set the child's managed `mode = ManagedWindowMode::Floating` before
   `initial_configure_size()`; `test_center_on_map()` stays false; `root_pos()` after
   `map_child()` equals `root_pos()` before it.
7. `a_remap_does_not_float_again` — `set_parent(41)`, `make_dialog()`,
   `initial_configure_size()`, `map_child()`; set the child's managed
   `mode = ManagedWindowMode::Tiled` (simulates the user tiling it); `unmap_child()`;
   `set_parent(41)` again (unmap cleared it); `initial_configure_size()` → child mode
   is still `Tiled` and `test_center_on_map()` is false.

**Done when:** build + tests green, no new warnings; existing `xdg_toplevel_drag_v1`
and `session` tests still pass.

**Commit** (stage only this phase's files by name; message exactly):
```
Float dialog toplevels and center them on their parent

A toplevel with an xdg_dialog_v1 object and a parent floats at its first
initial commit and is centered on its parent when it maps, if the parent is
visible. The decision is taken once: later commits and remaps never change
it, so a dialog the user tiled stays tiled.
```

---

## Phase 3 — IPC `modal`, `temactl`, ARCHITECTURE.md

1. `src/ipc/proto.rs` `Window` (`:97-114`): append after `icon`:
   ```rust
   /// Modal xdg dialog (`xdg_dialog_v1.set_modal` with a live parent). Absent on older clients.
   #[serde(default)]
   pub modal: bool,
   ```
   Fixture `window()` (`:345`): add `modal: false,`. In the three JSON strings at
   `:433`, `:455`, `:483`, replace the window object's closing `"icon":null}` with
   `"icon":null,"modal":false}`.
2. `src/ipc/snapshot.rs` `focused_window` (`:46-64`): add after `icon`:
   ```rust
   modal: state
       .toplevel(window)
       .and_then(|toplevel| toplevel.modal_parent())
       .is_some_and(|parent| state.windows.contains_key(&parent)),
   ```
   (`snapshot::build` runs from the IPC server, never inside a request handler, so
   `state.toplevel` cannot hit a grabbed object; `window_icon` in the same file
   already does this.)
3. `src/bin/temactl.rs` `format_focused_window`: after the `format!` block, before the
   `tag` line:
   ```rust
   if window.modal {
       text.push_str("  Modal: yes\n");
   }
   ```
   Fixture `window()` (`:902`): add `modal: false,`. Format test: add
   `let mut modal = window(); modal.modal = true;` and assert
   `format_focused_window(Some(&modal))` ends with `"  Fullscreen: no\n  Modal: yes\n"`.
4. `ARCHITECTURE.md`:
   - Section 26 (IPC), the paragraph starting `` `Window.tag`, `Window.description`,
     and `Window.icon` come from the xdg toplevel `` (≈`:1575`): append
     "`Window.modal` is true when the focused window is an xdg dialog with
     `set_modal` and a parent that still exists. `xdg_dialog_v1` requests and every
     `xdg_toplevel.destroy` mark the snapshot dirty."
   - Section 27 (≈`:1596`): change "Five version-1 globals" to "Six version-1 globals",
     add dialog to the list of globals registered in `src/globals.rs`, and add a
     subsection `### xdg-dialog-v1` stating: objects in
     `src/wayland_objects/xdg_dialog_v1.rs`; `already_used` only while a dialog is
     attached; modal is a stored hint exposed as IPC `Window.modal` (no focus or
     stacking effect); a never-mapped toplevel with a dialog and a parent floats at
     its initial commit and is centered over its parent (or its output) on the next
     map; remaps and later requests never change floating.

### Tests

1. Updated `proto.rs` JSON round trips; updated `temactl.rs` format test (above).
2. In `xdg_dialog_v1.rs` tests (phase-1 `Fixture`):
   `the_snapshot_reports_a_focused_modal_dialog` — set_parent(32, 22), get 40,
   set_modal; `crate::capture::map_window(&mut state, &mut dispatcher, w)` for both
   windows; `state.seat.keyboard_focus = Some(SurfaceFocus::new(child.root))` →
   `snapshot::build(&state).focused_window.unwrap().modal` is true; focus `parent.root`
   → `modal` false; destroy the parent toplevel (22) and focus the child again →
   `modal` false.
3. `a_modal_change_marks_dirty_and_a_repeat_does_not` (pattern of the tag test
   `:302`): set_parent, get 40, set_modal, map the child; then
   `state.ipc_enabled = true; take_refreshes(&mut fixture); state.ipc_dirty = false;`
   → `unset_modal(40)` → `take_refreshes == 1`; `state.ipc_dirty = false;` →
   `unset_modal(40)` again → `take_refreshes == 0`. (`take_refreshes` copied from the
   tag tests `:254`.)

**Done when:** build + tests green, no new warnings; diff touches `src/ipc/proto.rs`,
`src/ipc/snapshot.rs`, `src/bin/temactl.rs`, `src/wayland_objects/xdg_dialog_v1.rs`,
`ARCHITECTURE.md`.

**Commit** (stage only this phase's files by name; message exactly):
```
Report modal dialogs over IPC and in temactl

The IPC Window gains a modal field: true for an xdg dialog that called
set_modal and still has a live parent, false for X11 windows. temactl prints
it for the focused window, and ARCHITECTURE.md describes how tema handles
xdg-dialog (a hint only: no focus redirect, no raise).
```

---

## Open questions (implement the DEFAULT; answers may change it later)

- **Q1 — what floats.** DEFAULT: a never-mapped toplevel with an `xdg_dialog_v1` and a
  parent. Alternatives: only modal dialogs; every toplevel with a parent (sway, and
  tema's X11 rule for `WM_TRANSIENT_FOR`).
- **Q3 — IPC.** DEFAULT: `Window.modal` + `temactl` line. Alternative: no IPC change.
- **Q4 — X11.** DEFAULT: X windows report `modal = false` in IPC. Alternative: an X
  window with `_NET_WM_STATE_MODAL` + `WM_TRANSIENT_FOR` reports `modal = true`.
- **Q5 — workspace.** DEFAULT: the dialog opens on the workspace tema picks today and
  is centered on the output if the parent is elsewhere. Alternative: open it on the
  parent's workspace.
