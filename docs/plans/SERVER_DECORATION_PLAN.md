# KDE server-decoration (org_kde_kwin_server_decoration) — implementation plan

## Goal

Implement `org_kde_kwin_server_decoration_manager` (version 1) and
`org_kde_kwin_server_decoration` (version 1) so that GTK3 and Qt clients that
only speak the KDE protocol (or speak both) get the same decoration answer
tema already gives through xdg-decoration: server-side. Creating or releasing
a KDE decoration object feeds the same per-window decoration mode
(`XdgToplevel::decoration_mode`, used for the window clip) as
`zxdg_toplevel_decoration_v1`.

Spec: `protocols/wlr-protocols/unstable/server-decoration.xml`.

Round index: `PROTOCOLS_ROUND4_PLAN.md` (track C, plan 1 of 2;
`HYPRLAND_SURFACE_PLAN.md` comes after this one in the same worktree).
Prerequisite: the round's Phase 0 commit ("Generate Hyprland round 4 protocols
and KDE server-decoration") is in your branch: the generated types exist and
the two interfaces are `fake_obj!` stubs.

Three phases, in order, one commit each, tree green after each. Every design
choice is made below. If the code does not match what this plan describes,
STOP and report (`R3_EXECUTOR_RULES.md`). Line numbers are hints taken at
`9796077` + Phase 0; the quoted anchors are the truth.

Reference behaviour (not code):
- wlroots `~/github/wlroots/types/wlr_server_decoration.c`: `default_mode` on
  bind; `mode` on create; `request_mode` stores any value and echoes it (only
  when it changes); several objects per surface; surface destroy destroys the
  wlroots state but not the resource.
- sway `sway/server.c:328-335` (default mode `SERVER`), `sway/decoration.c`
  (a `mode` change re-arranges the view as CSD/SSD),
  `sway/desktop/xdg_shell.c:483-495` (at map, xdg-decoration wins when the
  view has one; otherwise the KDE mode decides; no object means CSD).
- Hyprland `src/protocols/ServerDecorationKDE.cpp`: `default_mode` = `SERVER`,
  `mode` = `SERVER` on create, `request_mode` answered with `SERVER` whatever
  the client asked, at most 4 replies per object ("don't start a tug of
  war"), several objects per surface, no effect on the window (Hyprland also
  always answers xdg-decoration with server-side).

---

## Generated names (from Phase 0, verify in `src/protocol_generated.rs`)

- Ids: `OrgKdeKwinServerDecorationManagerId`, `OrgKdeKwinServerDecorationId`.
- Module `org_kde_kwin_server_decoration_manager`:
  - `Request::Create { id: OrgKdeKwinServerDecorationId, surface: WlSurfaceId }`
    (wire opcode 0, args `id`, `surface`).
  - `Event::DefaultMode { mode: u32 }` (opcode 0).
  - `enum Mode { None = 0, Client = 1, Server = 2 }`.
  - No `Error` enum, no destructor request.
- Module `org_kde_kwin_server_decoration`:
  - `Request::Release` (opcode 0, destructor), `Request::RequestMode { mode: u32 }` (opcode 1).
  - `Event::Mode { mode: u32 }` (opcode 0).
  - `enum Mode { None = 0, Client = 1, Server = 2 }` (same values).
  - No `Error` enum.
- Both interfaces are version 1, so there is no `*_SINCE` constant.
- `INTERFACE_NAME`s: `"org_kde_kwin_server_decoration_manager"`,
  `"org_kde_kwin_server_decoration"`.
- The capitalised `Mode::None` variant would shadow `Option::None` if glob
  imported: the code below always writes the full path
  `org_kde_kwin_server_decoration::Mode::Server` and never
  `use …::Mode::*`. Do not add such a `use`.

These names were checked against the Phase 0 patch and compiled in a
prototype. If one differs or is missing, STOP and report.

---

## Decisions (settled, do not revisit)

**Policy: one policy for both decoration protocols**
- tema's policy is `State::xdg_decoration_mode_for_surface(negotiated: bool)`
  (`src/state.rs:3011`): a toplevel that negotiated gets `ServerSide`, one
  that did not gets `ClientSide`. This plan keeps that function and widens
  "negotiated": a toplevel negotiated when it has a
  `zxdg_toplevel_decoration_v1` **or** its `wl_surface` has at least one live
  `org_kde_kwin_server_decoration`. One helper computes it
  (`toplevel_negotiates_decoration`, Phase 2).
- `default_mode` (on bind) and the `mode` event (on create and in reply to
  `request_mode`) carry `policy_mode(state)`: the KDE encoding of
  `xdg_decoration_mode_for_surface(true)`, i.e. today always `Server` (2). If
  the policy ever changes, both protocols follow it.
- **`request_mode` never changes the answer (decided with the user).** A
  client asking `Client` (GTK3 header-bar apps) or `None` is answered
  `Server`, exactly like tema's xdg-decoration (`config.toml.example`: "A
  client that asks for client-side mode is still told to use server-side
  mode") and like Hyprland. The requested value is not stored and has no
  effect on the window. This knowingly deviates from the XML sentence "The
  server will acknowledge this by another event with the same mode", which
  KWin and wlroots/sway follow.
- **Accepted consequence for GTK3 header-bar (CSD) apps.** GTK3 has no
  xdg-decoration; when this global exists it creates a KDE object for every
  toplevel and sends `request_mode(Client)` when it draws its own header bar.
  Such a window, `ClientSide` today, becomes `ServerSide` as soon as the
  object exists: `WindowClip::Frame` hard-clips it to its rounded content box
  (the GTK client-side shadow outside the window geometry is cut), and the
  `ServerSide` mode is what root geometry and the pick/resize zones see
  (`root_geometry.rs`, `input/pick.rs`), as for any xdg-decoration window.
  GTK3 still draws its header bar (it ignores the answer), so the window shows
  both the header bar and tema's border. Do not "fix" this in the plan.
- `request_mode` with a value other than 0, 1, 2 is not an error (the XML
  defines no error enum); it is logged and answered like any other request.
- Feedback loop ("It's the responsibility of the server to prevent a
  feedback loop"): each object answers at most `MAX_MODE_REPLIES = 4`
  `request_mode`s (Hyprland's limit), then ignores further ones (debug log).
- "The server may change the default mode at any time" / "may emit this
  event at any time": tema never does (the policy is constant). A config
  reload does not touch it (there is no config for it).

**Precedence when a client uses both protocols on one toplevel**
- The window is `ServerSide` while **either** object lives. Destroying the
  xdg-decoration object (v1 at once, v2 on the next commit through
  `RevertUnnegotiatedDecoration`) does not revert to `ClientSide` while a KDE
  object lives; releasing the KDE object does not revert while the
  xdg-decoration object lives.
- A version 2 `zxdg_toplevel_decoration_v1` destroyed but not yet reverted
  (`XdgToplevel::decoration_revert_on_commit()` set, revert waits for the next
  commit) still counts as negotiated, so releasing the KDE object in that
  window does not revert early; the commit's `RevertUnnegotiatedDecoration`
  clears the flag first and then decides.
- Justification: sway lets xdg-decoration win and Hyprland ignores both, but
  both protocols always answer server-side in tema, so "xdg wins" and
  "either wins" give the same mode; the union is the only rule that never
  flips a window to client-side while the client still holds an object that
  was told server-side. The xdg-decoration `configure` events are unchanged
  (still sent only by xdg-decoration code), and the KDE `mode` is unchanged.

**What tema draws**
- Unchanged: every non-fullscreen window gets the `[decorations]` border and
  shadow whatever the mode (`config.toml.example` `[decorations.border]`).
  The mode only changes the clip (`State::root_surface_window_clip`,
  `src/state.rs:3090`): `ServerSide` → `WindowClip::Frame` (hard clip to the
  rounded content box), `ClientSide` → `WindowClip::Corners`. So a toplevel
  whose client created a KDE decoration is clipped like an xdg-decoration
  window. No config option, no `config.toml.example` change.

**Object model**
- The decoration object belongs to a `wl_surface`, not to a window.
  `WlSurface` gets `server_decorations: Vec<Resolved<OrgKdeKwinServerDecorationId>>`
  (same model as `idle_inhibitors`). The object stores
  `surface: Option<Resolved<WlSurfaceId>>`.
- `create` on a surface with no role yet (GTK3 creates it before
  `xdg_surface.get_toplevel`), or with a role that is not an xdg toplevel
  (popup, layer surface, subsurface, cursor, Xwayland `xwayland_surface_v1`),
  succeeds: the object answers `request_mode` and has no window effect. When
  that surface later gets an `xdg_toplevel`, the initial commit reads the
  surface list (Phase 2), so the initial configure already says server-side.
- Second `create` on the same surface: allowed (no error in the XML; wlroots
  and Hyprland allow it). Each object is in the list; the window stays
  server-side until the last one is released.
- `create` with an unknown surface id: `resolve_or_disconnect` disconnects
  the client, like every object argument in tema.
- `release`: detach from the surface (if still attached), re-apply the policy
  to the surface's toplevel (Phase 2), `delete_id`.
- Surface destroyed first: `WlSurface::delete_self` and
  `WlSurface::on_client_disconnect` detach every object (`surface = None`);
  the objects stay alive and inert (they still answer `request_mode`) until
  the client releases them. No event. No window refresh: the `xdg_toplevel`
  and `xdg_surface` must already be gone (xdg-shell requires destroying them
  before the `wl_surface`).
- Manager: version 1 has no destructor; the object lives until the client
  disconnects. Decoration objects do not depend on it.
- Client disconnect: each decoration detaches from its surface; nothing else.
- Xwayland: X clients never create this object; Xwayland's own toplevels are
  `ServerSide` already (`ARCHITECTURE.md` §21). An object created on an
  Xwayland-role surface is inert.
- Session lock, VT switch, multiple seats: no interaction (no input, no
  seat, no output in this protocol).
- Sandboxed clients: the global is **visible** (round decision; Hyprland
  whitelists it). Added to `SANDBOX_ALLOWED_INTERFACES`.

**Mode changes after the initial configure**
- `create` or `release` on a surface whose `xdg_toplevel` already finished
  its initial commit calls `XdgToplevel::schedule_decoration_mode(mode)`;
  when that reports a change, a normal `xdg_toplevel.configure` is scheduled
  (`XdgToplevel::schedule_configure`, the same call
  `revert_to_unnegotiated_mode` uses). The new mode applies when the client
  acks and commits, as for xdg-decoration. Before the initial commit only the
  pending mode is set; `XdgSurface::apply_commit` recomputes it anyway.

---

## What already exists (reuse, do not rebuild)

- Template global + surface-attached object + tests:
  `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs` (global, `Fixture`,
  `dispatch`, `closed`) and `src/wayland_objects/zwp_idle_inhibitor_v1.rs`
  (`detach`, `detach_destroyed_surface`, inert after surface destroy).
- xdg-decoration: `src/wayland_objects/zxdg_decoration_manager_v1.rs`,
  `src/wayland_objects/zxdg_toplevel_decoration_v1.rs`
  (`revert_to_unnegotiated_mode`, `queue_deferred_decoration_revert`,
  `RevertUnnegotiatedDecoration`).
- Policy: `State::xdg_decoration_mode_for_surface` (`src/state.rs:3011`).
  Its callers: `XdgSurface::apply_commit` initial-commit branch
  (`src/wayland_objects/xdg_surface.rs:780`), `Client::reconfigure_mapped_toplevel`
  (`src/clients.rs:3313`), the two revert paths in
  `zxdg_toplevel_decoration_v1.rs` (`:106`, `:173`), and
  `update_effective_mode` (always `true`, unchanged).
- `XdgToplevel` (module `xdg_toplevel` inside `src/wayland_objects/xdg_surface.rs`):
  `has_decoration_object`, `decoration_mode`, `decoration_mode_for_configure`,
  `schedule_decoration_mode`, `schedule_configure`,
  `configure_bounds_for_xdg_surface`, `xdg_surface`.
  `XdgSurface::wl_surface`, `toplevel_role`, `initial_commit_complete`;
  `WlSurface::xdg_surface`.
- `WlSurface` (`src/wayland_objects/wl_surface.rs`): fields `:379-385`,
  `new` initializers `:844-846`, `release_shortcuts_inhibitor` `:928`,
  `delete_self` (`self.release_shortcuts_inhibitor(state);` at `:4460`),
  `on_client_disconnect` (same call at `:4685`).
- Test helpers: `test_support::{state_for_tests, test_client_and_dispatcher,
  get_toplevel_request, test_output_drm0_wh}`,
  `XdgSurface::{test_set_initial_commit_complete, test_pending_configure_count,
  test_latest_pending_decoration_mode, test_commit}`,
  `Client::test_reconfigure_mapped_toplevels`, `WlSurface::test_map`,
  `crate::tiling::mark_workspace_dirty`.
- Sandbox list: `src/security_context.rs` `SANDBOX_ALLOWED_INTERFACES` and
  its tests `the_allow_list_uses_generated_interface_names`,
  `allowed_globals_are_visible`.

---

## Phase 1 — Objects, global, surface bookkeeping, sandbox visibility

**Goal:** the global is advertised (also to sandboxed clients); `default_mode`
and `mode` say `Server`; `request_mode` is answered (capped); objects attach
to and detach from their surface correctly. The window decoration mode is not
touched yet.

### 1a. `src/wayland_objects/mod.rs`
1. In the alphabetical module list, directly after the line
   `pub mod hyprland_ctm_control_manager_v1;` insert:
   ```rust
   pub mod org_kde_kwin_server_decoration;
   pub mod org_kde_kwin_server_decoration_manager;
   ```
   (The next existing line is `pub(crate) mod pointer_constraint;`.)
2. Inside `fake_obj! { … }`, under the comment
   `    // Round 4, track C (SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md)`,
   delete exactly these two lines (keep the comment and the two
   `hyprland_surface…` lines):
   ```rust
       { org_kde_kwin_server_decoration_manager, OrgKdeKwinServerDecorationManager },
       { org_kde_kwin_server_decoration, OrgKdeKwinServerDecoration },
   ```

### 1b. New file `src/wayland_objects/org_kde_kwin_server_decoration.rs`

Full content (Phase 2 replaces this file with a longer version):

```rust
//! `org_kde_kwin_server_decoration`: one per `create` request, on any `wl_surface`.
//!
//! The object is attached to its surface, not to a window: GTK3 creates it
//! before the surface has an `xdg_toplevel` role, and a surface may never get
//! one. Several objects may exist on one surface (the protocol has no error
//! for it). Surface destruction drops the association and leaves the object
//! inert until the client releases it, as wlroots does.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        org_kde_kwin_server_decoration, OrgKdeKwinServerDecorationId, WaylandId, WlSurfaceId,
    },
    state::{GrabbedObject, State},
    wayland_objects::{wl_display::WlDisplay, xdg_surface::xdg_toplevel::ToplevelDecorationMode},
};

/// `request_mode` gets a `mode` reply at most this many times per object, so a
/// client that keeps asking for another mode cannot start an endless loop
/// (the spec makes the server responsible for it). Hyprland stops after 4.
pub(crate) const MAX_MODE_REPLIES: u32 = 4;

/// The KDE `mode` value for tema's decoration policy. It is the mode
/// xdg-decoration sends to a client that negotiates, so both protocols agree.
pub(crate) fn policy_mode(state: &State) -> u32 {
    match state.xdg_decoration_mode_for_surface(true) {
        ToplevelDecorationMode::ServerSide => org_kde_kwin_server_decoration::Mode::Server as u32,
        ToplevelDecorationMode::ClientSide => org_kde_kwin_server_decoration::Mode::Client as u32,
    }
}

#[derive(Debug)]
pub struct OrgKdeKwinServerDecoration {
    id: OrgKdeKwinServerDecorationId,
    surface: Option<Resolved<WlSurfaceId>>,
    /// `mode` events sent in reply to `request_mode`.
    mode_replies: u32,
}

impl OrgKdeKwinServerDecoration {
    pub(crate) fn new(id: OrgKdeKwinServerDecorationId, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface: Some(surface), mode_replies: 0 }
    }

    #[cfg(test)]
    pub(crate) fn surface(&self) -> Option<Resolved<WlSurfaceId>> {
        self.surface
    }

    pub(crate) fn send_mode(&self, mode: u32, dispatcher: &mut ClientDispatcher) {
        self.send_event(org_kde_kwin_server_decoration::Event::Mode { mode }, dispatcher);
    }

    /// Drop the surface association. Returns the surface it was attached to.
    fn detach(&mut self, client: &Client, state: &mut State) -> Option<Resolved<WlSurfaceId>> {
        // Resolve first: the surface stays attached if this ever fails.
        let decoration = client.resolve(self.id, state)?;
        let surface = self.surface.take()?;
        if let Some(surface) = surface.try_ref_mut(state) {
            surface.remove_server_decoration(decoration);
        }
        Some(surface)
    }
}

/// The surface is going away. Drop every association without destroying the
/// client-owned decoration objects.
pub(crate) fn detach_destroyed_surface(
    decorations: Vec<Resolved<OrgKdeKwinServerDecorationId>>,
    state: &mut State,
) {
    for decoration in decorations {
        if let Some(decoration) = decoration.try_ref_mut(state) {
            decoration.surface = None;
        }
    }
}

impl Object for OrgKdeKwinServerDecoration {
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
        match client.parse::<Self>(req, dispatcher)? {
            org_kde_kwin_server_decoration::Request::Release => {
                self.detach(client, state);
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            org_kde_kwin_server_decoration::Request::RequestMode { mode } => {
                if self.mode_replies >= MAX_MODE_REPLIES {
                    log::debug!(
                        "kde server decoration {:?}: request_mode {} ignored after {} replies",
                        self.id,
                        mode,
                        MAX_MODE_REPLIES,
                    );
                    return Ok(());
                }
                self.mode_replies += 1;
                let reply = policy_mode(state);
                log::debug!(
                    "kde server decoration {:?}: request_mode {} answered with {}",
                    self.id,
                    mode,
                    reply,
                );
                self.send_mode(reply, dispatcher);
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
        self.detach(client, state);
    }
}
```

### 1c. New file `src/wayland_objects/org_kde_kwin_server_decoration_manager.rs`

Full content, tests included:

```rust
//! `org_kde_kwin_server_decoration_manager` (KDE server-decoration, version 1).
//!
//! The mode tema announces comes from the same policy as xdg-decoration
//! (`State::xdg_decoration_mode_for_surface`): a client that negotiates is
//! told to use server-side decorations.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        org_kde_kwin_server_decoration_manager, Constants, NewId, OrgKdeKwinServerDecorationId,
        OrgKdeKwinServerDecorationManagerId, WaylandId, WlSurfaceId,
    },
    state::{GrabbedObject, State},
    wayland_objects::org_kde_kwin_server_decoration::{policy_mode, OrgKdeKwinServerDecoration},
};

#[derive(Debug)]
pub struct OrgKdeKwinServerDecorationManagerGlobal;

impl OrgKdeKwinServerDecorationManagerGlobal {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for OrgKdeKwinServerDecorationManagerGlobal {
    fn interface(&self) -> (&'static str, u32) {
        (
            OrgKdeKwinServerDecorationManager::INTERFACE_NAME,
            OrgKdeKwinServerDecorationManager::INTERFACE_VERSION,
        )
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        let mode = policy_mode(state);
        let (_, manager) = client.insert_object(
            state,
            OrgKdeKwinServerDecorationManager { id: OrgKdeKwinServerDecorationManagerId::from(id) },
        );
        manager.send_event(
            org_kde_kwin_server_decoration_manager::Event::DefaultMode { mode },
            dispatcher,
        );
    }
}

/// Version 1 has no destructor: the manager lives until the client disconnects.
#[derive(Debug)]
pub struct OrgKdeKwinServerDecorationManager {
    id: OrgKdeKwinServerDecorationManagerId,
}

impl Object for OrgKdeKwinServerDecorationManager {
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
        match client.parse::<Self>(req, dispatcher)? {
            org_kde_kwin_server_decoration_manager::Request::Create { id, surface } => {
                let id = OrgKdeKwinServerDecorationId::from(id);
                let surface =
                    client.resolve_or_disconnect(WlSurfaceId::from(surface), state, dispatcher)?;
                let mode = policy_mode(state);
                let (decoration, decoration_ref) =
                    client.insert_object(state, OrgKdeKwinServerDecoration::new(id, surface));
                decoration_ref.send_mode(mode, dispatcher);
                surface
                    .try_ref_mut(state)
                    .expect("server decoration surface")
                    .add_server_decoration(decoration);
                log::debug!(
                    "kde server decoration client={:?} surface={:?} mode={}",
                    client.client_id(),
                    surface,
                    mode,
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientAction, ClientId, ClientManagerAction, RawRequest},
        globals::{Global, Globals},
        io_uring::model::IoUringAction,
        object::{Object, RequestResult},
        protocol_generated::{
            Constants, NewId, OrgKdeKwinServerDecorationId, OrgKdeKwinServerDecorationManagerId,
            WlSurfaceId,
        },
        runner::{Dispatcher, Model},
        state::{ObjectId, State},
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{
            org_kde_kwin_server_decoration::{OrgKdeKwinServerDecoration, MAX_MODE_REPLIES},
            wl_surface::WlSurface,
        },
    };

    use super::{OrgKdeKwinServerDecorationManager, OrgKdeKwinServerDecorationManagerGlobal};

    /// `org_kde_kwin_server_decoration_manager.mode.Server` / `.Client` on the wire.
    const SERVER: u32 = 2;
    const CLIENT: u32 = 1;

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: Dispatcher,
        surface: crate::clients::Resolved<WlSurfaceId>,
        manager: crate::clients::Resolved<OrgKdeKwinServerDecorationManagerId>,
    }

    /// Client 1, `wl_surface` 5, manager 6 (inserted directly: no `default_mode` queued).
    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        let (surface, _) = client
            .insert_object(&mut state, WlSurface::new(WlSurfaceId::from(5), client.client_id(), 6));
        let (manager, _) = client.insert_object(
            &mut state,
            OrgKdeKwinServerDecorationManager { id: OrgKdeKwinServerDecorationManagerId::from(6) },
        );
        Fixture { state, client, dispatcher, surface, manager }
    }

    fn request(object_id: u32, request_id: u16, words: &[u32]) -> RawRequest<'static> {
        RawRequest {
            object_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        }
    }

    fn dispatch(
        fixture: &mut Fixture,
        object: ObjectId,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let request = request(wire_id, request_id, words);
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        fixture.state.objects.grab(object).on(
            &mut fixture.client,
            &mut fixture.state,
            request,
            &mut client_dispatcher,
        )
    }

    /// `create(id, surface 5)` on manager 6 (opcode 0).
    fn create(fixture: &mut Fixture, id: u32) -> RequestResult {
        let manager = fixture.manager.object_id();
        dispatch(fixture, manager, 6, 0, &[id, 5])
    }

    fn decoration_object(fixture: &Fixture, id: u32) -> ObjectId {
        fixture
            .client
            .resolve(OrgKdeKwinServerDecorationId::from(id), &fixture.state)
            .expect("decoration object")
            .object_id()
    }

    /// `request_mode(mode)` on decoration `id` (opcode 1).
    fn request_mode(fixture: &mut Fixture, id: u32, mode: u32) -> RequestResult {
        let object = decoration_object(fixture, id);
        dispatch(fixture, object, id, 1, &[mode])
    }

    /// `release` on decoration `id` (opcode 0).
    fn release(fixture: &mut Fixture, id: u32) -> RequestResult {
        let object = decoration_object(fixture, id);
        dispatch(fixture, object, id, 0, &[])
    }

    fn has_decoration(fixture: &Fixture, id: u32) -> bool {
        fixture
            .client
            .contains_object(OrgKdeKwinServerDecorationId::from(id), &fixture.state)
    }

    fn surface_decorations(fixture: &Fixture) -> usize {
        fixture
            .surface
            .rref(&fixture.state)
            .server_decorations()
            .len()
    }

    /// Copy of `sent_events` in `xdg_toplevel_icon_manager_v1.rs` tests:
    /// `(object, opcode, arg0, arg1)` of every queued message.
    fn sent(dispatcher: &Dispatcher) -> Vec<(u32, u32, u32, u32)> {
        let mut sent = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            let IoUringAction::Sendmsg { buffer, .. } = action else {
                return;
            };
            if buffer.len() < 8 {
                return;
            }
            let object = u32::from_ne_bytes(buffer[0..4].try_into().unwrap());
            let opcode = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff;
            let arg = if buffer.len() >= 12 {
                u32::from_ne_bytes(buffer[8..12].try_into().unwrap())
            } else {
                0
            };
            let second = if buffer.len() >= 16 {
                u32::from_ne_bytes(buffer[12..16].try_into().unwrap())
            } else {
                0
            };
            sent.push((object, opcode, arg, second));
        });
        sent
    }

    fn closed(fixture: &Fixture) -> bool {
        fixture.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        })
    }

    #[test]
    fn the_global_is_advertised_at_version_one_and_sends_server_as_default_mode() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(OrgKdeKwinServerDecorationManager::INTERFACE_NAME));
        assert_eq!(
            OrgKdeKwinServerDecorationManagerGlobal.interface(),
            ("org_kde_kwin_server_decoration_manager", 1)
        );

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let mut global = OrgKdeKwinServerDecorationManagerGlobal;
            global.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
        }
        assert!(client.contains_object(OrgKdeKwinServerDecorationManagerId::from(6), &state));
        // default_mode (opcode 0) on the manager, value Server.
        assert_eq!(sent(&dispatcher), vec![(6, 0, SERVER, 0)]);
    }

    #[test]
    fn create_attaches_the_decoration_and_sends_server_mode() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7).unwrap();
        assert!(has_decoration(&fixture, 7));
        assert_eq!(surface_decorations(&fixture), 1);
        let object = decoration_object(&fixture, 7);
        assert_eq!(
            fixture
                .state
                .objects
                .try_ref_object::<OrgKdeKwinServerDecoration>(object)
                .unwrap()
                .surface(),
            Some(fixture.surface)
        );
        // mode (opcode 0) on the new object, value Server.
        assert_eq!(sent(&fixture.dispatcher), vec![(7, 0, SERVER, 0)]);
        assert!(!closed(&fixture));
    }

    #[test]
    fn request_mode_is_answered_with_server_whatever_the_client_asks() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7).unwrap();
        request_mode(&mut fixture, 7, CLIENT).unwrap();
        request_mode(&mut fixture, 7, SERVER).unwrap();
        request_mode(&mut fixture, 7, 0).unwrap();
        assert_eq!(
            sent(&fixture.dispatcher),
            vec![(7, 0, SERVER, 0), (7, 0, SERVER, 0), (7, 0, SERVER, 0), (7, 0, SERVER, 0)]
        );
        assert!(!closed(&fixture));
    }

    #[test]
    fn an_unknown_mode_value_is_answered_without_an_error() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7).unwrap();
        request_mode(&mut fixture, 7, 99).unwrap();
        assert_eq!(sent(&fixture.dispatcher), vec![(7, 0, SERVER, 0), (7, 0, SERVER, 0)]);
        assert!(!closed(&fixture));
    }

    #[test]
    fn request_mode_replies_stop_after_the_cap() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7).unwrap();
        for _ in 0..MAX_MODE_REPLIES + 3 {
            request_mode(&mut fixture, 7, CLIENT).unwrap();
        }
        let replies = sent(&fixture.dispatcher)
            .into_iter()
            .filter(|event| *event == (7, 0, SERVER, 0))
            .count();
        // One `mode` at creation, then MAX_MODE_REPLIES replies.
        assert_eq!(replies, 1 + MAX_MODE_REPLIES as usize);
        assert!(!closed(&fixture));
    }

    #[test]
    fn a_second_create_on_the_same_surface_is_allowed() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7).unwrap();
        create(&mut fixture, 8).unwrap();
        assert!(has_decoration(&fixture, 7));
        assert!(has_decoration(&fixture, 8));
        assert_eq!(surface_decorations(&fixture), 2);
        assert!(!closed(&fixture));

        release(&mut fixture, 7).unwrap();
        assert!(!has_decoration(&fixture, 7));
        assert_eq!(surface_decorations(&fixture), 1);
        assert_eq!(
            fixture.surface.rref(&fixture.state).server_decorations()[0],
            fixture
                .client
                .resolve(OrgKdeKwinServerDecorationId::from(8), &fixture.state)
                .unwrap()
        );
    }

    #[test]
    fn release_detaches_and_deletes_the_object() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7).unwrap();
        release(&mut fixture, 7).unwrap();
        assert!(!has_decoration(&fixture, 7));
        assert_eq!(surface_decorations(&fixture), 0);
        // wl_display.delete_id(7): object 1, opcode 1, arg 7.
        assert!(sent(&fixture.dispatcher).contains(&(1, 1, 7, 0)));
        assert!(!closed(&fixture));
    }

    #[test]
    fn an_unknown_surface_disconnects_without_a_decoration() {
        let mut fixture = new_fixture();
        let manager = fixture.manager.object_id();
        let result = dispatch(&mut fixture, manager, 6, 0, &[7, 99]);
        assert!(result.is_err());
        assert!(!has_decoration(&fixture, 7));
        assert_eq!(surface_decorations(&fixture), 0);
        assert!(!sent(&fixture.dispatcher)
            .iter()
            .any(|(object, ..)| *object == 7));
        assert!(closed(&fixture));
    }

    #[test]
    fn destroying_the_surface_leaves_an_inert_decoration() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7).unwrap();
        {
            let mut surface = fixture
                .state
                .objects
                .grab_object::<WlSurface>(fixture.surface.object_id());
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
            surface.delete_self(&mut fixture.client, &mut fixture.state, &mut client_dispatcher);
            client_dispatcher.drain_post_actions(&mut fixture.client, &mut fixture.state);
        }
        let object = decoration_object(&fixture, 7);
        assert!(fixture
            .state
            .objects
            .try_ref_object::<OrgKdeKwinServerDecoration>(object)
            .unwrap()
            .surface()
            .is_none());
        // The inert object still answers request_mode and can be released.
        request_mode(&mut fixture, 7, CLIENT).unwrap();
        release(&mut fixture, 7).unwrap();
        assert!(!has_decoration(&fixture, 7));
        assert!(!closed(&fixture));
    }

    #[test]
    fn client_disconnect_drops_the_association_and_the_objects() {
        let mut fixture = new_fixture();
        create(&mut fixture, 7).unwrap();
        let object = decoration_object(&fixture, 7);
        {
            let mut decoration = fixture
                .state
                .objects
                .try_grab_object::<OrgKdeKwinServerDecoration>(object)
                .unwrap();
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
            decoration.on_client_disconnect(
                &mut fixture.client,
                &mut fixture.state,
                &mut client_dispatcher,
            );
        }
        assert_eq!(surface_decorations(&fixture), 0);

        fixture
            .client
            .process(&mut fixture.state, ClientAction::Close, &mut fixture.dispatcher)
            .unwrap();
        assert!(!has_decoration(&fixture, 7));
        assert!(!fixture
            .client
            .contains_object(OrgKdeKwinServerDecorationManagerId::from(6), &fixture.state));
        assert!(!fixture
            .client
            .contains_object(WlSurfaceId::from(5), &fixture.state));
    }
}
```

Notes on the tests (each fails without this phase because the types and the
global do not exist; the assertions also pin the behaviour):
- `sent` decodes `(object, opcode, arg0, arg1)` of every queued message.
  `default_mode` is `(6, 0, 2, 0)`, `mode` on decoration 7 is `(7, 0, 2, 0)`,
  `wl_display.delete_id(7)` is `(1, 1, 7, 0)`.
- The fixture inserts the manager directly, so no `default_mode` is queued in
  the other tests.
- The fixture surface 5 has no role, so every Phase 1 test also covers
  `create`/`release` on a role-less surface (GTK3 creates the object before
  `get_toplevel`). Phase 2 adds an explicit no-window test, including a popup.
- `detach` resolves its own id before taking `surface`, so a failed resolve
  never leaves a stale entry in the surface list.

### 1d. `src/wayland_objects/wl_surface.rs`
1. Field. Anchor (in `pub struct WlSurface`, `:384`):
   ```rust
       shortcuts_inhibit_denied: BTreeSet<crate::seats::SeatId>,
   ```
   Insert directly after it:
   ```rust
       /// Live `org_kde_kwin_server_decoration` objects created on this surface.
       server_decorations: Vec<Resolved<crate::protocol_generated::OrgKdeKwinServerDecorationId>>,
   ```
2. Initializer. Anchor (in `WlSurface::new`, `:846`):
   ```rust
               shortcuts_inhibit_denied: BTreeSet::new(),
   ```
   Insert directly after it:
   ```rust
               server_decorations: Vec::new(),
   ```
3. Methods. Anchor (`:928-935`), the whole function:
   ```rust
       fn release_shortcuts_inhibitor(&mut self, state: &mut State) {
           for inhibitor in std::mem::take(&mut self.shortcuts_inhibitors).into_values() {
               crate::wayland_objects::zwp_keyboard_shortcuts_inhibitor_v1::detach_destroyed_surface(
                   Some(inhibitor),
                   state,
               );
           }
       }
   ```
   Insert directly after its closing `}` (one blank line before):
   ```rust

       pub(crate) fn add_server_decoration(
           &mut self,
           decoration: Resolved<crate::protocol_generated::OrgKdeKwinServerDecorationId>,
       ) {
           self.server_decorations.push(decoration);
       }

       pub(crate) fn remove_server_decoration(
           &mut self,
           decoration: Resolved<crate::protocol_generated::OrgKdeKwinServerDecorationId>,
       ) {
           self.server_decorations
               .retain(|existing| *existing != decoration);
       }

       #[cfg(test)]
       pub(crate) fn server_decorations(
           &self,
       ) -> &[Resolved<crate::protocol_generated::OrgKdeKwinServerDecorationId>] {
           &self.server_decorations
       }

       fn release_server_decorations(&mut self, state: &mut State) {
           crate::wayland_objects::org_kde_kwin_server_decoration::detach_destroyed_surface(
               std::mem::take(&mut self.server_decorations),
               state,
           );
       }
   ```
4. The line `        self.release_shortcuts_inhibitor(state);` appears exactly
   twice (in `delete_self` `:4460` and in `on_client_disconnect` `:4685`).
   After **each** of them insert the line:
   ```rust
           self.release_server_decorations(state);
   ```
   If the count is not exactly 2, STOP.

### 1e. `src/globals.rs`
1. In the `use crate::{ … wayland_objects::{ … } }` list, directly after
   `        ext_workspace_manager_v1::ExtWorkspaceManagerV1Global,` insert:
   ```rust
           org_kde_kwin_server_decoration_manager::OrgKdeKwinServerDecorationManagerGlobal,
   ```
2. In `Globals::initialize`, directly after the marker line
   `            // Round 4, track C: SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md`
   insert (12 spaces), so it is the line right above the list's closing `] {`:
   ```rust
               OrgKdeKwinServerDecorationManagerGlobal::new,
   ```

### 1f. `src/security_context.rs`
1. In `SANDBOX_ALLOWED_INTERFACES`, `// shell` group, directly after
   `    "zxdg_decoration_manager_v1",` insert:
   ```rust
       "org_kde_kwin_server_decoration_manager",
   ```
2. In test `the_allow_list_uses_generated_interface_names`, directly after the line
   `            <crate::wayland_objects::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1 as Constants>::INTERFACE_NAME,`
   insert:
   ```rust
               <crate::wayland_objects::org_kde_kwin_server_decoration_manager::OrgKdeKwinServerDecorationManager as Constants>::INTERFACE_NAME,
   ```
   (The test compares the two lists in order, so the position must match 1.)
3. In test `allowed_globals_are_visible`, directly after
   `        assert!(sandbox_may_see("zwp_input_timestamps_manager_v1"));` insert:
   ```rust
           assert!(sandbox_may_see("org_kde_kwin_server_decoration_manager"));
   ```

**Done when:**
- `cargo fmt`, then `cargo fmt -- --check` passes.
- `cargo build` prints no warning.
- `cargo test org_kde_kwin` → 10 passed, 0 failed.
- `cargo test security_context` → all pass.
- full `cargo test`: only the known failures (`R3_EXECUTOR_RULES.md`).
- `rg -n 'org_kde_kwin_server_decoration' src/wayland_objects/mod.rs` shows the
  two `pub mod` lines and no `fake_obj!` line.
- `rg -n 'OrgKdeKwinServerDecorationManagerGlobal::new' src/globals.rs` → 1 hit.
- `rg -c 'release_server_decorations\(state\)' src/wayland_objects/wl_surface.rs` → `2`.
- `git status --short | grep -v '^??'` lists exactly `src/globals.rs`,
  `src/security_context.rs`, `src/wayland_objects/mod.rs`,
  `src/wayland_objects/wl_surface.rs`, and the two new files appear as `??`.

**Commit** (stage exactly these six files by name:
`src/wayland_objects/org_kde_kwin_server_decoration.rs`,
`src/wayland_objects/org_kde_kwin_server_decoration_manager.rs`,
`src/wayland_objects/mod.rs`, `src/wayland_objects/wl_surface.rs`,
`src/globals.rs`, `src/security_context.rs`; message exactly):
```
Advertise KDE server-decoration and track its objects

Add the org_kde_kwin_server_decoration_manager global, visible to
sandboxed clients. default_mode and every mode event say Server, the
same answer tema gives through xdg-decoration; request_mode is answered
with it at most four times per object. Objects attach to their
wl_surface and go inert when it is destroyed. Window decoration modes
are not affected yet.
```

---

## Phase 2 — Feed the KDE decoration into the window decoration mode

**Goal:** a toplevel whose `wl_surface` has a live KDE decoration is
`ServerSide`, exactly like one with an xdg-decoration object: at its initial
configure, after a later `create`/`release`, in compositor reconfigures, and
when its xdg-decoration object is destroyed.

### 2a. Replace the whole content of `src/wayland_objects/org_kde_kwin_server_decoration.rs`

New full content (adds `surface_has_server_decoration`,
`toplevel_negotiates_decoration` (true for an xdg-decoration object, a
pending version 2 revert, or a live KDE object), `refresh_toplevel_decoration`,
and the refresh in `Release`):

```rust
//! `org_kde_kwin_server_decoration`: one per `create` request, on any `wl_surface`.
//!
//! The object is attached to its surface, not to a window: GTK3 creates it
//! before the surface has an `xdg_toplevel` role, and a surface may never get
//! one. Several objects may exist on one surface (the protocol has no error
//! for it). Surface destruction drops the association and leaves the object
//! inert until the client releases it, as wlroots does.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        org_kde_kwin_server_decoration, OrgKdeKwinServerDecorationId, WaylandId, WlSurfaceId,
        XdgToplevelId,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        wl_display::WlDisplay,
        xdg_surface::xdg_toplevel::{ToplevelDecorationMode, XdgToplevel},
    },
};

/// `request_mode` gets a `mode` reply at most this many times per object, so a
/// client that keeps asking for another mode cannot start an endless loop
/// (the spec makes the server responsible for it). Hyprland stops after 4.
pub(crate) const MAX_MODE_REPLIES: u32 = 4;

/// The KDE `mode` value for tema's decoration policy. It is the mode
/// xdg-decoration sends to a client that negotiates, so both protocols agree.
pub(crate) fn policy_mode(state: &State) -> u32 {
    match state.xdg_decoration_mode_for_surface(true) {
        ToplevelDecorationMode::ServerSide => org_kde_kwin_server_decoration::Mode::Server as u32,
        ToplevelDecorationMode::ClientSide => org_kde_kwin_server_decoration::Mode::Client as u32,
    }
}

/// True while `surface` has at least one live `org_kde_kwin_server_decoration`.
pub(crate) fn surface_has_server_decoration(state: &State, surface: Resolved<WlSurfaceId>) -> bool {
    surface
        .try_ref(state)
        .is_some_and(|surface| surface.has_server_decoration())
}

/// True when the toplevel negotiated decorations through either protocol: it
/// has a `zxdg_toplevel_decoration_v1` (or a destroyed version 2 one whose
/// revert waits for the next commit), or its `wl_surface` has a live
/// `org_kde_kwin_server_decoration`. This is the argument of
/// `State::xdg_decoration_mode_for_surface`.
pub(crate) fn toplevel_negotiates_decoration(
    state: &State,
    toplevel: Resolved<XdgToplevelId>,
) -> bool {
    let Some(toplevel) = toplevel.try_ref(state) else {
        return false;
    };
    toplevel.has_decoration_object()
        || toplevel.decoration_revert_on_commit()
        || toplevel
            .xdg_surface()
            .try_ref(state)
            .is_some_and(|xdg_surface| {
                surface_has_server_decoration(state, xdg_surface.wl_surface())
            })
}

/// Re-apply the decoration policy to the `xdg_toplevel` of `surface`, if it has
/// one, after a server decoration was created or released on it. A changed
/// mode goes out with a new configure once the initial commit is done; before
/// that, the initial configure picks it up (`XdgSurface::apply_commit`).
pub(crate) fn refresh_toplevel_decoration(
    client: &Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    surface: Resolved<WlSurfaceId>,
) {
    let Some(xdg_surface) = surface
        .try_ref(state)
        .and_then(|surface| surface.xdg_surface())
    else {
        return;
    };
    let Some(toplevel) = xdg_surface
        .try_ref(state)
        .and_then(|xdg_surface| xdg_surface.toplevel_role())
    else {
        return;
    };
    let mode =
        state.xdg_decoration_mode_for_surface(toplevel_negotiates_decoration(state, toplevel));
    let Some(toplevel_ref) = toplevel.try_ref_mut(state) else {
        return;
    };
    if !toplevel_ref.schedule_decoration_mode(mode) {
        return;
    }
    let configure_bounds = {
        let xdg_surface = xdg_surface.rref(state);
        XdgToplevel::configure_bounds_for_xdg_surface(client, state, xdg_surface)
    };
    let Some(mut xdg_surface) = xdg_surface.try_grab(state) else {
        return;
    };
    if !xdg_surface.initial_commit_complete() {
        return;
    }
    let Some(mut toplevel) = toplevel.try_grab(state) else {
        return;
    };
    toplevel.schedule_configure(client, state, configure_bounds, &mut xdg_surface, dispatcher);
}

#[derive(Debug)]
pub struct OrgKdeKwinServerDecoration {
    id: OrgKdeKwinServerDecorationId,
    surface: Option<Resolved<WlSurfaceId>>,
    /// `mode` events sent in reply to `request_mode`.
    mode_replies: u32,
}

impl OrgKdeKwinServerDecoration {
    pub(crate) fn new(id: OrgKdeKwinServerDecorationId, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface: Some(surface), mode_replies: 0 }
    }

    #[cfg(test)]
    pub(crate) fn surface(&self) -> Option<Resolved<WlSurfaceId>> {
        self.surface
    }

    pub(crate) fn send_mode(&self, mode: u32, dispatcher: &mut ClientDispatcher) {
        self.send_event(org_kde_kwin_server_decoration::Event::Mode { mode }, dispatcher);
    }

    /// Drop the surface association. Returns the surface it was attached to.
    fn detach(&mut self, client: &Client, state: &mut State) -> Option<Resolved<WlSurfaceId>> {
        // Resolve first: the surface stays attached if this ever fails.
        let decoration = client.resolve(self.id, state)?;
        let surface = self.surface.take()?;
        if let Some(surface) = surface.try_ref_mut(state) {
            surface.remove_server_decoration(decoration);
        }
        Some(surface)
    }
}

/// The surface is going away. Drop every association without destroying the
/// client-owned decoration objects.
pub(crate) fn detach_destroyed_surface(
    decorations: Vec<Resolved<OrgKdeKwinServerDecorationId>>,
    state: &mut State,
) {
    for decoration in decorations {
        if let Some(decoration) = decoration.try_ref_mut(state) {
            decoration.surface = None;
        }
    }
}

impl Object for OrgKdeKwinServerDecoration {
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
        match client.parse::<Self>(req, dispatcher)? {
            org_kde_kwin_server_decoration::Request::Release => {
                if let Some(surface) = self.detach(client, state) {
                    refresh_toplevel_decoration(client, state, dispatcher, surface);
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            org_kde_kwin_server_decoration::Request::RequestMode { mode } => {
                if self.mode_replies >= MAX_MODE_REPLIES {
                    log::debug!(
                        "kde server decoration {:?}: request_mode {} ignored after {} replies",
                        self.id,
                        mode,
                        MAX_MODE_REPLIES,
                    );
                    return Ok(());
                }
                self.mode_replies += 1;
                let reply = policy_mode(state);
                log::debug!(
                    "kde server decoration {:?}: request_mode {} answered with {}",
                    self.id,
                    mode,
                    reply,
                );
                self.send_mode(reply, dispatcher);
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
        self.detach(client, state);
    }
}
```

### 2b. `src/wayland_objects/org_kde_kwin_server_decoration_manager.rs`
1. Replace the import line
   ```rust
       wayland_objects::org_kde_kwin_server_decoration::{policy_mode, OrgKdeKwinServerDecoration},
   ```
   with
   ```rust
       wayland_objects::org_kde_kwin_server_decoration::{
           policy_mode, refresh_toplevel_decoration, OrgKdeKwinServerDecoration,
       },
   ```
2. In the `Create` arm, directly after the line
   `                    .add_server_decoration(decoration);` insert:
   ```rust
                   refresh_toplevel_decoration(client, state, dispatcher, surface);
   ```
3. Tests: the file ends with the closing `}` of `mod tests`, preceded by the
   end of test `client_disconnect_drops_the_association_and_the_objects`
   (`    }`). Insert the block below between that `    }` and the final `}`,
   with one blank line before it (the second `use` block inside `mod tests` is
   intended; it compiles as is):

```rust
    // ---- Phase 2: the KDE decoration drives the window's decoration mode ----

    use crate::{
        clients::Resolved,
        protocol_generated::{
            XdgPopupId, XdgSurfaceId, XdgToplevelId, XdgWmBaseId, ZxdgToplevelDecorationV1Id,
        },
        test_support::{get_toplevel_request, test_output_drm0_wh},
        wayland_objects::{
            wl_surface::Role,
            xdg_surface::{
                xdg_toplevel::{ToplevelDecorationMode, XdgToplevel},
                XdgSurface,
            },
            zxdg_toplevel_decoration_v1::{
                queue_deferred_decoration_revert, ZxdgToplevelDecorationV1,
            },
        },
    };

    struct Toplevel {
        xdg_surface: Resolved<XdgSurfaceId>,
        toplevel: Resolved<XdgToplevelId>,
    }

    /// Add a 1280x720 output, then give surface 5 the xdg role, `xdg_surface` 20
    /// and `xdg_toplevel` 21 through
    /// the real `get_toplevel` request (which also creates the window).
    /// `configured` marks the initial commit as done.
    fn add_toplevel(fixture: &mut Fixture, configured: bool) -> Toplevel {
        // The window needs an output (and so a workspace) for its layout.
        fixture.state.insert_output(test_output_drm0_wh(1280, 720));
        let surface = fixture.surface;
        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
            surface
                .try_ref_mut(&mut fixture.state)
                .unwrap()
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .unwrap();
        }
        fixture.state.register_root_surface(surface);
        let (xdg_surface, _) = fixture.client.insert_object(
            &mut fixture.state,
            XdgSurface::new(
                XdgSurfaceId::from(20),
                Resolved::new(
                    fixture.client.client_id(),
                    XdgWmBaseId::from(1),
                    ObjectId::from(1_000_000usize),
                ),
                surface,
                7,
            ),
        );
        surface
            .try_ref_mut(&mut fixture.state)
            .unwrap()
            .set_xdg_surface_impl(xdg_surface);
        dispatch(fixture, xdg_surface.object_id(), 20, 1, &[21]).unwrap();
        if configured {
            xdg_surface
                .try_ref_mut(&mut fixture.state)
                .unwrap()
                .test_set_initial_commit_complete(true);
        }
        let toplevel = fixture
            .client
            .resolve(XdgToplevelId::from(21), &fixture.state)
            .expect("xdg_toplevel 21");
        Toplevel { xdg_surface, toplevel }
    }

    /// The initial `wl_surface.commit` of the xdg part (no buffer).
    fn initial_commit(fixture: &mut Fixture, toplevel: &Toplevel) {
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        let mut xdg = toplevel.xdg_surface.grab(&mut fixture.state);
        xdg.test_commit(
            &mut fixture.client,
            &mut fixture.state,
            &mut client_dispatcher,
            false,
            false,
            None,
        )
        .expect("initial commit");
    }

    fn pending_configures(fixture: &Fixture, toplevel: &Toplevel) -> usize {
        toplevel
            .xdg_surface
            .rref(&fixture.state)
            .test_pending_configure_count()
    }

    fn latest_configure_mode(
        fixture: &Fixture,
        toplevel: &Toplevel,
    ) -> Option<ToplevelDecorationMode> {
        toplevel
            .xdg_surface
            .rref(&fixture.state)
            .test_latest_pending_decoration_mode()
    }

    fn mode_for_configure(fixture: &Fixture, toplevel: &Toplevel) -> ToplevelDecorationMode {
        toplevel
            .toplevel
            .rref(&fixture.state)
            .decoration_mode_for_configure()
    }

    /// A `zxdg_toplevel_decoration_v1` (wire 30, `version`) attached to the toplevel.
    fn add_xdg_decoration(fixture: &mut Fixture, toplevel: &Toplevel, version: u32) -> ObjectId {
        let (decoration, _) = fixture.client.insert_object(
            &mut fixture.state,
            ZxdgToplevelDecorationV1::new(
                ZxdgToplevelDecorationV1Id::from(30),
                toplevel.toplevel,
                version,
            ),
        );
        assert!(toplevel
            .toplevel
            .ref_mut(&mut fixture.state)
            .set_decoration_object(decoration));
        decoration.object_id()
    }

    #[test]
    fn create_on_a_configured_toplevel_switches_it_to_server_side() {
        let mut fixture = new_fixture();
        let toplevel = add_toplevel(&mut fixture, true);
        assert_eq!(pending_configures(&fixture, &toplevel), 0);
        create(&mut fixture, 7).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 1);
        assert_eq!(
            latest_configure_mode(&fixture, &toplevel),
            Some(ToplevelDecorationMode::ServerSide)
        );
        assert_eq!(mode_for_configure(&fixture, &toplevel), ToplevelDecorationMode::ServerSide);
    }

    #[test]
    fn releasing_the_last_decoration_reverts_to_client_side() {
        let mut fixture = new_fixture();
        let toplevel = add_toplevel(&mut fixture, true);
        create(&mut fixture, 7).unwrap();
        create(&mut fixture, 8).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 1);

        release(&mut fixture, 7).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 1);
        assert_eq!(mode_for_configure(&fixture, &toplevel), ToplevelDecorationMode::ServerSide);

        release(&mut fixture, 8).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 2);
        assert_eq!(
            latest_configure_mode(&fixture, &toplevel),
            Some(ToplevelDecorationMode::ClientSide)
        );
    }

    #[test]
    fn create_before_the_toplevel_exists_applies_at_the_initial_commit() {
        let mut fixture = new_fixture();
        // GTK3 order: the decoration comes before xdg_surface.get_toplevel.
        create(&mut fixture, 7).unwrap();
        let toplevel = add_toplevel(&mut fixture, false);
        initial_commit(&mut fixture, &toplevel);
        assert_eq!(
            latest_configure_mode(&fixture, &toplevel),
            Some(ToplevelDecorationMode::ServerSide)
        );
    }

    #[test]
    fn create_before_the_initial_commit_sends_no_early_configure() {
        let mut fixture = new_fixture();
        let toplevel = add_toplevel(&mut fixture, false);
        create(&mut fixture, 7).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 0);
        initial_commit(&mut fixture, &toplevel);
        assert_eq!(
            latest_configure_mode(&fixture, &toplevel),
            Some(ToplevelDecorationMode::ServerSide)
        );
    }

    #[test]
    fn destroying_a_v1_xdg_decoration_keeps_server_side_while_a_kde_decoration_lives() {
        let mut fixture = new_fixture();
        let toplevel = add_toplevel(&mut fixture, true);
        let xdg_decoration = add_xdg_decoration(&mut fixture, &toplevel, 1);
        create(&mut fixture, 7).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 1);

        // zxdg_toplevel_decoration_v1.destroy (opcode 0).
        dispatch(&mut fixture, xdg_decoration, 30, 0, &[]).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 1);
        assert_eq!(mode_for_configure(&fixture, &toplevel), ToplevelDecorationMode::ServerSide);
    }

    #[test]
    fn the_deferred_v2_revert_keeps_server_side_while_a_kde_decoration_lives() {
        let mut fixture = new_fixture();
        let toplevel = add_toplevel(&mut fixture, true);
        let xdg_decoration = add_xdg_decoration(&mut fixture, &toplevel, 2);
        create(&mut fixture, 7).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 1);

        dispatch(&mut fixture, xdg_decoration, 30, 0, &[]).unwrap();
        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
            queue_deferred_decoration_revert(
                Some(toplevel.xdg_surface),
                &mut fixture.state,
                &mut client_dispatcher,
            );
            client_dispatcher.drain_post_actions(&mut fixture.client, &mut fixture.state);
        }
        assert!(!toplevel
            .toplevel
            .rref(&fixture.state)
            .decoration_revert_on_commit());
        assert_eq!(pending_configures(&fixture, &toplevel), 1);
        assert_eq!(mode_for_configure(&fixture, &toplevel), ToplevelDecorationMode::ServerSide);
    }

    #[test]
    fn a_compositor_reconfigure_keeps_server_side() {
        let mut fixture = new_fixture();
        let toplevel = add_toplevel(&mut fixture, true);
        fixture
            .surface
            .try_ref_mut(&mut fixture.state)
            .unwrap()
            .test_map(ObjectId::from(5usize), 0, 0, 200, 120);
        let window = fixture.state.window_for_root(fixture.surface).unwrap();
        let workspace = fixture
            .state
            .managed_window_state(window)
            .unwrap()
            .workspace_id;
        crate::tiling::mark_workspace_dirty(&mut fixture.state, workspace);
        fixture.state.relayout_dirty_workspaces();
        create(&mut fixture, 7).unwrap();
        assert_eq!(mode_for_configure(&fixture, &toplevel), ToplevelDecorationMode::ServerSide);
        assert!(crate::scene::visibility::root_has_protocol_visibility(
            &fixture.state,
            fixture.surface
        ));

        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
            fixture
                .client
                .test_reconfigure_mapped_toplevels(&mut fixture.state, &mut client_dispatcher);
        }
        assert_eq!(mode_for_configure(&fixture, &toplevel), ToplevelDecorationMode::ServerSide);
    }

    #[test]
    fn releasing_the_kde_decoration_keeps_server_side_while_an_xdg_decoration_lives() {
        let mut fixture = new_fixture();
        let toplevel = add_toplevel(&mut fixture, true);
        add_xdg_decoration(&mut fixture, &toplevel, 1);
        create(&mut fixture, 7).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 1);

        release(&mut fixture, 7).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 1);
        assert_eq!(mode_for_configure(&fixture, &toplevel), ToplevelDecorationMode::ServerSide);
    }

    #[test]
    fn releasing_the_kde_decoration_during_a_pending_v2_revert_waits_for_the_commit() {
        let mut fixture = new_fixture();
        let toplevel = add_toplevel(&mut fixture, true);
        let xdg_decoration = add_xdg_decoration(&mut fixture, &toplevel, 2);
        create(&mut fixture, 7).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 1);

        // Version 2 destroy keeps the mode until the next commit.
        dispatch(&mut fixture, xdg_decoration, 30, 0, &[]).unwrap();
        assert!(toplevel
            .toplevel
            .rref(&fixture.state)
            .decoration_revert_on_commit());
        release(&mut fixture, 7).unwrap();
        assert_eq!(pending_configures(&fixture, &toplevel), 1);
        assert_eq!(mode_for_configure(&fixture, &toplevel), ToplevelDecorationMode::ServerSide);

        // The commit runs the deferred revert: nothing negotiates any more.
        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
            queue_deferred_decoration_revert(
                Some(toplevel.xdg_surface),
                &mut fixture.state,
                &mut client_dispatcher,
            );
            client_dispatcher.drain_post_actions(&mut fixture.client, &mut fixture.state);
        }
        assert_eq!(pending_configures(&fixture, &toplevel), 2);
        assert_eq!(
            latest_configure_mode(&fixture, &toplevel),
            Some(ToplevelDecorationMode::ClientSide)
        );
    }

    #[test]
    fn create_and_release_on_a_surface_without_a_toplevel_touch_no_window() {
        // Surface 5 has no role at all.
        let mut fixture = new_fixture();
        create(&mut fixture, 7).unwrap();
        release(&mut fixture, 7).unwrap();
        assert!(!closed(&fixture));
        assert!(fixture.state.window_for_root(fixture.surface).is_none());

        // Surface 9 has the xdg role with a popup, not a toplevel.
        let (surface, _) = fixture.client.insert_object(
            &mut fixture.state,
            WlSurface::new(WlSurfaceId::from(9), fixture.client.client_id(), 6),
        );
        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
            surface
                .try_ref_mut(&mut fixture.state)
                .unwrap()
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .unwrap();
        }
        let (xdg_surface, _) = fixture.client.insert_object(
            &mut fixture.state,
            XdgSurface::new(
                XdgSurfaceId::from(10),
                Resolved::new(
                    fixture.client.client_id(),
                    XdgWmBaseId::from(1),
                    ObjectId::from(1_000_000usize),
                ),
                surface,
                7,
            ),
        );
        surface
            .try_ref_mut(&mut fixture.state)
            .unwrap()
            .set_xdg_surface_impl(xdg_surface);
        {
            let xdg = xdg_surface.try_ref_mut(&mut fixture.state).unwrap();
            xdg.test_set_popup_role(Resolved::new(
                fixture.client.client_id(),
                XdgPopupId::from(11),
                ObjectId::from(1_000_001usize),
            ));
            xdg.test_set_initial_commit_complete(true);
        }
        let manager = fixture.manager.object_id();
        dispatch(&mut fixture, manager, 6, 0, &[8, 9]).unwrap();
        release(&mut fixture, 8).unwrap();
        assert_eq!(
            xdg_surface
                .rref(&fixture.state)
                .test_pending_configure_count(),
            0
        );
        assert!(!closed(&fixture));
    }
```

What each test covers (each was checked to FAIL with the named change
reverted):
- `create_on_a_configured_toplevel_switches_it_to_server_side`,
  `releasing_the_last_decoration_reverts_to_client_side`: the
  `refresh_toplevel_decoration` calls (2a `Release`, 2b step 2).
- `create_before_the_toplevel_exists_applies_at_the_initial_commit` (GTK3
  order), `create_before_the_initial_commit_sends_no_early_configure`: 2c.
- `a_compositor_reconfigure_keeps_server_side`: 2d.
- `destroying_a_v1_xdg_decoration_keeps_server_side_while_a_kde_decoration_lives`,
  `the_deferred_v2_revert_keeps_server_side_while_a_kde_decoration_lives`: 2e.
- `releasing_the_kde_decoration_keeps_server_side_while_an_xdg_decoration_lives`:
  the `has_decoration_object()` part of `toplevel_negotiates_decoration`.
- `releasing_the_kde_decoration_during_a_pending_v2_revert_waits_for_the_commit`:
  the `decoration_revert_on_commit()` part of `toplevel_negotiates_decoration`.
- `create_and_release_on_a_surface_without_a_toplevel_touch_no_window`: the
  early returns of `refresh_toplevel_decoration` (no role; popup role).

### 2c. `src/wayland_objects/xdg_surface.rs`, `XdgSurface::apply_commit` (`:780`)
The xdg_surface is grabbed during this call (the `wl_surface` is not), so the
KDE check reads the `wl_surface` directly through the local `surface_id`
(already defined at the top of `apply_commit` as
`let surface_id = self.wl_surface;`). Replace exactly:
```rust
                    let desired_decoration_mode = id.try_ref(state).map(|toplevel| {
                        state.xdg_decoration_mode_for_surface(toplevel.has_decoration_object())
                    });
```
with:
```rust
                    // The xdg_surface is grabbed here: read the KDE decoration
                    // from the wl_surface, not through the toplevel.
                    let kde_decorated = crate::wayland_objects::org_kde_kwin_server_decoration::surface_has_server_decoration(state, surface_id);
                    let desired_decoration_mode = id.try_ref(state).map(|toplevel| {
                        state.xdg_decoration_mode_for_surface(
                            toplevel.has_decoration_object() || kde_decorated,
                        )
                    });
```
(`cargo fmt` leaves the long `kde_decorated` line as it is; that is expected.)

### 2d. `src/clients.rs`, `Client::reconfigure_mapped_toplevel` (`:3313`)
Replace exactly the line
```rust
        let has_decoration_object = toplevel_ref.has_decoration_object();
```
with
```rust
        let has_decoration_object =
            crate::wayland_objects::org_kde_kwin_server_decoration::toplevel_negotiates_decoration(
                state, toplevel,
            );
```
(`toplevel` is the function's `Resolved<XdgToplevelId>` parameter. If that
line does not appear exactly once in the file, STOP.)

### 2e. `src/wayland_objects/zxdg_toplevel_decoration_v1.rs`
1. In the top `use crate::{ … wayland_objects::{` block, replace
   ```rust
       wayland_objects::{
           wl_display::WlDisplay,
   ```
   with
   ```rust
       wayland_objects::{
           org_kde_kwin_server_decoration::toplevel_negotiates_decoration,
           wl_display::WlDisplay,
   ```
2. The line
   ```rust
           let target_mode = state.xdg_decoration_mode_for_surface(false);
   ```
   appears exactly twice (in `revert_to_unnegotiated_mode` `:106` and in
   `RevertUnnegotiatedDecoration::execute` `:173`). Replace **both** with:
   ```rust
           let target_mode = state
               .xdg_decoration_mode_for_surface(toplevel_negotiates_decoration(state, self.toplevel));
   ```
   (In both places `self.toplevel` is a `Resolved<XdgToplevelId>`, and the
   xdg-decoration object is already cleared from the toplevel, so the helper
   returns the KDE part only.)

### 2f. `src/wayland_objects/wl_surface.rs`
Directly before the lines
```rust
    #[cfg(test)]
    pub(crate) fn server_decorations(
```
(added in Phase 1) insert:
```rust
    pub(crate) fn has_server_decoration(&self) -> bool {
        !self.server_decorations.is_empty()
    }

```

### 2g. `src/state.rs`, doc comment of `xdg_decoration_mode_for_surface` (`:3005`)
Replace exactly:
```rust
    /// A client that creates `zxdg_toplevel_decoration_v1` is always told to use
    /// server-side decorations, whatever mode it requested and whatever layout
    /// the window is in. A client that never creates that object stays
    /// client-side, because the protocol gives us no way to say otherwise.
```
with:
```rust
    /// A client that creates `zxdg_toplevel_decoration_v1`, or
    /// `org_kde_kwin_server_decoration` on the toplevel's surface, is always told
    /// to use server-side decorations, whatever mode it requested and whatever
    /// layout the window is in. A client that creates neither stays client-side,
    /// because the protocols give us no way to say otherwise.
```
(Comment only; the function body and its existing test
`xdg_decoration_mode_follows_whether_the_client_negotiates` are unchanged.)

**Done when:**
- `cargo fmt`, then `cargo fmt -- --check` passes.
- `cargo build` prints no warning.
- `cargo test org_kde_kwin` → 20 passed, 0 failed.
- `cargo test zxdg` and `cargo test xdg_surface` → all pass.
- full `cargo test`: only the known failures (prototype: 2818 passed,
  10 failed = the `x11::gen::xml::tests`).
- `rg -n 'xdg_decoration_mode_for_surface\(false\)' src` → exactly 1 hit, in
  `src/state.rs` (about `:7275`), the unchanged existing test
  `xdg_decoration_mode_follows_whether_the_client_negotiates`:
  `            state.xdg_decoration_mode_for_surface(false),`. Any other hit
  (in `zxdg_toplevel_decoration_v1.rs`) means 2e was not applied.
- `rg -c 'toplevel_negotiates_decoration' src/wayland_objects/zxdg_toplevel_decoration_v1.rs` → `3`.
- `rg -n 'refresh_toplevel_decoration\(client' src/wayland_objects` → 2 hits
  (manager `Create`, decoration `Release`).
- `git status --short | grep -v '^??'` lists exactly `src/clients.rs`,
  `src/state.rs`, `src/wayland_objects/org_kde_kwin_server_decoration.rs`,
  `src/wayland_objects/org_kde_kwin_server_decoration_manager.rs`,
  `src/wayland_objects/wl_surface.rs`, `src/wayland_objects/xdg_surface.rs`,
  `src/wayland_objects/zxdg_toplevel_decoration_v1.rs`.

**Commit** (stage exactly those seven files by name; message exactly):
```
Treat a KDE server decoration like xdg-decoration for the window

A toplevel whose wl_surface has a live org_kde_kwin_server_decoration
negotiated decorations, like one with zxdg_toplevel_decoration_v1, and
gets server-side mode: at the initial configure, after a later create
or release, in compositor reconfigures, and when its xdg-decoration
object goes away. The window stays server-side while either object
lives.
```

---

## Phase 3 — ARCHITECTURE.md section 5.16

**Goal:** document the protocol. No code change.

`ARCHITECTURE.md`: insert the section below directly before the line
`## 6. Linux Graphics Stack: The Lower Half`, with one blank line before and
after it. If other round-4 sections (5.11 … 5.15) are not present in this
worktree, that is expected (they land in other tracks); still insert directly
before `## 6.`.

```markdown
## 5.16 KDE server decoration

`org_kde_kwin_server_decoration_manager` (version 1) is the older KDE way for a
client to say whether it draws its own decorations. GTK3 and Qt use it when
the compositor has no xdg-decoration, or alongside it. tema answers it with
the same policy as `zxdg_decoration_manager_v1`: a client that negotiates is
told to use server-side decorations. The global is visible to sandboxed
clients (`SANDBOX_ALLOWED_INTERFACES`), as in Hyprland.

On bind the manager sends `default_mode`, and every new decoration object
sends `mode`, both from `policy_mode`
(`src/wayland_objects/org_kde_kwin_server_decoration.rs`), which maps
`State::xdg_decoration_mode_for_surface(true)` to the KDE enum: today always
`Server` (2). `request_mode` is answered with that same mode whatever the
client asked, including `Client`, `None` and unknown values (the protocol has
no error enum, so nothing is a protocol error). Each object answers at most
`MAX_MODE_REPLIES` (4) requests and then ignores them, so a client that
re-requests on every reply cannot loop; Hyprland stops after 4 too. tema
never changes the default or sends `mode` on its own.

The object belongs to a `wl_surface`, not to a window. `WlSurface` keeps a
list of the live objects (`server_decorations`); several objects on one
surface are allowed, as in wlroots and Hyprland. GTK3 creates the object
before `xdg_surface.get_toplevel`, and a surface may never get a toplevel
(Xwayland surfaces, layer surfaces, popups): the object then only answers
`request_mode`. Destroying the surface first leaves the object inert until
the client releases it. The manager has no destructor in version 1 and lives
until the client disconnects.

The window side is one rule: a toplevel negotiated decorations when it has a
`zxdg_toplevel_decoration_v1` or its `wl_surface` has at least one live KDE
decoration (`toplevel_negotiates_decoration`). That flag is what
`xdg_decoration_mode_for_surface` receives at the initial commit
(`XdgSurface::apply_commit`), in compositor reconfigures
(`reconfigure_mapped_toplevel`), and when an xdg-decoration object is
destroyed (version 1 at once, version 2 on the next commit). A destroyed
version 2 object whose revert waits for that commit still counts. Creating or
releasing a KDE decoration on a configured toplevel calls
`refresh_toplevel_decoration`, which schedules the new mode and sends an
`xdg_toplevel.configure` when it changed; before the initial commit, the
initial configure carries it. When a client uses both protocols the window
stays server-side while either object lives. sway lets xdg-decoration win;
the outcome is the same here because both protocols always answer
server-side. GTK3 header-bar apps request `Client` and still become
server-side: the mode is not negotiable here.

What tema draws does not depend on the protocol: every non-fullscreen
window gets the border and shadow of `[decorations]`. The mode only changes
the clip: a server-side window is hard-clipped to its rounded content box
(`WindowClip::Frame`), a client-side one only loses its square corner pixels
(`WindowClip::Corners`), so a GTK client shadow survives.
```

No `config.toml.example` change (no new option; the existing border comment
stays true). There is no README protocol list.

**Done when:** `rg -n '^## 5.16 KDE server decoration' ARCHITECTURE.md` → 1
hit, located before `## 6.`; `cargo build` and `cargo test` unchanged from
Phase 2; `git status --short | grep -v '^??'` lists only `ARCHITECTURE.md`.

**Commit** (stage only `ARCHITECTURE.md`; message exactly):
```
Document KDE server-decoration in ARCHITECTURE.md

Add section 5.16: the shared decoration policy with xdg-decoration,
the request_mode answer and its cap, objects on surfaces without a
toplevel, precedence when both protocols are used, and what tema draws.
```

---

## Manual tests (need a real session; the executor skips them)

1. `WAYLAND_DEBUG=1 gtk3-demo` (GTK3, no header bar window, e.g. a plain
   `GtkWindow` demo): after binding, `org_kde_kwin_server_decoration_manager.default_mode(2)`;
   GTK3 prefers SSD, creates `org_kde_kwin_server_decoration`, gets `mode(2)`,
   sends `request_mode(2)` and gets `mode(2)`; the window has no GTK title
   bar and is hard-clipped (no GTK shadow), tema border visible.
2. A GTK3 app with a header bar (e.g. `gnome-calculator` GTK3 build, or
   `gtk3-widget-factory`): `request_mode(1)` is answered `mode(2)`; the app
   keeps its header bar (GTK3 ignores the answer) and the window is now
   `ServerSide` (Frame clip, GTK shadow cut): the accepted consequence in
   Decisions. No endless `request_mode` loop in the log (at most 4 replies).
3. A Qt5 app with `QT_WAYLAND_DISABLE_WINDOWDECORATION` unset and
   `QT_WAYLAND_DECORATION` default on a Qt build that uses the KDE plugin
   (e.g. `kwrite` from Plasma 5, or `qt5ct`): no Qt CSD title bar.
4. Flatpak GTK3 app (sandboxed through `wp_security_context_v1`): the global
   is listed in its registry (`WAYLAND_DEBUG=1 flatpak run …`).
5. An app that uses both protocols (Firefox with GTK3 backend): the window
   stays server-side; closing and reopening a window shows no flicker
   between modes.

---

## Risks / things the executor must STOP on

- Phase 0 not committed in the branch, or the two `fake_obj!` lines, the
  track C marker comment in `Globals::initialize`, or the generated names
  differ from the "Generated names" section.
- Any anchor quoted above not found exactly once (except the two places that
  say "exactly twice").
- `WlSurface` fields or `new` initializers moved so that
  `shortcuts_inhibit_denied` is not the anchor described.
- `XdgSurface::apply_commit` no longer has `let surface_id = self.wl_surface;`
  before the initial-commit branch, or the `wl_surface` is grabbed when
  `apply_commit` runs (the prototype checked it is not: `WlSurface::apply_update`
  calls it inside `with_ungrabbed_mut`).
- A Phase 2 test fails: do not adapt it; report the failing assertion.
- `cargo build` warns about `unused_mut`, dead code, or an unused import in
  the new files.
- Sibling plan (`HYPRLAND_SURFACE_PLAN.md`, next in track C) also edits
  `src/wayland_objects/mod.rs`, `src/globals.rs` (directly above `] {`, i.e.
  below this plan's line), `src/security_context.rs`, probably `WlSurface`
  fields/methods, and `ARCHITECTURE.md` (5.17 after 5.16). It runs after this
  plan in the same worktree and was written against `wip` without this plan's
  lines, so its anchors may need to skip over the lines added here; that is
  its executor's concern, not this one's.
