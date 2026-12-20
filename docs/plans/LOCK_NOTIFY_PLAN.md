# hyprland-lock-notify-v1: implementation plan

## Goal

Implement `hyprland_lock_notifier_v1` (version 1) and
`hyprland_lock_notification_v1` (version 1) so that clients such as hypridle
(`on_lock_cmd` / `on_unlock_cmd`), bars and notification daemons learn when
the session is locked and unlocked.

Spec: `protocols/hyprland-protocols/protocols/hyprland-lock-notify-v1.xml`.

Round: `PROTOCOLS_ROUND4_PLAN.md`, track B, plan 1 of 3 (then
`FOCUS_GRAB_PLAN.md`, `GLOBAL_SHORTCUTS_PLAN.md`). Prerequisites, both
committed: `SESSION_LOCK_REPLACEMENT_FIX_PLAN.md` (on `wip`, before Round 4
Phase 0: a cancelled replacement locker returns to `Abandoned`), then Round 4
Phase 0 (generated types exist; the two interfaces are `fake_obj!` stubs; the
track markers exist in `Globals::initialize`).

Three phases, in order, one commit each, tree green after each. Every design
choice is made below. If the code does not match what this plan describes,
stop and report (`R3_EXECUTOR_RULES.md`). Line numbers are hints taken at
`wip` `9796077` + the replacement fix + Phase 0; the quoted anchors are the
truth.

This plan was prototyped: every phase below was applied verbatim on
`9796077` + `SESSION_LOCK_REPLACEMENT_FIX_PLAN.md` + the Phase 0 patch; each built with no warnings, its tests passed,
and the full `cargo test` showed only the 10 known `x11::gen::xml::tests`
failures (plus the known `process::sys` flake, which passed on rerun).

Reference: Hyprland `src/protocols/LockNotify.cpp/.hpp`, called from
`src/protocols/SessionLock.cpp` (`CSessionLock::sendLocked` → `onLocked`,
`unlock_and_destroy` → `onUnlocked`, `forceLock`/`forceUnlock`).

---

## Generated names (from Phase 0, `src/protocol_generated.rs`)

- Ids: `HyprlandLockNotifierV1Id`, `HyprlandLockNotificationV1Id`.
- `hyprland_lock_notifier_v1::Request::{Destroy, GetLockNotification { id: HyprlandLockNotificationV1Id }}`
  (opcodes 0, 1; the only argument of opcode 1 is the new id).
- `hyprland_lock_notification_v1::Request::Destroy` (opcode 0).
- `hyprland_lock_notification_v1::Event::{Locked, Unlocked}` (opcodes 0, 1, no args).
- Constants: `INTERFACE_NAME` `"hyprland_lock_notifier_v1"` /
  `"hyprland_lock_notification_v1"`, `INTERFACE_VERSION` 1, implemented on
  `crate::wayland_objects::hyprland_lock_notifier_v1::HyprlandLockNotifierV1` and
  `crate::wayland_objects::hyprland_lock_notification_v1::HyprlandLockNotificationV1`
  (so the two structs must have exactly these names and paths).
- No `error` enum: the protocol defines no client error.

---

## Decisions (settled, do not revisit)

**What "locked" means** (spec: notify after transition periods; for
ext-session-lock, `locked` corresponds to ext-session-lock `locked`).
tema's state machine is `SessionLockPhase` (`src/session_lock.rs`):
`Unlocked`, `Locking` (lock accepted, waiting for every output to present),
`Locked` (`confirm_if_presented` succeeded; ext-session-lock `locked` is being
sent), `Abandoned` (the confirmed locker died; desktop stays covered in red,
a replacement may lock; a replacement cancelled before its own `locked`
returns to `Abandoned`, per `SESSION_LOCK_REPLACEMENT_FIX_PLAN.md`). The announced lock-notify state is derived:

| Phase | Announced |
|---|---|
| `Unlocked` | unlocked |
| `Locking` | unchanged (a first lock is not locked yet; a replacement after `Abandoned` never unlocked) |
| `Locked` | locked |
| `Abandoned` | locked |

Consequences, each covered by a test:
- lock requested (`Locking`): nothing;
- ext-session-lock `locked` sent to the locker (presentation barrier met,
  through `on_protected_frame_presented`, `on_output_powered_off` or
  `confirm_lock`): `locked`;
- lock destroyed or locker disconnected before `locked` (`cancel_pending`):
  nothing;
- locker died after `locked` (`Abandoned`): nothing (stays locked);
- replacement locker accepted and confirmed: nothing (already locked);
- `unlock_and_destroy` after `locked`: `unlocked`;
- replacement locker destroyed/disconnected before its own `locked`
  (`cancel_pending` returns to `Abandoned`): nothing (stays locked).

Hyprland matches: `onLocked` from `CSessionLock::sendLocked`, `onUnlocked` from
`unlock_and_destroy`, nothing on locker death; its `m_isLocked` guard drops a
second `onLocked` from a replacement locker, and a cancelled replacement
leaves it locked too (its `m_locked` is only cleared by `unlock_and_destroy`).

**No duplicate events.** Two guards:
- `State::lock_notify.locked` (global): `sync` acts only when the derived
  state flips, and then queues one `ClientAction::LockNotification
  { notification, locked }` per listed notification.
- `HyprlandLockNotificationV1.locked` (per object, like Hyprland's
  `m_locked`): `send_state` sends only when the value differs from the last
  event this object sent, so `unlocked` can never be first and no event
  repeats, whatever the queue order. `Resolved` ids are generational, so a
  stale action never reaches a newer object reusing the slot.

**Initial state.** Spec and Hyprland: a notification created while locked gets
`locked` immediately. The notifier's `get_lock_notification` handler sends it
synchronously right after `insert_object` when `state.lock_notify.locked()`
is true. Nothing is sent when unlocked.

**Where `sync` is called** (all in `src/wayland_objects/ext_session_lock_v1.rs`,
the only code that changes the phase): `confirm_lock` (directly after
`confirm_if_presented` succeeds, before the locker's own `send_locked`,
because `lock` still borrows `state` afterwards; the order between watchers
and the locker is not specified), `on_protected_frame_presented` and
`on_output_powered_off` (after the ext-session-lock `locked` action is
queued), `ExtSessionLockV1::on_client_disconnect`
and `release_lock` (after `publish_locked_hint`). `accept_lock` is not hooked:
`Unlocked → Locking` and `Abandoned → Locking` never change the announced
state. `sync` is idempotent, so extra calls are harmless.
With the replacement fix in place, the hook in `on_client_disconnect` (2c.1)
and the cancel branch of `release_lock` never change the announced state
(first lock cancelled: `Locking → Unlocked`, never announced; locker died:
`Abandoned`; replacement cancelled: back to `Abandoned`). They are kept as
documented-defensive calls so any future phase change on those paths is
announced; no test can observe them today (see Phase 2 tests).

**Other lock sources: none.** Checked: IPC (`src/ipc/`) has no lock command;
idle (`ext_idle_notifier_v1`) only notifies the idle daemon, which runs the
locker; VT switching (`src/session.rs`, `dbus.rs` `note_session_resumed`)
never changes the phase and sends nothing; logind `Lock`/`Unlock` are not
handled by tema (the idle daemon's `lock_cmd` handles them); output power
only releases outputs from the barrier (covered by `on_output_powered_off`).
`state.session_lock.install` is also called from tests in `capture.rs` and
`input/gesture.rs`; these are test-only and need no hook.

**Lifetime.**
- Destroying the notifier keeps its notifications (spec).
- `hyprland_lock_notification_v1.destroy` and client disconnect remove the
  object from `State::lock_notify` (matched by client id + wayland id).
- No surface/output/seat/window is referenced. Multi-seat, Xwayland and VT
  switches do not matter: the lock is compositor-wide.

**Sandboxing.** Hidden from security-context clients (index decision). Hidden
is the default (`SANDBOX_ALLOWED_INTERFACES` is not touched); Phase 1 adds the
interface to the existing `hidden_globals_from_the_decision_table_are_hidden`
test. That assertion passes before and after the change; it guards against a
later whitelist edit.

**Registration.** The global line uses a full path in the `Globals::initialize`
list (no new `use` line in `src/globals.rs`), directly above the
`// Round 4, track C:` marker, so track merges stay mechanical.

No `DEFAULT (open question)` decisions in this plan.

---

## What already exists (reuse, do not rebuild)

- Template global + object + tests: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs`.
- Session lock: `src/session_lock.rs` (`SessionLockPhase`, `SessionLock::phase`,
  `set_phase_for_tests`), `src/wayland_objects/ext_session_lock_v1.rs`
  (`confirm_lock` `:159`, `on_protected_frame_presented` `:173`,
  `on_output_powered_off` `:190`, `release_lock` `:207`,
  `ExtSessionLockV1::on_client_disconnect` `:131`, `publish_locked_hint` `:394`).
- Delivering an event from the global `Dispatcher`:
  `dispatcher.dispatch_to(client_id, ClientAction::…)` handled in
  `impl Model for Client` (`src/clients.rs`, e.g. `SendSessionLockLocked`
  `:4220`). `ClientDispatcher` derefs to `crate::runner::Dispatcher`, so a
  function taking `&mut Dispatcher` accepts `dispatcher` from a request handler.
- Lock manager tests and helpers: `src/wayland_objects/ext_session_lock_manager_v1.rs`
  `mod tests` (`insert_manager`, `lock`, `dispatch`, `request`, `LOCK_ID`).
- Hidden-globals test: `src/security_context.rs:169`.

---

## Phase 1: objects, global, registry

**Goal:** the global is advertised; clients create and destroy notifications;
they are listed in `State::lock_notify`; a notification created while
`lock_notify` says locked gets `locked` at once. Nothing changes the
announced state yet (it stays unlocked), so no event is sent in practice.

### 1a. `src/wayland_objects/mod.rs`
1. Directly after the line `pub mod hyprland_ctm_control_manager_v1;` (`:29`) insert:
   ```rust
   pub mod hyprland_lock_notification_v1;
   pub mod hyprland_lock_notifier_v1;
   ```
2. In the `fake_obj!` block, under the comment
   `// Round 4, track B (LOCK_NOTIFY_PLAN.md, FOCUS_GRAB_PLAN.md, GLOBAL_SHORTCUTS_PLAN.md)`,
   delete exactly these two lines (keep the comment and the other lines):
   ```rust
       { hyprland_lock_notifier_v1, HyprlandLockNotifierV1 },
       { hyprland_lock_notification_v1, HyprlandLockNotificationV1 },
   ```

### 1b. New file `src/wayland_objects/hyprland_lock_notification_v1.rs`

```rust
//! `hyprland_lock_notification_v1`: `locked` / `unlocked` for clients that watch the
//! session lock (hypridle `on_lock_cmd` / `on_unlock_cmd`, bars, notification daemons).
//!
//! Every live notification is listed in `State::lock_notify`. Each object remembers the
//! last event it sent, so it never sends the same event twice in a row and never sends
//! `unlocked` first, whatever order the compositor-side updates arrive in.

use crate::{
    clients::{Client, ClientDispatcher, ClientId, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{hyprland_lock_notification_v1, HyprlandLockNotificationV1Id, WaylandId},
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

/// Compositor-wide lock-notify state, `State::lock_notify`.
#[derive(Clone, Debug, Default)]
pub struct LockNotify {
    /// The state last announced to every notification. New notifications start from it.
    locked: bool,
    /// Live notification objects. Destroying the notifier does not clear this.
    notifications: Vec<Resolved<HyprlandLockNotificationV1Id>>,
}

impl LockNotify {
    pub fn locked(&self) -> bool {
        self.locked
    }

    #[cfg(test)]
    pub(crate) fn notifications(&self) -> &[Resolved<HyprlandLockNotificationV1Id>] {
        &self.notifications
    }

    #[cfg(test)]
    pub(crate) fn set_locked_for_tests(&mut self, locked: bool) {
        self.locked = locked;
    }
}

/// List a new notification so later lock transitions reach it.
pub(crate) fn register(state: &mut State, notification: Resolved<HyprlandLockNotificationV1Id>) {
    state.lock_notify.notifications.push(notification);
}

#[derive(Debug)]
pub struct HyprlandLockNotificationV1 {
    id: HyprlandLockNotificationV1Id,
    client_id: ClientId,
    /// `true` after `locked` was sent, `false` before any event and after `unlocked`.
    locked: bool,
}

impl HyprlandLockNotificationV1 {
    pub(crate) fn new(id: HyprlandLockNotificationV1Id, client_id: ClientId) -> Self {
        Self { id, client_id, locked: false }
    }

    #[cfg(test)]
    pub(crate) fn locked(&self) -> bool {
        self.locked
    }

    /// Send `locked` or `unlocked` only when it differs from the last event sent.
    pub(crate) fn send_state(&mut self, locked: bool, dispatcher: &mut ClientDispatcher) {
        if self.locked == locked {
            return;
        }
        self.locked = locked;
        let event = if locked {
            hyprland_lock_notification_v1::Event::Locked
        } else {
            hyprland_lock_notification_v1::Event::Unlocked
        };
        self.send_event(event, dispatcher);
    }

    fn unregister(&self, state: &mut State) {
        let (client_id, id) = (self.client_id, self.id);
        state.lock_notify.notifications.retain(|notification| {
            notification.client_id() != client_id || notification.wayland_id() != id
        });
    }
}

impl Object for HyprlandLockNotificationV1 {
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
            hyprland_lock_notification_v1::Request::Destroy => {
                self.unregister(state);
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        self.unregister(state);
    }
}
```

### 1c. New file `src/wayland_objects/hyprland_lock_notifier_v1.rs`

```rust
//! `hyprland_lock_notifier_v1`. Advertised at version 1, hidden from sandboxed clients.
//!
//! Same model as Hyprland's `CLockNotifyProtocol`: the notifier only creates
//! notifications, and a notification created while the session is locked gets
//! `locked` at once (spec of `get_lock_notification`).

use crate::{
    clients::{Client, ClientDispatcher, RawRequest},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        hyprland_lock_notifier_v1, Constants, HyprlandLockNotificationV1Id,
        HyprlandLockNotifierV1Id, NewId, WaylandId,
    },
    state::{GrabbedObject, State},
    wayland_objects::{
        hyprland_lock_notification_v1::{register, HyprlandLockNotificationV1},
        wl_display::WlDisplay,
    },
};

#[derive(Debug)]
pub struct HyprlandLockNotifierV1Global;

impl HyprlandLockNotifierV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for HyprlandLockNotifierV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (HyprlandLockNotifierV1::INTERFACE_NAME, HyprlandLockNotifierV1::INTERFACE_VERSION)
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
            HyprlandLockNotifierV1 { id: HyprlandLockNotifierV1Id::from(id) },
        );
    }
}

#[derive(Debug)]
pub struct HyprlandLockNotifierV1 {
    id: HyprlandLockNotifierV1Id,
}

impl Object for HyprlandLockNotifierV1 {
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
        use hyprland_lock_notifier_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            GetLockNotification { id } => {
                let id = HyprlandLockNotificationV1Id::from(id);
                let locked = state.lock_notify.locked();
                let client_id = client.client_id();
                let (resolved, notification) =
                    client.insert_object(state, HyprlandLockNotificationV1::new(id, client_id));
                notification.send_state(locked, dispatcher);
                register(state, resolved);
                log::debug!(
                    "lock-notify: client={:?} notification={:?} locked={}",
                    client_id,
                    id,
                    locked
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
        object::{Object, RequestResult},
        protocol_generated::{
            Constants, HyprlandLockNotificationV1Id, HyprlandLockNotifierV1Id, NewId,
        },
        runner::Model,
        state::ObjectId,
        test_support::{state_for_tests, test_client_and_dispatcher},
        wayland_objects::hyprland_lock_notification_v1::HyprlandLockNotificationV1,
    };

    use super::{HyprlandLockNotifierV1, HyprlandLockNotifierV1Global};

    struct Fixture {
        state: crate::state::State,
        client: Client,
        dispatcher: crate::runner::Dispatcher,
        manager: crate::clients::Resolved<HyprlandLockNotifierV1Id>,
    }

    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(1);
        let (manager, _) = client.insert_object(
            &mut state,
            HyprlandLockNotifierV1 { id: HyprlandLockNotifierV1Id::from(6) },
        );
        Fixture { state, client, dispatcher, manager }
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

    /// `get_lock_notification(id)` on the notifier (wire id 6, opcode 1).
    fn get_notification(fixture: &mut Fixture, id: u32) -> RequestResult {
        let manager = fixture.manager.object_id();
        dispatch(fixture, manager, 6, 1, &[id])
    }

    fn notification(
        fixture: &Fixture,
        id: u32,
    ) -> Option<crate::clients::Resolved<HyprlandLockNotificationV1Id>> {
        fixture
            .client
            .resolve(HyprlandLockNotificationV1Id::from(id), &fixture.state)
    }

    fn closed(fixture: &Fixture) -> bool {
        fixture.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        })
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

    #[test]
    fn the_notifier_is_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(HyprlandLockNotifierV1::INTERFACE_NAME));
        assert_eq!(HyprlandLockNotifierV1Global.interface(), ("hyprland_lock_notifier_v1", 1));

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut global = HyprlandLockNotifierV1Global;
        global.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
        assert!(client.contains_object(HyprlandLockNotifierV1Id::from(6), &state));
    }

    #[test]
    fn a_notification_while_unlocked_is_listed_and_silent() {
        let mut fixture = new_fixture();
        get_notification(&mut fixture, 7).unwrap();
        let resolved = notification(&fixture, 7).expect("notification object");
        assert_eq!(fixture.state.lock_notify.notifications(), &[resolved]);
        assert!(!resolved.rref(&fixture.state).locked());
        assert!(sent(&fixture.dispatcher).is_empty());
        assert!(!closed(&fixture));
    }

    #[test]
    fn a_notification_while_locked_gets_locked_at_once() {
        let mut fixture = new_fixture();
        fixture.state.lock_notify.set_locked_for_tests(true);
        get_notification(&mut fixture, 7).unwrap();
        let resolved = notification(&fixture, 7).expect("notification object");
        assert!(resolved.rref(&fixture.state).locked());
        assert_eq!(sent(&fixture.dispatcher), vec![(7, 0, 0, 0)]);
        assert!(!closed(&fixture));
    }

    #[test]
    fn destroying_a_notification_unlists_it() {
        let mut fixture = new_fixture();
        get_notification(&mut fixture, 7).unwrap();
        get_notification(&mut fixture, 8).unwrap();
        let first = notification(&fixture, 7).unwrap().object_id();
        dispatch(&mut fixture, first, 7, 0, &[]).unwrap();
        assert!(notification(&fixture, 7).is_none());
        let second = notification(&fixture, 8).unwrap();
        assert_eq!(fixture.state.lock_notify.notifications(), &[second]);
        assert!(!closed(&fixture));
    }

    #[test]
    fn destroying_the_notifier_keeps_its_notifications() {
        let mut fixture = new_fixture();
        get_notification(&mut fixture, 7).unwrap();
        let manager = fixture.manager.object_id();
        dispatch(&mut fixture, manager, 6, 0, &[]).unwrap();
        assert!(!fixture
            .client
            .contains_object(HyprlandLockNotifierV1Id::from(6), &fixture.state));
        let resolved = notification(&fixture, 7).expect("notification survives");
        assert_eq!(fixture.state.lock_notify.notifications(), &[resolved]);
    }

    #[test]
    fn client_disconnect_unlists_the_notification() {
        let mut fixture = new_fixture();
        get_notification(&mut fixture, 7).unwrap();
        fixture
            .client
            .process(&mut fixture.state, ClientAction::Close, &mut fixture.dispatcher)
            .unwrap();
        assert!(fixture.state.lock_notify.notifications().is_empty());
        assert!(notification(&fixture, 7).is_none());
    }

    #[test]
    fn send_state_never_repeats_and_never_starts_with_unlocked() {
        let mut fixture = new_fixture();
        let (resolved, _) = fixture.client.insert_object(
            &mut fixture.state,
            HyprlandLockNotificationV1::new(
                HyprlandLockNotificationV1Id::from(7),
                ClientId::from_raw(1),
            ),
        );
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        for locked in [false, true, true, false, false] {
            resolved
                .ref_mut(&mut fixture.state)
                .send_state(locked, &mut client_dispatcher);
        }
        drop(client_dispatcher);
        assert_eq!(sent(&fixture.dispatcher), vec![(7, 0, 0, 0), (7, 1, 0, 0)]);
    }
}
```

### 1d. `src/state.rs`
1. In `pub struct State`, directly after the line (`:1248`)
   `    pub session_lock: crate::session_lock::SessionLock,` insert:
   ```rust
       /// `hyprland_lock_notification_v1` objects and the lock state last announced to them.
       pub lock_notify: crate::wayland_objects::hyprland_lock_notification_v1::LockNotify,
   ```
2. In the `State` initializer, directly after the line (`:1419`)
   `            session_lock: Default::default(),` insert:
   ```rust
               lock_notify: Default::default(),
   ```
   Each anchor occurs exactly once in `src/state.rs`; if not, stop.

### 1e. `src/globals.rs`
In `Globals::initialize`, directly above the line
`            // Round 4, track C: SERVER_DECORATION_PLAN.md, HYPRLAND_SURFACE_PLAN.md`
insert (12-space indentation, one line):
```rust
            crate::wayland_objects::hyprland_lock_notifier_v1::HyprlandLockNotifierV1Global::new,
```
Do not add a `use` line.

### 1f. `src/security_context.rs`
In `hidden_globals_from_the_decision_table_are_hidden` (`:169`), directly after
the line `            "hyprland_ctm_control_manager_v1",` insert:
```rust
            "hyprland_lock_notifier_v1",
```

### Tests (Phase 1)
In `hyprland_lock_notifier_v1.rs` (given in full above):
1. `the_notifier_is_advertised_at_version_one`: fails without 1e.
2. `a_notification_while_unlocked_is_listed_and_silent`: fails without `register`.
3. `a_notification_while_locked_gets_locked_at_once`: fails without the
   `send_state(locked, …)` call in `GetLockNotification`.
4. `destroying_a_notification_unlists_it`: fails without `unregister` in `Destroy`.
5. `destroying_the_notifier_keeps_its_notifications`.
6. `client_disconnect_unlists_the_notification`: fails without `on_client_disconnect`.
7. `send_state_never_repeats_and_never_starts_with_unlocked`: fails without the
   `self.locked == locked` guard.

**Done when:**
- `cargo fmt` then `cargo fmt -- --check` passes (the files above are already
  rustfmt-formatted);
- `cargo build` and `cargo test --no-run` print no `warning`;
- `cargo test hyprland_lock_notifier_v1` runs 7 tests, all pass;
- `cargo test security_context` passes;
- full `cargo test` shows only the known failures (`process::forker` / `process::sys` flakes: rerun `cargo test process::`; if that passes they count as known);
- `rg -n 'HyprlandLockNotifierV1Global::new' src/globals.rs` prints 1 line;
- `rg -n 'hyprland_lock_noti' src/wayland_objects/mod.rs` prints exactly the
  2 `pub mod` lines (no `fake_obj!` line left);
- `git status --short | grep -v '^??'` lists exactly `src/globals.rs`,
  `src/security_context.rs`, `src/state.rs`, `src/wayland_objects/mod.rs`
  (and the two new files show as `??` until staged).

**Commit** (stage exactly these six files by name:
`src/wayland_objects/hyprland_lock_notification_v1.rs`,
`src/wayland_objects/hyprland_lock_notifier_v1.rs`, `src/wayland_objects/mod.rs`,
`src/state.rs`, `src/globals.rs`, `src/security_context.rs`; message exactly):
```
Advertise hyprland-lock-notify and track notifications

Add the hyprland_lock_notifier_v1 global, hidden from sandboxed clients,
and its notification objects. Live notifications are listed in
State::lock_notify. A notification created while the session is locked
gets locked at once, and no object repeats an event. The session lock
does not drive the state yet.
```

---

## Phase 2: follow the session lock

**Goal:** `locked` and `unlocked` reach every notification on the transitions
in the Decisions table, exactly once each.

### 2a. `src/wayland_objects/hyprland_lock_notification_v1.rs`
1. Replace the import block
   ```rust
use crate::{
    clients::{Client, ClientDispatcher, ClientId, EventWriter, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{hyprland_lock_notification_v1, HyprlandLockNotificationV1Id, WaylandId},
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};
   ```
   with
   ```rust
use crate::{
    clients::{
        Client, ClientAction, ClientDispatcher, ClientId, EventWriter, RawRequest, Resolved,
    },
    object::{Object, Parser, RequestResult},
    protocol_generated::{hyprland_lock_notification_v1, HyprlandLockNotificationV1Id, WaylandId},
    runner::Dispatcher,
    session_lock::SessionLockPhase,
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};
   ```
2. Directly above the lines
   ```rust
   #[derive(Debug)]
   pub struct HyprlandLockNotificationV1 {
   ```
   insert (followed by one blank line):
   ```rust
/// Whether watchers see the session as locked in `phase`. `previous` is the state
/// last announced. A first lock is not locked until the locker gets `locked`
/// (`Locking` keeps `false`). An abandoned lock stays locked, and so does the
/// replacement locker that takes it over (`Locking` keeps `true`).
fn notified_locked(phase: SessionLockPhase, previous: bool) -> bool {
    match phase {
        SessionLockPhase::Unlocked => false,
        SessionLockPhase::Locking => previous,
        SessionLockPhase::Locked | SessionLockPhase::Abandoned => true,
    }
}

/// Announce a session-lock transition to every notification. Call it after every
/// change of `state.session_lock`'s phase; it does nothing when the announced
/// state does not change, so extra calls are harmless.
pub(crate) fn sync(state: &mut State, dispatcher: &mut Dispatcher) {
    let locked = notified_locked(state.session_lock.phase(), state.lock_notify.locked);
    if locked == state.lock_notify.locked {
        return;
    }
    state.lock_notify.locked = locked;
    log::info!(
        "lock-notify: session {} ({} notifications)",
        if locked { "locked" } else { "unlocked" },
        state.lock_notify.notifications.len()
    );
    for notification in state.lock_notify.notifications.iter().copied() {
        dispatcher.dispatch_to(
            notification.client_id(),
            ClientAction::LockNotification { notification, locked },
        );
    }
}
   ```
3. Append at the end of the file (after the closing `}` of
   `impl Object for HyprlandLockNotificationV1`, one blank line before it):
   ```rust
#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, ClientAction, ClientId, RawRequest},
        object::Object,
        protocol_generated::HyprlandLockNotificationV1Id,
        runner::{Dispatcher, Model},
        session_lock::SessionLockPhase,
        test_support::{state_for_tests, test_client_and_dispatcher},
    };

    use super::{register, sync, HyprlandLockNotificationV1};

    fn notices(dispatcher: &Dispatcher, locked: bool) -> usize {
        dispatcher.test_count_queued_action(|action: &ClientAction| {
            matches!(action, ClientAction::LockNotification { locked: value, .. } if *value == locked)
        })
    }

    /// `(object, opcode)` of every queued wire message.
    fn sent(dispatcher: &Dispatcher) -> Vec<(u32, u32)> {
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
            sent.push((object, opcode));
        });
        sent
    }

    #[test]
    fn sync_announces_only_real_transitions() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let (notification, _) = client.insert_object(
            &mut state,
            HyprlandLockNotificationV1::new(
                HyprlandLockNotificationV1Id::from(30),
                ClientId::from_raw(7),
            ),
        );
        register(&mut state, notification);
        // (phase, announced state, locked notices so far, unlocked notices so far)
        let steps = [
            (SessionLockPhase::Locking, false, 0, 0),
            (SessionLockPhase::Locked, true, 1, 0),
            (SessionLockPhase::Abandoned, true, 1, 0),
            (SessionLockPhase::Locking, true, 1, 0),
            (SessionLockPhase::Abandoned, true, 1, 0),
            (SessionLockPhase::Locking, true, 1, 0),
            (SessionLockPhase::Locked, true, 1, 0),
            (SessionLockPhase::Unlocked, false, 1, 1),
            (SessionLockPhase::Locking, false, 1, 1),
            (SessionLockPhase::Unlocked, false, 1, 1),
        ];
        for (phase, locked, locked_notices, unlocked_notices) in steps {
            state.session_lock.set_phase_for_tests(phase);
            sync(&mut state, &mut dispatcher);
            assert_eq!(state.lock_notify.locked(), locked, "{phase:?}");
            assert_eq!(notices(&dispatcher, true), locked_notices, "{phase:?}");
            assert_eq!(notices(&dispatcher, false), unlocked_notices, "{phase:?}");
        }
        assert!(dispatcher.test_has_queued_action_for(
            ClientId::from_raw(7),
            |action: &ClientAction| matches!(
                action,
                ClientAction::LockNotification { notification: target, locked: true }
                    if *target == notification
            )
        ));
    }

    #[test]
    fn the_action_sends_each_event_once() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let (notification, _) = client.insert_object(
            &mut state,
            HyprlandLockNotificationV1::new(
                HyprlandLockNotificationV1Id::from(30),
                ClientId::from_raw(7),
            ),
        );
        for locked in [false, true, true, false] {
            client
                .process(
                    &mut state,
                    ClientAction::LockNotification { notification, locked },
                    &mut dispatcher,
                )
                .unwrap();
        }
        assert_eq!(sent(&dispatcher), vec![(30, 0), (30, 1)]);
    }

    #[test]
    fn the_action_for_a_destroyed_notification_sends_nothing() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let (notification, _) = client.insert_object(
            &mut state,
            HyprlandLockNotificationV1::new(
                HyprlandLockNotificationV1Id::from(30),
                ClientId::from_raw(7),
            ),
        );
        register(&mut state, notification);
        {
            let request = RawRequest {
                object_id: 30,
                request_id: 0,
                arguments: Arguments::from_words(VecDeque::new()),
                fds: None,
            };
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client_dispatcher.set_requester_object_id_for_tests(30.into());
            state
                .objects
                .grab(notification.object_id())
                .on(&mut client, &mut state, request, &mut client_dispatcher)
                .unwrap();
        }
        assert!(state.lock_notify.notifications().is_empty());
        dispatcher.test_take_queued_actions::<crate::io_uring::model::IoUringAction>();
        client
            .process(
                &mut state,
                ClientAction::LockNotification { notification, locked: true },
                &mut dispatcher,
            )
            .unwrap();
        assert!(sent(&dispatcher).is_empty());
    }
}
   ```

### 2b. `src/clients.rs`
1. In `pub enum ClientAction`, directly after
   ```rust
       ReconfigureLockOutput {
           output_id: OutputId,
       },
   ```
   (`:1094`) insert:
   ```rust
       /// `hyprland_lock_notification_v1.locked` / `.unlocked` after a session-lock transition.
       LockNotification {
           notification: Resolved<crate::protocol_generated::HyprlandLockNotificationV1Id>,
           locked: bool,
       },
   ```
2. In `impl Model for Client`, `fn process`, directly above the arm line
   `            ReconfigureLockOutput { output_id } => {` (`:4229`) insert:
   ```rust
               LockNotification { notification, locked } => {
                   if let Some(notification) = notification.try_ref_mut(state) {
                       notification.send_state(locked, &mut dispatcher);
                   }
               }
   ```
   If the compiler reports another non-exhaustive `match` on `ClientAction`,
   stop and report (none existed in the prototype).

### 2c. `src/wayland_objects/ext_session_lock_v1.rs`
The hook line, used five times below, is exactly:
```rust
crate::wayland_objects::hyprland_lock_notification_v1::sync(state, dispatcher);
```
1. `ExtSessionLockV1::on_client_disconnect` (`:153`): after the 8-space-indented
   line `        publish_locked_hint(state, dispatcher);` insert the hook line
   with 8 spaces of indentation (before `crate::drm::request_outputs`).
2. `confirm_lock` (`:159`): directly after
   ```rust
       let Some(lock) = state.session_lock.confirm_if_presented() else {
           return false;
       };
   ```
   insert the hook line with 4 spaces of indentation.
3. `on_protected_frame_presented` (`:185`) and 4. `on_output_powered_off` (`:204`):
   each function ends with
   ```rust
       dispatcher.dispatch_to(client_id, crate::clients::ClientAction::SendSessionLockLocked);
   }
   ```
   In both, insert the hook line (4 spaces) after the `dispatch_to` line,
   before the closing `}`. The anchor occurs exactly twice in the file.
5. `release_lock` (`:245`): after the line that is exactly
   `    publish_locked_hint(state, dispatcher);` (4 spaces; it is the one
   directly after the closing `}` of the `if unlock { ... } else { ... }`
   block, immediately before `crate::drm::request_outputs(state, outputs, dispatcher);`)
   insert the hook line with 4 spaces. A plain substring search also hits the
   8-space line in `on_client_disconnect` (step 1); use the 4-space one here.

`rg -c 'hyprland_lock_notification_v1::sync' src/wayland_objects/ext_session_lock_v1.rs`
must print `5`.

### 2d. Tests in `src/wayland_objects/ext_session_lock_manager_v1.rs`
At the end of `mod tests`: directly after the closing `}` of the last test
`a_later_replacement_after_a_cancelled_one_locks_and_unlocks` (added by
`SESSION_LOCK_REPLACEMENT_FIX_PLAN.md`) and before the `}` that closes
`mod tests` (the last line of the file), insert (one blank line before it):
```rust
    /// A lock-notify watcher (client 7, notification 30) listed in `state.lock_notify`.
    fn watch_lock_notify(state: &mut State) {
        let mut watcher = Client::new_for_tests(ClientId::from_raw(7));
        let (notification, _) = watcher.insert_object(
            state,
            crate::wayland_objects::hyprland_lock_notification_v1::HyprlandLockNotificationV1::new(
                crate::protocol_generated::HyprlandLockNotificationV1Id::from(30),
                ClientId::from_raw(7),
            ),
        );
        crate::wayland_objects::hyprland_lock_notification_v1::register(state, notification);
    }

    /// Queued `ClientAction::LockNotification`s carrying `locked`.
    fn lock_notices(dispatcher: &Dispatcher, locked: bool) -> usize {
        dispatcher.test_count_queued_action(|action: &ClientAction| {
            matches!(action, ClientAction::LockNotification { locked: value, .. } if *value == locked)
        })
    }

    #[test]
    fn lock_notify_follows_presentation_abandon_and_unlock() {
        let mut state = state_for_tests();
        let output = state.insert_output(test_output_drm1(0, 0, 640, 480));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        insert_manager(&mut client, &mut state);
        watch_lock_notify(&mut state);

        lock(&mut client, &mut state, &mut dispatcher, LOCK_ID);
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Locking);
        assert_eq!(lock_notices(&dispatcher, true), 0);
        on_protected_frame_presented(&mut state, output, &mut dispatcher);
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Locked);
        assert_eq!(lock_notices(&dispatcher, true), 1);

        client
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Abandoned);
        let mut replacement = Client::new_for_tests(ClientId::from_raw(2));
        insert_manager(&mut replacement, &mut state);
        lock(&mut replacement, &mut state, &mut dispatcher, LOCK_ID);
        on_protected_frame_presented(&mut state, output, &mut dispatcher);
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Locked);
        assert_eq!(lock_notices(&dispatcher, true), 1);
        assert_eq!(lock_notices(&dispatcher, false), 0);

        dispatch(
            &mut replacement,
            &mut state,
            &mut dispatcher,
            ExtSessionLockV1Id::from(LOCK_ID),
            request(LOCK_ID, 2, 0),
        );
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Unlocked);
        assert_eq!(lock_notices(&dispatcher, true), 1);
        assert_eq!(lock_notices(&dispatcher, false), 1);
    }

    #[test]
    fn lock_notify_stays_silent_for_a_cancelled_lock() {
        let mut state = state_for_tests();
        state.insert_output(test_output_drm1(0, 0, 640, 480));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        insert_manager(&mut client, &mut state);
        watch_lock_notify(&mut state);
        lock(&mut client, &mut state, &mut dispatcher, LOCK_ID);
        dispatch(
            &mut client,
            &mut state,
            &mut dispatcher,
            ExtSessionLockV1Id::from(LOCK_ID),
            request(LOCK_ID, 0, 0),
        );
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Unlocked);
        assert_eq!(lock_notices(&dispatcher, true), 0);
        assert_eq!(lock_notices(&dispatcher, false), 0);
    }

    #[test]
    fn lock_notify_stays_locked_when_a_replacement_lock_is_cancelled() {
        let mut state = state_for_tests();
        let output = state.insert_output(test_output_drm1(0, 0, 640, 480));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        insert_manager(&mut client, &mut state);
        watch_lock_notify(&mut state);
        lock(&mut client, &mut state, &mut dispatcher, LOCK_ID);
        on_protected_frame_presented(&mut state, output, &mut dispatcher);
        client
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();
        let mut replacement = Client::new_for_tests(ClientId::from_raw(2));
        insert_manager(&mut replacement, &mut state);
        lock(&mut replacement, &mut state, &mut dispatcher, LOCK_ID);
        // The replacement gives up before its own `locked`: the session goes back
        // to `Abandoned` and stays locked.
        dispatch(
            &mut replacement,
            &mut state,
            &mut dispatcher,
            ExtSessionLockV1Id::from(LOCK_ID),
            request(LOCK_ID, 0, 0),
        );
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Abandoned);
        assert!(state.lock_notify.locked());
        assert_eq!(lock_notices(&dispatcher, true), 1);
        assert_eq!(lock_notices(&dispatcher, false), 0);
    }

    #[test]
    fn lock_notify_stays_locked_when_a_replacement_locker_disconnects() {
        let mut state = state_for_tests();
        let output = state.insert_output(test_output_drm1(0, 0, 640, 480));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        insert_manager(&mut client, &mut state);
        watch_lock_notify(&mut state);
        lock(&mut client, &mut state, &mut dispatcher, LOCK_ID);
        on_protected_frame_presented(&mut state, output, &mut dispatcher);
        client
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();
        let mut replacement = Client::new_for_tests(ClientId::from_raw(2));
        insert_manager(&mut replacement, &mut state);
        lock(&mut replacement, &mut state, &mut dispatcher, LOCK_ID);
        replacement
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Abandoned);
        assert!(state.lock_notify.locked());
        assert_eq!(lock_notices(&dispatcher, true), 1);
        assert_eq!(lock_notices(&dispatcher, false), 0);
    }

    #[test]
    fn lock_notify_follows_a_direct_confirm() {
        let mut state = state_for_tests();
        let output = state.insert_output(test_output_drm1(0, 0, 640, 480));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        insert_manager(&mut client, &mut state);
        watch_lock_notify(&mut state);
        lock(&mut client, &mut state, &mut dispatcher, LOCK_ID);
        state.session_lock.mark_output_presented(output);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            assert!(confirm_lock(&mut state, &mut client_dispatcher));
        }
        assert_eq!(lock_notices(&dispatcher, true), 1);
    }

    #[test]
    fn lock_notify_follows_a_confirm_by_power_off() {
        let mut state = state_for_tests();
        let output = state.insert_output(test_output_drm1(0, 0, 640, 480));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        insert_manager(&mut client, &mut state);
        watch_lock_notify(&mut state);
        lock(&mut client, &mut state, &mut dispatcher, LOCK_ID);
        crate::wayland_objects::ext_session_lock_v1::on_output_powered_off(
            &mut state,
            output,
            &mut dispatcher,
        );
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Locked);
        assert_eq!(lock_notices(&dispatcher, true), 1);
    }
```
No change to the module's `use` block (the new code uses full paths).

### Tests (Phase 2)
In `hyprland_lock_notification_v1.rs`:
1. `sync_announces_only_real_transitions`: walks every phase transition of the
   Decisions table; fails without `sync` / with a `Locking => false` mapping.
2. `the_action_sends_each_event_once`: fails without the 2b handler.
3. `the_action_for_a_destroyed_notification_sends_nothing`.
In `ext_session_lock_manager_v1.rs`:
4. `lock_notify_follows_presentation_abandon_and_unlock`: fails without hooks
   2c.3 (locked) and 2c.5 (unlocked).
5. `lock_notify_stays_silent_for_a_cancelled_lock`.
6. `lock_notify_stays_locked_when_a_replacement_lock_is_cancelled` (destroy
   path, `release_lock`).
7. `lock_notify_stays_locked_when_a_replacement_locker_disconnects`
   (disconnect path, `on_client_disconnect`).
8. `lock_notify_follows_a_direct_confirm`: fails without hook 2c.2.
9. `lock_notify_follows_a_confirm_by_power_off`: fails without hook 2c.4.

Tests 5, 6 and 7 are regression tests of the "nothing is sent" rows. They fail
without this phase (6 and 7 expect the `locked` from hook 2c.3), but they do
**not** fail when only hook 2c.1 or the cancel branch of 2c.5 is removed: with
`SESSION_LOCK_REPLACEMENT_FIX_PLAN.md` in place no path through those hooks
changes the announced state (see Decisions, "Where `sync` is called"). This is
expected; it is not a reason to stop. Keep both hooks exactly as written.

**Done when:**
- `cargo fmt -- --check` passes after `cargo fmt`;
- `cargo build` and `cargo test --no-run` print no `warning`;
- `cargo test lock_notif` runs 16 tests (7 from Phase 1 + 9 new), all pass;
- `cargo test ext_session_lock` passes (existing lock tests unchanged);
- full `cargo test` shows only the known failures (`process::forker` / `process::sys` flakes: rerun `cargo test process::`; if that passes they count as known);
- the `rg -c` check in 2c prints `5`.

**Commit** (stage exactly `src/wayland_objects/hyprland_lock_notification_v1.rs`,
`src/clients.rs`, `src/wayland_objects/ext_session_lock_v1.rs`,
`src/wayland_objects/ext_session_lock_manager_v1.rs`; message exactly):
```
Send lock-notify events on session-lock transitions

Derive the announced state from the ext-session-lock phase: locked once
the locker gets locked, still locked while a dead locker is replaced,
unlocked on unlock_and_destroy. Every phase change calls sync, which
queues one event per notification only when that state flips.
```

---

## Phase 3: documentation

### 3a. `ARCHITECTURE.md`
Directly above the line `## 6. Linux Graphics Stack: The Lower Half` insert
the following section (it ends with one blank line, so `## 6.` stays
separated):

```markdown
## 5.13 Lock notify

`hyprland_lock_notifier_v1` (hyprland-lock-notify, version 1) tells clients
such as hypridle (`on_lock_cmd` / `on_unlock_cmd`) when the session is locked
and unlocked. The notifier is hidden from sandboxed clients. Its only job is
`get_lock_notification`; destroying it keeps the notifications.

The announced state is `State::lock_notify`, derived from the ext-session-lock
phase by `hyprland_lock_notification_v1::sync`:

| Phase | Announced |
|---|---|
| `Unlocked` | unlocked |
| `Locking` | unchanged: a first lock is not locked yet, a replacement locker after an abandoned lock never unlocked |
| `Locked` | locked |
| `Abandoned` (locker died after `locked`) | locked |

So `locked` goes out when the locker gets ext-session-lock `locked`, after
every output has presented the lock scene (or was powered off), as the spec
asks and as Hyprland does. `unlocked` goes out on `unlock_and_destroy`. A lock
destroyed or disconnected before `locked` sends nothing. A replacement locker
that gives up before its own `locked` returns the session to `Abandoned`, so
it stays locked and nothing is sent.

`sync` runs after every phase change in `ext_session_lock_v1.rs`
(`confirm_lock`, `on_protected_frame_presented`, `on_output_powered_off`,
`release_lock`, the lock's `on_client_disconnect`). It only acts when the
announced state flips, and then queues `ClientAction::LockNotification` to each
listed notification's client. Each notification also remembers the last event
it sent, so it never repeats an event and never starts with `unlocked`. A
notification created while locked gets `locked` in the same request.

ext-session-lock is the only lock source. VT switches, output power, idle and
IPC never change it; logind `Lock` is left to the idle daemon's `lock_cmd`.
```

(If another round-4 section, 5.11 or 5.12, already sits before `## 6.` in
your checkout, insert 5.13 after them, still directly above `## 6.`.)

No `config.toml.example` change (no configuration). The README has no
protocol list; leave it.

**Done when:** `rg -n '^## 5.13 Lock notify' ARCHITECTURE.md` prints 1 line
and it is above the `## 6.` heading; `cargo build` and `cargo test` as before.

**Commit** (stage exactly `ARCHITECTURE.md`; message exactly):
```
Document hyprland-lock-notify in ARCHITECTURE.md

Add section 5.13: how the announced lock state follows the
ext-session-lock phases, where sync is called and why no event repeats.
```

---

## Manual tests (need a real session; not run by the executor)

1. `hypridle` with `general { on_lock_cmd = notify-send locked; on_unlock_cmd = notify-send unlocked }`
   and `lock_cmd = pidof hyprlock || hyprlock`: `loginctl lock-session`; the
   "locked" notification appears only after hyprlock's frame is on every
   output; unlocking with the password shows "unlocked" once.
2. `WAYLAND_DEBUG=1` on a small client that binds the notifier while hyprlock
   is already up: `hyprland_lock_notification_v1.locked` arrives right after
   `get_lock_notification`; no `unlocked` before it.
3. `pkill -9 hyprlock` while locked: red fallback, no `unlocked`; start
   hyprlock again (`hyprlock --immediate`) and unlock: exactly one `unlocked`.
   Variant: after the first `pkill -9`, start a second locker and `pkill -9` it
   before it shows its frame: still red, no event; a third locker that unlocks
   sends exactly one `unlocked`.
4. Lock with one monitor powered off (`wlopm --off`): `locked` still arrives.
5. A flatpak client (security-context) does not see `hyprland_lock_notifier_v1`
   in `wayland-info`.
6. Switch VT away and back while locked: no event.

---

## Risks / things the executor must STOP on

- Any anchor above not found exactly as quoted, or found a different number of
  times than stated (state.rs anchors once; the `dispatch_to(...SendSessionLockLocked)`
  + `}` anchor twice in `ext_session_lock_v1.rs`).
- `ClientAction` gained a variant named `LockNotification` from another plan,
  or another exhaustive `match` on `ClientAction` fails to compile.
- `State` already has a `lock_notify` field.
- Track B siblings (`FOCUS_GRAB_PLAN.md`, `GLOBAL_SHORTCUTS_PLAN.md`) land
  after this plan and touch seat focus and key bindings; this plan does not
  touch `src/seat.rs`, `src/input/`, `src/config.rs` or `Globals::initialize`
  outside its one line, so no overlap is expected.
- `SESSION_LOCK_REPLACEMENT_FIX_PLAN.md` is not committed in your checkout
  (`rg -n replaces_abandoned src/session_lock.rs` prints nothing, or the test
  `a_later_replacement_after_a_cancelled_one_locks_and_unlocks` is missing):
  stop; Phase 2 tests 6 and 7 and the 2d anchor depend on it.
