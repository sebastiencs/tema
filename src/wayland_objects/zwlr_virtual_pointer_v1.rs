//! `zwlr_virtual_pointer_v1`.
//!
//! Requests enter the same seat functions as libinput pointer events, so
//! compositor bindings, interactive grabs, drags, pointer constraints and the
//! session-lock gate see them like a mouse. Accepted input counts as user
//! activity. Motion and buttons apply at once; scroll is collected until
//! `frame`. Client timestamps are replaced by the compositor clock.

use std::collections::BTreeMap;

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wl_display, wl_pointer, zwlr_virtual_pointer_v1, WaylandId, ZwlrVirtualPointerV1Id,
    },
    region::RectI,
    runner::Dispatcher,
    seat::{
        self, monotonic_time_msec, monotonic_time_usec, PointerAxisChange, PointerScrollAxis,
        PointerScrollDirection, PointerScrollFrame, PointerScrollSource,
    },
    seats::SeatId,
    state::{OutputId, State},
    wayland_objects::wl_display::WlDisplay,
};

const AXIS_VERTICAL: u32 = wl_pointer::Axis::VerticalScroll as u32;
const AXIS_HORIZONTAL: u32 = wl_pointer::Axis::HorizontalScroll as u32;
const SOURCE_WHEEL: u32 = wl_pointer::AxisSource::Wheel as u32;
const SOURCE_FINGER: u32 = wl_pointer::AxisSource::Finger as u32;
const SOURCE_CONTINUOUS: u32 = wl_pointer::AxisSource::Continuous as u32;
const SOURCE_WHEEL_TILT: u32 = wl_pointer::AxisSource::WheelTilt as u32;

/// Scroll requests collected until `frame`.
#[derive(Debug, Default)]
struct PendingScroll {
    source: Option<PointerScrollSource>,
    vertical: Option<PendingAxis>,
    horizontal: Option<PendingAxis>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PendingAxis {
    Scroll { value: f32, discrete: i32 },
    Stop,
}

impl PendingScroll {
    fn slot(&mut self, axis: PointerScrollAxis) -> &mut Option<PendingAxis> {
        match axis {
            PointerScrollAxis::Vertical => &mut self.vertical,
            PointerScrollAxis::Horizontal => &mut self.horizontal,
        }
    }

    /// `axis` and `axis_discrete` on the same axis add up within one frame.
    fn add(&mut self, axis: PointerScrollAxis, value: f32, discrete: i32) {
        let slot = self.slot(axis);
        *slot = Some(match *slot {
            Some(PendingAxis::Scroll { value: old_value, discrete: old_discrete }) => {
                PendingAxis::Scroll {
                    value: old_value + value,
                    discrete: old_discrete.saturating_add(discrete),
                }
            }
            _ => PendingAxis::Scroll { value, discrete },
        });
    }

    /// A stop is kept only when the axis has no scroll in this frame.
    fn stop(&mut self, axis: PointerScrollAxis) {
        let slot = self.slot(axis);
        if slot.is_none() {
            *slot = Some(PendingAxis::Stop);
        }
    }

    /// Empty the batch. `None` when nothing scrolls or stops.
    fn take_frame(&mut self, time: u32) -> Option<PointerScrollFrame> {
        let pending = std::mem::take(self);
        let frame = PointerScrollFrame {
            time: seat::InputTime::from_msec(time),
            source: pending.source.unwrap_or(PointerScrollSource::Wheel),
            vertical: pending.vertical.and_then(axis_change),
            horizontal: pending.horizontal.and_then(axis_change),
        };
        (frame.vertical.is_some() || frame.horizontal.is_some()).then_some(frame)
    }
}

fn axis_change(axis: PendingAxis) -> Option<PointerAxisChange> {
    match axis {
        PendingAxis::Stop => Some(PointerAxisChange::Stop),
        PendingAxis::Scroll { value, discrete } => {
            if value == 0.0 && discrete == 0 {
                return None;
            }
            let discrete = (discrete != 0).then_some(discrete);
            Some(PointerAxisChange::Scroll {
                value,
                discrete,
                value120: discrete.map(|steps| steps.saturating_mul(120)),
                relative_direction: Some(PointerScrollDirection::Identical),
            })
        }
    }
}

#[derive(Debug)]
pub struct ZwlrVirtualPointerV1 {
    id: ZwlrVirtualPointerV1Id,
    /// Output named by `create_virtual_pointer_with_output`. Absolute motion
    /// spans it while it is in the layout, and the whole layout otherwise.
    output: Option<OutputId>,
    /// Created by a manager whose bind was refused. All input is dropped.
    inert: bool,
    /// Buttons this pointer pressed and the seat accepted, each with the seat's
    /// press id for that press. A press id that no longer matches the seat means
    /// another device has since released and re-pressed the button.
    pressed: BTreeMap<u32, u64>,
    /// Scroll waiting for `frame`.
    scroll: PendingScroll,
    /// Seat this pointer drives.
    seat: SeatId,
}

impl ZwlrVirtualPointerV1 {
    pub(crate) fn new(id: ZwlrVirtualPointerV1Id, output: Option<OutputId>, inert: bool) -> Self {
        Self {
            id,
            output,
            inert,
            pressed: BTreeMap::new(),
            scroll: PendingScroll::default(),
            seat: SeatId::SEAT0,
        }
    }

    pub(crate) fn on_seat(mut self, seat: SeatId) -> Self {
        self.seat = seat;
        self
    }

    pub(crate) fn seat(&self) -> SeatId {
        self.seat
    }

    fn error(
        this: Resolved<ZwlrVirtualPointerV1Id>,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
        code: u32,
        message: &str,
    ) {
        client.protocol_violation_disconnect(dispatcher, this.wayland_id().into(), code, message);
    }

    /// Input reaches the seat only from a live pointer while the session is
    /// active and no shutdown is under way, the same gates as the libinput
    /// event loop (`Libinput::process`, arm `Event`).
    ///
    /// Before a request is accepted, buttons this pointer no longer owns are
    /// forgotten, so they are never released on its behalf later.
    fn accepts_input(
        this: Resolved<ZwlrVirtualPointerV1Id>,
        state: &mut State,
        dispatcher: &Dispatcher,
    ) -> bool {
        let (seat, inert) = {
            let obj = this.rref(state);
            (obj.seat, obj.inert)
        };
        if !state.seats.contains(seat) {
            return false;
        }
        let accepted = !inert && state.session_active && !dispatcher.shutdown_requested();
        if accepted {
            Self::forget_stale(this, state);
        }
        accepted
    }

    /// `true` while `seat` still holds `button` from the press `id` (this
    /// pointer's press). A release by another device, then a press, makes it
    /// false.
    fn owns(state: &State, seat: SeatId, button: u32, id: u64) -> bool {
        state
            .seats
            .get(seat)
            .and_then(|seat| seat.pointer_button_press_id(button))
            == Some(id)
    }

    fn forget_stale(this: Resolved<ZwlrVirtualPointerV1Id>, state: &mut State) {
        let stale: Vec<u32> = {
            let obj = this.rref(state);
            let seat = obj.seat;
            obj.pressed
                .iter()
                .filter(|(button, id)| !Self::owns(state, seat, **button, **id))
                .map(|(button, _)| *button)
                .collect()
        };
        if !stale.is_empty() {
            let obj = this.ref_mut(state);
            for button in stale {
                obj.pressed.remove(&button);
            }
        }
    }

    /// Layout rectangle that `motion_absolute` spans.
    fn absolute_rect(this: Resolved<ZwlrVirtualPointerV1Id>, state: &State) -> Option<RectI> {
        let output = this.rref(state).output;
        output
            .and_then(|output_id| state.output_bounds(output_id))
            .or_else(|| state.output_layout_bounds())
    }

    /// Release the buttons this pointer still holds. Not activity.
    fn release_pressed(
        this: Resolved<ZwlrVirtualPointerV1Id>,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        let (held, seat) = {
            let obj = this.ref_mut(state);
            if obj.pressed.is_empty() {
                return;
            }
            let held: Vec<(u32, u64)> = std::mem::take(&mut obj.pressed).into_iter().collect();
            (held, obj.seat)
        };
        let time = monotonic_time_msec();
        for (button, id) in held {
            if Self::owns(state, seat, button, id) {
                seat::handle_pointer_button(state, dispatcher, seat, button, 0, time);
            }
        }
    }
}

/// `(x, y)` in `0..=extent` mapped onto `rect`, kept inside `rect`, then
/// clamped to the outputs like libinput absolute motion. `None` when an
/// extent is zero.
fn absolute_position(
    state: &State,
    rect: RectI,
    x: u32,
    y: u32,
    x_extent: u32,
    y_extent: u32,
) -> Option<(f64, f64)> {
    if x_extent == 0 || y_extent == 0 {
        return None;
    }
    let raw_x = rect.x as f64 + x as f64 / x_extent as f64 * rect.width as f64;
    let raw_y = rect.y as f64 + y as f64 / y_extent as f64 * rect.height as f64;
    // `x == x_extent` lands on the first pixel after `rect`, which can be a
    // neighbouring output. Keep the point on the last pixel of `rect`.
    let x = inside(raw_x, rect.x, rect.width);
    let y = inside(raw_y, rect.y, rect.height);
    Some(
        state
            .clamp_point_to_outputs(x, y)
            .map(|(x, y)| (x as f64, y as f64))
            .unwrap_or((x as f64, y as f64)),
    )
}

/// `value` rounded and clamped to `start..=start + len - 1`.
fn inside(value: f64, start: i32, len: i32) -> i32 {
    let last = i64::from(start) + i64::from(len.max(1)) - 1;
    (value.round() as i64).clamp(i64::from(start), last) as i32
}

fn scroll_axis(axis: u32) -> Option<PointerScrollAxis> {
    match axis {
        AXIS_VERTICAL => Some(PointerScrollAxis::Vertical),
        AXIS_HORIZONTAL => Some(PointerScrollAxis::Horizontal),
        _ => None,
    }
}

fn scroll_source(source: u32) -> Option<PointerScrollSource> {
    match source {
        SOURCE_WHEEL => Some(PointerScrollSource::Wheel),
        SOURCE_FINGER => Some(PointerScrollSource::Finger),
        SOURCE_CONTINUOUS => Some(PointerScrollSource::Continuous),
        SOURCE_WHEEL_TILT => Some(PointerScrollSource::WheelTilt),
        _ => None,
    }
}

impl WaylandObject for ZwlrVirtualPointerV1 {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwlr_virtual_pointer_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Motion { time: _, dx, dy } => {
                if !Self::accepts_input(this, state, dispatcher) {
                    return Ok(());
                }
                let seat_id = this.rref(state).seat;
                seat::record_real_input(state, dispatcher, seat_id);
                crate::output_power::wake_on_input(state, dispatcher);
                let (dx, dy) = (f64::from(dx), f64::from(dy));
                seat::handle_pointer_motion(
                    state,
                    dispatcher,
                    seat_id,
                    dx,
                    dy,
                    dx,
                    dy,
                    monotonic_time_msec(),
                    monotonic_time_usec(),
                );
            }
            MotionAbsolute { time: _, x, y, x_extent, y_extent } => {
                if !Self::accepts_input(this, state, dispatcher) {
                    return Ok(());
                }
                let Some(rect) = Self::absolute_rect(this, state) else {
                    return Ok(());
                };
                let Some((x, y)) = absolute_position(state, rect, x, y, x_extent, y_extent) else {
                    return Ok(());
                };
                let seat_id = this.rref(state).seat;
                seat::record_real_input(state, dispatcher, seat_id);
                crate::output_power::wake_on_input(state, dispatcher);
                seat::handle_pointer_motion_absolute(
                    state,
                    dispatcher,
                    seat_id,
                    x,
                    y,
                    monotonic_time_msec(),
                );
            }
            Button { time: _, button, state: button_state } => {
                if button_state > 1 {
                    Self::error(
                        this,
                        client,
                        dispatcher,
                        wl_display::Error::InvalidMethod as u32,
                        "zwlr_virtual_pointer_v1.button state must be released or pressed",
                    );
                    return Ok(());
                }
                let pressed = button_state == 1;
                if !Self::accepts_input(this, state, dispatcher) {
                    if !pressed {
                        this.ref_mut(state).pressed.remove(&button);
                    }
                    return Ok(());
                }
                let seat_id = this.rref(state).seat;
                if pressed {
                    if this.rref(state).pressed.contains_key(&button)
                        || state.seats[seat_id].pointer_button_pressed(button)
                    {
                        return Ok(());
                    }
                    // Only accepted presses wake: a duplicate press returned above,
                    // and releases never reach this branch.
                    seat::record_real_input(state, dispatcher, seat_id);
                    crate::output_power::wake_on_input(state, dispatcher);
                    seat::handle_pointer_button(
                        state,
                        dispatcher,
                        seat_id,
                        button,
                        1,
                        monotonic_time_msec(),
                    );
                    // The seat records every press it is handed before any gate or
                    // binding can return, so the id is present; keep it to own the press.
                    if let Some(id) = state.seats[seat_id].pointer_button_press_id(button) {
                        this.ref_mut(state).pressed.insert(button, id);
                    }
                    return Ok(());
                }
                let Some(id) = this.ref_mut(state).pressed.remove(&button) else {
                    return Ok(());
                };
                if !Self::owns(state, seat_id, button, id) {
                    return Ok(());
                }
                seat::record_real_input(state, dispatcher, seat_id);
                seat::handle_pointer_button(
                    state,
                    dispatcher,
                    seat_id,
                    button,
                    button_state,
                    monotonic_time_msec(),
                );
            }
            Axis { time: _, axis, value } => {
                let Some(axis) = scroll_axis(axis) else {
                    Self::error(
                        this,
                        client,
                        dispatcher,
                        zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                        "zwlr_virtual_pointer_v1.axis: unknown axis",
                    );
                    return Ok(());
                };
                this.ref_mut(state).scroll.add(axis, value, 0);
            }
            AxisSource { axis_source } => {
                let Some(source) = scroll_source(axis_source) else {
                    Self::error(
                        this,
                        client,
                        dispatcher,
                        zwlr_virtual_pointer_v1::Error::InvalidAxisSource as u32,
                        "zwlr_virtual_pointer_v1.axis_source: unknown axis source",
                    );
                    return Ok(());
                };
                this.ref_mut(state).scroll.source = Some(source);
            }
            AxisStop { time: _, axis } => {
                let Some(axis) = scroll_axis(axis) else {
                    Self::error(
                        this,
                        client,
                        dispatcher,
                        zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                        "zwlr_virtual_pointer_v1.axis_stop: unknown axis",
                    );
                    return Ok(());
                };
                this.ref_mut(state).scroll.stop(axis);
            }
            AxisDiscrete { time: _, axis, value, discrete } => {
                let Some(axis) = scroll_axis(axis) else {
                    Self::error(
                        this,
                        client,
                        dispatcher,
                        zwlr_virtual_pointer_v1::Error::InvalidAxis as u32,
                        "zwlr_virtual_pointer_v1.axis_discrete: unknown axis",
                    );
                    return Ok(());
                };
                this.ref_mut(state).scroll.add(axis, value, discrete);
            }
            Frame => {
                let Some(frame) = this.ref_mut(state).scroll.take_frame(monotonic_time_msec())
                else {
                    return Ok(());
                };
                if !Self::accepts_input(this, state, dispatcher) {
                    return Ok(());
                }
                let seat_id = this.rref(state).seat;
                seat::record_real_input(state, dispatcher, seat_id);
                crate::output_power::wake_on_input(state, dispatcher);
                seat::handle_pointer_scroll(state, dispatcher, seat_id, frame);
            }
            Destroy => {
                Self::release_pressed(this, state, dispatcher);
                let (inert, seat_id) = {
                    let obj = this.rref(state);
                    (obj.inert, obj.seat)
                };
                if !inert {
                    crate::seats::note_virtual_pointer(state, dispatcher, seat_id, false);
                }
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        Self::release_pressed(this, state, dispatcher);
        let (inert, seat_id) = {
            let obj = this.rref(state);
            (obj.inert, obj.seat)
        };
        if !inert {
            crate::seats::note_virtual_pointer(state, dispatcher, seat_id, false);
        }
    }
}

crate::object::impl_object_for_wayland!(ZwlrVirtualPointerV1);

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        clients::{Arguments, Client, ClientId, ClientManagerAction, RawRequest},
        object::RequestResult,
        protocol_generated::{
            wl_display, WaylandId, WlOutputId, WlSeatId, ZwlrVirtualPointerManagerV1Id,
            ZwlrVirtualPointerV1Id,
        },
        runner::Dispatcher,
        state::{OutputId, State},
        test_support::{state_for_tests, test_output_drm1_crtc},
        wayland_objects::{
            wl_output::WlOutput, wl_seat::WlSeat,
            zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        },
    };

    use super::ZwlrVirtualPointerV1;

    struct Fixture {
        state: State,
        dispatcher: Dispatcher,
        vp: Client,
        right: OutputId,
    }

    /// Left output 0..1000 x 0..500, right output 1000..1800 x 0..600.
    /// `wl_output` 7 is the right output, 8 the left one. Pointer 40 is unbound,
    /// 41 is bound to the right output, 43 to the left output.
    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let left = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1000, 500));
        let right = state.insert_output(test_output_drm1_crtc(2, 1000, 0, 800, 600));
        let mut vp = Client::new_for_tests(ClientId::from_raw(2));
        let _ = vp.insert_object(&mut state, WlSeat::new(WlSeatId::from(4)));
        let _ = vp.insert_object(&mut state, WlOutput::new(WlOutputId::from(7), right, 4));
        let _ = vp.insert_object(&mut state, WlOutput::new(WlOutputId::from(8), left, 4));
        let _ = vp.insert_object(
            &mut state,
            ZwlrVirtualPointerManagerV1::new(ZwlrVirtualPointerManagerV1Id::from(6), 2, true),
        );
        let mut fixture = Fixture { state, dispatcher: Dispatcher::default(), vp, right };
        call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 6, 0, &[4, 40]).unwrap();
        call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 6, 2, &[4, 7, 41])
            .unwrap();
        call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 6, 2, &[4, 8, 43])
            .unwrap();
        fixture
    }

    fn fixed(value: f64) -> u32 {
        (value * 256.0).round() as i32 as u32
    }

    fn call(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let request = RawRequest {
            object_id: wire_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        };
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        client.dispatch_request_for_tests(
            WaylandId::from(wire_id),
            state,
            request,
            &mut client_dispatcher,
        )
    }

    fn send(fixture: &mut Fixture, wire_id: u32, request_id: u16, words: &[u32]) -> RequestResult {
        call(
            &mut fixture.vp,
            &mut fixture.state,
            &mut fixture.dispatcher,
            wire_id,
            request_id,
            words,
        )
    }

    fn closed(dispatcher: &Dispatcher, client: ClientId) -> bool {
        dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == client)
        })
    }

    fn events(dispatcher: &Dispatcher, object: u32) -> Vec<(u32, Vec<u32>)> {
        let mut events = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            if buffer.len() >= 8 && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == object {
                let opcode = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff;
                let mut args = Vec::new();
                let mut offset = 8;
                while offset + 4 <= buffer.len() {
                    args.push(u32::from_ne_bytes(buffer[offset..offset + 4].try_into().unwrap()));
                    offset += 4;
                }
                events.push((opcode, args));
            }
        });
        events
    }

    fn error_code(dispatcher: &Dispatcher) -> Option<u32> {
        events(dispatcher, 1)
            .into_iter()
            .find_map(|(opcode, args)| (opcode == 0 && args.len() >= 2).then_some(args[1]))
    }

    #[test]
    fn relative_motion_moves_the_pointer_and_counts_as_activity() {
        let mut f = new_fixture();
        send(&mut f, 40, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), (30.0, 20.0));
        assert!(f.state.seats.seat0.last_real_input().is_some());
    }

    #[test]
    fn absolute_motion_spans_the_whole_layout() {
        let mut f = new_fixture();
        send(&mut f, 40, 1, &[5, 900, 300, 1800, 600]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), (900.0, 300.0));
    }

    #[test]
    fn absolute_motion_with_an_output_spans_that_output() {
        let mut f = new_fixture();
        send(&mut f, 41, 1, &[5, 400, 300, 800, 600]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), (1400.0, 300.0));
    }

    #[test]
    fn absolute_motion_falls_back_to_the_layout_when_the_output_is_gone() {
        let mut f = new_fixture();
        f.state.remove_output(f.right, &mut f.dispatcher);
        send(&mut f, 41, 1, &[5, 500, 250, 1000, 500]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), (500.0, 250.0));
    }

    #[test]
    fn absolute_motion_at_the_extent_stays_on_the_bound_output() {
        let mut f = new_fixture();
        send(&mut f, 43, 1, &[5, 1000, 250, 1000, 500]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), (999.0, 250.0));
    }

    #[test]
    fn a_zero_extent_is_ignored() {
        let mut f = new_fixture();
        send(&mut f, 40, 1, &[5, 10, 10, 0, 600]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), (0.0, 0.0));
        assert!(!closed(&f.dispatcher, ClientId::from_raw(2)));
    }

    #[test]
    fn destroy_releases_held_buttons() {
        let mut f = new_fixture();
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        assert!(f.state.seats.seat0.pointer_button_pressed(0x110));
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 1);
        send(&mut f, 40, 8, &[]).unwrap();
        assert!(!f.state.seats.seat0.pointer_button_pressed(0x110));
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 0);
        assert!(!f
            .vp
            .contains_object(ZwlrVirtualPointerV1Id::from(40), &f.state));
    }

    #[test]
    fn client_disconnect_releases_held_buttons() {
        let mut f = new_fixture();
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        let mut client_dispatcher = f.vp.test_dispatcher(&mut f.dispatcher);
        f.vp.dispatch_disconnect_for_tests(
            ZwlrVirtualPointerV1Id::from(40),
            &mut f.state,
            &mut client_dispatcher,
        );
        assert!(!f.state.seats.seat0.pointer_button_pressed(0x110));
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 0);
    }

    #[test]
    fn a_button_held_by_another_device_is_not_pressed_twice() {
        let mut f = new_fixture();
        crate::seat::handle_pointer_button(
            &mut f.state,
            &mut f.dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            1,
        );
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 1);
        send(&mut f, 40, 2, &[5, 0x110, 0]).unwrap();
        assert!(f.state.seats.seat0.pointer_button_pressed(0x110));
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 1);
        crate::seat::handle_pointer_button(
            &mut f.state,
            &mut f.dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            2,
        );
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 0);
    }

    #[test]
    fn a_release_without_a_press_is_dropped() {
        let mut f = new_fixture();
        send(&mut f, 40, 2, &[5, 0x111, 0]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 0);
        assert!(!closed(&f.dispatcher, ClientId::from_raw(2)));
    }

    #[test]
    fn an_invalid_button_state_disconnects() {
        let mut f = new_fixture();
        let _ = send(&mut f, 40, 2, &[5, 0x110, 2]);
        assert!(closed(&f.dispatcher, ClientId::from_raw(2)));
        assert_eq!(error_code(&f.dispatcher), Some(wl_display::Error::InvalidMethod as u32));
    }

    #[test]
    fn invalid_axis_and_source_use_the_spec_codes() {
        let cases: [(u16, &[u32], u32); 4] = [
            (3, &[5, 2, fixed(1.0)], 0),
            (5, &[4], 1),
            (6, &[5, 7], 0),
            (7, &[5, 2, fixed(15.0), 1], 0),
        ];
        for (request_id, words, code) in cases {
            let mut f = new_fixture();
            let _ = send(&mut f, 40, request_id, words);
            assert!(closed(&f.dispatcher, ClientId::from_raw(2)));
            assert_eq!(error_code(&f.dispatcher), Some(code));
        }
    }

    #[test]
    fn an_inert_pointer_changes_nothing() {
        let mut f = new_fixture();
        let _ = f.vp.insert_object(
            &mut f.state,
            ZwlrVirtualPointerManagerV1::new(ZwlrVirtualPointerManagerV1Id::from(9), 2, false),
        );
        send(&mut f, 9, 0, &[0, 44]).unwrap();
        send(&mut f, 44, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        send(&mut f, 44, 2, &[5, 0x110, 1]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), (0.0, 0.0));
        assert!(!f.state.seats.seat0.pointer_button_pressed(0x110));
        assert!(f.state.seats.seat0.last_real_input().is_none());
        assert!(!closed(&f.dispatcher, ClientId::from_raw(2)));
    }

    #[test]
    fn input_is_dropped_while_the_session_is_paused() {
        let mut f = new_fixture();
        f.state.session_active = false;
        send(&mut f, 40, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), (0.0, 0.0));
        assert!(!f.state.seats.seat0.pointer_button_pressed(0x110));
        assert!(f.state.seats.seat0.last_real_input().is_none());
    }

    use crate::{
        clients::ClientAction,
        input::{SurfaceFocus, SurfaceFocusPick, SurfaceRect},
        protocol_generated::WlSurfaceId,
        seat::{
            PointerAxisChange, PointerScrollDirection, PointerScrollFrame, PointerScrollSource,
            SeatClientEvent,
        },
        wayland_objects::wl_surface::WlSurface,
    };

    /// Client 1 gets pointer focus on a surface; scroll goes to it.
    fn focus_app(fixture: &mut Fixture) {
        let mut app = Client::new_for_tests(ClientId::from_raw(1));
        let (surface, _) = app.insert_object(
            &mut fixture.state,
            WlSurface::new(WlSurfaceId::from(5), app.client_id(), 6),
        );
        fixture.state.seats.seat0.pointer_focus = Some(SurfaceFocusPick {
            target: SurfaceFocus::new(surface),
            rect: SurfaceRect { x: 0, y: 0, width: 10, height: 10 },
        });
    }

    fn take_scroll_frames(fixture: &mut Fixture) -> Vec<PointerScrollFrame> {
        fixture
            .dispatcher
            .test_take_actions_for::<ClientAction, ClientId>(ClientId::from_raw(1))
            .into_iter()
            .filter_map(|action| match action {
                ClientAction::SeatEvent {
                    seat: _,
                    event: SeatClientEvent::PointerScroll(frame),
                } => Some(frame),
                _ => None,
            })
            .collect()
    }

    fn scroll(value: f32, discrete: Option<i32>) -> PointerAxisChange {
        PointerAxisChange::Scroll {
            value,
            discrete,
            value120: discrete.map(|steps| steps * 120),
            relative_direction: Some(PointerScrollDirection::Identical),
        }
    }

    #[test]
    fn axis_waits_for_frame() {
        let mut f = new_fixture();
        focus_app(&mut f);
        send(&mut f, 40, 5, &[1]).unwrap();
        send(&mut f, 40, 3, &[5, 0, fixed(3.5)]).unwrap();
        assert!(take_scroll_frames(&mut f).is_empty());
        send(&mut f, 40, 4, &[]).unwrap();
        let frames = take_scroll_frames(&mut f);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].source, PointerScrollSource::Finger);
        assert_eq!(frames[0].vertical, Some(scroll(3.5, None)));
        assert_eq!(frames[0].horizontal, None);
        assert!(f.state.seats.seat0.last_real_input().is_some());
    }

    #[test]
    fn axis_discrete_becomes_value120() {
        let mut f = new_fixture();
        focus_app(&mut f);
        send(&mut f, 40, 7, &[5, 0, fixed(15.0), 1]).unwrap();
        send(&mut f, 40, 4, &[]).unwrap();
        let frames = take_scroll_frames(&mut f);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].source, PointerScrollSource::Wheel);
        assert_eq!(frames[0].vertical, Some(scroll(15.0, Some(1))));
    }

    #[test]
    fn axis_requests_in_one_frame_add_up() {
        let mut f = new_fixture();
        focus_app(&mut f);
        send(&mut f, 40, 3, &[5, 0, fixed(2.0)]).unwrap();
        send(&mut f, 40, 3, &[5, 0, fixed(1.5)]).unwrap();
        send(&mut f, 40, 3, &[5, 1, fixed(4.0)]).unwrap();
        send(&mut f, 40, 4, &[]).unwrap();
        let frames = take_scroll_frames(&mut f);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].vertical, Some(scroll(3.5, None)));
        assert_eq!(frames[0].horizontal, Some(scroll(4.0, None)));
    }

    #[test]
    fn axis_stop_is_delivered() {
        let mut f = new_fixture();
        focus_app(&mut f);
        send(&mut f, 40, 6, &[5, 1]).unwrap();
        send(&mut f, 40, 4, &[]).unwrap();
        let frames = take_scroll_frames(&mut f);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].horizontal, Some(PointerAxisChange::Stop));
        assert_eq!(frames[0].vertical, None);
    }

    #[test]
    fn the_source_does_not_carry_to_the_next_frame() {
        let mut f = new_fixture();
        focus_app(&mut f);
        send(&mut f, 40, 5, &[1]).unwrap();
        send(&mut f, 40, 3, &[5, 0, fixed(1.0)]).unwrap();
        send(&mut f, 40, 4, &[]).unwrap();
        send(&mut f, 40, 3, &[5, 0, fixed(1.0)]).unwrap();
        send(&mut f, 40, 4, &[]).unwrap();
        let frames = take_scroll_frames(&mut f);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].source, PointerScrollSource::Finger);
        assert_eq!(frames[1].source, PointerScrollSource::Wheel);
    }

    #[test]
    fn a_frame_without_scroll_delivers_nothing() {
        let mut f = new_fixture();
        focus_app(&mut f);
        send(&mut f, 40, 4, &[]).unwrap();
        assert!(take_scroll_frames(&mut f).is_empty());
        assert!(f.state.seats.seat0.last_real_input().is_none());
    }

    #[test]
    fn scroll_is_dropped_while_the_session_is_paused() {
        let mut f = new_fixture();
        focus_app(&mut f);
        f.state.session_active = false;
        send(&mut f, 40, 3, &[5, 0, fixed(1.0)]).unwrap();
        send(&mut f, 40, 4, &[]).unwrap();
        assert!(take_scroll_frames(&mut f).is_empty());
        f.state.session_active = true;
        send(&mut f, 40, 4, &[]).unwrap();
        assert!(take_scroll_frames(&mut f).is_empty());
    }

    #[test]
    fn inputs_the_seat_does_not_take_are_not_activity() {
        let mut f = new_fixture();
        send(&mut f, 40, 1, &[5, 10, 10, 0, 600]).unwrap();
        assert!(f.state.seats.seat0.last_real_input().is_none());
        send(&mut f, 40, 2, &[5, 0x111, 0]).unwrap();
        assert!(f.state.seats.seat0.last_real_input().is_none());
    }

    #[test]
    fn a_hardware_press_after_a_hardware_release_is_not_released_by_destroy() {
        let mut f = new_fixture();
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        crate::seat::handle_pointer_button(
            &mut f.state,
            &mut f.dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            1,
        );
        crate::seat::handle_pointer_button(
            &mut f.state,
            &mut f.dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            2,
        );
        assert!(f.state.seats.seat0.pointer_button_pressed(0x110));
        send(&mut f, 40, 8, &[]).unwrap();
        assert!(f.state.seats.seat0.pointer_button_pressed(0x110));
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 1);
    }

    #[test]
    fn a_stale_press_is_forgotten_by_the_next_accepted_request() {
        let mut f = new_fixture();
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        crate::seat::handle_pointer_button(
            &mut f.state,
            &mut f.dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            1,
        );
        send(&mut f, 40, 0, &[5, fixed(1.0), fixed(1.0)]).unwrap();
        let object_id = f.vp.object_id_for_wayland(40).unwrap();
        let pointer = f
            .state
            .objects
            .try_ref_object::<ZwlrVirtualPointerV1>(object_id)
            .unwrap();
        assert!(pointer.pressed.is_empty());
    }

    #[test]
    fn input_is_dropped_while_shutdown_is_requested() {
        let mut f = new_fixture();
        focus_app(&mut f);
        send(&mut f, 40, 3, &[5, 0, fixed(1.0)]).unwrap();
        f.dispatcher
            .request_shutdown(crate::runner::ShutdownReason::Signal(libc::SIGTERM));
        send(&mut f, 40, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        send(&mut f, 40, 4, &[]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), (0.0, 0.0));
        assert!(!f.state.seats.seat0.pointer_button_pressed(0x110));
        assert!(take_scroll_frames(&mut f).is_empty());
        assert!(f.state.seats.seat0.last_real_input().is_none());
    }

    #[test]
    fn a_press_released_after_a_session_pause_leaves_no_button_held() {
        let mut f = new_fixture();
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 1);
        f.state.session_active = false;
        crate::seat::quiesce_for_session_pause(&mut f.state, &mut f.dispatcher);
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 0);
        send(&mut f, 40, 2, &[5, 0x110, 0]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 0);
        assert!(!f.state.seats.seat0.pointer_button_pressed(0x110));
    }

    #[test]
    fn axis_and_axis_discrete_on_one_axis_add_up_in_one_frame() {
        let mut f = new_fixture();
        focus_app(&mut f);
        send(&mut f, 40, 3, &[5, 0, fixed(2.0)]).unwrap();
        send(&mut f, 40, 7, &[5, 0, fixed(1.5), 2]).unwrap();
        send(&mut f, 40, 4, &[]).unwrap();
        let frames = take_scroll_frames(&mut f);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].vertical, Some(scroll(3.5, Some(2))));
    }

    #[test]
    fn a_duplicate_press_of_a_held_button_is_not_counted_twice() {
        let mut f = new_fixture();
        crate::seat::handle_pointer_button(
            &mut f.state,
            &mut f.dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            1,
        );
        send(&mut f, 40, 2, &[5, 0x110, 1]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 1);
        let object_id = f.vp.object_id_for_wayland(40).unwrap();
        let pointer = f
            .state
            .objects
            .try_ref_object::<ZwlrVirtualPointerV1>(object_id)
            .unwrap();
        assert!(pointer.pressed.is_empty());
        crate::seat::handle_pointer_button(
            &mut f.state,
            &mut f.dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            2,
        );
        assert!(!f.state.seats.seat0.pointer_button_pressed(0x110));
        assert_eq!(f.state.seats.seat0.pointer_button_count(), 0);
    }

    fn power_all_off(fixture: &mut Fixture) {
        let ids: Vec<OutputId> = fixture.state.outputs.iter().map(|(id, _)| id).collect();
        for id in ids {
            fixture.state.outputs.get_mut(id).powered = false;
        }
    }

    fn all_powered(fixture: &Fixture) -> bool {
        fixture
            .state
            .outputs
            .iter()
            .all(|(_, output)| output.powered)
    }

    #[test]
    fn presses_motion_and_scroll_wake_outputs_but_releases_do_not() {
        let mut fixture = new_fixture();
        power_all_off(&mut fixture);
        // Release of a button this pointer never pressed: recorded, never wakes.
        call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 40, 2, &[5, 0x110, 0])
            .unwrap();
        assert!(fixture
            .state
            .outputs
            .iter()
            .all(|(_, output)| !output.powered));
        // Relative motion wakes.
        call(
            &mut fixture.vp,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            0,
            &[5, fixed(30.0), fixed(20.0)],
        )
        .unwrap();
        assert!(all_powered(&fixture));
        // A button press wakes.
        power_all_off(&mut fixture);
        call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 40, 2, &[5, 0x110, 1])
            .unwrap();
        assert!(all_powered(&fixture));
        // Its release does not.
        power_all_off(&mut fixture);
        call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 40, 2, &[5, 0x110, 0])
            .unwrap();
        assert!(fixture
            .state
            .outputs
            .iter()
            .all(|(_, output)| !output.powered));
        // A scroll frame (axis 0 = vertical, then frame) wakes.
        call(
            &mut fixture.vp,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            3,
            &[5, 0, fixed(10.0)],
        )
        .unwrap();
        call(&mut fixture.vp, &mut fixture.state, &mut fixture.dispatcher, 40, 4, &[]).unwrap();
        assert!(all_powered(&fixture));
    }

    fn tombstone_pointer(f: &mut Fixture) -> u32 {
        let _ = f.vp.insert_object(
            &mut f.state,
            WlSeat::new_on(WlSeatId::from(9), crate::seats::SeatId::TOMBSTONE),
        );
        call(&mut f.vp, &mut f.state, &mut f.dispatcher, 6, 0, &[9, 45]).unwrap();
        45
    }

    #[test]
    fn motion_on_a_removed_seat_is_ignored() {
        let mut f = new_fixture();
        let pointer = tombstone_pointer(&mut f);
        let position = f.state.seats.seat0.pointer_position();
        send(&mut f, pointer, 0, &[5, fixed(30.0), fixed(20.0)]).unwrap();
        assert_eq!(f.state.seats.seat0.pointer_position(), position);
        assert!(f.state.seats.tombstone_is_pristine());
    }

    #[test]
    fn button_on_a_removed_seat_is_ignored() {
        let mut f = new_fixture();
        let pointer = tombstone_pointer(&mut f);
        send(&mut f, pointer, 2, &[5, 0x110, 1]).unwrap();
        assert!(!f.state.seats.seat0.pointer_button_pressed(0x110));
        assert!(f.state.seats.tombstone_is_pristine());
    }
}
