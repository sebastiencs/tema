# M1: XWayland Keyboard Grab Plan

Implement `zwp-xwayland-keyboard-grab-v1` in `tema` so XWayland applications (VMs, remote desktops, games) can request global keyboard grabs on their focused surface, gated exclusively to `xwayland_only()` clients, automatically suspended during session lock, and escapable via `toggle-shortcuts-inhibit`.

## Prerequisites

- Design doc: `docs/designs/COMPOSITOR_PARITY_DESIGN.md` (M1, D1, Session Lock Security Contract).
- Host XML available at `/usr/share/wayland-protocols/unstable/xwayland-keyboard-grab/xwayland-keyboard-grab-unstable-v1.xml`.
- No new Cargo dependencies.

## Read first

- `protocols/README.md` (lines 1–20)
- `src/protocol.rs` (lines 433–505, 610–620)
- `src/globals.rs` (lines 111–268)
- `src/wayland_objects/xwayland_shell_v1.rs` (lines 1–45)
- `src/wayland_objects/zwp_keyboard_shortcuts_inhibit_manager_v1.rs` (lines 1–135)
- `src/wayland_objects/zwp_keyboard_shortcuts_inhibitor_v1.rs` (lines 1–180)
- `src/wayland_objects/wl_surface.rs` (lines 500–515, 1025–1070, 3540–3555, 4980–5005, 5205–5220)
- `src/seat.rs` (lines 2475–2520)
- `src/config.rs` (lines 3380–3390)

## What it is, and what it is not

**What works when done:**
- `zwp_xwayland_keyboard_grab_manager_v1` (v1) is advertised exclusively to XWayland (`xwayland_only() == true`; hidden from normal and sandboxed Wayland clients, and rejected on `wl_registry.bind` for non-XWayland clients).
- Calling `grab_keyboard(id, surface, seat)` attaches a grab to `(surface, seat)`.
- While the grabbed XWayland surface holds keyboard focus on `seat` (and `session_lock.input_gated()` is false), compositor keybindings (except `Ctrl+Alt+Fn` VT switch and `toggle-shortcuts-inhibit`) are bypassed and forwarded to XWayland.
- Pressing `toggle-shortcuts-inhibit` toggles the active grab's user-enabled state on the focused surface (same escape hatch as `zwp-keyboard-shortcuts-inhibitor-v1`).
- Destroying the grab, disconnecting the XWayland client, or destroying the grabbed `wl_surface` cleanly detaches the grab.

**Out of scope:**
- ANR, DRM lease, EIS, portals (M2–M10).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | `zwp-xwayland-keyboard-grab-v1` is gated via `xwayland_only()` and shares the `toggle-shortcuts-inhibit` escape hatch. |
| Lock | While `state.session_lock.input_gated()` is true, `src/seat.rs:2492` already skips compositor bindings and routes all input to the lock surface; the grab has no effect while locked. |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (protocol XML + codegen + Wayland objects + global) ──► Phase 2 (WlSurface storage + seat/toggle integration + tests)
```

| Phase | Files touched |
|---|---|
| Phase 1 | `protocols/wayland-protocols/unstable/xwayland-keyboard-grab/xwayland-keyboard-grab-unstable-v1.xml`, `src/protocol.rs`, `src/protocol_generated.rs`, `src/wayland_objects/mod.rs`, `src/wayland_objects/zwp_xwayland_keyboard_grab_manager_v1.rs`, `src/wayland_objects/zwp_xwayland_keyboard_grab_v1.rs`, `src/globals.rs` |
| Phase 2 | `src/wayland_objects/wl_surface.rs`, `src/wayland_objects/zwp_xwayland_keyboard_grab_manager_v1.rs`, `src/wayland_objects/zwp_xwayland_keyboard_grab_v1.rs`, `src/seat.rs`, `src/config.rs` |

---

## Phase 1: Vendor protocol XML, regenerate bindings, and register `xwayland_only` global

**Goal:** Vendor `xwayland-keyboard-grab-unstable-v1.xml`, regenerate `src/protocol_generated.rs`, create `ZwpXwaylandKeyboardGrabManagerV1` / `ZwpXwaylandKeyboardGrabV1` object modules, and register the `xwayland_only()` global in `Globals::initialize`.

**Edit:**
- `protocols/wayland-protocols/unstable/xwayland-keyboard-grab/xwayland-keyboard-grab-unstable-v1.xml` (create)
- `src/protocol.rs`
- `src/protocol_generated.rs`
- `src/wayland_objects/mod.rs`
- `src/wayland_objects/zwp_xwayland_keyboard_grab_manager_v1.rs` (create)
- `src/wayland_objects/zwp_xwayland_keyboard_grab_v1.rs` (create)
- `src/globals.rs`

### Contracts

In `src/wayland_objects/zwp_xwayland_keyboard_grab_manager_v1.rs`:
```rust
#[derive(Debug)]
pub struct ZwpXwaylandKeyboardGrabManagerV1Global;

impl ZwpXwaylandKeyboardGrabManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZwpXwaylandKeyboardGrabManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            ZwpXwaylandKeyboardGrabManagerV1::INTERFACE_NAME,
            ZwpXwaylandKeyboardGrabManagerV1::INTERFACE_VERSION,
        )
    }

    fn xwayland_only(&self) -> bool {
        true
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, ZwpXwaylandKeyboardGrabManagerV1 { id: id.into() });
    }
}

#[derive(Debug)]
pub struct ZwpXwaylandKeyboardGrabManagerV1 {
    id: ZwpXwaylandKeyboardGrabManagerV1Id,
}
// plus `crate::object::impl_object_for_wayland!(ZwpXwaylandKeyboardGrabManagerV1);`
```

In `src/wayland_objects/zwp_xwayland_keyboard_grab_v1.rs`:
```rust
#[derive(Debug)]
pub struct ZwpXwaylandKeyboardGrabV1 {
    id: ZwpXwaylandKeyboardGrabV1Id,
    surface: Option<Resolved<WlSurfaceId>>,
    user_enabled: bool,
    seat: SeatId,
}

impl ZwpXwaylandKeyboardGrabV1 {
    pub(crate) fn new(
        id: ZwpXwaylandKeyboardGrabV1Id,
        surface: Option<Resolved<WlSurfaceId>>,
        user_enabled: bool,
        seat: SeatId,
    ) -> Self { ... }
}
// plus `crate::object::impl_object_for_wayland!(ZwpXwaylandKeyboardGrabV1);`
```

### Steps

1. Create parent dir and copy XML:
   ```bash
   mkdir -p protocols/wayland-protocols/unstable/xwayland-keyboard-grab
   cp /usr/share/wayland-protocols/unstable/xwayland-keyboard-grab/xwayland-keyboard-grab-unstable-v1.xml \
      protocols/wayland-protocols/unstable/xwayland-keyboard-grab/
   ```
2. In `src/protocol.rs:490`, uncomment `"wayland-protocols/unstable/xwayland-keyboard-grab/xwayland-keyboard-grab-unstable-v1.xml",`.
3. Regenerate `src/protocol_generated.rs` **before** adding references to the new generated types (since `regenerate_protocol_generated` is a Rust `#[test]` that compiles the crate first):
   ```bash
   cargo test regenerate_protocol_generated -- --ignored && rustfmt src/protocol_generated.rs
   ```
4. Create `src/wayland_objects/zwp_xwayland_keyboard_grab_manager_v1.rs` and `src/wayland_objects/zwp_xwayland_keyboard_grab_v1.rs` implementing `WaylandObject` + `crate::object::impl_object_for_wayland!(...)` (handling `Destroy` and `GrabKeyboard { id, surface, seat }`; in Phase 1 `GrabKeyboard` resolves `surface` and `seat` via `client.resolve_or_disconnect`, extracts `seat_id` via `seat.try_ref(state).map(|s| s.seat()).unwrap_or(SeatId::TOMBSTONE)`, and always inserts `ZwpXwaylandKeyboardGrabV1::new(id, (seat_id != SeatId::TOMBSTONE).then_some(surface), seat_id != SeatId::TOMBSTONE, seat_id)` via `client.insert_object(state, ...)`).
5. Register both modules in `src/wayland_objects/mod.rs` and register `ZwpXwaylandKeyboardGrabManagerV1Global::new` in `Globals::initialize` (`src/globals.rs`, next to `XwaylandShellV1Global::new`).

### Tests

1. Unit test in `src/wayland_objects/zwp_xwayland_keyboard_grab_manager_v1.rs`: verify `ZwpXwaylandKeyboardGrabManagerV1Global` has `xwayland_only() == true`, is visible to `ClientClass { xwayland: true, sandboxed: false }`, and is hidden from both normal (`{ xwayland: false, sandboxed: false }`) and sandboxed (`{ xwayland: false, sandboxed: true }`) clients.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema zwp_xwayland_keyboard_grab -- --test-threads=8
```

**Commit:** `wayland: add zwp-xwayland-keyboard-grab-v1 protocol and xwayland_only global`

---

## Phase 2: Wire grab storage, `seat.rs` keybind inhibition, `toggle-shortcuts-inhibit`, and tests

**Goal:** Attach XWayland keyboard grabs to `(WlSurface, SeatId)`, honor them in `seat::handle_keyboard_key_at` and `toggle-shortcuts-inhibit`, and cleanly detach on destroy/disconnect.

**Edit:**
- `src/wayland_objects/wl_surface.rs`
- `src/wayland_objects/zwp_xwayland_keyboard_grab_manager_v1.rs`
- `src/wayland_objects/zwp_xwayland_keyboard_grab_v1.rs`
- `src/seat.rs`
- `src/config.rs`

### Contracts

In `src/wayland_objects/wl_surface.rs` (next to `shortcuts_inhibitors` at L503):
```rust
    xwayland_keyboard_grabs: BTreeMap<crate::seats::SeatId, Resolved<ZwpXwaylandKeyboardGrabV1Id>>,
```
With methods on `WlSurface`:
```rust
    pub(crate) fn xwayland_keyboard_grab(
        &self,
        seat: crate::seats::SeatId,
    ) -> Option<Resolved<ZwpXwaylandKeyboardGrabV1Id>>
    pub(crate) fn set_xwayland_keyboard_grab(
        &mut self,
        seat: crate::seats::SeatId,
        grab: Resolved<ZwpXwaylandKeyboardGrabV1Id>,
    ) -> Option<Resolved<ZwpXwaylandKeyboardGrabV1Id>>
    pub(crate) fn clear_xwayland_keyboard_grab(
        &mut self,
        grab: Resolved<ZwpXwaylandKeyboardGrabV1Id>,
    )
```

In `src/wayland_objects/zwp_xwayland_keyboard_grab_v1.rs`:
```rust
pub(crate) fn focused_grab(state: &State, seat: SeatId) -> Option<Resolved<ZwpXwaylandKeyboardGrabV1Id>>
pub(crate) fn keyboard_grabbed(state: &State, seat: SeatId) -> bool
pub(crate) fn toggle_focused(state: &mut State, seat: SeatId) -> bool
pub(crate) fn detach_destroyed_surface(
    grab: Option<Resolved<ZwpXwaylandKeyboardGrabV1Id>>,
    state: &mut State,
)
```

### Steps

1. In `src/wayland_objects/wl_surface.rs`:
   - Add `xwayland_keyboard_grabs` field (initialized empty in `WlSurface::new`) and the three accessor/mutator methods above.
   - Add `fn release_xwayland_keyboard_grabs(self, state: &mut State)` on `impl Resolved<WlSurfaceId>` (matching `release_shortcuts_inhibitor(self, state: &mut State)` at L3544) and call it alongside `release_shortcuts_inhibitor(state)` in both `Resolved<WlSurfaceId>::delete_self` (L4987) and `WlSurface::on_client_disconnect` (L5215) to detach every stored grab via `zwp_xwayland_keyboard_grab_v1::detach_destroyed_surface`.
2. In `src/wayland_objects/zwp_xwayland_keyboard_grab_manager_v1.rs`:
   - On `GrabKeyboard { id, surface, seat }`: always register `id` with `client.insert_object(state, ...)`:
     - If `seat_id == SeatId::TOMBSTONE`: insert an inert `ZwpXwaylandKeyboardGrabV1::new(id, None, false, SeatId::TOMBSTONE)` without attaching it to `WlSurface`.
     - Otherwise: check `let granted = !surface.rref(state).shortcuts_inhibit_denied(seat_id);`, insert `ZwpXwaylandKeyboardGrabV1::new(id, Some(surface), granted, seat_id)`, attach via `surface.ref_mut(state).set_xwayland_keyboard_grab(seat_id, resolved)` — if a previous grab existed on `(surface, seat_id)`, detach that previous grab's `surface = None` via `detach_destroyed_surface` so it becomes inert cleanly without protocol error (the spec defines no `already_grabbed` error).
3. In `src/wayland_objects/zwp_xwayland_keyboard_grab_v1.rs`:
   - Implement `detach(this, state)` called from both `Request::Destroy` and `on_client_disconnect` (takes `self.surface` and calls `surface.clear_xwayland_keyboard_grab(this)`).
   - Implement `focused_grab(state, seat)`: checks `state.seats.get(seat)?.keyboard_focus?`, verifies `state.window_for_root(focus.surface).is_some()`, and returns `focus.surface.try_ref(state)?.xwayland_keyboard_grab(seat)` matching `object.seat() == seat`.
   - Implement `keyboard_grabbed(state, seat)`: `focused_grab(state, seat).and_then(|g| g.try_ref(state)).is_some_and(|g| g.user_enabled())`.
   - Implement `toggle_focused(state, seat) -> bool`: if `focused_grab(state, seat)` exists, flip `user_enabled`, mirror into `surface.set_shortcuts_inhibit_denied(seat, !active)`, and return `true`; else `false`.
4. In `src/seat.rs` (around L2499):
   - Update the shortcuts-inhibit check in `handle_keyboard_key_at` using full module paths matching L2500:
     ```rust
     let inhibited = crate::wayland_objects::zwp_keyboard_shortcuts_inhibitor_v1::shortcuts_inhibited(
         state, seat,
     ) || crate::wayland_objects::zwp_xwayland_keyboard_grab_v1::keyboard_grabbed(
         state, seat,
     );
     ```
5. In `src/config.rs` (around L3382, `CompositorAction::ToggleShortcutsInhibit`):
   - Call `zwp_keyboard_shortcuts_inhibitor_v1::toggle_focused(state, dispatcher, seat)` and also `zwp_xwayland_keyboard_grab_v1::toggle_focused(state, seat)`.

### Tests

Add unit tests in `src/wayland_objects/zwp_xwayland_keyboard_grab_v1.rs`:
1. `xwayland_grab_inhibits_compositor_shortcuts_only_when_focused`: focused XWayland surface with grab sets `keyboard_grabbed == true`; focusing another window sets `keyboard_grabbed == false`.
2. `xwayland_grab_toggle_shortcuts_inhibit_toggles_and_persists_denial`: `toggle_focused` disables the grab and re-enables it; creating a new grab while denied respects `shortcuts_inhibit_denied`.
3. `xwayland_grab_detaches_on_grab_destroy_and_surface_destroy`: destroying the grab clears `WlSurface::xwayland_keyboard_grab`; destroying the surface marks the grab inert (`surface == None`) without panicking on later grab destroy.
4. `xwayland_grab_replaces_existing_grab_cleanly`: a second `grab_keyboard` on the same `(surface, seat)` detaches the first grab and activates the new one.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema zwp_xwayland_keyboard_grab -- --test-threads=8 && cargo test --bin tema shortcuts_inhibit -- --test-threads=8
```

**Commit:** `input: honor zwp-xwayland-keyboard-grab-v1 on focused XWayland surfaces`
