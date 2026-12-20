---
name: M10 drag-and-drop bridge
overview: "Bridge Wayland and X11 drag-and-drop in both directions over Xdnd v5, reusing the M9 selection and INCR transfer machinery. Split into 10 small phases, each meant to be implemented, tested, and verified on its own."
todos:
  - id: p1-xdnd-types
    content: "Phase 1: src/xwayland/xwm/xdnd.rs Xdnd v5 constants, action/atom mapping, coordinate/rect packing, and ClientMessage builders/parsers + unit tests"
    status: pending
  - id: p2-dnd-selection
    content: "Phase 2: SelectionKind::Dnd, override-redirect InputOnly Xdnd window with XdndAware=5 in setup::claim, and focus-independent SelectionRequest handling for Dnd + tests"
    status: pending
  - id: p3-proxy-lookup
    content: "Phase 3: XdndProxy two-step lookup and verification (window -> proxy -> self) with generation tagging + tests"
    status: pending
  - id: p4-wl-to-x-enter-motion
    content: "Phase 4: Wayland -> X XdndEnter (with XdndTypeList when > 3 targets), XdndPosition throttling, and XdndStatus handling in xdnd.rs + tests"
    status: pending
  - id: p5-wl-to-x-drop-finish
    content: "Phase 5: Wayland -> X XdndLeave, XdndDrop, XdndFinished, outgoing Dnd transfers from WlDataSource, and seat/focus wiring + tests"
    status: pending
  - id: p6-x-drag-source
    content: "Phase 6: DragSource::Xwayland, source_actions on XSelectionSourceObject, and WlDataOffer drag support for Xwayland sources + tests"
    status: pending
  - id: p7-x-to-wl-detect-proxy
    content: "Phase 7: X -> Wayland foreign XdndSelection tracking, InputOnly proxy window map/unmap, and Xwayland pointer motion/button forwarding during X drags + tests"
    status: pending
  - id: p8-x-to-wl-enter-position
    content: "Phase 8: X -> Wayland XdndEnter (inline + XdndTypeList), atom name resolution, XdndPosition action updates, and XdndStatus replies + tests"
    status: pending
  - id: p9-x-to-wl-drop-finish
    content: "Phase 9: X -> Wayland XdndDrop, XdndLeave, post-drop incoming transfers, and XdndFinished on WlDataOffer finish/cancel + tests"
    status: pending
  - id: p10-docs
    content: "Phase 10: ARCHITECTURE.md Xdnd section and manual verification checklist"
    status: pending
isProject: false
---

# M10: Drag-and-drop bridge (Xdnd)

## Goal and constraints

After M10, a drag started in a Wayland client can be dropped onto an X11 window, and a drag started in an X11 client can be dropped onto a Wayland surface. Both directions negotiate actions (`copy`, `move`, `ask`) and transfer payloads (including `INCR` chunks and 5-second transfer step timeouts) through the M9 selection and transfer engine.

- **Jay reference:** Jay (`~/github/jay/src/xwayland/xwm.rs`) interns the 14 `Xdnd*` atoms and marks `_NET_WM_WINDOW_TYPE_DND` as `never_focus`, which tema already does in [src/x11/atoms.rs](src/x11/atoms.rs) and [src/xwayland/xwm/toplevel.rs](src/xwayland/xwm/toplevel.rs), but Jay does not implement the Xdnd bridge itself.
- **No code copied:** tema is BSD-3-Clause.
- **Rules for every phase:**
  - Each phase compiles, passes `cargo test --offline --bin tema -- --test-threads=1` (run with `required_permissions ["all"]`), and is formatted with `rustfmt --edition 2021 --config-path rustfmt.toml`.
  - No commit unless the user asks. Use affirmative wording in comments and docs.

## Decisions (settled with the user)

- **Target discovery (Wayland -> X):** do not gate `XdndEnter` on an `XdndAware` query or cached property. On entering a paired X surface, query `XdndProxy` on the paired X window and, if present, verify that the proxy's own `XdndProxy` points to itself. Send messages to the verified proxy (with the `ClientMessage.window` field still naming the original paired X window) or to the original window when no valid proxy exists. Ignore stale lookup replies and advertise Xdnd version 5 in `XdndEnter`.
- **Proxy window and pointer forwarding (X -> Wayland):** use an override-redirect `InputOnly` proxy window with `XdndAware = 5` mapped over the output bounds while an X drag is over non-X surfaces, and keep forwarding `wl_pointer` motion and button release events to the Xwayland client during the X drag so the X11 source's pointer grab sees cursor movement and button release.
- **Action mapping:**
  - Wayland -> X (`XdndPosition` carries a single action atom): pick the proposed action from the Wayland source's `effective_dnd_actions()` mask in `Copy > Move > Ask` order (`XdndActionCopy`, `XdndActionMove`, `XdndActionAsk`, or `Atom(0)`).
  - X -> Wayland: map `XdndActionCopy` and `XdndActionPrivate` to `DndAction::Copy`, `XdndActionMove` to `DndAction::Move`, `XdndActionAsk` to `DndAction::Ask`, and anything else to `0`.
- **Post-drop completion and drag icons:**
  - Do not put a timeout on waiting for `XdndFinished` or `wl_data_offer.finish`; only active property/pipe transfer steps use the 5-second `TransferTimer` from M9.
  - X11 drag icon windows (`_NET_WM_WINDOW_TYPE_DND` override-redirect windows) are already rendered in the unmanaged layer above normal windows and move with Xwayland's pointer; `DragState.icon_surface` stays `None` for X-originated drags.

## Data flow

### Wayland -> X (WM as Xdnd source)

```mermaid
sequenceDiagram
    participant WL as Wayland Source
    participant Seat as Seat / Focus
    participant WM as XWM (dnd.window)
    participant X as X Target (or verified XdndProxy)

    Seat->>WM: DndEnter(surface, source, root_x, root_y, time)
    WM->>WM: Own XdndSelection, intern targets, write XdndTypeList if >3
    WM->>X: GetProperty(XdndProxy) (+ verify proxy->proxy)
    WM->>X: SendEvent(XdndEnter, v5, up to 3 atoms)
    WM->>X: SendEvent(XdndPosition, (root_x, root_y), time, action)
    X->>WM: ClientMessage(XdndStatus, accept, want_pos, rect, action)
    WM->>WL: wl_data_source.target(mime) + action(dnd_action)
    Seat->>WM: DndDrop(time)
    WM->>WL: wl_data_source.dnd_drop_performed
    WM->>X: SendEvent(XdndDrop, time)
    X->>WM: SelectionRequest(XdndSelection, target, prop)
    WM->>WL: wl_data_source.send(mime, pipe)
    WM->>X: ChangeProperty + SelectionNotify (or INCR)
    X->>WM: ClientMessage(XdndFinished, accepted, action)
    WM->>WL: wl_data_source.action + dnd_finished (or cancelled)
```

### X -> Wayland (WM as Xdnd target proxy)

```mermaid
sequenceDiagram
    participant X as X Source
    participant XW as Xwayland wl_pointer
    participant WM as XWM (dnd.window InputOnly)
    participant Seat as Seat / Focus
    participant WL as Wayland Target (wl_data_device)

    X->>WM: XFixesSelectionNotify(XdndSelection, owner)
    Seat->>XW: Keep forwarding wl_pointer motion/button during X drag
    Seat->>WM: Pointer over non-X surface -> MapWindow(dnd.window, Above)
    X->>WM: ClientMessage(XdndEnter, source_win, flags, atoms)
    WM->>X: GetProperty(XdndTypeList) if >3 + GetAtomName for uncached
    WM->>Seat: Start DragSource::Xwayland(XSelectionSource)
    Seat->>WL: wl_data_device.data_offer + enter + motion
    X->>WM: ClientMessage(XdndPosition, (x, y), time, action_atom)
    WM->>WL: wl_data_offer.source_actions + action
    WL->>WM: wl_data_offer.accept + set_actions
    WM->>X: SendEvent(XdndStatus, accept, want_pos=1, action_atom)
    Seat->>XW: Button release forwarded to Xwayland
    X->>WM: ClientMessage(XdndDrop, time)
    WM->>WL: wl_data_device.drop (+ unmap dnd.window)
    WL->>WM: wl_data_offer.receive(mime, fd) -> ConvertSelection(XdndSelection)
    WL->>WM: wl_data_offer.finish
    WM->>X: SendEvent(XdndFinished, accepted=1, action_atom)
```

## Module layout

- `src/xwayland/xwm/xdnd.rs` (new): Xdnd v5 constants, action and coordinate helpers, `ClientMessage` builders/parsers, `WlToXDrag` and `XToWlDrag` state machines.
- `src/xwayland/xwm/setup.rs`: create the `SelectionKind::Dnd` window (`InputOnly`, `override_redirect = 1`, `EventMask::PropertyChange`, `XFixesSelectSelectionInput` on `XdndSelection`, `XdndAware = [5]`).
- `src/xwayland/xwm/selection.rs`: add `SelectionKind::Dnd` and `Selections.dnd`; allow `SelectionRequest` on `SelectionKind::Dnd` without requiring X keyboard focus.
- `src/xwayland/xwm/transfer.rs`: wire `SelectionKind::Dnd` into `start_front`, `fetch_property`, `selection_kind`, and `begin_outgoing` (reading from the Wayland drag's `WlDataSource`).
- `src/xwayland/selection_source.rs`: store `source_actions: u32` on `XSelectionSourceObject`.
- `src/state.rs`, `src/seat.rs`, `src/input/focus.rs`, `src/clients.rs`, `src/wayland_objects/wl_data_offer.rs`: `DragSource::Xwayland(XSelectionSource)`, Wayland <-> X drag routing in `refresh_drag_focus`, `complete_drag_drop`, `cancel_active_drag`, and `WlDataOffer` negotiation/finish hooks.

## Runtime gotchas the implementer must know

- **Do not require X keyboard focus for `XdndSelection`.** In [src/xwayland/xwm/selection.rs](src/xwayland/xwm/selection.rs), `on_selection_request` refuses `Clipboard` and `Primary` requests when `!x_keyboard_focus(ctx.state)`. During a Wayland -> X drag, keyboard focus usually stays on the Wayland source window, so `SelectionKind::Dnd` must skip the `x_keyboard_focus` check.
- **`XdndProxy` target vs destination window.** When `XdndProxy` is used, `SendEvent.destination` is the verified proxy window, while `ClientMessage.window` in `XdndEnter`, `XdndPosition`, `XdndLeave`, and `XdndDrop` is the **original paired X window**. In `XdndStatus` and `XdndFinished` replies from the target, `data32[0]` may name either the original window or the proxy window; accept both.
- **Root coordinates in `XdndPosition`.** `XdndPosition` carries global X root coordinates `((root_x << 16) | (root_y & 0xffff))`, whereas Wayland `wl_data_device.enter`/`motion` use surface-local `(x, y)`.
- **Xwayland needs `wl_pointer` events during an X -> Wayland drag.** In rootless Xwayland, X11 clients only learn that the pointer moved or the button was released when Xwayland receives `wl_pointer.motion` and `wl_pointer.button` relative to a focused Xwayland `wl_surface`. If the compositor stops sending `wl_pointer` events to Xwayland when the cursor moves over a Wayland surface, the X11 source's pointer grab freezes and never sends `XdndPosition` or `XdndDrop`.
- **`InputOnly` proxy window never creates a `wl_surface`.** Because `dnd.window` is `InputOnly` with `override_redirect = 1`, Xwayland does not create a Wayland surface for it. `surface_focus_pick_at` in the compositor continues to hit-test the real Wayland and Xwayland surfaces underneath, while X11's `QueryPointer`/`TranslateCoordinates` inside Xwayland hits `dnd.window` when it is mapped.

---

## Phases

### Phase 1: Xdnd protocol types, action mapping, and message helpers

New module `src/xwayland/xwm/xdnd.rs`, declared in [src/xwayland/xwm/mod.rs](src/xwayland/xwm/mod.rs).

- Constants:
  - `pub(super) const XDND_VERSION: u32 = 5;`
  - `pub(super) const ENTER_MORE_TYPES: u32 = 1 << 0;`
  - `pub(super) const ENTER_VERSION_SHIFT: u32 = 24;`
  - `pub(super) const STATUS_ACCEPT: u32 = 1 << 0;`
  - `pub(super) const STATUS_WANT_POSITION: u32 = 1 << 1;`
  - `pub(super) const FINISHED_ACCEPTED: u32 = 1 << 0;`
- Action mapping between `wl_data_device_manager::DndAction` (`Copy = 1`, `Move = 2`, `Ask = 4`) and `Atoms`:
  - `pub(super) fn action_to_atom(dnd_actions: u32, atoms: &Atoms) -> Atom`: returns `atoms.XdndActionCopy` if `Copy` is set, else `atoms.XdndActionMove` if `Move` is set, else `atoms.XdndActionAsk` if `Ask` is set, else `Atom(0)`.
  - `pub(super) fn atom_to_action(atom: Atom, atoms: &Atoms) -> u32`: maps `XdndActionCopy` and `XdndActionPrivate` to `DndAction::Copy as u32`, `XdndActionMove` to `DndAction::Move as u32`, `XdndActionAsk` to `DndAction::Ask as u32`, and any other atom to `0`.
- Coordinate and rectangle helpers:
  - `pub(super) fn pack_point(x: i32, y: i32) -> u32`: clamps `x` and `y` to `i16::MIN..=i16::MAX` and packs `((x as i16 as u16 as u32) << 16) | (y as i16 as u16 as u32)`.
  - `pub(super) fn unpack_point(word: u32) -> (i32, i32)`: unpacks signed 16-bit `(x, y)`.
  - `#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)] pub(super) struct SuppressRect { pub(super) x: i32, pub(super) y: i32, pub(super) width: u32, pub(super) height: u32 }` with `from_words(pos: u32, size: u32) -> Self` and `contains(self, x: i32, y: i32) -> bool` (returns `false` when `width == 0 || height == 0`).
- Typed Xdnd `ClientMessage` structs (`XdndEnterMsg`, `XdndPositionMsg`, `XdndStatusMsg`, `XdndLeaveMsg`, `XdndDropMsg`, `XdndFinishedMsg`), each with `to_client_message(target: Window, atoms: &Atoms) -> ClientMessage` and `from_client_message(event: &ClientMessage, atoms: &Atoms) -> Option<Self>`.
- Tests in `xdnd.rs`:
  - `action_to_atom` follows `Copy > Move > Ask` priority and returns `Atom(0)` for `0`;
  - `atom_to_action` maps `Copy`, `Private`, `Move`, `Ask`, and unknown atoms;
  - `pack_point` and `unpack_point` round-trip negative, zero, and positive coordinates and clamp out-of-range values;
  - `SuppressRect::contains` handles empty rects, inside points, and boundary points;
  - every `Xdnd*Msg` round-trips through `ClientMessage`.

### Phase 2: `SelectionKind::Dnd` and the Xdnd window in `setup`, `selection`, and `transfer`

- In [src/xwayland/xwm/selection.rs](src/xwayland/xwm/selection.rs):
  - Add `SelectionKind::Dnd`.
  - Add `pub(super) dnd: SelectionSide` to `Selections` (`Selections::pending` initializes it with `atoms.XdndSelection` and `Window(0)`; `Selections::contains` includes `self.dnd.window`).
  - Update `side_mut`, `side_mut_kind`, `side_for_kind`, `side_for_window`, `kind_for_selection`, and `on_interned` to include `selections.dnd`.
  - In `on_selection_request`: require `x_keyboard_focus(ctx.state)` only for `SelectionKind::Clipboard | SelectionKind::Primary`; allow `SelectionKind::Dnd` regardless of keyboard focus.
  - Add `pub(super) fn own_dnd_selection(&mut self, mimes: Vec<String>, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>` and `pub(super) fn release_dnd_selection(&mut self, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>` wrappers around `own_selection` / `release_selection` for `SelectionKind::Dnd`.
- In [src/xwayland/xwm/setup.rs](src/xwayland/xwm/setup.rs):
  - Create `dnd_window(connection, root, &atoms) -> Result<Window, ConnectionError>`:
    - `10x10` `InputOnly` window at `(0, 0)` with `CreateWindowAux::default().override_redirect(1).event_mask(EventMask::PropertyChange)`.
    - `XFixesSelectSelectionInput` for `atoms.XdndSelection` with `SELECTION_EVENTS`.
    - `change_property_atoms(window, atoms.XdndAware, Atom::ATOM, &[Atom(5)])`.
  - Store it in `ready.selections.dnd`.
- In [src/xwayland/xwm/transfer.rs](src/xwayland/xwm/transfer.rs):
  - Add `SelectionKind::Dnd => &ready.selections.dnd` to `start_front`, `fetch_property`, and `selection_kind`.
  - In `begin_outgoing`: for `SelectionKind::Dnd`, read the Wayland source from `self.dnd_wayland_source(ctx)` (which checks `ctx.state.seat.active_drag()` for `DragSource::DataSource { source }`, and in Phase 5 also checks the WM's in-flight Wayland -> X drag source) and dispatch `ClientAction::DataSourceEvent { source, event: DataSourceClientEvent::Send { mime_type: mime, fd: write_fd } }`.
- Update existing `setup` and `selection` tests for the extra `CreateWindow`, `XFixesSelectSelectionInput`, and `ChangeProperty(XdndAware)` requests in `setup::claim`.
- Tests in `selection_tests.rs`:
  - `setup::claim` creates the `dnd` window with `override_redirect = 1`, `XdndAware = [5]`, and `XFixesSelectSelectionInput` on `XdndSelection`;
  - `SelectionRequest` for `XdndSelection` succeeds when keyboard focus is on a Wayland surface (not an X surface);
  - `own_dnd_selection` interns missing MIME atoms and answers `TARGETS` and data requests from an active `DragSource::DataSource`.

### Phase 3: `XdndProxy` lookup and verification

- In [src/xwayland/xwm/mod.rs](src/xwayland/xwm/mod.rs):
  - Add `WmEvent::XdndProxy { generation: u64, target: Window, step: xdnd::ProxyStep, result: Result<Property, PropertyError> }`.
- In `src/xwayland/xwm/xdnd.rs`:
  - `#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub(crate) enum ProxyStep { Target, Verify { proxy: Window } }`.
  - Add `ProxyLookup { generation: u64, target: Window, resolved: Option<Window> }`.
  - `begin_proxy_lookup(&mut self, target: Window, ctx: &WmCtx<'_>) -> Result<(), WmFailure>`:
    - Bumps `dnd_generation`, sends `get_property(&mut self.conn, target, atoms.XdndProxy, Atom::WINDOW, 4, redispatch)` with `ProxyStep::Target`.
  - `on_xdnd_proxy(&mut self, generation: u64, target: Window, step: ProxyStep, result: Result<Property, PropertyError>, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - Ignores replies whose `generation` does not match the current lookup or whose `target` is no longer in `self.windows`.
    - On `ProxyStep::Target`:
      - If `result` has format 32, type `WINDOW`, and a first window `proxy` with `proxy.0 != 0 && proxy != target`: send `get_property` on `proxy` for `atoms.XdndProxy` with `ProxyStep::Verify { proxy }`.
      - Otherwise (missing property, `proxy.0 == 0`, `proxy == target`, or error): resolve destination to `target`.
    - On `ProxyStep::Verify { proxy }`:
      - If `result` has format 32, type `WINDOW`, and first window `== proxy`: resolve destination to `proxy`.
      - Otherwise: resolve destination to `target`.
- Tests in `xdnd.rs`:
  - target without `XdndProxy` resolves to `target`;
  - target with `XdndProxy = proxy` where `proxy` has `XdndProxy = proxy` resolves to `proxy`;
  - target with `XdndProxy = proxy` where `proxy` has a different `XdndProxy` or missing property falls back to `target`;
  - stale `generation` reply is ignored.

### Phase 4: Wayland -> X `XdndEnter`, `XdndPosition` throttling, and `XdndStatus`

- In `src/xwayland/xwm/xdnd.rs`:
  - Define `WlToXDrag` held on `Wm` (`wl_to_x: Option<WlToXDrag>`):
    - `source: Resolved<WlDataSourceId>`
    - `source_actions: u32`
    - `first_mime: Option<String>`
    - `target: Window`
    - `destination: Option<Window>` (filled when `ProxyLookup` finishes)
    - `generation: u64`
    - `enter_sent: bool`
    - `x: i32`, `y: i32`, `time: u32`
    - `waiting_for_status: bool`
    - `position_pending: bool`
    - `accept_drop: bool`
    - `want_position: bool`
    - `suppress_rect: SuppressRect`
    - `accepted_action: u32`
    - `dropped: bool`
  - `wl_dnd_enter(&mut self, surface: Resolved<WlSurfaceId>, source: Resolved<WlDataSourceId>, x: f64, y: f64, time: u32, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - Find the paired, shown X `Window` for `surface`. If none, leave any previous X target and return.
    - If already targeting another X window (and not `dropped`), send `XdndLeave` to the old target first.
    - Own `XdndSelection` via `own_dnd_selection(mimes, ctx)`.
    - Start `begin_proxy_lookup(target, ctx)`.
  - `try_send_wl_enter_and_position(&mut self, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - Called when `on_xdnd_proxy` resolves `destination` and when `on_interned` finishes interning `SelectionKind::Dnd` target atoms.
    - Waits until `destination.is_some()` and `ready.selections.dnd.offer` has `interns_outstanding == 0`.
    - When there are more than 3 target atoms, writes `XdndTypeList` (`Atom::ATOM`) on `dnd.window`.
    - Sends `XdndEnterMsg` (`version = 5`, `source = dnd.window`, `more_types = atoms.len() > 3`, first 3 atoms) with `ClientMessage.window = target` and `SendEvent.destination = destination`.
    - Sends the initial `XdndPositionMsg` for `(self.x, self.y, self.time)` and `action_to_atom(source_actions, &atoms)`, setting `waiting_for_status = true`.
  - `wl_dnd_motion(&mut self, x: f64, y: f64, time: u32) -> Result<(), WmFailure>`:
    - Updates `x = x.round() as i32`, `y = y.round() as i32`, `time`.
    - If `!enter_sent` or `dropped`, returns `Ok(())`.
    - If `waiting_for_status`, sets `position_pending = true` and returns `Ok(())`.
    - If `!want_position && suppress_rect.contains(x, y)`, returns `Ok(())`.
    - Otherwise sends `XdndPositionMsg` and sets `waiting_for_status = true`, `position_pending = false`.
  - `on_xdnd_status(&mut self, event: ClientMessage, atoms: Atoms, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - Parses `XdndStatusMsg`. Must match `wl_to_x.target` or `wl_to_x.destination`.
    - Updates `accept_drop`, `want_position`, `suppress_rect`, and `accepted_action = if msg.accept { atom_to_action(msg.action, &atoms) & source_actions } else { 0 }`.
    - Updates `ctx.state.seat.active_drag_mut()` (`negotiation.accepted_mime = (accept_drop && accepted_action != 0).then(|| first_mime.clone()).flatten()`, `negotiation.chosen_action = accepted_action`) and dispatches `DataSourceClientEvent::Target` and `DataSourceClientEvent::Action` to `source.client_id()`.
    - Sets `waiting_for_status = false`; if `position_pending && !dropped`, sends the follow-up `XdndPositionMsg` (unless suppressed by `suppress_rect`).
- Tests in `xdnd.rs`:
  - entering a paired surface with <= 3 MIME types queries `XdndProxy`, sends `XdndEnter` without `XdndTypeList`, and sends `XdndPosition`;
  - entering with > 3 MIME types writes `XdndTypeList` on `dnd.window` and sets bit 0 in `XdndEnter`;
  - motion while `waiting_for_status` queues one pending position, flushed on `XdndStatus`;
  - `XdndStatus` with `want_position = false` and a suppression rect suppresses motion inside the rect and sends `XdndPosition` once pointer exits the rect;
  - `XdndStatus` updates `active_drag` negotiation and dispatches `Target` and `Action` to the Wayland source client.

### Phase 5: Wayland -> X `XdndLeave`, `XdndDrop`, `XdndFinished`, and seat/focus wiring

- In `src/xwayland/xwm/xdnd.rs`:
  - `wl_dnd_leave(&mut self, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - If `wl_to_x` is present and `!dropped`: sends `XdndLeaveMsg` (if `enter_sent`), clears `wl_to_x`, and calls `release_dnd_selection(ctx)`.
  - `wl_dnd_drop(&mut self, time: u32, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - If `wl_to_x` is present and `enter_sent && accept_drop && accepted_action != 0`: sends `XdndDropMsg` with `time` and sets `dropped = true`.
    - Otherwise sends `XdndLeaveMsg`, cancels the drag, and releases `XdndSelection`.
  - `on_xdnd_finished(&mut self, event: ClientMessage, atoms: Atoms, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - Parses `XdndFinishedMsg`. Matches `wl_to_x.target` or `wl_to_x.destination`.
    - Takes `wl_to_x` and releases `XdndSelection`.
    - If `msg.accepted`:
      - Computes `action = atom_to_action(msg.action, &atoms) & source_actions`.
      - If `action != 0`, dispatches `DataSourceClientEvent::Action { dnd_action: action }` to `source.client_id()`.
      - Dispatches `DataSourceClientEvent::DndFinished` to `source.client_id()`.
      - Calls `crate::seat::finish_active_drag(ctx.state, ctx.dispatcher)`.
    - If `!msg.accepted`:
      - Calls `crate::seat::cancel_active_drag(ctx.state, ctx.dispatcher, Some(source))`.
  - Handle target `DestroyNotify` while `wl_to_x` is active (if `dropped`, cancel the Wayland source and release `XdndSelection`).
  - `dnd_wayland_source` returns `wl_to_x.as_ref().map(|d| d.source)` so `SelectionRequest`s arriving after `XdndDrop` and before `XdndFinished` still read from `source`.
- In [src/xwayland/mod.rs](src/xwayland/mod.rs) and [src/xwayland/xwm/mod.rs](src/xwayland/xwm/mod.rs):
  - Add `XwaylandAction::DndEnter { surface: Resolved<WlSurfaceId>, source: Resolved<WlDataSourceId>, x: f64, y: f64, time: u32 }`, `DndMotion { x: f64, y: f64, time: u32 }`, `DndLeave`, `DndDrop { time: u32 }`, and matching `WmEvent` variants.
- In [src/input/focus.rs](src/input/focus.rs) `refresh_drag_focus` and [src/seat.rs](src/seat.rs) `complete_drag_drop` / `cancel_active_drag` / `finish_active_drag`:
  - Helper `is_xwayland_surface(state: &State, surface: Resolved<WlSurfaceId>) -> bool`: checks `root_surface_for_surface(surface).unwrap_or(surface).try_ref(state).is_some_and(|s| s.has_xwayland_role())`.
  - In `refresh_drag_focus`:
    - When `old_target` was an Xwayland surface and `old_target != new_target`, dispatch `XwaylandAction::DndLeave` (unless `new_target` is also an Xwayland surface, in which case `DndEnter` leaves the old X window first).
    - When `new_target` is an Xwayland surface and `active_drag.source` is `DragSource::DataSource { source }`, dispatch `XwaylandAction::DndEnter { surface: root, source, x: pointer_pos.0, y: pointer_pos.1, time }` on target change, and `XwaylandAction::DndMotion { x: pointer_pos.0, y: pointer_pos.1, time }` on motion.
  - In `complete_drag_drop`:
    - Pass `time: u32` from `handle_pointer_button`.
    - When `target.surface` is an Xwayland surface and `active_drag_can_drop()` is true: set `DragPhase::DropSent`, dispatch `XwaylandAction::DndDrop { time }`, and dispatch `DataSourceClientEvent::DndDropPerformed` to `source.client_id()`.
  - In `cancel_active_drag`: if `drag.target` is an Xwayland surface, dispatch `XwaylandAction::DndLeave`.
- Tests in `xdnd.rs`:
  - full Wayland -> X drag lifecycle: enter -> status(accept, copy) -> drop -> `SelectionRequest` data transfer -> `XdndFinished` -> `DndFinished` sent to Wayland source;
  - `XdndFinished` with `accepted = false` sends `Cancelled` to Wayland source;
  - destroying the X target window after drop cancels the Wayland drag and releases `XdndSelection`.

### Phase 6: `DragSource::Xwayland` and `WlDataOffer` support for X drag sources

- In [src/xwayland/selection_source.rs](src/xwayland/selection_source.rs):
  - Add `source_actions: u32` to `XSelectionSourceObject` (default `0`, with `pub(crate) fn with_actions(run: u64, kind: SelectionKind, mime_types: Vec<String>, source_actions: u32) -> Self`, `pub(crate) fn source_actions(&self) -> u32`, and `pub(crate) fn set_source_actions(&mut self, actions: u32)`).
- In [src/state.rs](src/state.rs):
  - Add `DragSource::Xwayland(XSelectionSource)` to `DragSource`.
  - Update `DragSource::initiator_client_id` (`source.client`), `DragSource::object_id` (`Some(source.object)`), and add `pub fn xwayland(self) -> Option<XSelectionSource>` and `pub fn selection_source(self) -> Option<SelectionSourceState>` (`DataSource` -> `Some(SelectionSourceState::WlData(source))`, `Xwayland` -> `Some(SelectionSourceState::Xwayland(source))`, `None` -> `None`).
- In [src/clients.rs](src/clients.rs):
  - Change `ClientAction::DataDeviceDragEnter.source` from `Option<Resolved<WlDataSourceId>>` to `Option<SelectionSourceState>` (or pass `DragSource`).
  - Update `create_data_offer_for_device` and `handle_data_device_drag_enter` to accept `SelectionSourceState`:
    - `mime_types` comes from `source.mime_types(state)?`;
    - `source_actions` comes from `WlDataSource::effective_dnd_actions` for `WlData`, or `XSelectionSourceObject::source_actions` for `Xwayland`.
- In [src/wayland_objects/wl_data_offer.rs](src/wayland_objects/wl_data_offer.rs):
  - Add `WlDataOffer::new_for_source(id, version, role, source: Option<SelectionSourceState>)`.
  - In `Accept` and `SetActions`: when `self.source` is `Some(SelectionSourceState::Xwayland(_))`, read `source_actions` from `XSelectionSourceObject` and dispatch `XwaylandAction::DndNegotiationChanged`.
  - In `Finish` and `before_destroy`: when `self.source` is `Some(SelectionSourceState::Xwayland(_))`:
    - On successful finish (either `Finish` request or legacy `before_destroy` in `DropSent` phase): dispatch `XwaylandAction::DndFinish { accepted: true, action: drag.negotiation.chosen_action }`.
    - On cancel in `before_destroy`: `cancel_active_drag` dispatches `XwaylandAction::DndFinish { accepted: false, action: 0 }`.
- Tests in `wl_data_offer.rs`:
  - a drag offer backed by `SelectionSourceState::Xwayland` advertises MIME types and `source_actions`;
  - `accept` and `set_actions` negotiate `chosen_action` and queue `XwaylandAction::DndNegotiationChanged`;
  - `finish` queues `XwaylandAction::DndFinish { accepted: true, action }` and clears `active_drag`;
  - `receive` on the drag offer queues `XwaylandAction::SelectionSend`.

### Phase 7: X -> Wayland drag detection, `InputOnly` proxy window map/unmap, and Xwayland pointer forwarding

- In `src/xwayland/xwm/xdnd.rs`:
  - Define `XToWlDrag` held on `Wm` (`x_to_wl: Option<XToWlDrag>`):
    - `owner: Window` (from `XFixesSelectionNotify` on `XdndSelection`)
    - `source_window: Option<Window>` (from `XdndEnter`)
    - `version: u32`
    - `proxy_mapped: bool`
    - `source_object: Option<ObjectId>`
    - `proposed_action: u32`
    - `dropped: bool`
    - `names_generation: u64`
    - `pending_atoms: Option<(u64, Vec<Atom>, u32)>`
  - In `on_selection_owner`: when `event.selection == ready.atoms.XdndSelection`:
    - If `event.owner == side.window`: record `own_timestamp` and return.
    - If `event.owner == Window::None`: clean up any active `x_to_wl` drag (unmap `dnd.window`, cancel active Xwayland drag on seat, clear incoming `SelectionKind::Dnd` transfers).
    - If `event.owner != Window::None`: initialize `x_to_wl` with `owner = event.owner` and sync the proxy window state (`sync_x_dnd_proxy(ctx)`).
  - `sync_x_dnd_proxy(&mut self, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - The proxy window (`ready.selections.dnd.window`) should be mapped when `x_to_wl` has an owner, `!dropped`, `ctx.state.seat.pointer_button_count > 0`, and the surface under the pointer (`surface_focus_pick_at`) is NOT an Xwayland surface.
    - When mapping: `ConfigureWindow` `dnd.window` to the output layout bounds (or `(0, 0, 8192, 8192)` if none) with `StackMode::Above`, then `MapWindow { window: dnd.window }`, and set `proxy_mapped = true`.
    - When unmapping (pointer moved over an Xwayland surface, button released/dropped, or owner lost): `UnmapWindow { window: dnd.window }` and set `proxy_mapped = false`.
- In [src/seat.rs](src/seat.rs) and [src/input/focus.rs](src/input/focus.rs):
  - Track `xwayland_dnd_active: bool` on `SeatState` (set when `Wm` sees a foreign `XdndSelection` owner while a pointer button is pressed, or when `active_drag` has `DragSource::Xwayland`, and cleared when the X drag ends).
  - While `xwayland_dnd_active` is true and `pointer_button_count > 0`:
    - Keep forwarding pointer motion to the Xwayland client (`forward_xwayland_drag_motion(state, dispatcher, time)`) using the Xwayland surface that held `pointer_focus` when the drag began (or any shown Xwayland root surface), without sending `PointerLeave` to Xwayland when the cursor crosses onto a Wayland surface.
    - Notify `XwaylandAction::DndPointerMoved` on pointer motion so `Wm::sync_x_dnd_proxy` maps or unmaps `dnd.window` as the pointer crosses between Xwayland and Wayland surfaces.
    - In `handle_pointer_button`: when a button is released during an `Xwayland` drag (`pointer_button_count == 0`), forward the `PointerButton` release + `PointerFrame` to Xwayland so the X11 source client releases its pointer grab and sends `XdndDrop` (do not call `complete_drag_drop` on button release for `DragSource::Xwayland`; `XdndDrop` from the X client triggers the drop in Phase 9).
- Tests:
  - foreign `XFixesSelectionNotify` on `XdndSelection` while pointer is over a Wayland surface with button pressed configures and maps `dnd.window` `Above`;
  - moving the pointer over an Xwayland surface unmaps `dnd.window`;
  - pointer motion and button release during an X drag forward `SeatClientEvent::PointerMotion` and `SeatClientEvent::PointerButton` to the Xwayland client.

### Phase 8: X -> Wayland `XdndEnter`, `XdndTypeList`, `XdndPosition`, and `XdndStatus`

- In `src/xwayland/xwm/xdnd.rs`:
  - `on_x_dnd_enter(&mut self, event: ClientMessage, atoms: Atoms, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - Parses `XdndEnterMsg` arriving on `dnd.window`.
    - Records `source_window = Some(msg.source)` and `version = msg.version.min(5)` on `x_to_wl`.
    - If `msg.more_types`: fetches `XdndTypeList` (`Atom::ATOM`, `MAX_BYTES`) from `msg.source` via `get_property` -> `WmEvent::XdndTypeList { generation, result }`.
    - If `!msg.more_types`: passes `msg.types` directly to `resolve_x_dnd_atoms(atoms_list, ctx)`.
  - `resolve_x_dnd_atoms`:
    - Looks up each atom in `ready.atom_cache`. Requests `GetAtomName` for any uncached atoms (reusing `SelectionKind::Dnd`'s `NameBatch` or `WmEvent::AtomName { kind: SelectionKind::Dnd, ... }`).
    - Once all names are resolved, maps `(Atom, Option<Vec<u8>>)` through `mime::x_mime_types` and starts (or updates) the compositor-owned Wayland drag:
      - Inserts `XSelectionSourceObject::with_actions(ctx.run, SelectionKind::Dnd, mime_types, proposed_action)`.
      - Sets `ctx.state.seat.set_active_drag(DragState { source: DragSource::Xwayland(XSelectionSource { client, object }), origin_surface, icon_surface: None, target: None, negotiation: Default::default(), phase: DragPhase::Dragging })`.
      - Calls `crate::seat::refresh_active_drag_focus(ctx.state, ctx.dispatcher, 0)`.
  - `on_x_dnd_position(&mut self, event: ClientMessage, atoms: Atoms, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - Parses `XdndPositionMsg`. Matches `x_to_wl.source_window`.
    - Maps `msg.action` via `atom_to_action(msg.action, &atoms)` and updates `proposed_action`.
    - If `source_object` exists and `proposed_action` changed, updates `XSelectionSourceObject::set_source_actions`, sends `wl_data_offer.source_actions` and updated `wl_data_offer.action` to active drag offers on the target Wayland client.
    - Refreshes Wayland drag focus (`refresh_active_drag_focus(ctx.state, ctx.dispatcher, msg.time)`).
    - Sends `XdndStatusMsg` back to `msg.source` via `send_x_dnd_status(ctx)`:
      - Reads `ctx.state.seat.active_drag()` negotiation: `accept = drag.target.is_some() && drag.negotiation.accepted_mime.is_some() && drag.negotiation.chosen_action != 0`.
      - `action = if accept { action_to_atom(drag.negotiation.chosen_action, &atoms) } else { Atom(0) }`.
      - `want_position = true`, empty `SuppressRect`.
  - When `XwaylandAction::DndNegotiationChanged` arrives (from `WlDataOffer::Accept` or `SetActions` in Phase 6), call `send_x_dnd_status(ctx)` so the X source immediately learns the new acceptance/action.
- Tests in `xdnd.rs`:
  - `XdndEnter` with inline atoms creates `DragSource::Xwayland` and enters the Wayland target under the pointer;
  - `XdndEnter` with `more_types = true` fetches `XdndTypeList`, resolves unknown atoms via `GetAtomName`, and publishes the MIME list;
  - `XdndPosition` updates `source_actions` (including `XdndActionPrivate` -> `Copy`) and replies with `XdndStatus`;
  - Wayland target `accept` + `set_actions` triggers an updated `XdndStatus` with `STATUS_ACCEPT` and the negotiated action atom.

### Phase 9: X -> Wayland `XdndDrop`, `XdndLeave`, incoming transfers, and `XdndFinished`

- In `src/xwayland/xwm/xdnd.rs`:
  - `on_x_dnd_leave(&mut self, event: ClientMessage, atoms: Atoms, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - Parses `XdndLeaveMsg`. Matches `x_to_wl.source_window`.
    - If `!dropped`: cancels/clears the Wayland drag target (if `pointer_button_count == 0`, cancels the active drag completely; if button is still held, leaves the Wayland target so the drag can re-enter if the pointer comes back).
  - `on_x_dnd_drop(&mut self, event: ClientMessage, atoms: Atoms, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - Parses `XdndDropMsg`. Matches `x_to_wl.source_window`.
    - Unmaps `dnd.window` (`UnmapWindow { window: dnd.window }`, `proxy_mapped = false`).
    - Checks `ctx.state.seat.active_drag_can_drop()`:
      - If true:
        - Sets `dropped = true` on `x_to_wl`.
        - Sets `ctx.state.seat.set_active_drag_phase(DragPhase::DropSent)` and dispatches `ClientAction::DataDeviceDragDrop` to the Wayland target client.
      - If false:
        - Sends `XdndFinishedMsg { source: dnd.window, accepted: false, action: Atom(0) }` to `msg.source`.
        - Cancels the active drag and clears `x_to_wl`.
  - `on_x_dnd_finish_from_wayland(&mut self, accepted: bool, action: u32, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure>`:
    - Triggered by `XwaylandAction::DndFinish { accepted, action }` when the Wayland target calls `wl_data_offer.finish` (or destroys the offer).
    - If `x_to_wl` has `source_window`:
      - Sends `XdndFinishedMsg { source: dnd.window, accepted, action: if accepted { action_to_atom(action, &atoms) } else { Atom(0) } }` to `source_window`.
    - Removes `source_object` from `ctx.state.objects` and clears `x_to_wl`.
  - In `Wm::stop`: clean up both `wl_to_x` and `x_to_wl` (cancel any active drag owned by or targeting Xwayland and remove any `source_object`).
- Tests in `xdnd.rs`:
  - full X -> Wayland drag lifecycle: `XFixesSelectionNotify` -> `XdndEnter` -> `XdndPosition` -> Wayland `accept` + `set_actions` -> `XdndDrop` -> `wl_data_offer.receive` (`ConvertSelection` on `XdndSelection` + pipe write) -> `wl_data_offer.finish` -> `XdndFinished` sent to X source;
  - `XdndDrop` when Wayland target has not accepted sends `XdndFinished(accepted = false)` immediately and cancels the drag;
  - `XdndLeave` before drop sends `wl_data_device.leave` to the Wayland target.

### Phase 10: Documentation and manual verification checklist

- [ARCHITECTURE.md](ARCHITECTURE.md): add section "25. X drag-and-drop (Xdnd)" covering:
  - the `SelectionKind::Dnd` window (`InputOnly`, `override_redirect`, `XdndAware = 5`) and why it does not require X keyboard focus;
  - Wayland -> X flow: `XdndProxy` two-step verification, `XdndEnter` (v5 + `XdndTypeList`), `XdndPosition` throttling and suppression rectangle, `XdndStatus`, `XdndDrop`, outgoing transfers from `WlDataSource`, and `XdndFinished`;
  - X -> Wayland flow: `XdndSelection` owner detection, mapping/unmapping `dnd.window`, Xwayland `wl_pointer` forwarding during the X grab, `XdndEnter` / `XdndTypeList` -> `DragSource::Xwayland`, `XdndPosition` / `XdndStatus`, `XdndDrop`, incoming transfers, and `XdndFinished`;
  - action mapping table (`Copy`, `Move`, `Ask`, `Private`).
- Manual verification checklist:
  1. Drag text or a file from a native Wayland app (e.g. GTK4/Nautilus or Firefox on Wayland) into an X11 app (`GDK_BACKEND=x11` GTK3 test app or Qt5/X11 app): cursor updates on hover, drop transfers the payload, and the source sees completion.
  2. Drag from an X11 app (`GDK_BACKEND=x11`) into a native Wayland app: the X drag icon follows the cursor across the Wayland window, drop transfers the payload, and the X11 source releases its grab cleanly.
  3. Drag a payload larger than 64 KiB in both directions to exercise `INCR` over `XdndSelection`.
  4. Drag between two X11 windows while a Wayland window is adjacent: moving from X11 -> Wayland -> X11 unmaps the proxy window when re-entering X11 so native X11-to-X11 drop still succeeds.
  5. Cancel a drag (release over an unaccepted area or press Escape) in both directions: no stuck grab, proxy window is unmapped, and the source receives `cancelled` / `XdndFinished(accepted=0)`.

## Out of scope for M10
- Xdnd versions older than 3 or Direct Save (`XdndDirectSave0`).
- Wayland `xdg_toplevel_drag_v1` window-tab dragging across X11.
- Coordinate wire-scaling for HiDPI Xwayland clients (M11).
