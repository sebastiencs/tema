//! `InputCapture` outer-edge barrier validation, crossing detection, and input forwarding.

use std::collections::BTreeMap;

use xkbcommon::xkb;

use crate::{
    clients::ClientAction,
    runner::Dispatcher,
    seat::{InputTime, PointerScrollFrame},
    seats::SeatId,
    state::{OutputLayout, State},
    xkb::KeyboardModifiers,
};

use super::{
    client::{EisClientAction, EisClientId},
    control::{EisControlConnAction, EisControlConnId, EisControlReply},
    BarrierSpec, EisSessionMode,
};

/// Result returned when pointer motion crosses an active `InputCapture` barrier.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BarrierHit {
    pub clamp_pos: (f64, f64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EdgeSide {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ValidatedBarrier {
    spec: BarrierSpec,
    edge: EdgeSide,
}

#[derive(Debug)]
struct BarrierSession {
    control_conn: EisControlConnId,
    eis_client: EisClientId,
    seat: SeatId,
    mode: EisSessionMode,
    barriers: Vec<ValidatedBarrier>,
    enabled: bool,
}

#[derive(Clone, Copy, Debug)]
struct ActiveCapture {
    session_id: u64,
    control_conn: EisControlConnId,
    eis_client: EisClientId,
    seat: SeatId,
    activation_id: u32,
}

/// Compositor-wide `InputCapture` barrier registry and active capture tracking.
#[derive(Default, Debug)]
pub struct EisBarrierState {
    sessions: BTreeMap<u64, BarrierSession>,
    active_by_seat: BTreeMap<SeatId, ActiveCapture>,
    next_activation_id: u32,
    next_sequence: u32,
}

impl EisBarrierState {
    fn next_activation(&mut self) -> u32 {
        self.next_activation_id = self.next_activation_id.wrapping_add(1).max(1);
        self.next_activation_id
    }

    fn next_emulating_sequence(&mut self) -> u32 {
        self.next_sequence = self.next_sequence.wrapping_add(1).max(1);
        self.next_sequence
    }
}

pub(crate) fn register_session(
    state: &mut State,
    session_id: u64,
    control_conn: EisControlConnId,
    eis_client: EisClientId,
    seat: SeatId,
    mode: EisSessionMode,
) {
    state.eis_barriers.sessions.insert(
        session_id,
        BarrierSession {
            control_conn,
            eis_client,
            seat,
            mode,
            barriers: Vec::new(),
            enabled: false,
        },
    );
}

pub(crate) fn unregister_session(state: &mut State, session_id: u64, dispatcher: &mut Dispatcher) {
    release_capture(state, session_id, None, dispatcher);
    state.eis_barriers.sessions.remove(&session_id);
}

pub(crate) fn is_receiver_session(state: &State, session_id: u64) -> bool {
    state
        .eis_barriers
        .sessions
        .get(&session_id)
        .is_some_and(|session| session.mode == EisSessionMode::Receiver)
}

pub(crate) fn set_barriers(
    state: &mut State,
    session_id: u64,
    barriers: &[BarrierSpec],
) -> Result<Vec<u32>, String> {
    let is_receiver = state
        .eis_barriers
        .sessions
        .get(&session_id)
        .ok_or_else(|| format!("unknown EIS session {session_id}"))?
        .mode
        == EisSessionMode::Receiver;
    if !is_receiver {
        return Err(format!("EIS session {session_id} is not a receiver"));
    }

    let layout = state.output_layout();
    let mut validated = Vec::with_capacity(barriers.len());
    let mut failed_barriers = Vec::new();
    for &spec in barriers {
        if let Some(edge) = classify_outer_edge(&layout, spec) {
            validated.push(ValidatedBarrier { spec, edge });
        } else {
            failed_barriers.push(spec.id);
        }
    }

    if let Some(session) = state.eis_barriers.sessions.get_mut(&session_id) {
        session.barriers = validated;
    }
    Ok(failed_barriers)
}

pub(crate) fn enable_capture(state: &mut State, session_id: u64) -> Result<(), String> {
    let session = state
        .eis_barriers
        .sessions
        .get_mut(&session_id)
        .ok_or_else(|| format!("unknown EIS session {session_id}"))?;
    if session.mode != EisSessionMode::Receiver {
        return Err(format!("EIS session {session_id} is not a receiver"));
    }
    session.enabled = true;
    Ok(())
}

pub(crate) fn disable_capture(
    state: &mut State,
    session_id: u64,
    dispatcher: &mut Dispatcher,
) -> Result<(), String> {
    {
        let session = state
            .eis_barriers
            .sessions
            .get_mut(&session_id)
            .ok_or_else(|| format!("unknown EIS session {session_id}"))?;
        if session.mode != EisSessionMode::Receiver {
            return Err(format!("EIS session {session_id} is not a receiver"));
        }
        session.enabled = false;
    }
    release_capture(state, session_id, None, dispatcher);
    Ok(())
}

/// Checks if pointer motion `(old_pos -> raw_new_pos)` crosses an enabled outer-edge barrier.
pub(crate) fn check_barrier_crossing(
    state: &mut State,
    seat: SeatId,
    old_pos: (f64, f64),
    raw_new_pos: (f64, f64),
    dispatcher: &mut Dispatcher,
) -> Option<BarrierHit> {
    if state.session_lock.input_gated()
        || !state.session_active
        || !state.seats.contains(seat)
        || state.eis_barriers.active_by_seat.contains_key(&seat)
        || crate::input::pointer_lock::compositor_blocks_pointer_capture(state, seat)
        || state.seats[seat].active_pointer_lock.is_some()
        || state.seats[seat].active_pointer_confine.is_some()
    {
        return None;
    }

    let has_enabled = state.eis_barriers.sessions.values().any(|session| {
        session.mode == EisSessionMode::Receiver
            && session.seat == seat
            && session.enabled
            && !session.barriers.is_empty()
    });
    if !has_enabled {
        return None;
    }

    let layout = state.output_layout();
    let mut matched = None;
    'outer: for (&session_id, session) in &state.eis_barriers.sessions {
        if session.mode != EisSessionMode::Receiver || session.seat != seat || !session.enabled {
            continue;
        }
        for barrier in &session.barriers {
            if let Some(edge) = classify_outer_edge(&layout, barrier.spec) {
                if let Some(clamp_pos) =
                    barrier_crossing_point(barrier.spec, edge, old_pos, raw_new_pos)
                {
                    matched = Some((
                        session_id,
                        session.control_conn,
                        session.eis_client,
                        barrier.spec.id,
                        clamp_pos,
                    ));
                    break 'outer;
                }
            }
        }
    }

    let (session_id, control_conn, eis_client, barrier_id, clamp_pos) = matched?;
    let activation_id = state.eis_barriers.next_activation();
    let sequence = state.eis_barriers.next_emulating_sequence();
    state
        .eis_barriers
        .active_by_seat
        .insert(seat, ActiveCapture { session_id, control_conn, eis_client, seat, activation_id });

    state.seats[seat].set_pointer_position(clamp_pos);
    crate::seat::clear_pointer_focus(state, dispatcher, seat);
    let previous_cursor_owner = state.seats[seat].cursor_owner_client_id();
    let cursor_changed = state.seats[seat].clear_cursor();
    if cursor_changed {
        if let Some(prev_owner) = previous_cursor_owner {
            dispatcher.dispatch_to(prev_owner, ClientAction::RefreshSurfaceOutputs);
        }
        if seat == SeatId::SEAT0 {
            crate::drm::request_cursor_outputs_for_points(state, [old_pos, clamp_pos], dispatcher);
        } else {
            crate::drm::request_outputs_for_points(state, [old_pos, clamp_pos], dispatcher);
        }
    }

    dispatcher.dispatch_to(eis_client, EisClientAction::StartEmulating { sequence });
    dispatcher.dispatch_to(
        control_conn,
        EisControlConnAction::SendReply(EisControlReply::CaptureActivated {
            session_id,
            barrier_id,
            activation_id,
            cursor_pos: clamp_pos,
        }),
    );

    Some(BarrierHit { clamp_pos })
}

pub(crate) fn is_capturing(state: &State, seat: SeatId) -> bool {
    state.eis_barriers.active_by_seat.contains_key(&seat)
}

pub(crate) fn active_session_for_seat(state: &State, seat: SeatId) -> Option<u64> {
    state
        .eis_barriers
        .active_by_seat
        .get(&seat)
        .map(|active| active.session_id)
}

pub(crate) fn is_escape_combo(state: &State, seat: SeatId, key: u32) -> bool {
    let Some(seat_state) = state.seats.get(seat) else {
        return false;
    };
    if seat_state.keyboard.key_get_one_sym(key).raw() != xkb::keysyms::KEY_Escape {
        return false;
    }
    let keymap = state.xkb.keymap();
    let Some(ctrl_bit) = mod_bit(keymap, xkb::MOD_NAME_CTRL) else {
        return false;
    };
    let Some(alt_bit) = mod_bit(keymap, xkb::MOD_NAME_ALT) else {
        return false;
    };
    let Some(shift_bit) = mod_bit(keymap, xkb::MOD_NAME_SHIFT) else {
        return false;
    };
    let required = ctrl_bit | alt_bit | shift_bit;
    let logo_bit = mod_bit(keymap, xkb::MOD_NAME_LOGO).unwrap_or(0);
    let effective = seat_state.keyboard.effective_modifiers();
    (effective & required) == required && (effective & logo_bit) == 0
}

fn mod_bit(keymap: &xkb::Keymap, name: &str) -> Option<u32> {
    let idx = keymap.mod_get_index(name);
    if idx == xkb::MOD_INVALID || idx >= u32::BITS {
        None
    } else {
        Some(1u32 << idx)
    }
}

pub(crate) fn forward_pointer_motion(
    state: &mut State,
    seat: SeatId,
    dx: f64,
    dy: f64,
    dispatcher: &mut Dispatcher,
) {
    let Some(active) = state.eis_barriers.active_by_seat.get(&seat) else {
        return;
    };
    dispatcher.dispatch_to(
        active.eis_client,
        EisClientAction::ForwardMotion { dx, dy, time_usec: InputTime::now().usec() },
    );
}

pub(crate) fn forward_pointer_button(
    state: &mut State,
    seat: SeatId,
    button: u32,
    pressed: bool,
    dispatcher: &mut Dispatcher,
) {
    let Some(active) = state.eis_barriers.active_by_seat.get(&seat) else {
        return;
    };
    dispatcher.dispatch_to(
        active.eis_client,
        EisClientAction::ForwardButton { button, pressed, time_usec: InputTime::now().usec() },
    );
}

pub(crate) fn forward_pointer_scroll(
    state: &mut State,
    seat: SeatId,
    frame: &PointerScrollFrame,
    dispatcher: &mut Dispatcher,
) {
    let Some(active) = state.eis_barriers.active_by_seat.get(&seat) else {
        return;
    };
    dispatcher.dispatch_to(active.eis_client, EisClientAction::ForwardScroll { frame: *frame });
}

pub(crate) fn forward_keyboard_key(
    state: &mut State,
    seat: SeatId,
    key: u32,
    pressed: bool,
    mods: Option<KeyboardModifiers>,
    dispatcher: &mut Dispatcher,
) {
    let Some(active) = state.eis_barriers.active_by_seat.get(&seat) else {
        return;
    };
    dispatcher.dispatch_to(
        active.eis_client,
        EisClientAction::ForwardKey { key, pressed, mods, time_usec: InputTime::now().usec() },
    );
}

pub(crate) fn release_capture(
    state: &mut State,
    session_id: u64,
    cursor_pos: Option<(f64, f64)>,
    dispatcher: &mut Dispatcher,
) {
    let Some(seat) = state
        .eis_barriers
        .active_by_seat
        .iter()
        .find_map(|(&seat, active)| (active.session_id == session_id).then_some(seat))
    else {
        return;
    };
    let Some(active) = state.eis_barriers.active_by_seat.remove(&seat) else {
        return;
    };

    dispatcher.dispatch_to(active.eis_client, EisClientAction::StopEmulating);
    dispatcher.dispatch_to(
        active.control_conn,
        EisControlConnAction::SendReply(EisControlReply::CaptureDeactivated {
            session_id: active.session_id,
            activation_id: active.activation_id,
        }),
    );

    if state.seats.contains(active.seat) {
        let old_pos = state.seats[active.seat].pointer_position();
        if let Some((x, y)) = cursor_pos {
            if x.is_finite() && y.is_finite() {
                state.seats[active.seat].set_pointer_position((x, y));
            }
        }
        crate::seat::clamp_pointer_to_outputs(state, active.seat);
        let new_pos = state.seats[active.seat].pointer_position();
        if !state.seats[active.seat].cursor_is_visible() {
            state.seats[active.seat].set_default_cursor();
        }
        crate::seat::refresh_pointer_focus_at(
            state,
            dispatcher,
            active.seat,
            InputTime::now(),
            false,
        );
        crate::seat::after_pointer_warp(state, dispatcher, active.seat, old_pos);
        // `after_pointer_warp` skips repainting when cursor is still hidden (e.g. test without theme).
        if active.seat == SeatId::SEAT0 {
            crate::drm::request_cursor_outputs_for_points(state, [old_pos, new_pos], dispatcher);
        } else {
            crate::drm::request_outputs_for_points(state, [old_pos, new_pos], dispatcher);
        }
    }
}

pub(crate) fn release_all_for_lock(state: &mut State, dispatcher: &mut Dispatcher) {
    let session_ids: Vec<u64> = state
        .eis_barriers
        .active_by_seat
        .values()
        .map(|active| active.session_id)
        .collect();
    for session_id in session_ids {
        release_capture(state, session_id, None, dispatcher);
    }
}

fn intervals_cover(intervals: &mut [(i32, i32)], lo: i32, hi: i32) -> bool {
    if lo >= hi || intervals.is_empty() {
        return false;
    }
    intervals.sort_unstable_by_key(|&(start, end)| (start, end));
    let mut covered_until = lo;
    for &(start, end) in intervals.iter() {
        if start > covered_until {
            return false;
        }
        covered_until = covered_until.max(end);
        if covered_until >= hi {
            return true;
        }
    }
    covered_until >= hi
}

fn classify_outer_edge(layout: &OutputLayout, spec: BarrierSpec) -> Option<EdgeSide> {
    let entries = layout.entries();
    if entries.is_empty() {
        return None;
    }
    if spec.x1 == spec.x2 && spec.y1 != spec.y2 {
        let x = spec.x1;
        let y_lo = spec.y1.min(spec.y2);
        let y_hi = spec.y1.max(spec.y2);

        let mut left_spans = Vec::new();
        let mut right_spans = Vec::new();
        let mut blocks_left_side = false;
        let mut blocks_right_side = false;
        for entry in entries {
            let b = entry.bounds;
            if b.y < y_hi && b.y2() > y_lo {
                if b.x == x {
                    left_spans.push((b.y, b.y2()));
                }
                if b.x2() == x {
                    right_spans.push((b.y, b.y2()));
                }
                if b.x < x && b.x2() >= x {
                    blocks_left_side = true;
                }
                if b.x <= x && b.x2() > x {
                    blocks_right_side = true;
                }
            }
        }
        if !blocks_left_side && intervals_cover(&mut left_spans, y_lo, y_hi) {
            return Some(EdgeSide::Left);
        }
        if !blocks_right_side && intervals_cover(&mut right_spans, y_lo, y_hi) {
            return Some(EdgeSide::Right);
        }
        None
    } else if spec.y1 == spec.y2 && spec.x1 != spec.x2 {
        let y = spec.y1;
        let x_lo = spec.x1.min(spec.x2);
        let x_hi = spec.x1.max(spec.x2);

        let mut top_spans = Vec::new();
        let mut bottom_spans = Vec::new();
        let mut blocks_top_side = false;
        let mut blocks_bottom_side = false;
        for entry in entries {
            let b = entry.bounds;
            if b.x < x_hi && b.x2() > x_lo {
                if b.y == y {
                    top_spans.push((b.x, b.x2()));
                }
                if b.y2() == y {
                    bottom_spans.push((b.x, b.x2()));
                }
                if b.y < y && b.y2() >= y {
                    blocks_top_side = true;
                }
                if b.y <= y && b.y2() > y {
                    blocks_bottom_side = true;
                }
            }
        }
        if !blocks_top_side && intervals_cover(&mut top_spans, x_lo, x_hi) {
            return Some(EdgeSide::Top);
        }
        if !blocks_bottom_side && intervals_cover(&mut bottom_spans, x_lo, x_hi) {
            return Some(EdgeSide::Bottom);
        }
        None
    } else {
        None
    }
}

fn barrier_crossing_point(
    spec: BarrierSpec,
    edge: EdgeSide,
    old_pos: (f64, f64),
    raw_new_pos: (f64, f64),
) -> Option<(f64, f64)> {
    let (ox, oy) = old_pos;
    let (nx, ny) = raw_new_pos;
    match edge {
        EdgeSide::Left => {
            let edge_x = f64::from(spec.x1);
            let dx = nx - ox;
            if dx >= 0.0 || ox < edge_x || nx >= edge_x {
                return None;
            }
            let t = ((edge_x - ox) / dx).clamp(0.0, 1.0);
            let cross_y = oy + t * (ny - oy);
            let y_lo = spec.y1.min(spec.y2);
            let y_hi = spec.y1.max(spec.y2);
            if cross_y < f64::from(y_lo) || cross_y > f64::from(y_hi) {
                return None;
            }
            let clamped_y = cross_y.clamp(f64::from(y_lo), f64::from((y_hi - 1).max(y_lo)));
            Some((edge_x, clamped_y))
        }
        EdgeSide::Right => {
            let edge_x = spec.x1;
            let edge_f = f64::from(edge_x);
            let max_pixel_x = f64::from(edge_x - 1);
            let dx = nx - ox;
            if dx <= 0.0 || ox > edge_f || (nx < edge_f && ox < max_pixel_x) {
                return None;
            }
            let t = ((edge_f - ox) / dx).clamp(0.0, 1.0);
            let cross_y = oy + t * (ny - oy);
            let y_lo = spec.y1.min(spec.y2);
            let y_hi = spec.y1.max(spec.y2);
            if cross_y < f64::from(y_lo) || cross_y > f64::from(y_hi) {
                return None;
            }
            let clamped_y = cross_y.clamp(f64::from(y_lo), f64::from((y_hi - 1).max(y_lo)));
            Some((max_pixel_x, clamped_y))
        }
        EdgeSide::Top => {
            let edge_y = f64::from(spec.y1);
            let dy = ny - oy;
            if dy >= 0.0 || oy < edge_y || ny >= edge_y {
                return None;
            }
            let t = ((edge_y - oy) / dy).clamp(0.0, 1.0);
            let cross_x = ox + t * (nx - ox);
            let x_lo = spec.x1.min(spec.x2);
            let x_hi = spec.x1.max(spec.x2);
            if cross_x < f64::from(x_lo) || cross_x > f64::from(x_hi) {
                return None;
            }
            let clamped_x = cross_x.clamp(f64::from(x_lo), f64::from((x_hi - 1).max(x_lo)));
            Some((clamped_x, edge_y))
        }
        EdgeSide::Bottom => {
            let edge_y = spec.y1;
            let edge_f = f64::from(edge_y);
            let max_pixel_y = f64::from(edge_y - 1);
            let dy = ny - oy;
            if dy <= 0.0 || oy > edge_f || (ny < edge_f && oy < max_pixel_y) {
                return None;
            }
            let t = ((edge_f - oy) / dy).clamp(0.0, 1.0);
            let cross_x = ox + t * (nx - ox);
            let x_lo = spec.x1.min(spec.x2);
            let x_hi = spec.x1.max(spec.x2);
            if cross_x < f64::from(x_lo) || cross_x > f64::from(x_hi) {
                return None;
            }
            let clamped_x = cross_x.clamp(f64::from(x_lo), f64::from((x_hi - 1).max(x_lo)));
            Some((clamped_x, max_pixel_y))
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{ClientId, Resolved},
            cursor::CursorImage,
            input::ActiveGrabState,
            protocol_generated::{WlSurfaceId, ZwpConfinedPointerV1Id, ZwpLockedPointerV1Id},
            region::RectI,
            root_geometry::WindowTargetGeometry,
            seat,
            session_lock::SessionLockPhase,
            state::ObjectId,
            test_support::{state_for_tests, test_output_drm1_crtc},
        },
    };

    const SESSION_ID: u64 = 42;

    fn setup_receiver_session(state: &mut State) -> (EisControlConnId, EisClientId) {
        let control_conn = EisControlConnId::from(10);
        let eis_client = EisClientId::from(SESSION_ID);
        register_session(
            state,
            SESSION_ID,
            control_conn,
            eis_client,
            SeatId::SEAT0,
            EisSessionMode::Receiver,
        );
        (control_conn, eis_client)
    }

    fn install_dummy_cursor(state: &mut State, seat: SeatId) {
        let image = CursorImage::new("default".to_string(), 4, 4, 0, 0, 0, vec![0xff; 4 * 4 * 4]);
        state.seats[seat].test_cache_cursor_icon("default", image);
        if !state.seats[seat].cursor_is_visible() {
            assert!(state.seats[seat].set_default_cursor());
        }
        assert!(state.seats[seat].cursor_is_visible());
    }

    #[test]
    fn barrier_crossing_triggers_on_outer_edge_hides_cursor_and_ignores_interior_motion() {
        let mut state = state_for_tests();
        state.insert_output(test_output_drm1_crtc(1, 0, 0, 1920, 1080));
        state.insert_output(test_output_drm1_crtc(2, 1920, 0, 1920, 1080));
        let mut dispatcher = Dispatcher::default();

        let (control_conn, eis_client) = setup_receiver_session(&mut state);
        install_dummy_cursor(&mut state, SeatId::SEAT0);

        // Interior shared edge between output 1 and output 2 must be reported as failed.
        let interior_failed = set_barriers(
            &mut state,
            SESSION_ID,
            &[BarrierSpec { id: 99, x1: 1920, y1: 0, x2: 1920, y2: 1080 }],
        )
        .unwrap();
        assert_eq!(interior_failed, vec![99]);

        // Register outer left and right edges and enable capture.
        let failed = set_barriers(
            &mut state,
            SESSION_ID,
            &[
                BarrierSpec { id: 1, x1: 0, y1: 0, x2: 0, y2: 1080 },
                BarrierSpec { id: 2, x1: 3840, y1: 0, x2: 3840, y2: 1080 },
            ],
        )
        .unwrap();
        assert!(failed.is_empty());
        enable_capture(&mut state, SESSION_ID).unwrap();

        // Motion within the interior and across the shared boundary x=1920 must NOT trigger capture.
        state.seats[SeatId::SEAT0].pointer_pos = (1910.0, 500.0);
        seat::handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            20.0,
            0.0,
            20.0,
            0.0,
            1,
            1000,
        );
        assert!(!is_capturing(&state, SeatId::SEAT0));
        assert_eq!(state.seats[SeatId::SEAT0].pointer_position(), (1930.0, 500.0));
        assert!(state.seats[SeatId::SEAT0].cursor_is_visible());

        // Move across the outer left edge (x=0).
        state.seats[SeatId::SEAT0].pointer_pos = (10.0, 500.0);
        seat::handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            -25.0,
            0.0,
            -25.0,
            0.0,
            2,
            2000,
        );
        assert!(is_capturing(&state, SeatId::SEAT0));
        assert_eq!(state.seats[SeatId::SEAT0].pointer_position(), (0.0, 500.0));
        assert!(!state.seats[SeatId::SEAT0].cursor_is_visible());
        assert!(state.seats[SeatId::SEAT0].pointer_focus.is_none());

        assert!(dispatcher.test_has_queued_action_for::<EisClientAction, _>(
            eis_client,
            |action| matches!(action, EisClientAction::StartEmulating { .. })
        ));
        assert!(dispatcher.test_has_queued_action_for::<EisControlConnAction, _>(
            control_conn,
            |action| matches!(
                action,
                EisControlConnAction::SendReply(EisControlReply::CaptureActivated {
                    session_id: SESSION_ID,
                    barrier_id: 1,
                    cursor_pos: (x, y),
                    ..
                }) if (*x - 0.0).abs() < 1e-6 && (*y - 500.0).abs() < 1e-6
            )
        ));

        // Subsequent motion while capturing forwards raw deltas to EIS and keeps local pointer clamped.
        seat::handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            15.0,
            -4.0,
            15.0,
            -4.0,
            3,
            3000,
        );
        assert_eq!(state.seats[SeatId::SEAT0].pointer_position(), (0.0, 500.0));
        assert!(dispatcher.test_has_queued_action_for::<EisClientAction, _>(
            eis_client,
            |action| matches!(
                action,
                EisClientAction::ForwardMotion { dx, dy, .. } if *dx == 15.0 && *dy == -4.0
            )
        ));
    }

    #[test]
    fn barrier_crossing_blocked_while_locked_or_pointer_locked() {
        let mut state = state_for_tests();
        state.insert_output(test_output_drm1_crtc(1, 0, 0, 1920, 1080));
        let mut dispatcher = Dispatcher::default();

        setup_receiver_session(&mut state);
        set_barriers(
            &mut state,
            SESSION_ID,
            &[BarrierSpec { id: 1, x1: 0, y1: 0, x2: 0, y2: 1080 }],
        )
        .unwrap();
        enable_capture(&mut state, SESSION_ID).unwrap();

        // 1. Blocked while session_lock is locked.
        state
            .session_lock
            .set_phase_for_tests(SessionLockPhase::Locked);
        assert!(check_barrier_crossing(
            &mut state,
            SeatId::SEAT0,
            (5.0, 400.0),
            (-5.0, 400.0),
            &mut dispatcher,
        )
        .is_none());
        state
            .session_lock
            .set_phase_for_tests(SessionLockPhase::Unlocked);

        // 2. Blocked while pointer lock is active.
        state.seats[SeatId::SEAT0].active_pointer_lock = Some(Resolved::new(
            ClientId::from_raw(1),
            ZwpLockedPointerV1Id::from(1),
            ObjectId::from(100usize),
        ));
        assert!(check_barrier_crossing(
            &mut state,
            SeatId::SEAT0,
            (5.0, 400.0),
            (-5.0, 400.0),
            &mut dispatcher,
        )
        .is_none());
        state.seats[SeatId::SEAT0].active_pointer_lock = None;

        // 3. Blocked while pointer confine is active.
        state.seats[SeatId::SEAT0].active_pointer_confine = Some(Resolved::new(
            ClientId::from_raw(1),
            ZwpConfinedPointerV1Id::from(1),
            ObjectId::from(101usize),
        ));
        assert!(check_barrier_crossing(
            &mut state,
            SeatId::SEAT0,
            (5.0, 400.0),
            (-5.0, 400.0),
            &mut dispatcher,
        )
        .is_none());
        state.seats[SeatId::SEAT0].active_pointer_confine = None;

        // 4. Blocked while compositor interactive grab is active.
        state.seats[SeatId::SEAT0].pointer_interactive_grab = Some(ActiveGrabState::Move {
            window: crate::window::WindowId::for_tests(1),
            root_surface: Resolved::new(
                ClientId::from_raw(1),
                WlSurfaceId::from(1),
                ObjectId::from(102usize),
            ),
            initial_pointer_pos: (5.0, 400.0),
            initial_geometry: WindowTargetGeometry {
                root_pos: (0, 0),
                resize_size: (10, 10),
                target_rect: RectI { x: 0, y: 0, width: 10, height: 10 },
                binding_rect: RectI { x: 0, y: 0, width: 10, height: 10 },
            },
        });
        assert!(check_barrier_crossing(
            &mut state,
            SeatId::SEAT0,
            (5.0, 400.0),
            (-5.0, 400.0),
            &mut dispatcher,
        )
        .is_none());
        state.seats[SeatId::SEAT0].pointer_interactive_grab = None;

        // Once unlocked and unblocked, crossing succeeds.
        assert!(check_barrier_crossing(
            &mut state,
            SeatId::SEAT0,
            (5.0, 400.0),
            (-5.0, 400.0),
            &mut dispatcher,
        )
        .is_some());
        assert!(is_capturing(&state, SeatId::SEAT0));
    }

    #[test]
    fn release_all_for_lock_deactivates_active_capture() {
        let mut state = state_for_tests();
        state.insert_output(test_output_drm1_crtc(1, 0, 0, 1920, 1080));
        let mut dispatcher = Dispatcher::default();

        let (control_conn, eis_client) = setup_receiver_session(&mut state);
        set_barriers(
            &mut state,
            SESSION_ID,
            &[BarrierSpec { id: 1, x1: 1920, y1: 0, x2: 1920, y2: 1080 }],
        )
        .unwrap();
        enable_capture(&mut state, SESSION_ID).unwrap();

        state.seats[SeatId::SEAT0].pointer_pos = (1919.0, 300.0);
        seat::handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            5.0,
            0.0,
            5.0,
            0.0,
            1,
            1000,
        );
        assert!(is_capturing(&state, SeatId::SEAT0));
        assert_eq!(state.seats[SeatId::SEAT0].pointer_position(), (1919.0, 300.0));

        seat::gate_for_session_lock(&mut state, &mut dispatcher);
        assert!(!is_capturing(&state, SeatId::SEAT0));

        assert!(dispatcher.test_has_queued_action_for::<EisClientAction, _>(
            eis_client,
            |action| matches!(action, EisClientAction::StopEmulating)
        ));
        assert!(dispatcher.test_has_queued_action_for::<EisControlConnAction, _>(
            control_conn,
            |action| matches!(
                action,
                EisControlConnAction::SendReply(EisControlReply::CaptureDeactivated {
                    session_id: SESSION_ID,
                    ..
                })
            )
        ));
    }

    #[test]
    fn escape_combo_releases_active_capture_and_intercepts_release() {
        let mut state = state_for_tests();
        state.insert_output(test_output_drm1_crtc(1, 0, 0, 1920, 1080));
        let mut dispatcher = Dispatcher::default();

        let (control_conn, eis_client) = setup_receiver_session(&mut state);
        install_dummy_cursor(&mut state, SeatId::SEAT0);
        set_barriers(
            &mut state,
            SESSION_ID,
            &[BarrierSpec { id: 1, x1: 0, y1: 0, x2: 0, y2: 1080 }],
        )
        .unwrap();
        enable_capture(&mut state, SESSION_ID).unwrap();

        state.seats[SeatId::SEAT0].pointer_pos = (5.0, 200.0);
        seat::handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            -10.0,
            0.0,
            -10.0,
            0.0,
            1,
            1000,
        );
        assert!(is_capturing(&state, SeatId::SEAT0));
        assert!(!state.seats[SeatId::SEAT0].cursor_is_visible());

        // Evdev keycodes: LeftCtrl=29, LeftAlt=56, LeftShift=42, Esc=1.
        seat::handle_keyboard_key(&mut state, &mut dispatcher, SeatId::SEAT0, 29, 1, 10);
        seat::handle_keyboard_key(&mut state, &mut dispatcher, SeatId::SEAT0, 56, 1, 11);
        seat::handle_keyboard_key(&mut state, &mut dispatcher, SeatId::SEAT0, 42, 1, 12);
        assert!(is_capturing(&state, SeatId::SEAT0));
        assert!(dispatcher.test_has_queued_action_for::<EisClientAction, _>(
            eis_client,
            |action| matches!(
                action,
                EisClientAction::ForwardKey { key: 29, pressed: true, mods: Some(_), .. }
            )
        ));

        // Pressing Esc completes Ctrl+Alt+Shift+Escape and releases capture without forwarding Esc.
        seat::handle_keyboard_key(&mut state, &mut dispatcher, SeatId::SEAT0, 1, 1, 13);
        assert!(!is_capturing(&state, SeatId::SEAT0));
        assert!(state.seats[SeatId::SEAT0].cursor_is_visible());
        assert!(!dispatcher.test_has_queued_action_for::<EisClientAction, _>(
            eis_client,
            |action| matches!(action, EisClientAction::ForwardKey { key: 1, .. })
        ));
        assert!(dispatcher.test_has_queued_action_for::<EisClientAction, _>(
            eis_client,
            |action| matches!(action, EisClientAction::StopEmulating)
        ));
        assert!(dispatcher.test_has_queued_action_for::<EisControlConnAction, _>(
            control_conn,
            |action| matches!(
                action,
                EisControlConnAction::SendReply(EisControlReply::CaptureDeactivated {
                    session_id: SESSION_ID,
                    ..
                })
            )
        ));

        // Releasing Esc is intercepted and swallowed.
        seat::handle_keyboard_key(&mut state, &mut dispatcher, SeatId::SEAT0, 1, 0, 14);
        assert!(!state.seats[SeatId::SEAT0]
            .keyboard
            .pressed_keys()
            .to_u32s()
            .contains(&1));
        assert!(!dispatcher.test_has_queued_action_for::<EisClientAction, _>(
            eis_client,
            |action| matches!(action, EisClientAction::ForwardKey { key: 1, .. })
        ));
    }

    #[test]
    fn set_barriers_installs_valid_and_reports_failed_barriers() {
        let mut state = state_for_tests();
        state.insert_output(test_output_drm1_crtc(1, 0, 0, 1920, 1080));
        state.insert_output(test_output_drm1_crtc(2, 1920, 0, 1920, 1080));
        let mut dispatcher = Dispatcher::default();

        // Unknown session and sender session still return Err.
        assert!(set_barriers(&mut state, 999, &[]).is_err());
        register_session(
            &mut state,
            77,
            EisControlConnId::from(11),
            EisClientId::from(77),
            SeatId::SEAT0,
            EisSessionMode::Sender,
        );
        assert!(set_barriers(&mut state, 77, &[]).is_err());

        setup_receiver_session(&mut state);
        let failed = set_barriers(
            &mut state,
            SESSION_ID,
            &[
                BarrierSpec { id: 1, x1: 0, y1: 0, x2: 0, y2: 1080 },
                BarrierSpec { id: 10, x1: 1920, y1: 0, x2: 1920, y2: 1080 },
                BarrierSpec { id: 2, x1: 3840, y1: 0, x2: 3840, y2: 1080 },
                BarrierSpec { id: 11, x1: 0, y1: 0, x2: 100, y2: 100 },
                BarrierSpec { id: 12, x1: 5000, y1: 0, x2: 5000, y2: 1080 },
            ],
        )
        .unwrap();
        assert_eq!(failed, vec![10, 11, 12]);

        let installed_ids: Vec<u32> = state.eis_barriers.sessions[&SESSION_ID]
            .barriers
            .iter()
            .map(|b| b.spec.id)
            .collect();
        assert_eq!(installed_ids, vec![1, 2]);

        enable_capture(&mut state, SESSION_ID).unwrap();
        // Interior boundary x=1920 was not installed and does not trigger capture.
        assert!(check_barrier_crossing(
            &mut state,
            SeatId::SEAT0,
            (1910.0, 500.0),
            (1930.0, 500.0),
            &mut dispatcher,
        )
        .is_none());
        // Valid outer barrier id=1 triggers capture.
        assert!(check_barrier_crossing(
            &mut state,
            SeatId::SEAT0,
            (5.0, 500.0),
            (-5.0, 500.0),
            &mut dispatcher,
        )
        .is_some());
    }
}
