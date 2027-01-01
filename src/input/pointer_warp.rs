//! Client-requested pointer warps (`wp_pointer_warp_v1`).
//!
//! A warp names a surface in the same root tree as the pointer focus, with the
//! latest `wl_pointer.enter` serial (which must have gone to that client), at a
//! point inside that surface. The point is rounded like every pointer move when
//! outputs exist, and the pick there must hit the same tree. It is refused while
//! the session is inactive or locked, during a compositor move/resize grab or a
//! drag, while the pointer is locked, and outside an active confinement. A
//! refusal is silent: the protocol has no error or failure event. Staying on the
//! focus surface sends `wl_pointer.warp` (or `motion` before v11) and `frame`;
//! moving to another surface of the tree sends `leave`/`enter`. No relative
//! motion is sent. Pointer constraints are re-checked afterwards.

use crate::{
    clients::Resolved,
    input::{SurfaceFocusPick, SurfaceRect},
    protocol_generated::WlSurfaceId,
    runner::Dispatcher,
    state::State,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WarpRefusal {
    SessionInactive,
    SessionLocked,
    CompositorGrab,
    NotPointerFocus,
    WrongSerial,
    PointerLocked,
    OutsideSurface,
    NotTopmostAtPoint,
    OutsideConfinement,
}

/// Same client and same `root_surface_for_surface`.
fn same_tree(state: &State, a: Resolved<WlSurfaceId>, b: Resolved<WlSurfaceId>) -> bool {
    if a == b {
        return true;
    }
    if a.client_id() != b.client_id() {
        return false;
    }
    match (state.root_surface_for_surface(a), state.root_surface_for_surface(b)) {
        (Some(root_a), Some(root_b)) => root_a == root_b,
        _ => false,
    }
}

/// The rect `hit_test_subtree` (`src/input/pick.rs`) gives `surface`: the base
/// origin (root: (0, 0); popup: its scene origin; subsurface: parent rect origin
/// plus its subsurface position) plus the surface's own `on_screen` offset,
/// with its logical size. `None` when unmapped.
pub(crate) fn surface_pick_rect(
    state: &State,
    surface: Resolved<WlSurfaceId>,
    depth: u32,
) -> Option<SurfaceRect> {
    if depth > 32 {
        return None;
    }
    let wl_surface = surface.try_ref(state)?;
    let size = wl_surface.logical_size()?;
    let (offset_x, offset_y) = wl_surface.root_position();
    let (base_x, base_y) = if let Some(parent) = wl_surface.parent_surface().copied() {
        let (dx, dy) = wl_surface.current_subsurface_position();
        let parent_rect = surface_pick_rect(state, parent, depth + 1)?;
        (parent_rect.x.saturating_add(dx), parent_rect.y.saturating_add(dy))
    } else if state.popup_parent_surface(surface).is_some() {
        state.surface_scene_origin(surface)?
    } else {
        (0, 0)
    };
    Some(SurfaceRect {
        x: base_x.saturating_add(offset_x),
        y: base_y.saturating_add(offset_y),
        width: size.width,
        height: size.height,
    })
}

fn local_in(state: &State, pick: SurfaceFocusPick, destination: (f64, f64)) -> (f64, f64) {
    let logical = state.logical_pointer_for_surface(pick.target.surface, destination);
    (logical.0 - f64::from(pick.rect.x), logical.1 - f64::from(pick.rect.y))
}

/// `local` is surface-local and logical (already converted from wire scale).
pub(crate) fn warp_pointer_for_client(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    surface: Resolved<WlSurfaceId>,
    local: (f64, f64),
    serial: u32,
) -> Result<(), WarpRefusal> {
    if !state.session_active {
        return Err(WarpRefusal::SessionInactive);
    }
    if state.session_lock.input_gated() {
        return Err(WarpRefusal::SessionLocked);
    }
    if state.seats[seat].pointer_interactive_grab.is_some()
        || state.seats[seat].active_drag().is_some()
    {
        return Err(WarpRefusal::CompositorGrab);
    }
    let Some(focus) = state.seats[seat].pointer_focus else {
        return Err(WarpRefusal::NotPointerFocus);
    };
    if !same_tree(state, surface, focus.target.surface) {
        return Err(WarpRefusal::NotPointerFocus);
    }
    if !state.seats[seat].pointer_enter_serial_matches(surface.client_id(), serial) {
        return Err(WarpRefusal::WrongSerial);
    }
    if state.seats[seat].active_pointer_lock.is_some() {
        return Err(WarpRefusal::PointerLocked);
    }
    let rect = if surface == focus.target.surface {
        focus.rect
    } else {
        surface_pick_rect(state, surface, 0).ok_or(WarpRefusal::OutsideSurface)?
    };
    let logical = (f64::from(rect.x) + local.0, f64::from(rect.y) + local.1);
    let mut destination = state.visual_pointer_for_surface(surface, logical);
    if state.outputs.iter().next().is_some() {
        destination = (destination.0.round(), destination.1.round());
    }
    let target = SurfaceFocusPick { target: crate::input::SurfaceFocus::new(surface), rect };
    let (x, y) = local_in(state, target, destination);
    let inside = x >= 0.0 && y >= 0.0 && x < f64::from(rect.width) && y < f64::from(rect.height);
    if !inside {
        return Err(WarpRefusal::OutsideSurface);
    }
    let Some(hit) = crate::input::pick::surface_focus_pick_at(state, seat, destination) else {
        return Err(WarpRefusal::NotTopmostAtPoint);
    };
    if !same_tree(state, hit.target.surface, surface)
        || (hit.target.surface == surface && hit.rect != rect)
    {
        return Err(WarpRefusal::NotTopmostAtPoint);
    }
    let hit_local = local_in(state, hit, destination);
    if !crate::input::pointer_confine::active_confine_allows(
        state,
        seat,
        hit.target.surface,
        hit_local,
    ) {
        return Err(WarpRefusal::OutsideConfinement);
    }
    let old_pointer_pos = state.seats[seat].pointer_position();
    if hit.target.surface == focus.target.surface {
        state.seats[seat].pointer_focus = Some(hit);
        crate::input::pointer_confine::warp_pointer(state, dispatcher, seat, hit, hit_local);
    } else {
        state.seats[seat].pointer_pos = destination;
        crate::seat::clamp_pointer_to_outputs(state, seat);
        crate::input::refresh_pointer_focus_at(
            state,
            dispatcher,
            seat,
            crate::seat::InputTime::now(),
            false,
        );
    }
    crate::seat::after_pointer_warp(state, dispatcher, seat, old_pointer_pos);
    crate::input::pointer_lock::recheck_pointer_capture(state, dispatcher, seat);
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{ClientAction, ClientId, Resolved},
        input::{set_keyboard_focus, SurfaceFocus, SurfaceFocusPick},
        protocol_generated::{
            WlPointerId, WlSubsurfaceId, WlSurfaceId, XdgPopupId, XdgSurfaceId, XdgWmBaseId,
            ZwpConfinedPointerV1Id, ZwpLockedPointerV1Id,
        },
        region::{RectI, RegionSpec, RegionValue},
        runner::Dispatcher,
        scheduler::{output_scheduler_id, OutputSchedulerAction, RequestFrameReason},
        seat::SeatClientEvent,
        state::{
            DragNegotiationState, DragPhase, DragSource, DragState, ObjectId, OutputId, State,
        },
        test_support::{
            insert_window, insert_wl_subsurface, state_for_tests, test_client_and_dispatcher,
            test_output_drm1,
        },
        wayland_objects::{
            pointer_constraint::{ConstraintLifetime, SurfacePointerConstraint},
            wl_pointer::WlPointer,
            wl_surface::WlSurface,
            xdg_popup::XdgPopup,
            xdg_surface::XdgSurface,
            zwp_confined_pointer_v1::ZwpConfinedPointerV1,
        },
    };

    use super::{warp_pointer_for_client, WarpRefusal};

    const CLIENT: u64 = 4;
    const ENTER_SERIAL: u32 = 7;

    struct Setup {
        state: State,
        client: crate::clients::Client,
        dispatcher: Dispatcher,
        surface: Resolved<WlSurfaceId>,
        pointer: Resolved<WlPointerId>,
        focus: SurfaceFocusPick,
    }

    fn rect_region(x: i32, y: i32, width: i32, height: i32) -> RegionValue {
        let mut spec = RegionSpec::default();
        spec.add_rect(RectI::new(x, y, width, height).unwrap());
        RegionValue::from_spec(spec)
    }

    /// Root surface `WlSurfaceId 4` of client 4, mapped 100x80, registered as a
    /// root; a `wl_pointer` (id 5). No focus yet.
    fn base(
    ) -> (State, crate::clients::Client, Dispatcher, Resolved<WlSurfaceId>, Resolved<WlPointerId>)
    {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(CLIENT);
        let (surface, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(4), ClientId::from_raw(CLIENT), 6),
        );
        surface
            .try_ref_mut(&mut state)
            .unwrap()
            .test_map(ObjectId::from(41usize), 0, 0, 100, 80);
        state.register_root_surface(surface);
        crate::test_support::mark_test_xwayland_shown(&mut state, surface);
        let (pointer, _) =
            client.insert_object(&mut state, WlPointer::new(WlPointerId::from(5), 9));
        (state, client, dispatcher, surface, pointer)
    }

    /// Pointer at `pointer`, pointer focus from a real pick, latest enter serial
    /// 7 sent to client 4.
    fn focus_at(
        mut state: State,
        client: crate::clients::Client,
        dispatcher: Dispatcher,
        surface: Resolved<WlSurfaceId>,
        pointer_id: Resolved<WlPointerId>,
        pointer: (f64, f64),
    ) -> Setup {
        state.seats.seat0.pointer_pos = pointer;
        let focus =
            crate::input::pick::surface_focus_pick_at(&state, crate::seats::SeatId::SEAT0, pointer)
                .expect("a surface is under the pointer");
        state.seats.seat0.pointer_focus = Some(focus);
        state
            .seats
            .seat0
            .record_pointer_enter(ClientId::from_raw(CLIENT), ENTER_SERIAL);
        Setup {
            state,
            client,
            dispatcher,
            surface,
            pointer: pointer_id,
            focus,
        }
    }

    fn prepare(pointer: (f64, f64)) -> Setup {
        let (state, client, dispatcher, surface, pointer_id) = base();
        let setup = focus_at(state, client, dispatcher, surface, pointer_id, pointer);
        assert_eq!(setup.focus.target.surface, setup.surface);
        setup
    }

    fn warp(s: &mut Setup, local: (f64, f64), serial: u32) -> Result<(), WarpRefusal> {
        let surface = s.surface;
        warp_to(s, surface, local, serial)
    }

    fn warp_to(
        s: &mut Setup,
        surface: Resolved<WlSurfaceId>,
        local: (f64, f64),
        serial: u32,
    ) -> Result<(), WarpRefusal> {
        warp_pointer_for_client(
            &mut s.state,
            &mut s.dispatcher,
            crate::seats::SeatId::SEAT0,
            surface,
            local,
            serial,
        )
    }

    fn global(rect: crate::input::SurfaceRect, local: (f64, f64)) -> (f64, f64) {
        (rect.x as f64 + local.0, rect.y as f64 + local.1)
    }

    fn warp_events(dispatcher: &Dispatcher) -> Vec<(f32, f32)> {
        let mut events = Vec::new();
        dispatcher.test_for_each_queued_action::<ClientAction>(|action| {
            if let ClientAction::SeatEvent {
                seat: _,
                event: SeatClientEvent::PointerWarp { x, y, .. },
            } = action
            {
                events.push((*x, *y));
            }
        });
        events
    }

    fn enter_events(dispatcher: &Dispatcher) -> Vec<(f32, f32)> {
        let mut events = Vec::new();
        dispatcher.test_for_each_queued_action::<ClientAction>(|action| {
            if let ClientAction::SeatEvent {
                seat: _,
                event: SeatClientEvent::PointerEnter { x, y, .. },
            } = action
            {
                events.push((*x, *y));
            }
        });
        events
    }

    fn count(dispatcher: &Dispatcher, pick: fn(&SeatClientEvent) -> bool) -> usize {
        dispatcher.test_count_queued_action::<ClientAction>(|action| match action {
            ClientAction::SeatEvent { seat: _, event } => pick(event),
            _ => false,
        })
    }

    /// Persistent confinement on `on`, with keyboard focus on `on` so that it can
    /// activate.
    fn confine(
        s: &mut Setup,
        on: Resolved<WlSurfaceId>,
        region: RegionValue,
    ) -> Resolved<ZwpConfinedPointerV1Id> {
        let (confine, _) = s.client.insert_object(
            &mut s.state,
            ZwpConfinedPointerV1::new(
                ZwpConfinedPointerV1Id::from(9),
                on,
                s.pointer,
                ConstraintLifetime::Persistent,
                Some(region),
            ),
        );
        on.try_ref_mut(&mut s.state)
            .unwrap()
            .set_pointer_constraint(
                crate::seats::SeatId::SEAT0,
                SurfacePointerConstraint::Confine(confine),
            );
        set_keyboard_focus(
            &mut s.state,
            &mut s.dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(SurfaceFocus::new(on)),
        );
        confine
    }

    /// Adds subsurface `WlSurfaceId 14` (client 4), mapped 40x40 at (0, 0) of
    /// the root and stacked above it; the child is not a registered root.
    /// Recipe: `hit_test_prefers_above_then_parent_then_below` in `src/seat.rs`.
    fn add_child(
        state: &mut State,
        client: &mut crate::clients::Client,
        root: Resolved<WlSurfaceId>,
    ) -> Resolved<WlSurfaceId> {
        let (child, _) = client.insert_object(
            state,
            WlSurface::new(WlSurfaceId::from(14), ClientId::from_raw(CLIENT), 6),
        );
        let subsurface = insert_wl_subsurface(
            state,
            ClientId::from_raw(CLIENT),
            WlSubsurfaceId::from(31),
            child.object_id(),
            root.object_id(),
        );
        {
            let root_surface = root.try_ref_mut(state).unwrap();
            root_surface.add_pending_child(child);
            assert!(root_surface.restack_child_relative(child, None, true));
        }
        {
            let child_surface = child.try_ref_mut(state).unwrap();
            child_surface.assign_subsurface(subsurface, root);
            child_surface.set_subsurface_position(0, 0);
            child_surface.test_map(ObjectId::from(42usize), 0, 0, 40, 40);
        }
        assert!(root.apply_pending_tree_state(state));
        child
    }

    /// One 200x100 output at (0, 0); the fixture root becomes a mapped floating
    /// window on its active workspace. Recipe:
    /// `hit_test_prefers_topmost_workspace_root_from_scene_order` in `src/seat.rs`.
    fn add_output(state: &mut State, root: Resolved<WlSurfaceId>) -> OutputId {
        let output_id = state.insert_output(test_output_drm1(0, 0, 200, 100));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let _ = state.assign_root_surface_to_workspace(root, workspace_id);
        insert_window(state, root);
        let window = state.window_for_root(root).unwrap();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack = vec![window];
        state.managed_window_mut(root).unwrap().mapped = true;
        output_id
    }

    fn damage_requested(dispatcher: &Dispatcher, output: OutputId) -> bool {
        dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output),
            |action| {
                matches!(
                    action,
                    OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::CursorOnly }
                )
            },
        )
    }

    #[test]
    fn an_accepted_warp_moves_the_pointer_and_sends_warp_and_frame_only() {
        let mut s = prepare((10.0, 10.0));
        let rect = s.focus.rect;
        assert_eq!(warp(&mut s, (30.5, 40.25), ENTER_SERIAL), Ok(()));
        assert_eq!(s.state.seats.seat0.pointer_pos, global(rect, (30.5, 40.25)));
        assert_eq!(warp_events(&s.dispatcher), vec![(30.5, 40.25)]);
        assert_eq!(count(&s.dispatcher, |e| matches!(e, SeatClientEvent::PointerFrame)), 1);
        assert_eq!(count(&s.dispatcher, |e| matches!(e, SeatClientEvent::PointerMotion { .. })), 0);
        assert_eq!(
            count(&s.dispatcher, |e| matches!(e, SeatClientEvent::RelativePointerMotion { .. })),
            0
        );
        assert_eq!(count(&s.dispatcher, |e| matches!(e, SeatClientEvent::PointerEnter { .. })), 0);
        assert_eq!(count(&s.dispatcher, |e| matches!(e, SeatClientEvent::PointerLeave { .. })), 0);
        assert_eq!(s.state.seats.seat0.pointer_focus, Some(s.focus));
    }

    #[test]
    fn a_wrong_or_foreign_enter_serial_is_refused() {
        let mut s = prepare((10.0, 10.0));
        assert_eq!(warp(&mut s, (30.0, 30.0), ENTER_SERIAL + 1), Err(WarpRefusal::WrongSerial));
        s.state
            .seats
            .seat0
            .record_pointer_enter(ClientId::from_raw(99), ENTER_SERIAL);
        assert_eq!(warp(&mut s, (30.0, 30.0), ENTER_SERIAL), Err(WarpRefusal::WrongSerial));
        assert_eq!(s.state.seats.seat0.pointer_pos, (10.0, 10.0));
        assert!(warp_events(&s.dispatcher).is_empty());
    }

    #[test]
    fn a_surface_outside_the_focus_tree_is_refused() {
        let mut s = prepare((10.0, 10.0));
        let (second, _) = s.client.insert_object(
            &mut s.state,
            WlSurface::new(WlSurfaceId::from(24), ClientId::from_raw(CLIENT), 6),
        );
        second
            .try_ref_mut(&mut s.state)
            .unwrap()
            .test_map(ObjectId::from(43usize), 0, 0, 100, 80);
        s.state.register_root_surface(second);
        assert_eq!(
            warp_to(&mut s, second, (5.0, 5.0), ENTER_SERIAL),
            Err(WarpRefusal::NotPointerFocus)
        );
        s.state.seats.seat0.pointer_focus = None;
        assert_eq!(warp(&mut s, (5.0, 5.0), ENTER_SERIAL), Err(WarpRefusal::NotPointerFocus));
    }

    #[test]
    fn points_outside_the_surface_are_refused() {
        let mut s = prepare((10.0, 10.0));
        let rect = s.focus.rect;
        for point in
            [(-0.5, 10.0), (10.0, -0.5), (rect.width as f64, 10.0), (10.0, rect.height as f64)]
        {
            assert_eq!(warp(&mut s, point, ENTER_SERIAL), Err(WarpRefusal::OutsideSurface));
        }
        assert_eq!(
            warp(&mut s, (rect.width as f64 - 1.0, rect.height as f64 - 1.0), ENTER_SERIAL),
            Ok(())
        );
    }

    #[test]
    fn a_point_outside_the_input_region_is_refused() {
        let mut s = prepare((10.0, 10.0));
        s.surface
            .try_ref_mut(&mut s.state)
            .unwrap()
            .test_set_input_region(rect_region(0, 0, 50, 50));
        assert_eq!(warp(&mut s, (60.0, 60.0), ENTER_SERIAL), Err(WarpRefusal::NotTopmostAtPoint));
        assert_eq!(s.state.seats.seat0.pointer_pos, (10.0, 10.0));
        assert_eq!(warp(&mut s, (20.0, 20.0), ENTER_SERIAL), Ok(()));
    }

    #[test]
    fn an_inactive_session_refuses_the_warp() {
        let mut s = prepare((10.0, 10.0));
        s.state.session_active = false;
        assert_eq!(warp(&mut s, (30.0, 30.0), ENTER_SERIAL), Err(WarpRefusal::SessionInactive));
        assert_eq!(s.state.seats.seat0.pointer_pos, (10.0, 10.0));
        assert!(warp_events(&s.dispatcher).is_empty());
    }

    #[test]
    fn session_lock_refuses_the_warp() {
        let mut s = prepare((10.0, 10.0));
        s.state.session_lock.mark_locked_for_tests();
        assert_eq!(warp(&mut s, (30.0, 30.0), ENTER_SERIAL), Err(WarpRefusal::SessionLocked));
        assert_eq!(s.state.seats.seat0.pointer_pos, (10.0, 10.0));
    }

    #[test]
    fn a_drag_refuses_the_warp() {
        let mut s = prepare((10.0, 10.0));
        s.state.seats.seat0.set_active_drag(DragState {
            source: DragSource::None { initiator_client_id: ClientId::from_raw(CLIENT) },
            origin_surface: s.surface,
            icon_surface: None,
            target: None,
            negotiation: DragNegotiationState::default(),
            phase: DragPhase::Dragging,
        });
        assert_eq!(warp(&mut s, (30.0, 30.0), ENTER_SERIAL), Err(WarpRefusal::CompositorGrab));
    }

    #[test]
    fn a_popup_grab_does_not_refuse_the_warp() {
        let mut s = prepare((10.0, 10.0));
        let rect = s.focus.rect;
        s.state.seats.seat0.start_popup_grab(
            ClientId::from_raw(CLIENT),
            Resolved::new(
                ClientId::from_raw(CLIENT),
                XdgPopupId::from(20),
                ObjectId::from(998usize),
            ),
            s.surface,
        );
        assert_eq!(warp(&mut s, (30.0, 30.0), ENTER_SERIAL), Ok(()));
        assert_eq!(s.state.seats.seat0.pointer_pos, global(rect, (30.0, 30.0)));
    }

    #[test]
    fn a_locked_pointer_refuses_the_warp() {
        let mut s = prepare((10.0, 10.0));
        s.state.seats.seat0.active_pointer_lock = Some(Resolved::new(
            ClientId::from_raw(CLIENT),
            ZwpLockedPointerV1Id::from(10),
            ObjectId::from(999usize),
        ));
        assert_eq!(warp(&mut s, (30.0, 30.0), ENTER_SERIAL), Err(WarpRefusal::PointerLocked));
    }

    #[test]
    fn an_active_confinement_limits_the_warp() {
        let mut s = prepare((10.0, 10.0));
        let rect = s.focus.rect;
        let surface = s.surface;
        confine(&mut s, surface, rect_region(0, 0, 50, 50));
        assert!(s.state.seats.seat0.active_pointer_confine.is_some());
        assert_eq!(warp(&mut s, (70.0, 70.0), ENTER_SERIAL), Err(WarpRefusal::OutsideConfinement));
        assert_eq!(warp(&mut s, (20.0, 20.0), ENTER_SERIAL), Ok(()));
        assert_eq!(s.state.seats.seat0.pointer_pos, global(rect, (20.0, 20.0)));
    }

    #[test]
    fn warping_into_a_confinement_region_activates_it() {
        let mut s = prepare((70.0, 70.0));
        let surface = s.surface;
        let c = confine(&mut s, surface, rect_region(0, 0, 50, 50));
        assert!(s.state.seats.seat0.active_pointer_confine.is_none());
        assert_eq!(warp(&mut s, (20.0, 20.0), ENTER_SERIAL), Ok(()));
        assert_eq!(s.state.seats.seat0.active_pointer_confine, Some(c));
    }

    #[test]
    fn naming_the_root_while_focus_is_on_a_subsurface_is_accepted() {
        let (mut state, mut client, dispatcher, surface, pointer) = base();
        let child = add_child(&mut state, &mut client, surface);
        let mut s = focus_at(state, client, dispatcher, surface, pointer, (10.0, 10.0));
        assert_eq!(s.focus.target.surface, child);
        let root_rect = super::surface_pick_rect(&s.state, s.surface, 0).unwrap();
        let child_rect = s.focus.rect;

        // a) The point is under the child: focus stays on the child.
        let root = s.surface;
        assert_eq!(warp_to(&mut s, root, (20.0, 20.0), ENTER_SERIAL), Ok(()));
        assert_eq!(
            warp_events(&s.dispatcher),
            vec![(
                (root_rect.x + 20 - child_rect.x) as f32,
                (root_rect.y + 20 - child_rect.y) as f32
            )]
        );
        assert_eq!(count(&s.dispatcher, |e| matches!(e, SeatClientEvent::PointerEnter { .. })), 0);
        assert_eq!(count(&s.dispatcher, |e| matches!(e, SeatClientEvent::PointerLeave { .. })), 0);

        // b) The point is outside the child: focus moves to the root.
        assert_eq!(warp_to(&mut s, root, (60.0, 60.0), ENTER_SERIAL), Ok(()));
        assert_eq!(s.state.seats.seat0.pointer_focus.unwrap().target.surface, s.surface);
        assert_eq!(count(&s.dispatcher, |e| matches!(e, SeatClientEvent::PointerLeave { .. })), 1);
        assert_eq!(count(&s.dispatcher, |e| matches!(e, SeatClientEvent::PointerEnter { .. })), 1);
        assert_eq!(enter_events(&s.dispatcher), vec![(60.0, 60.0)]);
        assert_eq!(warp_events(&s.dispatcher).len(), 1);
        assert_eq!(count(&s.dispatcher, |e| matches!(e, SeatClientEvent::PointerMotion { .. })), 0);
        assert!(!s
            .state
            .seats
            .seat0
            .pointer_enter_serial_matches(ClientId::from_raw(CLIENT), ENTER_SERIAL));
    }

    #[test]
    fn a_confinement_on_another_surface_of_the_tree_refuses() {
        let (mut state, mut client, dispatcher, surface, pointer) = base();
        let _child = add_child(&mut state, &mut client, surface);
        let mut s = focus_at(state, client, dispatcher, surface, pointer, (60.0, 60.0));
        assert_eq!(s.focus.target.surface, s.surface);
        let root = s.surface;
        confine(&mut s, root, rect_region(0, 0, 100, 80));
        assert!(s.state.seats.seat0.active_pointer_confine.is_some());
        assert_eq!(warp(&mut s, (20.0, 20.0), ENTER_SERIAL), Err(WarpRefusal::OutsideConfinement));
    }

    #[test]
    fn with_an_output_the_destination_is_rounded_and_repainted() {
        let (mut state, client, dispatcher, surface, pointer) = base();
        let output = add_output(&mut state, surface);
        let mut s = focus_at(state, client, dispatcher, surface, pointer, (10.0, 10.0));
        let rect = s.focus.rect;
        let _ = s
            .dispatcher
            .test_take_queued_actions::<OutputSchedulerAction>();

        // a) 99.5 rounds onto the right edge (outside).
        assert_eq!(
            warp(&mut s, (rect.width as f64 - 0.5, 10.0), ENTER_SERIAL),
            Err(WarpRefusal::OutsideSurface)
        );

        // b) (30.4, 40.6) rounds to (30, 41).
        assert_eq!(warp(&mut s, (30.4, 40.6), ENTER_SERIAL), Ok(()));
        assert_eq!(s.state.seats.seat0.pointer_pos, global(rect, (30.0, 41.0)));
        assert_eq!(warp_events(&s.dispatcher), vec![(30.0, 41.0)]);
        assert!(damage_requested(&s.dispatcher, output));
    }

    /// A mapped root of another client, at (`x`, `y`) with size `w` x `h`.
    fn other_client_root(
        state: &mut State,
        other: &mut crate::clients::Client,
        wl_id: u32,
        object: usize,
        (x, y, w, h): (i32, i32, i32, i32),
    ) -> Resolved<WlSurfaceId> {
        let (surface, _) = other
            .insert_object(state, WlSurface::new(WlSurfaceId::from(wl_id), other.client_id(), 6));
        surface
            .try_ref_mut(state)
            .unwrap()
            .test_map(ObjectId::from(object), x, y, w, h);
        state.register_root_surface(surface);
        crate::test_support::mark_test_xwayland_shown(state, surface);
        surface
    }

    #[test]
    fn an_interactive_grab_refuses_the_warp() {
        let mut s = prepare((10.0, 10.0));
        let window = crate::test_support::insert_window(&mut s.state, s.surface);
        s.state.seats.seat0.pointer_interactive_grab = Some(crate::input::ActiveGrabState::Move {
            window,
            root_surface: s.surface,
            initial_pointer_pos: (0.0, 0.0),
            initial_geometry: crate::root_geometry::WindowTargetGeometry {
                root_pos: (0, 0),
                resize_size: (10, 10),
                target_rect: RectI { x: 0, y: 0, width: 10, height: 10 },
                binding_rect: RectI { x: 0, y: 0, width: 10, height: 10 },
            },
        });
        assert_eq!(warp(&mut s, (30.0, 30.0), ENTER_SERIAL), Err(WarpRefusal::CompositorGrab));
        assert_eq!(s.state.seats.seat0.pointer_pos, (10.0, 10.0));
    }

    #[test]
    fn a_surface_of_another_client_is_refused() {
        let mut s = prepare((10.0, 10.0));
        let (mut other, _other_dispatcher) = test_client_and_dispatcher(9);
        let foreign = other_client_root(&mut s.state, &mut other, 30, 44, (200, 0, 50, 50));
        assert_eq!(
            warp_to(&mut s, foreign, (5.0, 5.0), ENTER_SERIAL),
            Err(WarpRefusal::NotPointerFocus)
        );
        assert_eq!(s.state.seats.seat0.pointer_pos, (10.0, 10.0));
    }

    #[test]
    fn another_clients_root_above_the_destination_is_refused() {
        let (mut state, client, dispatcher, surface, pointer) = base();
        let output = add_output(&mut state, surface);
        let (mut other, _other_dispatcher) = test_client_and_dispatcher(9);
        let upper = other_client_root(&mut state, &mut other, 30, 44, (0, 0, 50, 50));
        let workspace_id = state.active_workspace_for_output(output).unwrap();
        let _ = state.assign_root_surface_to_workspace(upper, workspace_id);
        crate::test_support::insert_window(&mut state, upper);
        let base_window = state.window_for_root(surface).unwrap();
        let upper_window = state.window_for_root(upper).unwrap();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack = vec![base_window, upper_window];
        state.managed_window_mut(upper).unwrap().mapped = true;

        // The focus point (70, 70) is outside the other root (0..50).
        let mut s = focus_at(state, client, dispatcher, surface, pointer, (70.0, 70.0));
        assert_eq!(s.focus.target.surface, s.surface);
        // (30, 30) lies inside the other client's root, which is on top.
        assert_eq!(warp(&mut s, (30.0, 30.0), ENTER_SERIAL), Err(WarpRefusal::NotTopmostAtPoint));
        assert_eq!(s.state.seats.seat0.pointer_pos, (70.0, 70.0));
    }

    #[test]
    fn naming_a_popup_of_the_focused_toplevel_is_accepted() {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(CLIENT);
        let cid = ClientId::from_raw(CLIENT);
        let (surface, _) =
            client.insert_object(&mut state, WlSurface::new(WlSurfaceId::from(4), cid, 6));
        surface
            .try_ref_mut(&mut state)
            .unwrap()
            .test_map(ObjectId::from(41usize), 0, 0, 100, 80);
        state.register_root_surface(surface);
        let (pointer, _) =
            client.insert_object(&mut state, WlPointer::new(WlPointerId::from(5), 9));
        let wm_base = Resolved::new(cid, XdgWmBaseId::from(1), ObjectId::from(1usize));

        let (root_xdg, _root_toplevel) =
            crate::test_support::attach_test_xdg_toplevel(&mut state, surface);

        let popup_wl_object = state.insert_object(WlSurface::new(WlSurfaceId::from(63), cid, 6));
        let popup_wl = Resolved::new(cid, WlSurfaceId::from(63), popup_wl_object);
        {
            let mut tmp_dispatcher = Dispatcher::default();
            let mut client_dispatcher = client.test_dispatcher(&mut tmp_dispatcher);
            popup_wl
                .try_ref_mut(&mut state)
                .unwrap()
                .set_role(
                    crate::wayland_objects::wl_surface::Role::XdgSurface,
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        popup_wl
            .try_ref_mut(&mut state)
            .unwrap()
            .test_map(ObjectId::from(402usize), 0, 0, 40, 30);
        let popup_xdg_object =
            state.insert_object(XdgSurface::new(XdgSurfaceId::from(41), wm_base, popup_wl, 7));
        let popup_xdg = Resolved::new(cid, XdgSurfaceId::from(41), popup_xdg_object);
        popup_wl
            .try_ref_mut(&mut state)
            .unwrap()
            .set_xdg_surface_impl(popup_xdg);

        let popup_object = state.insert_object(XdgPopup::new(
            XdgPopupId::from(65),
            popup_xdg,
            Some(root_xdg),
            crate::wayland_objects::xdg_positioner::PositionerState::default(),
            7,
        ));
        let popup = Resolved::new(cid, XdgPopupId::from(65), popup_object);
        state
            .objects
            .get_mut(popup_object)
            .downcast_mut::<crate::wayland_objects::xdg_popup::XdgPopup>()
            .unwrap()
            .apply_acked_configure(RectI { x: 20, y: 20, width: 40, height: 30 });
        {
            let popup_surface = state
                .objects
                .get_mut(popup_xdg_object)
                .downcast_mut::<crate::wayland_objects::xdg_surface::XdgSurface>()
                .unwrap();
            popup_surface.test_set_current_window_geometry(Some(RectI {
                x: 0,
                y: 0,
                width: 40,
                height: 30,
            }));
            popup_surface.test_set_popup_role(popup);
        }
        state
            .objects
            .get_mut(root_xdg.object_id())
            .downcast_mut::<crate::wayland_objects::xdg_surface::XdgSurface>()
            .unwrap()
            .add_popup_child(popup);

        // Focus stays on the toplevel: (10, 10) is outside the popup.
        let mut s = focus_at(state, client, dispatcher, surface, pointer, (10.0, 10.0));
        assert_eq!(s.focus.target.surface, surface);

        let rect = super::surface_pick_rect(&s.state, popup_wl, 0).expect("the popup is mapped");
        let point = (rect.x as f64 + 5.0, rect.y as f64 + 5.0);
        let hit =
            crate::input::pick::surface_focus_pick_at(&s.state, crate::seats::SeatId::SEAT0, point)
                .expect("the popup is under the point");
        assert_eq!(hit.target.surface, popup_wl);
        assert_eq!(hit.rect, rect);

        assert_eq!(warp_to(&mut s, popup_wl, (5.0, 5.0), ENTER_SERIAL), Ok(()));
    }
}
