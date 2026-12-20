# hyprland-toplevel-mapping-v1 — implementation plan

## Goal

Implement `hyprland_toplevel_mapping_manager_v1` (version 1) and
`hyprland_toplevel_window_mapping_handle_v1` (version 1). A client (in practice
xdg-desktop-portal-hyprland, which lists windows with ext-foreign-toplevel or
wlr-foreign-toplevel and captures them with hyprland-toplevel-export) asks for
the Hyprland "window address" of a foreign-toplevel handle and gets it back in
one event. tema's window address is `WindowId::as_u64()` (index, "Cross-plan
contracts"); this plan adds the two `WindowId` helpers that
`TOPLEVEL_EXPORT_PLAN.md` builds on.

Spec: `protocols/hyprland-protocols/protocols/hyprland-toplevel-mapping-v1.xml`.

Round index: `PROTOCOLS_ROUND4_PLAN.md` (track A, plan 1 of 2; Phase 0 there
must be committed first). Executor rules: `R3_EXECUTOR_RULES.md`.

Two phases, in order, one commit each, tree green after each. Every design
choice is made below. If the code does not match what this plan describes,
stop and report (`BLOCKED:`) instead of improvising. Line numbers are hints
taken at `9796077` + Phase 0; search for the quoted anchor.

Reference: Hyprland `~/github/Hyprland/src/protocols/ToplevelMapping.cpp/.hpp`
(answer sent inside the request handler; `failed` when
`windowFromHandleResource` returns null; the manager and handles have no other
state). Neither wlroots nor sway implement this protocol.

---

## Generated names (from Phase 0, verify in `src/protocol_generated.rs`)

- Ids: `HyprlandToplevelMappingManagerV1Id`,
  `HyprlandToplevelWindowMappingHandleV1Id` (both in the `wayland_id!` list).
  Argument ids already exist: `ExtForeignToplevelHandleV1Id`,
  `ZwlrForeignToplevelHandleV1Id`.
- `hyprland_toplevel_mapping_manager_v1::Request`:
  - `GetWindowForToplevel { handle: HyprlandToplevelWindowMappingHandleV1Id, toplevel: ExtForeignToplevelHandleV1Id }` — opcode 0, wire args `handle`, `toplevel`;
  - `GetWindowForToplevelWlr { handle: HyprlandToplevelWindowMappingHandleV1Id, toplevel: ZwlrForeignToplevelHandleV1Id }` — opcode 1, same arg order;
  - `Destroy` — opcode 2.
- `hyprland_toplevel_window_mapping_handle_v1::Request::Destroy` — opcode 0.
- `hyprland_toplevel_window_mapping_handle_v1::Event::WindowAddress { address_hi: u32, address: u32 }` — opcode 0 (`address_hi` is written first on the wire);
  `hyprland_toplevel_window_mapping_handle_v1::Event::Failed` — opcode 1, no args.
- No `Error` enum and no `*_SINCE` constant (both interfaces are version 1
  with no errors).
- `Constants` for the two objects: `INTERFACE_NAME` =
  `"hyprland_toplevel_mapping_manager_v1"` /
  `"hyprland_toplevel_window_mapping_handle_v1"`, `INTERFACE_VERSION` = 1.
- Phase 0 stubs to delete (in `fake_obj!`, `src/wayland_objects/mod.rs`):
  `    { hyprland_toplevel_mapping_manager_v1, HyprlandToplevelMappingManagerV1 },`
  and
  `    { hyprland_toplevel_window_mapping_handle_v1, HyprlandToplevelWindowMappingHandleV1 },`.

If one differs or is missing, stop and report.

---

## Decisions (settled, do not revisit)

**Address**
- The address of a window is `WindowId::hyprland_address()` (= `as_u64()`,
  the IPC `id`). `window_address` sends `address_hi = (address >> 32) as u32`
  and `address = window.hyprland_handle32()` (the low 32 bits, by definition
  of the contract). WindowIds start at 1 and are never reused, so in practice
  `address_hi` is 0 and an address never names two windows.

**When the answer is sent**
- Immediately, inside the `get_window_for_toplevel*` request handler, right
  after the handle object is inserted (Hyprland does the same). Exactly one
  event per handle, ever. Nothing is sent later, whatever happens to the
  window (the spec defines no update).

**Which handle maps to which window**
- Both handle objects store a `capture::ToplevelKey` (`key()`), and both have
  `is_closed()`. A key is created by `capture::map_window` and is per *map*:
  `capture::unmap_window` removes the window → key entry from
  `CaptureRegistry::by_window` at once, and a later map of the same window gets
  a new key. Lookup: `capture::root_surface_for_toplevel_key(state, key)`
  (already `pub(crate)`, `src/capture.rs:3502`) gives the root surface, then
  `State::window_for_root(root)` (`src/window.rs:167`) the `WindowId`. This
  composes two existing public functions so that `src/capture.rs` is not
  edited (`TOPLEVEL_EXPORT_PLAN.md` edits it heavily next).
- `window_address` is sent when the handle object is not closed **and** the
  lookup returns a window. `failed` is sent when:
  - the handle got `closed` (`is_closed()`), or
  - the toplevel was unmapped or destroyed but `closed` is not delivered yet
    (the key is gone from `by_window`), or
  - the window was unmapped and mapped again (the handle names the old key;
    the client will get a new handle for the new map).
  The spec's "Most likely the window does not exist (anymore)" covers these.
  Hyprland may still answer with the window for a handle whose window is
  unmapped but not freed; tema answers `failed`, because a closed handle in
  tema never refers to a live map and the export plan could not capture it
  anyway.
- **Xwayland windows** are managed windows with a `WindowId` and a root
  surface, announced through the same `capture::map_window`
  (`src/xwayland/xwm/window.rs:734`), so they get `window_address` exactly like
  xdg toplevels. Override-redirect X windows have no `WindowId` and never get
  a foreign-toplevel handle, so they cannot be asked about.
- Layer-shell, lock and popup surfaces never get a foreign-toplevel handle;
  nothing to do.

**Protocol errors**
- The XML defines no error enum. The only fatal case is the generic one: a
  `toplevel` argument that is not a live object of the expected interface (an
  unknown id, an id of a destroyed object, or e.g. a wlr handle passed to
  `get_window_for_toplevel`). It is resolved with
  `client.resolve_or_disconnect(...)`, which sends
  `wl_display.error(invalid_object)` on the manager and disconnects (same as
  every other object argument in tema; libwayland servers do the same). The
  handle object is **not** created in that case. The `toplevel` is resolved
  **before** the handle is inserted.

**Lifetime**
- The manager has no state besides its id. `destroy` removes it; existing
  handles stay valid (spec: "All objects created by the manager will still
  remain valid").
- The handle has no state besides its id. `destroy` removes it at any time
  (spec: "This request can be sent at any time"). There is no bookkeeping
  outside the object map, so client disconnect needs no code (the default
  `Object::on_client_disconnect` does nothing and the object map drops the
  objects).
- Window destroyed, unmapped or remapped after the answer: nothing (no event).
- Foreign-toplevel handle destroyed after the answer: nothing; the mapping
  handle does not reference it.
- Session lock, VT switch, multiple seats: irrelevant (no input, no output,
  no rendering). Answers are still given while locked; the client already
  has the toplevel list.

**Sandboxing**
- Hidden from sandboxed clients (index decision). Hidden is the default
  (`SANDBOX_ALLOWED_INTERFACES` in `src/security_context.rs` does not list
  it); Phase 1 adds an assertion to
  `hidden_globals_from_the_decision_table_are_hidden` so that nobody adds it
  to the allow list by mistake. No `Global::sandbox_hidden` override is
  needed (interface-based hiding already applies).
- No other bind policy (Hyprland has none either; the foreign-toplevel lists
  the client needs are already privileged).

**Docs**
- `ARCHITECTURE.md` section **5.11** (index contract), inserted right before
  `## 6. Linux Graphics Stack: The Lower Half`. `README.md` has no protocol
  list; it is not changed. No config.

---

## What already exists (reuse, do not rebuild)

- Template global + object + tests: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs`
  (global `:15-44`, `Destroy` `:65-67`, test `request`/`dispatch`/`closed`
  `:116-158`).
- Foreign-toplevel handles: `src/wayland_objects/ext_foreign_toplevel_handle_v1.rs`
  (`ExtForeignToplevelHandleV1::key()` `:40`, `is_closed()` `:52`) and
  `src/wayland_objects/zwlr_foreign_toplevel_handle_v1.rs`
  (`ZwlrForeignToplevelHandleV1::key()` `:47`, `is_closed()` `:59`). Both are
  server-created objects; the client names them by their server id.
- `capture::root_surface_for_toplevel_key` (`src/capture.rs:3502`),
  `capture::map_window` / `capture::unmap_window` (`:3353`, `:3394`),
  test helpers `capture::test_toplevel_for_window` (`:3653`, returns
  `TestToplevel { ext_handles, wlr_handles, .. }`) and `capture::test_deliver`
  (`:3796`, processes `ClientAction::DeliverCaptureEvents`, which creates
  handle objects and sends `closed`).
- The capture tests' `insert_toplevel` (`src/capture.rs:5849-5877`): an
  `XdgToplevel` role object + `state.insert_window` + `test_set_identity`,
  enough for `map_window`. The new tests copy it.
- `ExtForeignToplevelListV1::attach` (`src/wayland_objects/ext_foreign_toplevel_list_v1.rs:54`),
  `ZwlrForeignToplevelManagerV1::attach` (`src/wayland_objects/zwlr_foreign_toplevel_manager_v1.rs:63`).
- `WindowId` (`src/window.rs:18`): `as_u64()` `:22`, `for_tests(raw)` `:27`.
- `State::window_for_root` `src/window.rs:167`.
- `Client::resolve_or_disconnect` `src/clients.rs:1488` (type-checked;
  `invalid_object` on the requester), `Client::insert_object` `:1681`.
- Wire-event decoding in tests: `sent_events` in
  `src/wayland_objects/xdg_toplevel_icon_manager_v1.rs:327-351` (copied below
  as `sent`). `wl_display.error` appears as `(1, 0, <object id>, <code>)`.
- Sandbox test: `hidden_globals_from_the_decision_table_are_hidden`
  (`src/security_context.rs:169`).

---

## Phase 1 — Objects, global, window-address helpers

**Goal:** the global is advertised (not to sandboxed clients); both requests
answer at once with `window_address` or `failed`; the `WindowId` helpers of
the cross-plan contract exist.

### 1a. `src/window.rs` — the contract helpers

Anchor (`src/window.rs:21-24`, inside `impl WindowId`):
```rust
    pub(crate) const fn as_u64(self) -> u64 {
        self.0
    }
```
Insert directly after it (a blank line first), exactly:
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
Both are used in production by 1c (`send_window_address`), so there is no
dead-code warning and no `allow` attribute.

### 1b. `src/wayland_objects/mod.rs`

1. In the alphabetical `pub mod` list, directly after the line
   `pub mod hyprland_ctm_control_manager_v1;` insert:
   ```rust
   pub mod hyprland_toplevel_mapping_manager_v1;
   pub mod hyprland_toplevel_window_mapping_handle_v1;
   ```
2. In the `fake_obj! { … }` block, under the comment
   `    // Round 4, track A (TOPLEVEL_MAPPING_PLAN.md, TOPLEVEL_EXPORT_PLAN.md)`,
   delete exactly these two lines (keep the comment and the two export lines):
   ```rust
       { hyprland_toplevel_mapping_manager_v1, HyprlandToplevelMappingManagerV1 },
       { hyprland_toplevel_window_mapping_handle_v1, HyprlandToplevelWindowMappingHandleV1 },
   ```

### 1c. New file `src/wayland_objects/hyprland_toplevel_window_mapping_handle_v1.rs`

Full content:
```rust
//! `hyprland_toplevel_window_mapping_handle_v1`. It gets exactly one event,
//! `window_address` or `failed`, in the request that creates it. Nothing is sent
//! afterwards; only `destroy` is meaningful.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        hyprland_toplevel_window_mapping_handle_v1, HyprlandToplevelWindowMappingHandleV1Id,
        WaylandId,
    },
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
    window::WindowId,
};

#[derive(Debug)]
pub struct HyprlandToplevelWindowMappingHandleV1 {
    id: HyprlandToplevelWindowMappingHandleV1Id,
}

impl HyprlandToplevelWindowMappingHandleV1 {
    pub(crate) fn new(id: HyprlandToplevelWindowMappingHandleV1Id) -> Self {
        Self { id }
    }

    /// `window_address`: upper then lower 32 bits of [`WindowId::hyprland_address`].
    pub(crate) fn send_window_address(&self, window: WindowId, dispatcher: &mut ClientDispatcher) {
        self.send_event(
            hyprland_toplevel_window_mapping_handle_v1::Event::WindowAddress {
                address_hi: (window.hyprland_address() >> 32) as u32,
                address: window.hyprland_handle32(),
            },
            dispatcher,
        );
    }

    pub(crate) fn send_failed(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(hyprland_toplevel_window_mapping_handle_v1::Event::Failed, dispatcher);
    }
}

impl Object for HyprlandToplevelWindowMappingHandleV1 {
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
        use hyprland_toplevel_window_mapping_handle_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}
```

### 1d. New file `src/wayland_objects/hyprland_toplevel_mapping_manager_v1.rs`

Full content (production code and tests):
```rust
//! `hyprland_toplevel_mapping_manager_v1` (version 1): the window address of an
//! ext or wlr foreign-toplevel handle. The address is [`WindowId::hyprland_address`].
//! The answer is sent at once, in the creating request, like Hyprland.

use crate::{
    capture::ToplevelKey,
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        hyprland_toplevel_mapping_manager_v1, Constants, HyprlandToplevelMappingManagerV1Id,
        HyprlandToplevelWindowMappingHandleV1Id, NewId, WaylandId,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        hyprland_toplevel_window_mapping_handle_v1::HyprlandToplevelWindowMappingHandleV1,
        wl_display::WlDisplay,
    },
    window::WindowId,
};

/// Hidden from sandboxed clients (not in `SANDBOX_ALLOWED_INTERFACES`).
#[derive(Debug)]
pub struct HyprlandToplevelMappingManagerV1Global;

impl HyprlandToplevelMappingManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for HyprlandToplevelMappingManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            HyprlandToplevelMappingManagerV1::INTERFACE_NAME,
            HyprlandToplevelMappingManagerV1::INTERFACE_VERSION,
        )
    }

    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(
            state,
            HyprlandToplevelMappingManagerV1 { id: HyprlandToplevelMappingManagerV1Id::from(id) },
        );
    }
}

#[derive(Debug)]
pub struct HyprlandToplevelMappingManagerV1 {
    id: HyprlandToplevelMappingManagerV1Id,
}

/// The live window behind a foreign-toplevel key. `None` once the toplevel was
/// unmapped: `capture::unmap_window` drops the key from `by_window` at once, before
/// the handle's `closed` event is delivered, and a later map gets a new key.
fn window_for_toplevel_key(state: &State, key: ToplevelKey) -> Option<WindowId> {
    let root = crate::capture::root_surface_for_toplevel_key(state, key)?;
    state.window_for_root(root)
}

/// Create the mapping handle and send its only event.
fn answer(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    id: HyprlandToplevelWindowMappingHandleV1Id,
    window: Option<WindowId>,
) {
    let (_, handle) = client.insert_object(state, HyprlandToplevelWindowMappingHandleV1::new(id));
    match window {
        Some(window) => handle.send_window_address(window, dispatcher),
        None => handle.send_failed(dispatcher),
    }
    log::debug!(
        "toplevel mapping client={:?} handle={:?} window={:?}",
        client.client_id(),
        id,
        window,
    );
}

impl Object for HyprlandToplevelMappingManagerV1 {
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
        use hyprland_toplevel_mapping_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            GetWindowForToplevel { handle, toplevel } => {
                let toplevel = client.resolve_or_disconnect(toplevel, state, dispatcher)?;
                let window = toplevel
                    .try_ref(state)
                    .filter(|toplevel| !toplevel.is_closed())
                    .map(|toplevel| toplevel.key())
                    .and_then(|key| window_for_toplevel_key(state, key));
                answer(client, state, dispatcher, handle, window);
            }
            GetWindowForToplevelWlr { handle, toplevel } => {
                let toplevel = client.resolve_or_disconnect(toplevel, state, dispatcher)?;
                let window = toplevel
                    .try_ref(state)
                    .filter(|toplevel| !toplevel.is_closed())
                    .map(|toplevel| toplevel.key())
                    .and_then(|key| window_for_toplevel_key(state, key));
                answer(client, state, dispatcher, handle, window);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        capture::{map_window, test_deliver, test_toplevel_for_window, unmap_window},
        clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest, Resolved},
        globals::{Global, Globals},
        object::{Object, RequestResult},
        protocol_generated::{
            Constants, ExtForeignToplevelListV1Id, HyprlandToplevelMappingManagerV1Id,
            HyprlandToplevelWindowMappingHandleV1Id, NewId, WlSurfaceId, XdgSurfaceId,
            XdgToplevelId, ZwlrForeignToplevelManagerV1Id,
        },
        state::{ObjectId, State},
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::{
            ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1, xdg_toplevel::XdgToplevel,
            zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
        },
        window::WindowId,
    };

    use super::{HyprlandToplevelMappingManagerV1, HyprlandToplevelMappingManagerV1Global};

    const MANAGER: u32 = 70;
    const HANDLE: u32 = 71;
    /// Upper half 2, lower half 3: proves both halves are sent in the right order.
    const WINDOW_RAW: u64 = 0x0000_0002_0000_0003;

    struct Fixture {
        state: State,
        client: Client,
        dispatcher: crate::runner::Dispatcher,
        window: WindowId,
        manager: Resolved<HyprlandToplevelMappingManagerV1Id>,
    }

    /// One xdg toplevel window (not mapped yet) and a mapping manager, client 1.
    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        let window = WindowId::for_tests(WINDOW_RAW);
        let (toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(
                XdgToplevelId::from(60),
                Resolved::new(client.client_id(), XdgSurfaceId::from(1), ObjectId::from(1usize)),
                7,
                window,
            ),
        );
        let root =
            Resolved::new(client.client_id(), WlSurfaceId::from(60), ObjectId::from(60usize));
        state.insert_window(window, root, toplevel.object_id());
        toplevel
            .ref_mut(&mut state)
            .test_set_identity("Terminal", "app");
        let (manager, _) = client.insert_object(
            &mut state,
            HyprlandToplevelMappingManagerV1 {
                id: HyprlandToplevelMappingManagerV1Id::from(MANAGER),
            },
        );
        Fixture { state, client, dispatcher, window, manager }
    }

    /// Bind an ext list, map the window and deliver: wire id of its ext handle.
    fn mapped_ext_handle(fixture: &mut Fixture) -> u32 {
        ExtForeignToplevelListV1::attach(
            &mut fixture.client,
            &mut fixture.state,
            &mut fixture.dispatcher,
            ExtForeignToplevelListV1Id::from(50),
        );
        map_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        test_deliver(&mut fixture.client, &mut fixture.state, &mut fixture.dispatcher);
        let record = test_toplevel_for_window(&fixture.state, fixture.window).unwrap();
        record.ext_handles[0].wayland_id().into()
    }

    /// Bind a wlr manager (version 3), map the window and deliver: wire id of its wlr handle.
    fn mapped_wlr_handle(fixture: &mut Fixture) -> u32 {
        ZwlrForeignToplevelManagerV1::attach(
            &mut fixture.client,
            &mut fixture.state,
            &mut fixture.dispatcher,
            ZwlrForeignToplevelManagerV1Id::from(51),
            3,
        );
        map_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        test_deliver(&mut fixture.client, &mut fixture.state, &mut fixture.dispatcher);
        let record = test_toplevel_for_window(&fixture.state, fixture.window).unwrap();
        record.wlr_handles[0].wayland_id().into()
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

    /// `get_window_for_toplevel` (opcode 0) or `get_window_for_toplevel_wlr` (opcode 1).
    fn get_window(fixture: &mut Fixture, opcode: u16, toplevel: u32) -> RequestResult {
        let manager = fixture.manager.object_id();
        dispatch(fixture, manager, MANAGER, opcode, &[HANDLE, toplevel])
    }

    fn handle_exists(fixture: &Fixture) -> bool {
        fixture
            .client
            .contains_object(HyprlandToplevelWindowMappingHandleV1Id::from(HANDLE), &fixture.state)
    }

    /// `(object, opcode, arg0, arg1)` of every queued wire message; missing args are 0.
    fn sent(dispatcher: &crate::runner::Dispatcher) -> Vec<(u32, u32, u32, u32)> {
        let mut sent = Vec::new();
        dispatcher.test_for_each_queued_action::<crate::io_uring::model::IoUringAction>(|action| {
            let crate::io_uring::model::IoUringAction::Sendmsg { buffer, .. } = action else {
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

    /// Every message sent to the mapping handle.
    fn sent_to_handle(fixture: &Fixture) -> Vec<(u32, u32, u32, u32)> {
        sent(&fixture.dispatcher)
            .into_iter()
            .filter(|(object, ..)| *object == HANDLE)
            .collect()
    }

    fn closed(fixture: &Fixture) -> bool {
        fixture.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        })
    }

    #[test]
    fn the_global_is_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(HyprlandToplevelMappingManagerV1::INTERFACE_NAME));
        assert_eq!(
            HyprlandToplevelMappingManagerV1Global.interface(),
            ("hyprland_toplevel_mapping_manager_v1", 1)
        );

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut global = HyprlandToplevelMappingManagerV1Global;
        global.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
        assert!(client.contains_object(HyprlandToplevelMappingManagerV1Id::from(6), &state));
    }

    #[test]
    fn the_window_address_is_the_window_id_split_in_halves() {
        let window = WindowId::for_tests(WINDOW_RAW);
        assert_eq!(window.hyprland_address(), WINDOW_RAW);
        assert_eq!(window.hyprland_address(), window.as_u64());
        assert_eq!(window.hyprland_handle32(), 3);
    }

    #[test]
    fn an_ext_handle_gets_the_window_address() {
        let mut fixture = new_fixture();
        let toplevel = mapped_ext_handle(&mut fixture);
        get_window(&mut fixture, 0, toplevel).unwrap();
        assert!(handle_exists(&fixture));
        assert_eq!(sent_to_handle(&fixture), vec![(HANDLE, 0, 2, 3)]);
        assert!(!closed(&fixture));
    }

    #[test]
    fn a_wlr_handle_gets_the_window_address() {
        let mut fixture = new_fixture();
        let toplevel = mapped_wlr_handle(&mut fixture);
        get_window(&mut fixture, 1, toplevel).unwrap();
        assert!(handle_exists(&fixture));
        assert_eq!(sent_to_handle(&fixture), vec![(HANDLE, 0, 2, 3)]);
        assert!(!closed(&fixture));
    }

    #[test]
    fn a_closed_ext_handle_fails() {
        let mut fixture = new_fixture();
        let toplevel = mapped_ext_handle(&mut fixture);
        unmap_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        test_deliver(&mut fixture.client, &mut fixture.state, &mut fixture.dispatcher);
        get_window(&mut fixture, 0, toplevel).unwrap();
        assert!(handle_exists(&fixture));
        assert_eq!(sent_to_handle(&fixture), vec![(HANDLE, 1, 0, 0)]);
        assert!(!closed(&fixture));
    }

    #[test]
    fn a_closed_wlr_handle_fails() {
        let mut fixture = new_fixture();
        let toplevel = mapped_wlr_handle(&mut fixture);
        unmap_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        test_deliver(&mut fixture.client, &mut fixture.state, &mut fixture.dispatcher);
        get_window(&mut fixture, 1, toplevel).unwrap();
        assert!(handle_exists(&fixture));
        assert_eq!(sent_to_handle(&fixture), vec![(HANDLE, 1, 0, 0)]);
        assert!(!closed(&fixture));
    }

    #[test]
    fn an_unmapped_window_fails_before_closed_is_delivered() {
        let mut fixture = new_fixture();
        let toplevel = mapped_ext_handle(&mut fixture);
        unmap_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        get_window(&mut fixture, 0, toplevel).unwrap();
        assert_eq!(sent_to_handle(&fixture), vec![(HANDLE, 1, 0, 0)]);
    }

    #[test]
    fn a_remapped_window_fails_on_the_old_handle() {
        let mut fixture = new_fixture();
        let toplevel = mapped_wlr_handle(&mut fixture);
        unmap_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        map_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        get_window(&mut fixture, 1, toplevel).unwrap();
        assert_eq!(sent_to_handle(&fixture), vec![(HANDLE, 1, 0, 0)]);
    }

    #[test]
    fn an_unknown_toplevel_disconnects_without_a_handle() {
        let mut fixture = new_fixture();
        assert!(get_window(&mut fixture, 0, 99).is_err());
        assert!(!handle_exists(&fixture));
        assert!(closed(&fixture));
        // wl_display.error(object = manager, code = invalid_object = 0)
        assert!(sent(&fixture.dispatcher).contains(&(1, 0, MANAGER, 0)));
        assert!(sent_to_handle(&fixture).is_empty());
    }

    #[test]
    fn a_wlr_handle_passed_as_an_ext_handle_disconnects() {
        let mut fixture = new_fixture();
        let toplevel = mapped_wlr_handle(&mut fixture);
        assert!(get_window(&mut fixture, 0, toplevel).is_err());
        assert!(!handle_exists(&fixture));
        assert!(closed(&fixture));
        assert!(sent(&fixture.dispatcher).contains(&(1, 0, MANAGER, 0)));
    }

    #[test]
    fn the_handle_answers_once_and_outlives_the_manager() {
        let mut fixture = new_fixture();
        let toplevel = mapped_ext_handle(&mut fixture);
        get_window(&mut fixture, 0, toplevel).unwrap();

        let manager = fixture.manager.object_id();
        dispatch(&mut fixture, manager, MANAGER, 2, &[]).unwrap();
        assert!(!fixture
            .client
            .contains_object(HyprlandToplevelMappingManagerV1Id::from(MANAGER), &fixture.state));
        assert!(handle_exists(&fixture));

        unmap_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        test_deliver(&mut fixture.client, &mut fixture.state, &mut fixture.dispatcher);
        assert_eq!(sent_to_handle(&fixture), vec![(HANDLE, 0, 2, 3)]);

        let handle = fixture
            .client
            .resolve(HyprlandToplevelWindowMappingHandleV1Id::from(HANDLE), &fixture.state)
            .unwrap()
            .object_id();
        dispatch(&mut fixture, handle, HANDLE, 0, &[]).unwrap();
        assert!(!handle_exists(&fixture));
        assert!(!closed(&fixture));
    }
}
```

### 1e. `src/globals.rs`

1. In the `use crate::{ … wayland_objects::{ … } }` block, directly after the
   line `        ext_workspace_manager_v1::ExtWorkspaceManagerV1Global,` insert
   (8-space indentation):
   ```rust
           hyprland_toplevel_mapping_manager_v1::HyprlandToplevelMappingManagerV1Global,
   ```
2. In `Globals::initialize`, directly **above** the marker line
   `            // Round 4, track B: LOCK_NOTIFY_PLAN.md, FOCUS_GRAB_PLAN.md, GLOBAL_SHORTCUTS_PLAN.md`
   insert (12-space indentation):
   ```rust
               HyprlandToplevelMappingManagerV1Global::new,
   ```
   So the list reads: `// Round 4, track A: …`, `HyprlandToplevelMappingManagerV1Global::new,`,
   `// Round 4, track B: …`.

### 1f. `src/security_context.rs`

In the test `hidden_globals_from_the_decision_table_are_hidden`, directly after
the line `            "hyprland_ctm_control_manager_v1",` insert:
```rust
            "hyprland_toplevel_mapping_manager_v1",
```
Do **not** touch `SANDBOX_ALLOWED_INTERFACES`.

### Tests

All in the `#[cfg(test)] mod tests` of
`src/wayland_objects/hyprland_toplevel_mapping_manager_v1.rs`, already given in
full in 1d. The fixture copies the capture tests' `insert_toplevel` with
`WindowId::for_tests(0x0000_0002_0000_0003)`, binds an ext list (id 50) or a
wlr manager (id 51, version 3), maps the window and delivers the capture
events, then sends requests to manager 70 creating handle 71.

What each test covers (and why it fails without the change):
1. `the_global_is_advertised_at_version_one` — fails without 1e (the global is
   not in `Globals::initialize`).
2. `the_window_address_is_the_window_id_split_in_halves` — the contract
   helpers of 1a (does not compile without them; checks `hyprland_address == as_u64`
   and `hyprland_handle32` is the low half).
3. `an_ext_handle_gets_the_window_address` / 4.
   `a_wlr_handle_gets_the_window_address` — `window_address(address_hi = 2,
   address = 3)` for window `0x0000_0002_0000_0003`, on handle 71, as the
   only message to 71; would fail with swapped halves or with `failed`.
5. `a_closed_ext_handle_fails` / 6. `a_closed_wlr_handle_fails` — after
   unmap and delivery of `closed`, the answer is `failed` and the client is
   not disconnected.
7. `an_unmapped_window_fails_before_closed_is_delivered` — unmap without
   delivering `closed`: still `failed`.

Note: the `.filter(|toplevel| !toplevel.is_closed())` lines in the manager are
defensive. `closed` is only set by unmap, which already removes the key from
`by_window`, so no test can reach that filter on its own; tests 5 to 7 cover
the unmap path. Do not try to write a test for the filter alone.
8. `a_remapped_window_fails_on_the_old_handle` — unmap + map again: the old
   handle names the old key, answer `failed`.
9. `an_unknown_toplevel_disconnects_without_a_handle` — unknown `toplevel`:
   `Err`, client closed, `wl_display.error(object 70, code 0)`, no handle
   object, nothing sent to 71.
10. `a_wlr_handle_passed_as_an_ext_handle_disconnects` — wrong interface for
    `toplevel` (type-checked resolve): same as 9.
11. `the_handle_answers_once_and_outlives_the_manager` — manager `destroy`
    leaves the handle; a later unmap sends nothing more to the handle; handle
    `destroy` removes it without closing the client.

Sandbox assertion (1f): it passes without 1f too, because hidden is the
default; it is a guard against a later edit of `SANDBOX_ALLOWED_INTERFACES`
(the index asks for it).

**Done when:**
- `cargo fmt` leaves no diff in the files of this phase (`cargo fmt -- --check`
  passes);
- `cargo build` shows no warning (`cargo build 2>&1 | grep -c '^warning'` is 0);
- `cargo test hyprland_toplevel_mapping` runs 11 tests, all pass;
- `cargo test security_context` passes;
- full `cargo test`: only the known failures (`R3_EXECUTOR_RULES.md`);
- `rg -n 'hyprland_toplevel_mapping_manager_v1, HyprlandToplevelMappingManagerV1|hyprland_toplevel_window_mapping_handle_v1, HyprlandToplevelWindowMappingHandleV1' src/wayland_objects/mod.rs`
  prints nothing (stubs gone);
- `rg -n 'fn hyprland_address|fn hyprland_handle32' src/window.rs` prints 2 lines;
- `rg -n 'HyprlandToplevelMappingManagerV1Global::new' src/globals.rs` prints 1 line;
- `rg -n '"hyprland_toplevel_mapping_manager_v1"' src/security_context.rs` prints
  exactly 1 line (inside the hidden-globals test);
- `git status --short | grep -v '^??'` lists exactly: `src/globals.rs`,
  `src/security_context.rs`, `src/wayland_objects/mod.rs`, `src/window.rs`,
  and the two new files (`??` before `git add`).

**Commit** (stage exactly these six files by name:
`src/window.rs src/wayland_objects/mod.rs src/globals.rs src/security_context.rs src/wayland_objects/hyprland_toplevel_mapping_manager_v1.rs src/wayland_objects/hyprland_toplevel_window_mapping_handle_v1.rs`;
use this message exactly):
```
Add hyprland-toplevel-mapping-v1

Advertise hyprland_toplevel_mapping_manager_v1 (hidden from sandboxed
clients). get_window_for_toplevel and get_window_for_toplevel_wlr answer
at once with the window address, WindowId::hyprland_address, or with
failed when the handle is closed or its toplevel is no longer mapped.
Add the hyprland_address and hyprland_handle32 helpers on WindowId.
```

---

## Phase 2 — Documentation

### 2a. `ARCHITECTURE.md` section 5.11

Anchor: the line `## 6. Linux Graphics Stack: The Lower Half` (`ARCHITECTURE.md:380`).
Directly above it (so that there is one blank line between the end of 5.10 and
the new heading, and one blank line between the new section and `## 6.`),
insert exactly:
```markdown
## 5.11 Toplevel mapping

`hyprland_toplevel_mapping_manager_v1` (v1, `src/wayland_objects/hyprland_toplevel_mapping_manager_v1.rs`) turns an `ext_foreign_toplevel_handle_v1` or a `zwlr_foreign_toplevel_handle_v1` into the window "address" Hyprland clients use (xdg-desktop-portal-hyprland, then hyprland-toplevel-export). The address is `WindowId::hyprland_address()`, which is `WindowId::as_u64()`, the IPC window `id`; `window_address` sends its upper and lower 32 bits. `WindowId::hyprland_handle32()` is the lower half, the `handle` of `capture_toplevel` (5.12). Window ids are never reused, so an address never names a newer window.

The answer is sent at once, in the request that creates the `hyprland_toplevel_window_mapping_handle_v1`, and it is the handle's only event. The foreign-toplevel handle stores the toplevel key of one map (`src/capture.rs`; a map after an unmap gets a new key): the key leads to the root surface (`capture::root_surface_for_toplevel_key`), then to the window (`State::window_for_root`). `failed` is sent when the handle is closed, when the toplevel was unmapped (even before `closed` reached the client), and for a handle of an earlier map of the same window. Managed X windows are answered like xdg toplevels. A `toplevel` that is not a live object of the right interface is `invalid_object` on the manager and disconnects. Destroying the manager keeps its handles; nothing is tracked outside the object map, so destroy and disconnect need no cleanup. Sandboxed clients do not see the global.

```
(The fenced block above ends with an empty line; keep exactly one blank line
before `## 6.`.)

**Done when:** `rg -n '^## 5.11 Toplevel mapping$' ARCHITECTURE.md` prints one
line whose number is smaller than the line of `rg -n '^## 6\. ' ARCHITECTURE.md`;
`rg -n -B2 '^## 6\. ' ARCHITECTURE.md` shows, in order, the last line of the
5.11 text, an empty line, then the `## 6.` heading (fix the blank line if not);
`git diff --stat` shows only `ARCHITECTURE.md`; `cargo build` and
`cargo test hyprland_toplevel_mapping` still pass (no code change).

**Commit** (stage `ARCHITECTURE.md` only; message exactly):
```
Document hyprland-toplevel-mapping in ARCHITECTURE.md

Add section 5.11: what the window address is, when the mapping handle
answers window_address or failed, and how the objects are cleaned up.
```

---

## Manual tests (cannot run in the executor's environment)

1. `WAYLAND_DEBUG=1 xdg-desktop-portal-hyprland` (with tema's
   `XDG_CURRENT_DESKTOP` set so the portal starts; or any client that binds
   the manager): the registry lists `hyprland_toplevel_mapping_manager_v1`
   v1; for each listed toplevel the log shows
   `hyprland_toplevel_window_mapping_handle_v1#N.window_address(0, <id>)`
   right after the request, and `<id>` equals the window's `id` from
   `temactl` / IPC `windows`.
2. Close a window while the portal's picker is open: a mapping requested for
   it afterwards gets `failed`; the portal does not crash.
3. An `xterm` under Xwayland is listed and mapped like a Wayland window.
4. A Flatpak (security-context) client does not see the global
   (`WAYLAND_DEBUG=1 flatpak run …` shows no `hyprland_toplevel_mapping_manager_v1`).

---

## Risks / things the executor must STOP on

- Phase 0 must be committed (the stubs, the generated module, the
  `// Round 4, track A/B/C` markers). If a marker or stub line is missing or
  different, stop.
- If a generated name differs from "Generated names" (for example the
  `toplevel` field is a `WaylandId` instead of `ExtForeignToplevelHandleV1Id`),
  stop; do not add conversions.
- If `ExtForeignToplevelHandleV1::key`/`is_closed`,
  `ZwlrForeignToplevelHandleV1::key`/`is_closed`,
  `capture::root_surface_for_toplevel_key`, `capture::test_toplevel_for_window`,
  `capture::test_deliver`, `ExtForeignToplevelListV1::attach`,
  `ZwlrForeignToplevelManagerV1::attach`, `XdgToplevel::new` (4 args) or
  `test_set_identity` are missing or have another signature or visibility,
  stop. Do not change `src/capture.rs`.
- If the compiler reports an unused import in one of the two new files,
  stop and report it (the import lists were compiled as written).
- Sibling plans: `TOPLEVEL_EXPORT_PLAN.md` (same track, after this plan) uses
  `WindowId::hyprland_handle32` and inserts its global line under the same
  track-A marker, below this plan's line; it may also add a line to the same
  hidden-globals test. Tracks B and C add lines to the same test and to
  `src/wayland_objects/mod.rs` / `src/globals.rs` in other worktrees; the
  merge conflicts are mechanical (index, "Merging the tracks").
- The full `cargo test` must show only the known failures listed in
  `R3_EXECUTOR_RULES.md`. Any other failure: stop.
