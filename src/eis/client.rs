//! Poll-driven `reis::eis::Context` model for EIS `Sender` and `Receiver` sessions.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
};

use reis::{
    eis,
    enumflags2::BitFlags,
    handshake::EisHandshaker,
    request::{
        Connection as EisConnection, Device as EisDevice, DeviceCapability, EisRequest,
        EisRequestConverter, Seat as EisSeat,
    },
    Interface as _, PendingRequestResult,
};

use crate::{
    io_uring::{
        model::IoUringAction,
        ring::{PollCompleted, RingId},
    },
    runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
    seat::{
        self, InputTime, PointerAxisChange, PointerScrollAxis, PointerScrollDirection,
        PointerScrollFrame, PointerScrollSource,
    },
    seats::SeatId,
    state::State,
    xkb::KeyboardModifiers,
};

use super::{
    control::{EisControlConnAction, EisControlConnId},
    EisSessionMode,
};

model_instance_id!(pub(crate) EisClientId => EisClient);

const WHEEL_DEGREES_PER_STEP: f32 = 15.0;

#[derive(Debug)]
pub(crate) enum EisClientAction {
    Start,
    PollIn(io::Result<PollCompleted>),
    PollOut(io::Result<PollCompleted>),
    StartEmulating { sequence: u32 },
    StopEmulating,
    ForwardMotion { dx: f64, dy: f64, time_usec: u64 },
    ForwardButton { button: u32, pressed: bool, time_usec: u64 },
    ForwardScroll { frame: PointerScrollFrame },
    ForwardKey { key: u32, pressed: bool, mods: Option<KeyboardModifiers>, time_usec: u64 },
    Stop,
}

impl ModelAction for EisClientAction {}

/// Scroll requests accumulated within a single `ei_device.frame`.
#[derive(Debug, Default)]
struct PendingScroll {
    has_discrete: bool,
    vertical: Option<PendingAxis>,
    horizontal: Option<PendingAxis>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PendingAxis {
    Scroll { value: f32, value120: i32 },
    Stop,
}

impl PendingScroll {
    fn slot(&mut self, axis: PointerScrollAxis) -> &mut Option<PendingAxis> {
        match axis {
            PointerScrollAxis::Vertical => &mut self.vertical,
            PointerScrollAxis::Horizontal => &mut self.horizontal,
        }
    }

    fn add_delta(&mut self, dx: f32, dy: f32) {
        if dx != 0.0 {
            self.add_axis(PointerScrollAxis::Horizontal, dx, 0);
        }
        if dy != 0.0 {
            self.add_axis(PointerScrollAxis::Vertical, dy, 0);
        }
    }

    fn add_discrete(&mut self, discrete_dx: i32, discrete_dy: i32) {
        if discrete_dx != 0 {
            self.has_discrete = true;
            let value = (discrete_dx as f32 / 120.0) * WHEEL_DEGREES_PER_STEP;
            self.add_axis(PointerScrollAxis::Horizontal, value, discrete_dx);
        }
        if discrete_dy != 0 {
            self.has_discrete = true;
            let value = (discrete_dy as f32 / 120.0) * WHEEL_DEGREES_PER_STEP;
            self.add_axis(PointerScrollAxis::Vertical, value, discrete_dy);
        }
    }

    fn add_axis(&mut self, axis: PointerScrollAxis, value: f32, value120: i32) {
        let slot = self.slot(axis);
        *slot = Some(match *slot {
            Some(PendingAxis::Scroll { value: old_value, value120: old_value120 }) => {
                PendingAxis::Scroll {
                    value: old_value + value,
                    value120: old_value120.saturating_add(value120),
                }
            }
            _ => PendingAxis::Scroll { value, value120 },
        });
    }

    fn stop(&mut self, x: bool, y: bool) {
        if x {
            let slot = self.slot(PointerScrollAxis::Horizontal);
            if slot.is_none() {
                *slot = Some(PendingAxis::Stop);
            }
        }
        if y {
            let slot = self.slot(PointerScrollAxis::Vertical);
            if slot.is_none() {
                *slot = Some(PendingAxis::Stop);
            }
        }
    }

    fn take_frame(&mut self, time: InputTime) -> Option<PointerScrollFrame> {
        let pending = std::mem::take(self);
        let source = if pending.has_discrete {
            PointerScrollSource::Wheel
        } else {
            PointerScrollSource::Continuous
        };
        let frame = PointerScrollFrame {
            time,
            source,
            vertical: pending.vertical.and_then(axis_change),
            horizontal: pending.horizontal.and_then(axis_change),
        };
        (frame.vertical.is_some() || frame.horizontal.is_some()).then_some(frame)
    }
}

fn axis_change(axis: PendingAxis) -> Option<PointerAxisChange> {
    match axis {
        PendingAxis::Stop => Some(PointerAxisChange::Stop),
        PendingAxis::Scroll { value, value120 } => {
            if value == 0.0 && value120 == 0 {
                return None;
            }
            let value120 = (value120 != 0).then_some(value120);
            let discrete = value120.and_then(|v| {
                let steps = v / 120;
                (steps != 0).then_some(steps)
            });
            Some(PointerAxisChange::Scroll {
                value,
                discrete,
                value120,
                relative_direction: Some(PointerScrollDirection::Identical),
            })
        }
    }
}

struct ConnectedState {
    converter: EisRequestConverter,
    #[allow(dead_code)]
    eis_seat: EisSeat,
    device_pointer: Option<EisDevice>,
    device_pointer_absolute: Option<EisDevice>,
    device_keyboard: Option<EisDevice>,
    abs_region_origin: (i32, i32),
    emulating_sequence: Option<u32>,
}

enum ClientPhase {
    Uninitialized,
    Handshake(EisHandshaker),
    Connected(ConnectedState),
}

/// One EIS client connection driven by `io_uring` `Poll` / `PollOut` readiness.
pub(crate) struct EisClient {
    id: EisClientId,
    session_id: u64,
    control_conn: EisControlConnId,
    mode: EisSessionMode,
    pointer: bool,
    keyboard: bool,
    seat_id: SeatId,
    transient_seat: bool,
    pointer_registered: bool,
    context: eis::Context,
    phase: ClientPhase,
    held_buttons: BTreeMap<u32, u64>,
    held_keys: BTreeSet<u32>,
    pending_scroll: PendingScroll,
    poll_in_id: Option<RingId>,
    poll_out_id: Option<RingId>,
    closing: bool,
}

impl EisClient {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: EisClientId,
        session_id: u64,
        control_conn: EisControlConnId,
        mode: EisSessionMode,
        pointer: bool,
        keyboard: bool,
        seat_id: SeatId,
        transient_seat: bool,
        stream: UnixStream,
    ) -> io::Result<Self> {
        let context = eis::Context::new(stream)?;
        Ok(Self {
            id,
            session_id,
            control_conn,
            mode,
            pointer,
            keyboard,
            seat_id,
            transient_seat,
            pointer_registered: false,
            context,
            phase: ClientPhase::Uninitialized,
            held_buttons: BTreeMap::new(),
            held_keys: BTreeSet::new(),
            pending_scroll: PendingScroll::default(),
            poll_in_id: None,
            poll_out_id: None,
            closing: false,
        })
    }

    fn expected_context_type(&self) -> eis::handshake::ContextType {
        match self.mode {
            EisSessionMode::Sender => eis::handshake::ContextType::Sender,
            EisSessionMode::Receiver => eis::handshake::ContextType::Receiver,
        }
    }

    fn advertised_capabilities(&self, conn: &EisConnection) -> BitFlags<DeviceCapability> {
        let mut caps = BitFlags::empty();
        if self.pointer {
            for (cap, name) in [
                (DeviceCapability::Pointer, eis::Pointer::NAME),
                (DeviceCapability::PointerAbsolute, eis::PointerAbsolute::NAME),
                (DeviceCapability::Button, eis::Button::NAME),
                (DeviceCapability::Scroll, eis::Scroll::NAME),
            ] {
                if conn.has_interface(name) {
                    caps |= cap;
                }
            }
        }
        if self.keyboard && conn.has_interface(eis::Keyboard::NAME) {
            caps |= DeviceCapability::Keyboard;
        }
        caps
    }

    fn arm_poll_in(&mut self, dispatcher: &mut Dispatcher) {
        if self.closing || self.poll_in_id.is_some() {
            return;
        }
        let poll_id = RingId::fresh();
        self.poll_in_id = Some(poll_id);
        dispatcher.dispatch(IoUringAction::Poll {
            id: Some(poll_id),
            fd: self.context.as_raw_fd(),
            dispatch_to: Redispatcher::to_instance(self.id, EisClientAction::PollIn),
        });
    }

    fn arm_poll_out(&mut self, dispatcher: &mut Dispatcher) {
        if self.closing || self.poll_out_id.is_some() {
            return;
        }
        let poll_id = RingId::fresh();
        self.poll_out_id = Some(poll_id);
        dispatcher.dispatch(IoUringAction::PollOut {
            id: Some(poll_id),
            fd: self.context.as_raw_fd(),
            dispatch_to: Redispatcher::to_instance(self.id, EisClientAction::PollOut),
        });
    }

    fn cancel_polls(&mut self, dispatcher: &mut Dispatcher) {
        if let Some(poll_id) = self.poll_in_id.take() {
            dispatcher.dispatch(IoUringAction::PollRemove { target: poll_id });
        }
        if let Some(poll_id) = self.poll_out_id.take() {
            dispatcher.dispatch(IoUringAction::PollRemove { target: poll_id });
        }
    }

    fn flush_context(&mut self, dispatcher: &mut Dispatcher) -> bool {
        match self.context.flush() {
            Ok(()) => true,
            Err(err) => {
                let io_err = io::Error::from(err);
                if io_err.kind() == io::ErrorKind::WouldBlock {
                    self.arm_poll_out(dispatcher);
                    true
                } else {
                    log::warn!("eis session {} flush failed: {io_err}", self.session_id);
                    false
                }
            }
        }
    }

    fn accepts_sender_input(&mut self, state: &mut State, dispatcher: &Dispatcher) -> bool {
        if self.mode != EisSessionMode::Sender
            || state.session_lock.input_gated()
            || !state.session_active
            || dispatcher.shutdown_requested()
            || !state.seats.contains(self.seat_id)
        {
            return false;
        }
        self.forget_stale_buttons(state);
        true
    }

    fn forget_stale_buttons(&mut self, state: &State) {
        let seat_id = self.seat_id;
        self.held_buttons.retain(|button, press_id| {
            state
                .seats
                .get(seat_id)
                .and_then(|seat| seat.pointer_button_press_id(*button))
                == Some(*press_id)
        });
    }

    fn release_held_buttons(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        let held = std::mem::take(&mut self.held_buttons);
        if held.is_empty() || !state.seats.contains(self.seat_id) {
            return;
        }
        let now = InputTime::now();
        for (button, press_id) in held {
            if state
                .seats
                .get(self.seat_id)
                .and_then(|seat| seat.pointer_button_press_id(button))
                == Some(press_id)
            {
                seat::handle_pointer_button_at(state, dispatcher, self.seat_id, button, 0, now);
            }
        }
    }

    fn release_held_keys(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        let held = std::mem::take(&mut self.held_keys);
        if held.is_empty() || !state.seats.contains(self.seat_id) {
            return;
        }
        let now = InputTime::now();
        for key in held {
            seat::handle_keyboard_key_at(state, dispatcher, self.seat_id, key, 0, now);
        }
    }

    fn update_pointer_registration(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        has_pointer_device: bool,
    ) {
        if self.mode != EisSessionMode::Sender {
            return;
        }
        if has_pointer_device && !self.pointer_registered {
            self.pointer_registered = true;
            crate::seats::note_virtual_pointer(state, dispatcher, self.seat_id, true);
        } else if !has_pointer_device && self.pointer_registered {
            self.pointer_registered = false;
            crate::seats::note_virtual_pointer(state, dispatcher, self.seat_id, false);
        }
    }

    fn handle_bind(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        seat: &EisSeat,
        capabilities: BitFlags<DeviceCapability>,
    ) {
        let ClientPhase::Connected(connected) = &mut self.phase else {
            return;
        };

        let want_rel = self.pointer
            && (capabilities.contains(DeviceCapability::Pointer)
                || (!capabilities.contains(DeviceCapability::PointerAbsolute)
                    && capabilities
                        .intersects(DeviceCapability::Button | DeviceCapability::Scroll)));
        if want_rel && connected.device_pointer.is_none() {
            let dev_caps = capabilities
                & (DeviceCapability::Pointer | DeviceCapability::Button | DeviceCapability::Scroll);
            let device = seat.add_device(
                Some("eis-pointer"),
                eis::device::DeviceType::Virtual,
                dev_caps,
                |_| {},
            );
            device.resumed();
            if self.mode == EisSessionMode::Receiver {
                if let Some(sequence) = connected.emulating_sequence {
                    device.start_emulating(sequence);
                }
            }
            connected.device_pointer = Some(device);
        }

        let want_abs = self.pointer && capabilities.contains(DeviceCapability::PointerAbsolute);
        if want_abs && connected.device_pointer_absolute.is_none() {
            let layout = state.output_layout();
            let entries = layout.entries();
            let min_x = entries
                .iter()
                .map(|entry| entry.bounds.x)
                .min()
                .unwrap_or(0)
                .min(0);
            let min_y = entries
                .iter()
                .map(|entry| entry.bounds.y)
                .min()
                .unwrap_or(0)
                .min(0);
            connected.abs_region_origin = (min_x, min_y);

            let dev_caps = capabilities
                & (DeviceCapability::PointerAbsolute
                    | DeviceCapability::Button
                    | DeviceCapability::Scroll);
            let device = seat.add_device(
                Some("eis-pointer-absolute"),
                eis::device::DeviceType::Virtual,
                dev_caps,
                |device| {
                    for entry in entries {
                        let offset_x = (entry.bounds.x - min_x).max(0) as u32;
                        let offset_y = (entry.bounds.y - min_y).max(0) as u32;
                        let width = entry.bounds.width.max(0) as u32;
                        let height = entry.bounds.height.max(0) as u32;
                        let scale = state
                            .outputs
                            .try_get(entry.output_id)
                            .map_or(1.0, |output| output.scale.as_f64() as f32);
                        if device.device().version() >= 2 {
                            if let Some(output) = state.outputs.try_get(entry.output_id) {
                                if !output.name.is_empty() {
                                    device.device().region_mapping_id(&output.name);
                                }
                            }
                        }
                        device
                            .device()
                            .region(offset_x, offset_y, width, height, scale);
                    }
                },
            );
            device.resumed();
            if self.mode == EisSessionMode::Receiver {
                if let Some(sequence) = connected.emulating_sequence {
                    device.start_emulating(sequence);
                }
            }
            connected.device_pointer_absolute = Some(device);
        }

        let want_kbd = self.keyboard && capabilities.contains(DeviceCapability::Keyboard);
        if want_kbd && connected.device_keyboard.is_none() {
            let keymap = state.xkb.keymap_blob();
            let keymap_fd = keymap.fd.rc();
            let keymap_size = keymap.fd.len() as u32;
            let device = seat.add_device(
                Some("eis-keyboard"),
                eis::device::DeviceType::Virtual,
                DeviceCapability::Keyboard.into(),
                |device| {
                    if let Some(kbd) = device.interface::<eis::Keyboard>() {
                        kbd.keymap(eis::keyboard::KeymapType::Xkb, keymap_size, keymap_fd.as_fd());
                    }
                },
            );
            device.resumed();
            if self.mode == EisSessionMode::Receiver {
                if let Some(sequence) = connected.emulating_sequence {
                    device.start_emulating(sequence);
                }
            }
            connected.device_keyboard = Some(device);
        }

        let has_pointer =
            connected.device_pointer.is_some() || connected.device_pointer_absolute.is_some();
        self.update_pointer_registration(state, dispatcher, has_pointer);
    }

    fn handle_device_closed(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        device: &EisDevice,
    ) {
        device.remove();
        let (has_pointer, has_keyboard) = {
            let ClientPhase::Connected(connected) = &mut self.phase else {
                return;
            };
            if connected.device_pointer.as_ref() == Some(device) {
                connected.device_pointer = None;
            }
            if connected.device_pointer_absolute.as_ref() == Some(device) {
                connected.device_pointer_absolute = None;
            }
            if connected.device_keyboard.as_ref() == Some(device) {
                connected.device_keyboard = None;
            }
            (
                connected.device_pointer.is_some() || connected.device_pointer_absolute.is_some(),
                connected.device_keyboard.is_some(),
            )
        };
        if !has_pointer {
            self.release_held_buttons(state, dispatcher);
            self.update_pointer_registration(state, dispatcher, false);
        }
        if !has_keyboard {
            self.release_held_keys(state, dispatcher);
        }
    }

    fn handle_eis_request(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        req: EisRequest,
    ) -> bool {
        match req {
            EisRequest::Disconnect => return false,
            EisRequest::Bind(bind) => {
                self.handle_bind(state, dispatcher, &bind.seat, bind.capabilities);
            }
            EisRequest::DeviceClosed(closed) => {
                self.handle_device_closed(state, dispatcher, &closed.device);
            }
            EisRequest::RequestDevice(_)
            | EisRequest::Ready(_)
            | EisRequest::DeviceStartEmulating(_)
            | EisRequest::DeviceStopEmulating(_) => {}
            EisRequest::PointerMotion(ev) => {
                if !self.accepts_sender_input(state, dispatcher) {
                    return true;
                }
                let input_time = event_input_time(ev.time);
                seat::record_real_input(state, dispatcher, self.seat_id);
                crate::output_power::wake_on_input(state, dispatcher);
                let (dx, dy) = (f64::from(ev.dx), f64::from(ev.dy));
                seat::handle_pointer_motion(
                    state,
                    dispatcher,
                    self.seat_id,
                    dx,
                    dy,
                    dx,
                    dy,
                    input_time.msec(),
                    input_time.usec(),
                );
            }
            EisRequest::PointerMotionAbsolute(ev) => {
                if !self.accepts_sender_input(state, dispatcher) {
                    return true;
                }
                let origin = match &self.phase {
                    ClientPhase::Connected(connected) => connected.abs_region_origin,
                    _ => (0, 0),
                };
                let input_time = event_input_time(ev.time);
                seat::record_real_input(state, dispatcher, self.seat_id);
                crate::output_power::wake_on_input(state, dispatcher);
                let x = f64::from(ev.dx_absolute) + f64::from(origin.0);
                let y = f64::from(ev.dy_absolute) + f64::from(origin.1);
                seat::handle_pointer_motion_absolute_at(
                    state,
                    dispatcher,
                    self.seat_id,
                    x,
                    y,
                    input_time,
                );
            }
            EisRequest::Button(ev) => {
                let pressed = ev.state == eis::button::ButtonState::Press;
                if !self.accepts_sender_input(state, dispatcher) {
                    if !pressed {
                        self.held_buttons.remove(&ev.button);
                    }
                    return true;
                }
                let input_time = event_input_time(ev.time);
                if pressed {
                    if self.held_buttons.contains_key(&ev.button)
                        || state.seats[self.seat_id].pointer_button_pressed(ev.button)
                    {
                        return true;
                    }
                    seat::record_real_input(state, dispatcher, self.seat_id);
                    crate::output_power::wake_on_input(state, dispatcher);
                    seat::handle_pointer_button_at(
                        state,
                        dispatcher,
                        self.seat_id,
                        ev.button,
                        1,
                        input_time,
                    );
                    if let Some(press_id) =
                        state.seats[self.seat_id].pointer_button_press_id(ev.button)
                    {
                        self.held_buttons.insert(ev.button, press_id);
                    }
                } else {
                    let Some(press_id) = self.held_buttons.remove(&ev.button) else {
                        return true;
                    };
                    if state
                        .seats
                        .get(self.seat_id)
                        .and_then(|seat| seat.pointer_button_press_id(ev.button))
                        != Some(press_id)
                    {
                        return true;
                    }
                    seat::record_real_input(state, dispatcher, self.seat_id);
                    seat::handle_pointer_button_at(
                        state,
                        dispatcher,
                        self.seat_id,
                        ev.button,
                        0,
                        input_time,
                    );
                }
            }
            EisRequest::ScrollDelta(ev) => {
                self.pending_scroll.add_delta(ev.dx, ev.dy);
            }
            EisRequest::ScrollDiscrete(ev) => {
                self.pending_scroll
                    .add_discrete(ev.discrete_dx, ev.discrete_dy);
            }
            EisRequest::ScrollStop(ev) => {
                self.pending_scroll.stop(ev.x, ev.y);
            }
            EisRequest::ScrollCancel(ev) => {
                self.pending_scroll.stop(ev.x, ev.y);
            }
            EisRequest::Frame(frame) => {
                let input_time = event_input_time(frame.time);
                let Some(scroll_frame) = self.pending_scroll.take_frame(input_time) else {
                    return true;
                };
                if !self.accepts_sender_input(state, dispatcher) {
                    return true;
                }
                seat::record_real_input(state, dispatcher, self.seat_id);
                crate::output_power::wake_on_input(state, dispatcher);
                seat::handle_pointer_scroll(state, dispatcher, self.seat_id, scroll_frame);
            }
            EisRequest::KeyboardKey(ev) => {
                let pressed = ev.state == eis::keyboard::KeyState::Press;
                if !self.accepts_sender_input(state, dispatcher) {
                    if !pressed {
                        self.held_keys.remove(&ev.key);
                    }
                    return true;
                }
                let input_time = event_input_time(ev.time);
                if pressed {
                    if self.held_keys.contains(&ev.key)
                        || state.seats[self.seat_id]
                            .keyboard
                            .pressed_keys()
                            .to_u32s()
                            .contains(&ev.key)
                    {
                        return true;
                    }
                    self.held_keys.insert(ev.key);
                    seat::record_real_input(state, dispatcher, self.seat_id);
                    crate::output_power::wake_on_input(state, dispatcher);
                    seat::handle_keyboard_key_at(
                        state,
                        dispatcher,
                        self.seat_id,
                        ev.key,
                        1,
                        input_time,
                    );
                } else {
                    if !self.held_keys.remove(&ev.key) {
                        return true;
                    }
                    seat::record_real_input(state, dispatcher, self.seat_id);
                    seat::handle_keyboard_key_at(
                        state,
                        dispatcher,
                        self.seat_id,
                        ev.key,
                        0,
                        input_time,
                    );
                }
            }
            EisRequest::TouchDown(_)
            | EisRequest::TouchUp(_)
            | EisRequest::TouchMotion(_)
            | EisRequest::TouchCancel(_)
            | EisRequest::TextKeysym(_)
            | EisRequest::TextUtf8(_) => {}
        }
        true
    }

    fn process_pending_requests(&mut self, state: &mut State, dispatcher: &mut Dispatcher) -> bool {
        while let Some(pending) = self.context.pending_request() {
            match pending {
                PendingRequestResult::Request(request) => match &mut self.phase {
                    ClientPhase::Uninitialized => return false,
                    ClientPhase::Handshake(handshaker) => {
                        let resp = match handshaker.handle_request(request) {
                            Ok(Some(resp)) => resp,
                            Ok(None) => continue,
                            Err(err) => {
                                log::warn!(
                                    "eis session {} handshake failed: {err}",
                                    self.session_id
                                );
                                return false;
                            }
                        };
                        let expected = self.expected_context_type();
                        if resp.context_type != expected {
                            log::warn!(
                                "eis session {} context_type {:?} does not match {:?}",
                                self.session_id,
                                resp.context_type,
                                self.mode
                            );
                            resp.connection.disconnected(
                                1,
                                eis::connection::DisconnectReason::Mode,
                                Some("context_type mismatch"),
                            );
                            let _ = self.context.flush();
                            return false;
                        }
                        let converter = EisRequestConverter::new(&self.context, resp, 1);
                        let conn = converter.handle().clone();
                        if !conn.has_interface("ei_seat") || !conn.has_interface("ei_device") {
                            conn.disconnected(
                                eis::connection::DisconnectReason::Protocol,
                                Some("Need `ei_seat` and `ei_device`"),
                            );
                            return false;
                        }
                        let caps = self.advertised_capabilities(&conn);
                        let seat_name = state
                            .seats
                            .get(self.seat_id)
                            .map_or("seat0", |seat| seat.name());
                        let eis_seat = conn.add_seat(Some(seat_name), caps);
                        self.phase = ClientPhase::Connected(ConnectedState {
                            converter,
                            eis_seat,
                            device_pointer: None,
                            device_pointer_absolute: None,
                            device_keyboard: None,
                            abs_region_origin: (0, 0),
                            emulating_sequence: None,
                        });
                    }
                    ClientPhase::Connected(connected) => {
                        if let Err(err) = connected.converter.handle_request(request) {
                            let reason = if matches!(
                                err,
                                reis::Error::Request(
                                    reis::request::RequestError::InvalidCapabilities
                                )
                            ) {
                                eis::connection::DisconnectReason::Value
                            } else {
                                eis::connection::DisconnectReason::Protocol
                            };
                            connected
                                .converter
                                .handle()
                                .disconnected(reason, Some(&err.to_string()));
                            return false;
                        }
                        let mut drained = Vec::new();
                        while let Some(req) = connected.converter.next_request() {
                            drained.push(req);
                        }
                        for req in drained {
                            if !self.handle_eis_request(state, dispatcher, req) {
                                return false;
                            }
                        }
                    }
                },
                PendingRequestResult::ParseError(err) => {
                    log::warn!("eis session {} parse error: {err}", self.session_id);
                    if let ClientPhase::Connected(connected) = &self.phase {
                        connected.converter.handle().disconnected(
                            eis::connection::DisconnectReason::Protocol,
                            Some(&err.to_string()),
                        );
                    }
                    return false;
                }
                PendingRequestResult::InvalidObject(object_id) => {
                    if let ClientPhase::Connected(connected) = &self.phase {
                        let conn = connected.converter.handle();
                        conn.connection()
                            .invalid_object(conn.last_serial(), object_id);
                    } else {
                        log::warn!(
                            "eis session {} invalid object {object_id} during handshake",
                            self.session_id
                        );
                        return false;
                    }
                }
            }
        }
        true
    }

    fn start_emulating(&mut self, dispatcher: &mut Dispatcher, sequence: u32) -> bool {
        if self.mode != EisSessionMode::Receiver {
            return true;
        }
        let ClientPhase::Connected(connected) = &mut self.phase else {
            return true;
        };
        connected.emulating_sequence = Some(sequence);
        for device in [
            connected.device_pointer.as_ref(),
            connected.device_pointer_absolute.as_ref(),
            connected.device_keyboard.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            device.start_emulating(sequence);
        }
        self.flush_context(dispatcher)
    }

    fn stop_emulating(&mut self, dispatcher: &mut Dispatcher) -> bool {
        if self.mode != EisSessionMode::Receiver {
            return true;
        }
        let ClientPhase::Connected(connected) = &mut self.phase else {
            return true;
        };
        if connected.emulating_sequence.take().is_none() {
            return true;
        }
        for device in [
            connected.device_pointer.as_ref(),
            connected.device_pointer_absolute.as_ref(),
            connected.device_keyboard.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            device.stop_emulating();
        }
        self.flush_context(dispatcher)
    }

    fn forward_motion(
        &mut self,
        dispatcher: &mut Dispatcher,
        dx: f64,
        dy: f64,
        time_usec: u64,
    ) -> bool {
        if self.mode != EisSessionMode::Receiver {
            return true;
        }
        let ClientPhase::Connected(connected) = &self.phase else {
            return true;
        };
        if connected.emulating_sequence.is_none() {
            return true;
        }
        let Some(device) = connected.device_pointer.as_ref() else {
            return true;
        };
        let Some(ei_ptr) = device.interface::<eis::Pointer>() else {
            return true;
        };
        ei_ptr.motion_relative(dx as f32, dy as f32);
        device.frame(time_usec);
        self.flush_context(dispatcher)
    }

    fn forward_button(
        &mut self,
        dispatcher: &mut Dispatcher,
        button: u32,
        pressed: bool,
        time_usec: u64,
    ) -> bool {
        if self.mode != EisSessionMode::Receiver {
            return true;
        }
        let ClientPhase::Connected(connected) = &self.phase else {
            return true;
        };
        if connected.emulating_sequence.is_none() {
            return true;
        }
        let Some(device) = connected
            .device_pointer
            .as_ref()
            .filter(|dev| dev.has_capability(DeviceCapability::Button))
            .or_else(|| {
                connected
                    .device_pointer_absolute
                    .as_ref()
                    .filter(|dev| dev.has_capability(DeviceCapability::Button))
            })
        else {
            return true;
        };
        let Some(ei_btn) = device.interface::<eis::Button>() else {
            return true;
        };
        let state = if pressed {
            eis::button::ButtonState::Press
        } else {
            eis::button::ButtonState::Released
        };
        ei_btn.button(button, state);
        device.frame(time_usec);
        self.flush_context(dispatcher)
    }

    fn forward_scroll(&mut self, dispatcher: &mut Dispatcher, frame: &PointerScrollFrame) -> bool {
        if self.mode != EisSessionMode::Receiver {
            return true;
        }
        let ClientPhase::Connected(connected) = &self.phase else {
            return true;
        };
        if connected.emulating_sequence.is_none() {
            return true;
        }
        let Some(device) = connected
            .device_pointer
            .as_ref()
            .filter(|dev| dev.has_capability(DeviceCapability::Scroll))
            .or_else(|| {
                connected
                    .device_pointer_absolute
                    .as_ref()
                    .filter(|dev| dev.has_capability(DeviceCapability::Scroll))
            })
        else {
            return true;
        };
        let Some(ei_scroll) = device.interface::<eis::Scroll>() else {
            return true;
        };

        let (mut dx, mut dy) = (0.0f32, 0.0f32);
        let (mut dx120, mut dy120) = (0i32, 0i32);
        let (mut has_continuous, mut has_discrete) = (false, false);
        let (mut stop_x, mut stop_y) = (0u32, 0u32);

        if let Some(change) = frame.horizontal {
            match change {
                PointerAxisChange::Stop => stop_x = 1,
                PointerAxisChange::Scroll { value, discrete, value120, .. } => {
                    if let Some(v120) = value120.or_else(|| discrete.map(|d| d.saturating_mul(120)))
                    {
                        dx120 = v120;
                        has_discrete = true;
                    } else {
                        dx = value;
                        has_continuous = true;
                    }
                }
            }
        }
        if let Some(change) = frame.vertical {
            match change {
                PointerAxisChange::Stop => stop_y = 1,
                PointerAxisChange::Scroll { value, discrete, value120, .. } => {
                    if let Some(v120) = value120.or_else(|| discrete.map(|d| d.saturating_mul(120)))
                    {
                        dy120 = v120;
                        has_discrete = true;
                    } else {
                        dy = value;
                        has_continuous = true;
                    }
                }
            }
        }

        if has_discrete {
            ei_scroll.scroll_discrete(dx120, dy120);
        }
        if has_continuous {
            ei_scroll.scroll(dx, dy);
        }
        if stop_x != 0 || stop_y != 0 {
            ei_scroll.scroll_stop(stop_x, stop_y, 0);
        }
        if !has_discrete && !has_continuous && stop_x == 0 && stop_y == 0 {
            return true;
        }
        device.frame(frame.time.usec());
        self.flush_context(dispatcher)
    }

    fn forward_key(
        &mut self,
        dispatcher: &mut Dispatcher,
        key: u32,
        pressed: bool,
        mods: Option<KeyboardModifiers>,
        time_usec: u64,
    ) -> bool {
        if self.mode != EisSessionMode::Receiver {
            return true;
        }
        let ClientPhase::Connected(connected) = &self.phase else {
            return true;
        };
        if connected.emulating_sequence.is_none() {
            return true;
        }
        let Some(device) = connected.device_keyboard.as_ref() else {
            return true;
        };
        let Some(ei_kbd) = device.interface::<eis::Keyboard>() else {
            return true;
        };
        let key_state = if pressed {
            eis::keyboard::KeyState::Press
        } else {
            eis::keyboard::KeyState::Released
        };
        ei_kbd.key(key, key_state);
        device.frame(time_usec);
        if let Some(mods) = mods {
            // `ei_keyboard.modifiers` puts `locked` before `latched`.
            connected.converter.handle().with_next_serial(|serial| {
                ei_kbd.modifiers(
                    serial,
                    mods.mods_depressed,
                    mods.mods_locked,
                    mods.mods_latched,
                    mods.group,
                );
            });
        }
        self.flush_context(dispatcher)
    }

    fn cleanup(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.cancel_polls(dispatcher);
        crate::eis::barriers::unregister_session(state, self.session_id, dispatcher);
        self.release_held_buttons(state, dispatcher);
        self.release_held_keys(state, dispatcher);
        if self.pointer_registered {
            self.pointer_registered = false;
            crate::seats::note_virtual_pointer(state, dispatcher, self.seat_id, false);
        }
        if self.transient_seat {
            self.transient_seat = false;
            crate::seats::remove_eis_transient_seat(state, dispatcher, self.seat_id);
        }
    }

    fn disconnect(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        if self.closing {
            return;
        }
        self.cleanup(state, dispatcher);
        dispatcher.dispatch_to(
            self.control_conn,
            EisControlConnAction::SessionClosed { session_id: self.session_id },
        );
        dispatcher.stop_model(self.id);
    }
}

fn event_input_time(time_usec: u64) -> InputTime {
    if time_usec != 0 {
        InputTime::from_usec(time_usec)
    } else {
        InputTime::now()
    }
}

impl Model for EisClient {
    type State = State;
    type Action = EisClientAction;

    const START: Option<Self::Action> = Some(EisClientAction::Start);
    const STOP: Option<Self::Action> = Some(EisClientAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> Result<(), ModelFailure> {
        match action {
            EisClientAction::Start => {
                if self.closing {
                    return Ok(());
                }
                self.phase = ClientPhase::Handshake(EisHandshaker::new(&self.context, 1));
                if !self.flush_context(dispatcher) {
                    self.disconnect(state, dispatcher);
                    return Ok(());
                }
                self.arm_poll_in(dispatcher);
            }
            EisClientAction::PollIn(result) => {
                if self.closing {
                    return Ok(());
                }
                if let Err(err) = result {
                    self.poll_in_id = None;
                    log::warn!("eis session {} poll failed: {err}", self.session_id);
                    self.disconnect(state, dispatcher);
                    return Ok(());
                }
                match self.context.read() {
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(err) => {
                        log::debug!("eis session {} read closed: {err}", self.session_id);
                        self.disconnect(state, dispatcher);
                        return Ok(());
                    }
                }
                if !self.process_pending_requests(state, dispatcher) {
                    self.disconnect(state, dispatcher);
                    return Ok(());
                }
                if !self.flush_context(dispatcher) {
                    self.disconnect(state, dispatcher);
                    return Ok(());
                }
            }
            EisClientAction::PollOut(result) => {
                self.poll_out_id = None;
                if self.closing {
                    return Ok(());
                }
                if let Err(err) = result {
                    log::warn!("eis session {} pollout failed: {err}", self.session_id);
                    self.disconnect(state, dispatcher);
                    return Ok(());
                }
                if !self.flush_context(dispatcher) {
                    self.disconnect(state, dispatcher);
                    return Ok(());
                }
            }
            EisClientAction::StartEmulating { sequence } => {
                if !self.closing && !self.start_emulating(dispatcher, sequence) {
                    self.disconnect(state, dispatcher);
                }
            }
            EisClientAction::StopEmulating => {
                if !self.closing && !self.stop_emulating(dispatcher) {
                    self.disconnect(state, dispatcher);
                }
            }
            EisClientAction::ForwardMotion { dx, dy, time_usec } => {
                if !self.closing && !self.forward_motion(dispatcher, dx, dy, time_usec) {
                    self.disconnect(state, dispatcher);
                }
            }
            EisClientAction::ForwardButton { button, pressed, time_usec } => {
                if !self.closing && !self.forward_button(dispatcher, button, pressed, time_usec) {
                    self.disconnect(state, dispatcher);
                }
            }
            EisClientAction::ForwardScroll { frame } => {
                if !self.closing && !self.forward_scroll(dispatcher, &frame) {
                    self.disconnect(state, dispatcher);
                }
            }
            EisClientAction::ForwardKey { key, pressed, mods, time_usec } => {
                if !self.closing && !self.forward_key(dispatcher, key, pressed, mods, time_usec) {
                    self.disconnect(state, dispatcher);
                }
            }
            EisClientAction::Stop => {
                if !self.closing {
                    if let ClientPhase::Connected(connected) = &self.phase {
                        connected
                            .converter
                            .handle()
                            .disconnected(eis::connection::DisconnectReason::Disconnected, None);
                    }
                }
                self.cleanup(state, dispatcher);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use reis::{
        ei,
        event::{Device as EiDevice, EiEvent, EiEventConverter},
        handshake::EiHandshaker,
        request::DeviceCapability,
    };

    use crate::{
        session_lock::SessionLockPhase,
        test_support::{state_for_tests, test_output_drm0_wh, test_output_drm1_crtc},
    };

    use super::*;

    struct TestEiPeer {
        ctx: ei::Context,
        conv: EiEventConverter,
        devices: Vec<EiDevice>,
        last_serial: u32,
    }

    impl TestEiPeer {
        fn connect(
            server: &mut EisClient,
            client_stream: UnixStream,
            state: &mut State,
            dispatcher: &mut Dispatcher,
            context_type: ei::handshake::ContextType,
            bind_caps: BitFlags<DeviceCapability>,
        ) -> Self {
            server
                .process(state, EisClientAction::Start, dispatcher)
                .unwrap();

            let ctx = ei::Context::new(client_stream).unwrap();
            let mut handshaker = EiHandshaker::new("test-ei-client", context_type);
            let mut conv: Option<EiEventConverter> = None;
            let mut devices = Vec::new();
            let mut last_serial = 0;

            for _ in 0..8 {
                match ctx.read() {
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                    Err(err) => panic!("unexpected client read error: {err}"),
                }
                while let Some(pending) = ctx.pending_event() {
                    let event = match pending {
                        PendingRequestResult::Request(event) => event,
                        other => panic!("unexpected pending event: {other:?}"),
                    };
                    if let Some(c) = &mut conv {
                        c.handle_event(event).unwrap();
                    } else if let Some(resp) = handshaker.handle_event(event).unwrap() {
                        last_serial = resp.serial;
                        conv = Some(EiEventConverter::new(&ctx, resp));
                    }
                }
                let _ = ctx.flush();

                if let Some(c) = &mut conv {
                    while let Some(ev) = c.next_event() {
                        match ev {
                            EiEvent::SeatAdded(added) => {
                                added.seat.bind_capabilities(bind_caps);
                                ctx.flush().unwrap();
                            }
                            EiEvent::DeviceAdded(added) => {
                                devices.push(added.device);
                            }
                            EiEvent::DeviceResumed(resumed) => {
                                last_serial = resumed.serial;
                            }
                            EiEvent::Disconnected(disc) => {
                                panic!("unexpected disconnect: {:?}", disc);
                            }
                            _ => {}
                        }
                    }
                }

                if !devices.is_empty() && !server.closing {
                    break;
                }
                server
                    .process(state, EisClientAction::PollIn(Ok(PollCompleted {})), dispatcher)
                    .unwrap();
                if server.closing {
                    break;
                }
            }

            Self {
                ctx,
                conv: conv.expect("handshake should complete"),
                devices,
                last_serial,
            }
        }

        fn pump_events(&mut self) -> Vec<EiEvent> {
            match self.ctx.read() {
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("unexpected read error: {err}"),
            }
            while let Some(pending) = self.ctx.pending_event() {
                if let PendingRequestResult::Request(event) = pending {
                    self.conv.handle_event(event).unwrap();
                }
            }
            let mut out = Vec::new();
            while let Some(ev) = self.conv.next_event() {
                out.push(ev);
            }
            out
        }
    }

    #[test]
    fn sender_handshake_bind_injects_input_respects_lock_and_releases_buttons_on_drop() {
        let mut state = state_for_tests();
        state.insert_output(test_output_drm0_wh(1920, 1080));
        let mut dispatcher = Dispatcher::default();

        let (server_stream, client_stream) = UnixStream::pair().unwrap();
        let client_id = EisClientId::from(1);
        let mut eis_client = EisClient::new(
            client_id,
            1,
            EisControlConnId::from(1),
            EisSessionMode::Sender,
            true,
            true,
            SeatId::SEAT0,
            false,
            server_stream,
        )
        .unwrap();

        let bind_caps = DeviceCapability::Pointer
            | DeviceCapability::Button
            | DeviceCapability::Scroll
            | DeviceCapability::Keyboard;
        let peer = TestEiPeer::connect(
            &mut eis_client,
            client_stream,
            &mut state,
            &mut dispatcher,
            ei::handshake::ContextType::Sender,
            bind_caps,
        );
        assert!(state.seats[SeatId::SEAT0].has_pointer());

        let ptr_dev = peer
            .devices
            .iter()
            .find(|dev| dev.has_capability(DeviceCapability::Pointer))
            .expect("pointer device");
        let ei_ptr = ptr_dev.interface::<ei::Pointer>().unwrap();
        let ei_btn = ptr_dev.interface::<ei::Button>().unwrap();
        let ei_scroll = ptr_dev.interface::<ei::Scroll>().unwrap();

        ptr_dev.device().start_emulating(peer.last_serial, 1);
        ei_ptr.motion_relative(120.0, 80.0);
        ei_btn.button(272, ei::button::ButtonState::Press);
        ei_scroll.scroll(0.0, 15.0);
        ptr_dev.device().frame(peer.last_serial, 10_000);
        peer.ctx.flush().unwrap();

        eis_client
            .process(&mut state, EisClientAction::PollIn(Ok(PollCompleted {})), &mut dispatcher)
            .unwrap();

        assert_eq!(state.seats[SeatId::SEAT0].pointer_position(), (120.0, 80.0));
        assert!(state.seats[SeatId::SEAT0].pointer_button_pressed(272));

        // While session_lock is locked, injected EIS input must be ignored.
        state
            .session_lock
            .set_phase_for_tests(SessionLockPhase::Locked);
        ei_ptr.motion_relative(200.0, 200.0);
        ptr_dev.device().frame(peer.last_serial, 20_000);
        peer.ctx.flush().unwrap();
        eis_client
            .process(&mut state, EisClientAction::PollIn(Ok(PollCompleted {})), &mut dispatcher)
            .unwrap();
        assert_eq!(state.seats[SeatId::SEAT0].pointer_position(), (120.0, 80.0));

        // Dropping the client closes the socket; held buttons must release and virtual pointer must unregister.
        state
            .session_lock
            .set_phase_for_tests(SessionLockPhase::Unlocked);
        drop(peer);
        eis_client
            .process(&mut state, EisClientAction::PollIn(Ok(PollCompleted {})), &mut dispatcher)
            .unwrap();
        assert!(eis_client.closing);
        assert!(!state.seats[SeatId::SEAT0].pointer_button_pressed(272));
        assert!(!state.seats[SeatId::SEAT0].has_pointer());
        assert!(dispatcher.test_has_queued_action::<EisControlConnAction>(|action| matches!(
            action,
            EisControlConnAction::SessionClosed { session_id: 1 }
        )));
    }

    #[test]
    fn sender_context_type_mismatch_disconnects_client() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (server_stream, client_stream) = UnixStream::pair().unwrap();
        let mut eis_client = EisClient::new(
            EisClientId::from(2),
            2,
            EisControlConnId::from(1),
            EisSessionMode::Sender,
            true,
            false,
            SeatId::SEAT0,
            false,
            server_stream,
        )
        .unwrap();

        eis_client
            .process(&mut state, EisClientAction::Start, &mut dispatcher)
            .unwrap();

        let ctx = ei::Context::new(client_stream).unwrap();
        let mut handshaker = EiHandshaker::new("wrong-mode", ei::handshake::ContextType::Receiver);
        ctx.read().unwrap();
        while let Some(PendingRequestResult::Request(ev)) = ctx.pending_event() {
            assert!(handshaker.handle_event(ev).unwrap().is_none());
        }
        ctx.flush().unwrap();

        eis_client
            .process(&mut state, EisClientAction::PollIn(Ok(PollCompleted {})), &mut dispatcher)
            .unwrap();
        assert!(eis_client.closing);

        ctx.read().unwrap();
        let mut disconnected_reason = None;
        while let Some(PendingRequestResult::Request(ev)) = ctx.pending_event() {
            if let Ok(Some(resp)) = handshaker.handle_event(ev) {
                let mut conv = EiEventConverter::new(&ctx, resp);
                while let Some(PendingRequestResult::Request(ev2)) = ctx.pending_event() {
                    conv.handle_event(ev2).unwrap();
                }
                while let Some(high) = conv.next_event() {
                    if let EiEvent::Disconnected(d) = high {
                        disconnected_reason = Some(d.reason);
                    }
                }
                break;
            }
        }
        assert_eq!(disconnected_reason, Some(ei::connection::DisconnectReason::Mode));
    }

    #[test]
    fn sender_absolute_regions_normalize_negative_origins_and_keyboard_releases_on_stop() {
        let mut state = state_for_tests();
        // Left output starts at x = -1000, right output at x = 0.
        state.insert_output(test_output_drm1_crtc(1, -1000, 0, 1000, 600));
        state.insert_output(test_output_drm1_crtc(2, 0, 0, 1200, 800));
        let mut dispatcher = Dispatcher::default();

        let seat_id =
            crate::seats::create_eis_transient_seat(&mut state, &mut dispatcher, 99).unwrap();
        let (server_stream, client_stream) = UnixStream::pair().unwrap();
        let mut eis_client = EisClient::new(
            EisClientId::from(99),
            99,
            EisControlConnId::from(1),
            EisSessionMode::Sender,
            true,
            true,
            seat_id,
            true,
            server_stream,
        )
        .unwrap();

        let mut peer = TestEiPeer::connect(
            &mut eis_client,
            client_stream,
            &mut state,
            &mut dispatcher,
            ei::handshake::ContextType::Sender,
            DeviceCapability::PointerAbsolute
                | DeviceCapability::Button
                | DeviceCapability::Keyboard,
        );

        let abs_dev = peer
            .devices
            .iter()
            .find(|dev| dev.has_capability(DeviceCapability::PointerAbsolute))
            .expect("absolute pointer device");
        assert_eq!(abs_dev.regions().len(), 2);
        assert_eq!(abs_dev.regions()[0].x, 0);
        assert_eq!(abs_dev.regions()[0].width, 1000);
        assert_eq!(abs_dev.regions()[0].mapping_id.as_deref(), Some("output-1"));
        assert_eq!(abs_dev.regions()[1].x, 1000);
        assert_eq!(abs_dev.regions()[1].width, 1200);
        assert_eq!(abs_dev.regions()[1].mapping_id.as_deref(), Some("output-2"));

        let kbd_dev = peer
            .devices
            .iter()
            .find(|dev| dev.has_capability(DeviceCapability::Keyboard))
            .expect("keyboard device");
        assert!(kbd_dev.keymap().is_some());

        // Sync roundtrip must receive callback.done without stalling.
        let cb = peer.conv.connection().connection().sync(1);
        let synced = std::rc::Rc::new(std::cell::Cell::new(false));
        let synced_flag = synced.clone();
        peer.conv
            .add_callback_handler(cb, move |_| synced_flag.set(true));

        let ei_abs = abs_dev.interface::<ei::PointerAbsolute>().unwrap();
        let ei_kbd = kbd_dev.interface::<ei::Keyboard>().unwrap();
        // Send (250, 100) in normalized region coords -> maps to (-750, 100) in global layout.
        ei_abs.motion_absolute(250.0, 100.0);
        abs_dev.device().frame(peer.last_serial, 30_000);
        ei_kbd.key(30, ei::keyboard::KeyState::Press);
        kbd_dev.device().frame(peer.last_serial, 30_000);
        peer.ctx.flush().unwrap();

        eis_client
            .process(&mut state, EisClientAction::PollIn(Ok(PollCompleted {})), &mut dispatcher)
            .unwrap();
        let _ = peer.pump_events();
        assert!(synced.get());
        assert_eq!(state.seats[seat_id].pointer_position(), (-750.0, 100.0));
        assert!(state.seats[seat_id]
            .keyboard
            .pressed_keys()
            .to_u32s()
            .contains(&30));

        // Stopping the EIS client removes the transient seat cleanly.
        eis_client
            .process(&mut state, EisClientAction::Stop, &mut dispatcher)
            .unwrap();
        assert!(!state.seats.contains(seat_id));
    }

    #[test]
    fn receiver_forwards_motion_button_scroll_and_keyboard_with_modifiers() {
        let mut state = state_for_tests();
        state.insert_output(test_output_drm0_wh(1920, 1080));
        let mut dispatcher = Dispatcher::default();

        let (server_stream, client_stream) = UnixStream::pair().unwrap();
        let mut eis_client = EisClient::new(
            EisClientId::from(100),
            100,
            EisControlConnId::from(1),
            EisSessionMode::Receiver,
            true,
            true,
            SeatId::SEAT0,
            false,
            server_stream,
        )
        .unwrap();

        let bind_caps = DeviceCapability::Pointer
            | DeviceCapability::Button
            | DeviceCapability::Scroll
            | DeviceCapability::Keyboard;
        let mut peer = TestEiPeer::connect(
            &mut eis_client,
            client_stream,
            &mut state,
            &mut dispatcher,
            ei::handshake::ContextType::Receiver,
            bind_caps,
        );

        eis_client
            .process(&mut state, EisClientAction::StartEmulating { sequence: 7 }, &mut dispatcher)
            .unwrap();
        eis_client
            .process(
                &mut state,
                EisClientAction::ForwardMotion { dx: 12.5, dy: -3.5, time_usec: 1000 },
                &mut dispatcher,
            )
            .unwrap();
        eis_client
            .process(
                &mut state,
                EisClientAction::ForwardButton { button: 272, pressed: true, time_usec: 2000 },
                &mut dispatcher,
            )
            .unwrap();
        eis_client
            .process(
                &mut state,
                EisClientAction::ForwardScroll {
                    frame: PointerScrollFrame {
                        time: InputTime::from_usec(3000),
                        source: PointerScrollSource::Wheel,
                        vertical: Some(PointerAxisChange::Scroll {
                            value: 15.0,
                            discrete: Some(1),
                            value120: Some(120),
                            relative_direction: Some(PointerScrollDirection::Identical),
                        }),
                        horizontal: Some(PointerAxisChange::Stop),
                    },
                },
                &mut dispatcher,
            )
            .unwrap();
        eis_client
            .process(
                &mut state,
                EisClientAction::ForwardKey {
                    key: 29,
                    pressed: true,
                    mods: Some(KeyboardModifiers {
                        mods_depressed: 4,
                        mods_latched: 1,
                        mods_locked: 2,
                        group: 3,
                    }),
                    time_usec: 4000,
                },
                &mut dispatcher,
            )
            .unwrap();
        eis_client
            .process(&mut state, EisClientAction::StopEmulating, &mut dispatcher)
            .unwrap();

        let events = peer.pump_events();
        assert!(events
            .iter()
            .any(|ev| matches!(ev, EiEvent::DeviceStartEmulating(s) if s.sequence == 7)));
        assert!(events
            .iter()
            .any(|ev| matches!(ev, EiEvent::PointerMotion(m) if m.dx == 12.5 && m.dy == -3.5)));
        assert!(events.iter().any(|ev| matches!(
            ev,
            EiEvent::Button(b) if b.button == 272 && b.state == ei::button::ButtonState::Press
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            EiEvent::ScrollDiscrete(s) if s.discrete_dx == 0 && s.discrete_dy == 120
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            EiEvent::ScrollStop(s) if s.x && !s.y
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            EiEvent::KeyboardKey(k) if k.key == 29 && k.state == ei::keyboard::KeyState::Press
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            EiEvent::KeyboardModifiers(m)
                if m.depressed == 4 && m.locked == 2 && m.latched == 1 && m.group == 3
        )));
        assert!(events
            .iter()
            .any(|ev| matches!(ev, EiEvent::DeviceStopEmulating(_))));
    }
}
