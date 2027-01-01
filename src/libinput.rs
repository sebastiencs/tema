use std::{
    collections::{BTreeMap, BTreeSet},
    os::fd::{AsRawFd, OwnedFd},
    path::Path,
    sync::{Arc, Mutex},
};

use input::{
    event::{
        gesture::{
            GestureEndEvent, GestureEvent, GestureEventCoordinates, GestureEventTrait,
            GestureHoldEvent, GesturePinchEvent, GesturePinchEventTrait, GestureSwipeEvent,
        },
        keyboard::{KeyState, KeyboardEvent, KeyboardEventTrait},
        pointer::{Axis, ButtonState, PointerEvent, PointerEventTrait, PointerScrollEvent},
        EventTrait,
    },
    AsRaw,
};

use crate::{
    dbus::DbusAction,
    io_uring::{
        model::IoUringAction,
        ring::{PollCompleted, RingId},
    },
    runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher, ShutdownReason},
    seat::{
        self, record_real_input, InputTime, PointerAxisChange, PointerScrollDirection,
        PointerScrollFrame, PointerScrollSource,
    },
    smooth_scroll::{scale_wheel_axis, SmoothScrollAction, SmoothScrollImpulse},
    state::{InputId, State},
    udev::UdevAction,
};

use {input::LibinputInterface, nix::unistd::dup};

struct PendingPointerMotionBatch {
    seat: crate::seats::SeatId,
    last_input_time: crate::seat::InputTime,
    points: Vec<(f64, f64)>,
}

fn flush_pending_motion_batch(
    batch: &mut Option<PendingPointerMotionBatch>,
    state: &mut State,
    dispatcher: &mut Dispatcher,
) {
    if let Some(batch) = batch.take() {
        crate::seat::finish_pointer_motion_batch(
            state,
            dispatcher,
            batch.seat,
            batch.last_input_time,
            &batch.points,
        );
    }
}

/// Process one relative pointer motion event into `pending_motion` (factored out of
/// `Libinput::process` so unit tests can exercise seat-change flushing, point batching,
/// and `BarrierCrossed` handling directly without constructing C `input::Event` values).
#[allow(clippy::too_many_arguments)]
fn push_pointer_motion_step(
    pending_motion: &mut Option<PendingPointerMotionBatch>,
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    dx: f64,
    dy: f64,
    dx_unaccel: f64,
    dy_unaccel: f64,
    time: u32,
    time_usec: u64,
) {
    if pending_motion
        .as_ref()
        .is_some_and(|batch| batch.seat != seat)
    {
        flush_pending_motion_batch(pending_motion, state, dispatcher);
    }
    match crate::seat::apply_pointer_motion_step(
        state, dispatcher, seat, dx, dy, dx_unaccel, dy_unaccel, time, time_usec,
    ) {
        crate::seat::PointerMotionStepOutcome::Moved(step) => match pending_motion {
            Some(batch) => {
                batch.last_input_time = step.input_time;
                batch.points.push(step.new_pos);
            }
            None => {
                *pending_motion = Some(PendingPointerMotionBatch {
                    seat,
                    last_input_time: step.input_time,
                    points: vec![step.old_pos, step.new_pos],
                });
            }
        },
        crate::seat::PointerMotionStepOutcome::BarrierCrossed => {
            // Do NOT call `finish_pointer_motion_batch` — EIS capture has already cleared
            // focus/cursor; only request redraws on previously traversed outputs.
            if let Some(batch) = pending_motion.take() {
                if batch.seat == crate::seats::SeatId::SEAT0 {
                    crate::drm::request_cursor_outputs_for_points(state, batch.points, dispatcher);
                } else {
                    crate::drm::request_outputs_for_points(state, batch.points, dispatcher);
                }
            }
        }
        crate::seat::PointerMotionStepOutcome::Consumed => {}
    }
}

struct Interface {
    dev_to_fd: Arc<Mutex<BTreeMap<u64, OwnedFd>>>,
}

impl LibinputInterface for Interface {
    #[allow(clippy::bad_bit_mask)]
    fn open_restricted(&mut self, path: &Path, _flags: i32) -> Result<OwnedFd, i32> {
        let Ok(stat) = nix::sys::stat::stat(path) else {
            log::error!("Failed to `stat(2)` {:?}", path);
            return Err(-1);
        };
        let fd = {
            let dev_to_fd = self.dev_to_fd.lock().unwrap();
            let Some(fd) = dev_to_fd.get(&stat.st_rdev) else {
                log::error!("No session fd cached for libinput device {:?}", path);
                return Err(-1);
            };
            match dup(fd) {
                Ok(fd) => fd,
                Err(e) => {
                    log::error!("Failed to dup libinput device fd for {:?}: {:?}", path, e);
                    return Err(-1);
                }
            }
        };
        Ok(fd)
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        drop(fd);
    }
}

pub struct Libinput {
    libinput: input::Libinput,
    /// We put that in an `Arc<Mutex<_>>` because not sure if libinput
    /// open the files in another thread or not
    dev_to_fd: Arc<Mutex<BTreeMap<u64, OwnedFd>>>,
    inputs: BTreeSet<InputId>,
    /// Devnodes whose session fd is held until the session is active.
    pending_open: BTreeMap<u64, String>,
    poll_op_id: Option<RingId>,
}

impl Libinput {
    pub fn new() -> Box<Self> {
        let dev_to_fd = Arc::default();
        let libinput =
            input::Libinput::new_from_path(Interface { dev_to_fd: Arc::clone(&dev_to_fd) });
        set_logger(&libinput);
        let inputs = Default::default();

        Box::new(Self {
            libinput,
            dev_to_fd,
            inputs,
            pending_open: BTreeMap::new(),
            poll_op_id: None,
        })
    }

    pub fn dispatch(&mut self) -> std::io::Result<()> {
        self.libinput.dispatch()
    }

    pub fn next_event(&mut self) -> Option<input::Event> {
        self.libinput.next()
    }

    /// Seat of the device that produced `event`; seat0 when unknown.
    fn seat_for_event(&self, state: &State, event: &input::Event) -> crate::seats::SeatId {
        let device = event.device();
        self.inputs
            .iter()
            .find_map(|input_id| {
                state
                    .inputs
                    .try_get(*input_id)
                    .filter(|input| input.device.as_ref() == Some(&device))
                    .map(|input| input.seat)
            })
            .filter(|seat| state.seats.contains(*seat))
            .unwrap_or(crate::seats::SeatId::SEAT0)
    }

    fn scroll_settings_for_device(&self, state: &State, device: &input::Device) -> (f64, bool) {
        self.inputs
            .iter()
            .find_map(|input_id| {
                state
                    .inputs
                    .try_get(*input_id)
                    .filter(|input| input.device.as_ref() == Some(device))
                    .map(|input| (input.scroll_factor, input.smooth_scroll))
            })
            .unwrap_or((crate::config::DEFAULT_SCROLL_FACTOR, false))
    }

    fn dispatch_poll_libinput(&mut self, dispatcher: &mut Dispatcher) {
        let poll_op_id = RingId::fresh();
        self.poll_op_id = Some(poll_op_id);
        dispatcher.dispatch(IoUringAction::Poll {
            id: Some(poll_op_id),
            fd: self.libinput.as_raw_fd(),
            dispatch_to: Redispatcher::to::<Libinput>(|result: std::io::Result<PollCompleted>| {
                LibinputAction::from(result)
            }),
        });
    }

    fn insert_device_fd(&mut self, fd: OwnedFd, devnum: u64) {
        let mut dev_to_fd = self.dev_to_fd.lock().unwrap();
        dev_to_fd.insert(devnum, fd);
    }

    fn drain_events(&mut self) {
        if let Err(error) = self.dispatch() {
            log::error!("libinput dispatch failed: {error}");
        }
        while self.next_event().is_some() {}
    }

    fn quiesce_device(&mut self, state: &mut State, dispatcher: &mut Dispatcher, devnum: u64) {
        let input_ids: Vec<_> = self
            .inputs
            .iter()
            .copied()
            .filter(|input_id| {
                state
                    .inputs
                    .try_get(*input_id)
                    .is_some_and(|input| input.devnum == devnum)
            })
            .collect();
        for input_id in input_ids {
            self.inputs.remove(&input_id);
            let Some(input) = state.inputs.remove(input_id) else {
                continue;
            };
            if input.pointer && state.seats.contains(input.seat) {
                dispatcher.dispatch(SmoothScrollAction::ClearSeat(input.seat));
                if crate::seats::pointer_device_removed(state, dispatcher, input.seat) {
                    // Its cursor disappears (Phase 12 stops drawing it): repaint there.
                    let position = state.seats[input.seat].pointer_position();
                    if input.seat == crate::seats::SeatId::SEAT0 {
                        crate::drm::request_cursor_outputs_for_points(
                            state,
                            [position],
                            dispatcher,
                        );
                    } else {
                        crate::drm::request_outputs_for_points(state, [position], dispatcher);
                    }
                }
            }
            if let Some(device) = input.device {
                self.libinput.path_remove_device(device);
            }
        }
        self.drain_events();
        self.pending_open.remove(&devnum);
        self.dev_to_fd.lock().unwrap().remove(&devnum);
    }

    fn add_device(
        &mut self,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        devnode: String,
        devnum: u64,
    ) {
        self.pending_open.remove(&devnum);
        let mut device = match self.libinput.path_add_device(&devnode) {
            Some(device) => device,
            None => {
                crate::runner::isolate_session_fault(
                    crate::runner::SessionFault::InputRestore,
                    format!("failed to restore input device {devnode}"),
                );
                dispatcher.dispatch(DbusAction::ReleaseDevice { devnum: devnum as libc::dev_t });
                dispatcher.dispatch(LibinputAction::CloseFailedFd { devnum });
                dispatcher.dispatch(UdevAction::InputLost { devnum: devnum as libc::dev_t });
                return;
            }
        };
        let info = crate::config::InputDeviceInfo {
            name: device.name().to_string(),
            sysname: device.sysname().to_string(),
            id_path: udev::Device::from_devnum(udev::DeviceType::Character, devnum as libc::dev_t)
                .ok()
                .and_then(|udev_device| {
                    udev_device
                        .property_value("ID_PATH")
                        .and_then(|value| value.to_str())
                        .map(str::to_string)
                }),
        };
        let (scroll_factor, smooth_scroll) =
            apply_device_config(&mut device, &info, &state.config.input);
        let pointer = device.has_capability(input::DeviceCapability::Pointer);
        let keyboard = device.has_capability(input::DeviceCapability::Keyboard);
        let seat = crate::seats::seat_for_device(state, dispatcher, &info);
        log::info!(
            "input device {:?} ({}) on seat {}",
            info.name,
            info.sysname,
            state.seats[seat].name()
        );
        if pointer {
            state.seats[seat].pointer_devices += 1;
            if state.seats[seat].pointer_devices == 1 {
                let position = state.seats[seat].pointer_position();
                if seat == crate::seats::SeatId::SEAT0 {
                    crate::drm::request_cursor_outputs_for_points(state, [position], dispatcher);
                } else {
                    crate::drm::request_outputs_for_points(state, [position], dispatcher);
                }
            }
        }
        let input_id = state.inputs.insert(Input {
            device: Some(device),
            devnum,
            info,
            pointer,
            keyboard,
            seat,
            scroll_factor,
            smooth_scroll,
        });
        self.inputs.insert(input_id);
    }
}

pub(crate) fn apply_input_config(state: &mut State) {
    let config = state.config.input.clone();
    let input_ids: Vec<_> = state.inputs.iter().map(|(id, _)| id).collect();
    for input_id in input_ids {
        let input = &mut state.inputs[input_id];
        if let Some(device) = input.device.as_mut() {
            let (scroll_factor, smooth_scroll) = apply_device_config(device, &input.info, &config);
            input.scroll_factor = scroll_factor;
            input.smooth_scroll = smooth_scroll;
        }
    }
}

fn log_device_config_result(
    info: &crate::config::InputDeviceInfo,
    setting: &str,
    explicit: bool,
    result: input::DeviceConfigResult,
) {
    if let Err(err) = result {
        if explicit {
            log::warn!(
                "libinput {:?} ({}): failed to set {setting}: {err:?}",
                info.name,
                info.sysname
            );
        } else {
            log::debug!(
                "libinput {:?} ({}): failed to reset {setting} to default: {err:?}",
                info.name,
                info.sysname
            );
        }
    }
}

fn apply_device_config(
    device: &mut input::Device,
    info: &crate::config::InputDeviceInfo,
    config: &crate::config::InputConfig,
) -> (f64, bool) {
    let is_touchpad = device.config_tap_finger_count() > 0;
    let resolved = config.resolve_for_device(info, is_touchpad);

    if is_touchpad {
        let tap = resolved
            .tap
            .unwrap_or_else(|| device.config_tap_default_enabled());
        log_device_config_result(
            info,
            "tap",
            resolved.tap.is_some(),
            device.config_tap_set_enabled(tap),
        );

        let tap_map = resolved
            .tap_button_map
            .map(|map| match map {
                crate::config::TapButtonMapConfig::Lrm => input::TapButtonMap::LeftRightMiddle,
                crate::config::TapButtonMapConfig::Lmr => input::TapButtonMap::LeftMiddleRight,
            })
            .or_else(|| device.config_tap_default_button_map());
        if let Some(tap_map) = tap_map {
            log_device_config_result(
                info,
                "tap_button_map",
                resolved.tap_button_map.is_some(),
                device.config_tap_set_button_map(tap_map),
            );
        }

        let drag = resolved
            .tap_and_drag
            .unwrap_or_else(|| device.config_tap_default_drag_enabled());
        log_device_config_result(
            info,
            "tap_and_drag",
            resolved.tap_and_drag.is_some(),
            device.config_tap_set_drag_enabled(drag),
        );

        let drag_lock = resolved
            .drag_lock
            .unwrap_or_else(|| device.config_tap_default_drag_lock_enabled());
        log_device_config_result(
            info,
            "drag_lock",
            resolved.drag_lock.is_some(),
            device.config_tap_set_drag_lock_enabled(drag_lock),
        );
    }

    if device.config_scroll_has_natural_scroll() {
        let natural = resolved
            .natural_scroll
            .unwrap_or_else(|| device.config_scroll_default_natural_scroll_enabled());
        log_device_config_result(
            info,
            "natural_scroll",
            resolved.natural_scroll.is_some(),
            device.config_scroll_set_natural_scroll_enabled(natural),
        );
    }

    if device.config_dwt_is_available() {
        let dwt = resolved
            .dwt
            .unwrap_or_else(|| device.config_dwt_default_enabled());
        log_device_config_result(
            info,
            "dwt",
            resolved.dwt.is_some(),
            device.config_dwt_set_enabled(dwt),
        );
    }

    if device.config_dwtp_is_available() {
        let dwtp = resolved
            .dwtp
            .unwrap_or_else(|| device.config_dwtp_default_enabled());
        log_device_config_result(
            info,
            "dwtp",
            resolved.dwtp.is_some(),
            device.config_dwtp_set_enabled(dwtp),
        );
    }

    if !device.config_click_methods().is_empty() {
        let method = resolved
            .click_method
            .map(|method| match method {
                crate::config::ClickMethodConfig::ButtonAreas => input::ClickMethod::ButtonAreas,
                crate::config::ClickMethodConfig::Clickfinger => input::ClickMethod::Clickfinger,
            })
            .or_else(|| device.config_click_default_method());
        if let Some(method) = method {
            log_device_config_result(
                info,
                "click_method",
                resolved.click_method.is_some(),
                device.config_click_set_method(method),
            );
        }
    }

    if !device.config_scroll_methods().is_empty() {
        let method = resolved
            .scroll_method
            .map(|method| match method {
                crate::config::ScrollMethodConfig::NoScroll => input::ScrollMethod::NoScroll,
                crate::config::ScrollMethodConfig::TwoFinger => input::ScrollMethod::TwoFinger,
                crate::config::ScrollMethodConfig::Edge => input::ScrollMethod::Edge,
                crate::config::ScrollMethodConfig::OnButtonDown => {
                    input::ScrollMethod::OnButtonDown
                }
            })
            .or_else(|| device.config_scroll_default_method());
        if let Some(method) = method {
            log_device_config_result(
                info,
                "scroll_method",
                resolved.scroll_method.is_some(),
                device.config_scroll_set_method(method),
            );
        }
    }

    if let Some(button) = resolved.scroll_button {
        log_device_config_result(
            info,
            "scroll_button",
            true,
            device.config_scroll_set_button(button),
        );
    } else if device
        .config_scroll_methods()
        .contains(&input::ScrollMethod::OnButtonDown)
    {
        let default_button = device.config_scroll_default_button();
        if default_button != 0 {
            log_device_config_result(
                info,
                "scroll_button",
                false,
                device.config_scroll_set_button(default_button),
            );
        }
    }

    if device
        .config_scroll_methods()
        .contains(&input::ScrollMethod::OnButtonDown)
    {
        let lock = resolved
            .scroll_button_lock
            .map(|enabled| {
                if enabled {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                }
            })
            .unwrap_or_else(|| device.config_scroll_default_button_lock());
        log_device_config_result(
            info,
            "scroll_button_lock",
            resolved.scroll_button_lock.is_some(),
            device.config_scroll_set_button_lock(lock),
        );
    }

    if device.config_accel_is_available() {
        let speed = resolved
            .accel_speed
            .unwrap_or_else(|| device.config_accel_default_speed());
        log_device_config_result(
            info,
            "accel_speed",
            resolved.accel_speed.is_some(),
            device.config_accel_set_speed(speed),
        );

        let profile = resolved
            .accel_profile
            .map(|profile| match profile {
                crate::config::AccelProfileConfig::Adaptive => input::AccelProfile::Adaptive,
                crate::config::AccelProfileConfig::Flat => input::AccelProfile::Flat,
            })
            .or_else(|| device.config_accel_default_profile());
        if let Some(profile) = profile {
            log_device_config_result(
                info,
                "accel_profile",
                resolved.accel_profile.is_some(),
                device.config_accel_set_profile(profile),
            );
        }
    }

    if device.config_left_handed_is_available() {
        let left_handed = resolved
            .left_handed
            .unwrap_or_else(|| device.config_left_handed_default());
        log_device_config_result(
            info,
            "left_handed",
            resolved.left_handed.is_some(),
            device.config_left_handed_set(left_handed),
        );
    }

    if device.config_middle_emulation_is_available() {
        let middle = resolved
            .middle_emulation
            .unwrap_or_else(|| device.config_middle_emulation_default_enabled());
        log_device_config_result(
            info,
            "middle_emulation",
            resolved.middle_emulation.is_some(),
            device.config_middle_emulation_set_enabled(middle),
        );
    }

    (
        resolved
            .scroll_factor
            .unwrap_or(crate::config::DEFAULT_SCROLL_FACTOR),
        resolved.smooth_scroll.unwrap_or(false),
    )
}

#[derive(Debug)]
pub enum LibinputAction {
    Start,
    Event,
    OpenInput {
        devnode: String,
        fd: OwnedFd,
        devnum: u64,
    },
    /// Remove one device from libinput and close its session fd afterwards.
    Quiesce {
        devnum: u64,
    },
    /// Open devices that were held back while the session was inactive.
    SessionActive,
    /// Close one session fd after its logind release has been queued.
    CloseFailedFd {
        devnum: u64,
    },
    CloseSessionFds,
    PollFailed {
        message: String,
    },
    Stop,
}

impl ModelAction for LibinputAction {}

impl From<std::io::Result<PollCompleted>> for LibinputAction {
    fn from(result: std::io::Result<PollCompleted>) -> Self {
        match result {
            Ok(PollCompleted {}) => Self::Event,
            Err(error) => Self::PollFailed { message: error.to_string() },
        }
    }
}

impl Model for Libinput {
    type State = State;
    type Action = LibinputAction;

    const START: Option<Self::Action> = Some(Self::Action::Start);
    const STOP: Option<Self::Action> = Some(Self::Action::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        use LibinputAction::*;

        match action {
            Start => {
                crate::seats::apply_seat_config(state, dispatcher, false);
                self.dispatch_poll_libinput(dispatcher);
            }
            Event => {
                if dispatcher.shutdown_requested() {
                    return Ok(());
                }
                // Events drained while the session is paused are not activity.
                // Real events that pass this gate update the idle clock before
                // binding and client routing, so a swallowed binding still counts
                // and a synthetic pause release, which never reaches this loop, does not.
                if !state.session_active {
                    self.drain_events();
                    dispatcher.dispatch(SmoothScrollAction::ClearAll);
                    return Ok(());
                }
                if let Err(error) = self.dispatch() {
                    log::error!("libinput dispatch failed: {error}");
                    return Ok(());
                }
                let mut pending_motion = None;
                while let Some(event) = self.next_event() {
                    let seat = self.seat_for_event(state, &event);
                    if !matches!(event, input::Event::Pointer(PointerEvent::Motion(_))) {
                        flush_pending_motion_batch(&mut pending_motion, state, dispatcher);
                    }
                    match event {
                        input::Event::Pointer(pointer) => match pointer {
                            PointerEvent::Motion(motion) => {
                                record_real_input(state, dispatcher, seat);
                                crate::output_power::wake_on_input(state, dispatcher);
                                log::debug!(
                                    "libinput pointer motion dx={} dy={} time={}",
                                    motion.dx(),
                                    motion.dy(),
                                    motion.time()
                                );
                                push_pointer_motion_step(
                                    &mut pending_motion,
                                    state,
                                    dispatcher,
                                    seat,
                                    motion.dx(),
                                    motion.dy(),
                                    motion.dx_unaccelerated(),
                                    motion.dy_unaccelerated(),
                                    motion.time(),
                                    motion.time_usec(),
                                );
                            }
                            PointerEvent::MotionAbsolute(motion) => {
                                record_real_input(state, dispatcher, seat);
                                crate::output_power::wake_on_input(state, dispatcher);
                                let Some(bounds) = current_output_layout_bounds(state) else {
                                    continue;
                                };
                                let raw_x = bounds.x as f64
                                    + motion.absolute_x_transformed(bounds.width as u32) as f64;
                                let raw_y = bounds.y as f64
                                    + motion.absolute_y_transformed(bounds.height as u32) as f64;
                                let (x, y) = state
                                    .clamp_point_to_outputs(
                                        raw_x.round() as i32,
                                        raw_y.round() as i32,
                                    )
                                    .map(|(x, y)| (x as f64, y as f64))
                                    .unwrap_or((raw_x, raw_y));
                                // log::debug!(
                                //     "libinput pointer motion absolute x={} y={} time={}",
                                //     x,
                                //     y,
                                //     motion.time()
                                // );
                                seat::handle_pointer_motion_absolute_at(
                                    state,
                                    dispatcher,
                                    seat,
                                    x,
                                    y,
                                    InputTime::from_usec(motion.time_usec()),
                                );
                            }
                            PointerEvent::Button(button) => {
                                record_real_input(state, dispatcher, seat);
                                let button_state = match button.button_state() {
                                    ButtonState::Pressed => 1,
                                    ButtonState::Released => 0,
                                };
                                if button_state == 1 {
                                    crate::output_power::wake_on_input(state, dispatcher);
                                }
                                log::debug!(
                                    "libinput pointer button button={} state={} time={}",
                                    button.button(),
                                    button_state,
                                    button.time()
                                );
                                seat::handle_pointer_button_at(
                                    state,
                                    dispatcher,
                                    seat,
                                    button.button(),
                                    button_state,
                                    InputTime::from_usec(button.time_usec()),
                                );
                            }
                            PointerEvent::ScrollWheel(wheel) => {
                                record_real_input(state, dispatcher, seat);
                                crate::output_power::wake_on_input(state, dispatcher);
                                let (scroll_factor, smooth_scroll) =
                                    self.scroll_settings_for_device(state, &wheel.device());
                                deliver_wheel_scroll(
                                    state,
                                    dispatcher,
                                    seat,
                                    &wheel,
                                    scroll_factor,
                                    smooth_scroll,
                                );
                            }
                            PointerEvent::ScrollFinger(finger) => {
                                record_real_input(state, dispatcher, seat);
                                crate::output_power::wake_on_input(state, dispatcher);
                                let (scroll_factor, _) =
                                    self.scroll_settings_for_device(state, &finger.device());
                                deliver_smooth_scroll(
                                    state,
                                    dispatcher,
                                    seat,
                                    PointerScrollSource::Finger,
                                    &finger,
                                    scroll_factor,
                                );
                            }
                            PointerEvent::ScrollContinuous(continuous) => {
                                record_real_input(state, dispatcher, seat);
                                crate::output_power::wake_on_input(state, dispatcher);
                                let (scroll_factor, _) =
                                    self.scroll_settings_for_device(state, &continuous.device());
                                deliver_smooth_scroll(
                                    state,
                                    dispatcher,
                                    seat,
                                    PointerScrollSource::Continuous,
                                    &continuous,
                                    scroll_factor,
                                );
                            }
                            // libinput emits the deprecated axis event in addition to the
                            // scroll events above. Forwarding both would scroll twice.
                            #[allow(deprecated)]
                            PointerEvent::Axis(_) => {}
                            _ => {}
                        },
                        input::Event::Keyboard(keyboard) => match keyboard {
                            KeyboardEvent::Key(key) => {
                                record_real_input(state, dispatcher, seat);
                                let key_state = match key.key_state() {
                                    KeyState::Pressed => 1,
                                    KeyState::Released => 0,
                                };
                                if key_state == 1 {
                                    crate::output_power::wake_on_input(state, dispatcher);
                                }
                                log::debug!(
                                    "libinput keyboard key key={} state={} time={}",
                                    key.key(),
                                    key_state,
                                    key.time()
                                );
                                seat::handle_keyboard_key_at(
                                    state,
                                    dispatcher,
                                    seat,
                                    key.key(),
                                    key_state,
                                    InputTime::from_usec(key.time_usec()),
                                );
                            }
                            _ => {}
                        },
                        input::Event::Gesture(gesture) => {
                            record_real_input(state, dispatcher, seat);
                            crate::output_power::wake_on_input(state, dispatcher);
                            deliver_gesture(state, dispatcher, seat, gesture);
                        }
                        // Not routed to clients yet; they still mean the user is back.
                        input::Event::Touch(input::event::TouchEvent::Down(_))
                        | input::Event::Tablet(_)
                        | input::Event::TabletPad(_) => {
                            crate::output_power::wake_on_input(state, dispatcher);
                        }
                        _ => {}
                    }
                }
                flush_pending_motion_batch(&mut pending_motion, state, dispatcher);
            }
            OpenInput { devnode, fd, devnum } => {
                if dispatcher.shutdown_requested() {
                    log::info!("ignoring input device {devnode} opened during shutdown");
                    return Ok(());
                }
                if !state.session_active {
                    log::info!("parking input device {devnode} while the session is inactive");
                    self.insert_device_fd(fd, devnum);
                    self.pending_open.insert(devnum, devnode);
                    return Ok(());
                }
                self.insert_device_fd(fd, devnum);
                self.add_device(state, dispatcher, devnode, devnum);
            }
            Quiesce { devnum } => {
                for seat in state.seats.ids() {
                    crate::input::gesture::abort_owned_swipe(state, dispatcher, seat);
                }
                for seat in state.seats.ids() {
                    crate::input::gesture::cancel_pointer_gesture(
                        state,
                        dispatcher,
                        seat,
                        crate::seat::monotonic_time_msec(),
                    );
                }
                self.quiesce_device(state, dispatcher, devnum);
            }
            SessionActive => {
                if dispatcher.shutdown_requested() || !state.session_active {
                    return Ok(());
                }
                let pending: Vec<_> = self
                    .pending_open
                    .iter()
                    .map(|(devnum, devnode)| (*devnum, devnode.clone()))
                    .collect();
                for (devnum, devnode) in pending {
                    self.add_device(state, dispatcher, devnode, devnum);
                }
            }
            CloseFailedFd { devnum } => {
                self.pending_open.remove(&devnum);
                self.dev_to_fd.lock().unwrap().remove(&devnum);
            }
            PollFailed { message } => {
                return Err(ModelFailure::Shutdown(ShutdownReason::Fatal {
                    source: "libinput",
                    message: format!("input poll failed: {message}"),
                }));
            }
            Stop => {
                if let Some(poll_op_id) = self.poll_op_id.take() {
                    dispatcher.dispatch(IoUringAction::PollRemove { target: poll_op_id });
                }
                let input_ids: Vec<_> = self.inputs.iter().copied().collect();
                for input_id in input_ids {
                    self.inputs.remove(&input_id);
                    let Some(input) = state.inputs.remove(input_id) else {
                        continue;
                    };
                    if input.pointer && state.seats.contains(input.seat) {
                        let seat_state = &mut state.seats[input.seat];
                        seat_state.pointer_devices = seat_state.pointer_devices.saturating_sub(1);
                    }
                    if let Some(device) = input.device {
                        self.libinput.path_remove_device(device);
                    }
                    dispatcher.dispatch(DbusAction::ReleaseDevice { devnum: input.devnum });
                }
                // Close the cached session fds only after ReleaseDevice is queued,
                // so logind still sees an open fd when the release is written.
                dispatcher.dispatch(LibinputAction::CloseSessionFds);
                for seat in state.seats.ids() {
                    crate::input::pointer_lock::release_active_pointer_lock(
                        state, dispatcher, seat,
                    );
                    crate::input::pointer_confine::release_active_pointer_confine(
                        state, dispatcher, seat,
                    );
                }
                for seat in state.seats.ids() {
                    crate::input::abort_pointer_interactive_grab(state, dispatcher, seat, 0);
                }
                for seat in state.seats.ids() {
                    crate::input::toplevel_drag::end(
                        state,
                        dispatcher,
                        seat,
                        crate::input::ToplevelDragEnd::Cancelled,
                    );
                }
                for seat in state.seats.ids() {
                    crate::input::gesture::abort_owned_swipe(state, dispatcher, seat);
                }
                for seat in state.seats.ids() {
                    state.seats[seat].clear_device_state();
                }
            }
            CloseSessionFds => {
                self.dev_to_fd.lock().unwrap().clear();
            }
        }
        Ok(())
    }
}

pub struct Input {
    /// `None` only for inputs built by `Input::test_new`.
    device: Option<input::Device>,
    devnum: u64,
    info: crate::config::InputDeviceInfo,
    pointer: bool,
    keyboard: bool,
    seat: crate::seats::SeatId,
    scroll_factor: f64,
    smooth_scroll: bool,
}

impl Input {
    pub(crate) fn info(&self) -> &crate::config::InputDeviceInfo {
        &self.info
    }

    pub(crate) fn has_pointer(&self) -> bool {
        self.pointer
    }

    pub(crate) fn has_keyboard(&self) -> bool {
        self.keyboard
    }

    pub(crate) fn seat(&self) -> crate::seats::SeatId {
        self.seat
    }

    pub(crate) fn set_seat(&mut self, seat: crate::seats::SeatId) {
        self.seat = seat;
    }

    #[cfg(test)]
    pub(crate) fn test_new(
        info: crate::config::InputDeviceInfo,
        pointer: bool,
        keyboard: bool,
        seat: crate::seats::SeatId,
    ) -> Self {
        Self {
            device: None,
            devnum: 0,
            info,
            pointer,
            keyboard,
            seat,
            scroll_factor: crate::config::DEFAULT_SCROLL_FACTOR,
            smooth_scroll: false,
        }
    }
}

fn current_output_layout_bounds(state: &State) -> Option<crate::region::RectI> {
    state.output_layout_bounds()
}

#[derive(derive_more::Deref, derive_more::From)]
pub struct ForeignStr<'a>(&'a std::ffi::CStr);
impl<'a> Drop for ForeignStr<'a> {
    fn drop(&mut self) {
        unsafe { libc::free(self.as_ptr() as *mut _) }
    }
}

unsafe extern "C" fn log_handler(
    _libinput: *mut input::ffi::libinput,
    priority: input::ffi::libinput_log_priority,
    format: *const libc::c_char,
    args: std::ffi::VaList,
) {
    extern "C" {
        fn vasprintf(
            strp: *mut *mut libc::c_char,
            fmt: *const libc::c_char,
            ap: std::ffi::VaList,
        ) -> libc::c_int;
    }

    let s: ForeignStr = {
        let mut strp = std::ptr::null_mut();
        if vasprintf(&mut strp, format, args) == -1 {
            return log::error!("Unable to format libinput logs");
        }
        std::ffi::CStr::from_ptr(strp).into()
    };

    let priority = match priority {
        input::ffi::libinput_log_priority_LIBINPUT_LOG_PRIORITY_DEBUG => log::Level::Debug,
        input::ffi::libinput_log_priority_LIBINPUT_LOG_PRIORITY_INFO => log::Level::Info,
        _ => log::Level::Error,
    };

    log::log!(priority, "libinput: {}", s.to_string_lossy().trim());
}

/// One reported libinput axis. `value120` is present for wheel events.
struct LibinputScrollAxis {
    value: f64,
    value120: Option<f64>,
}

/// Build one scroll frame from one libinput scroll event.
///
/// `value` is libinput's `scroll_value`: degrees for a wheel, pointer-motion units for
/// finger and continuous sources. Wheel frames also carry `scroll_value_v120` and the
/// whole clicks that distance contains. A reported axis whose value is zero is a stop.
/// An axis libinput did not report stays absent, so a wheel timeout that produces no
/// event does not invent motion.
///
/// wlroots' `handle_pointer_axis_value120` forwards this same pair. Jay turns `value120`
/// into pixels with a per-device wheel scale; this milestone keeps libinput's values.
/// Relative direction follows the device natural-scroll setting, which both wlroots and
/// Jay report, because libinput has already applied that transform to the values.
fn pointer_scroll_frame(
    time: InputTime,
    source: PointerScrollSource,
    natural_scroll: bool,
    vertical: Option<LibinputScrollAxis>,
    horizontal: Option<LibinputScrollAxis>,
) -> Option<PointerScrollFrame> {
    let frame = PointerScrollFrame {
        time,
        source,
        vertical: vertical.map(|axis| pointer_axis_change(natural_scroll, axis)),
        horizontal: horizontal.map(|axis| pointer_axis_change(natural_scroll, axis)),
    };
    (frame.vertical.is_some() || frame.horizontal.is_some()).then_some(frame)
}

fn pointer_axis_change(natural_scroll: bool, axis: LibinputScrollAxis) -> PointerAxisChange {
    if axis.value == 0.0 {
        return PointerAxisChange::Stop;
    }
    let value120 = axis.value120.and_then(nonzero_value120);
    let discrete = value120.and_then(|value| {
        let steps = value / 120;
        (steps != 0).then_some(steps)
    });
    PointerAxisChange::Scroll {
        value: axis.value as f32,
        discrete,
        value120,
        relative_direction: Some(if natural_scroll {
            PointerScrollDirection::Inverted
        } else {
            PointerScrollDirection::Identical
        }),
    }
}

fn nonzero_value120(value: f64) -> Option<i32> {
    let value = value.round() as i32;
    (value != 0).then_some(value)
}

fn gesture_fingers(count: i32) -> u32 {
    u32::try_from(count).unwrap_or(0)
}

fn deliver_gesture(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    event: GestureEvent,
) {
    use crate::input::gesture::{
        handle_pointer_gesture_begin, handle_pointer_gesture_end,
        handle_pointer_gesture_pinch_update, handle_pointer_gesture_swipe_update,
        PointerGestureKind::{Hold, Pinch, Swipe},
    };
    match event {
        GestureEvent::Swipe(swipe) => match swipe {
            GestureSwipeEvent::Begin(begin) => handle_pointer_gesture_begin(
                state,
                dispatcher,
                seat,
                Swipe,
                begin.time(),
                gesture_fingers(begin.finger_count()),
            ),
            GestureSwipeEvent::Update(update) => handle_pointer_gesture_swipe_update(
                state,
                dispatcher,
                seat,
                update.time(),
                update.dx(),
                update.dy(),
            ),
            GestureSwipeEvent::End(end) => handle_pointer_gesture_end(
                state,
                dispatcher,
                seat,
                Swipe,
                end.time(),
                end.cancelled(),
            ),
            _ => {}
        },
        GestureEvent::Pinch(pinch) => match pinch {
            GesturePinchEvent::Begin(begin) => handle_pointer_gesture_begin(
                state,
                dispatcher,
                seat,
                Pinch,
                begin.time(),
                gesture_fingers(begin.finger_count()),
            ),
            GesturePinchEvent::Update(update) => handle_pointer_gesture_pinch_update(
                state,
                dispatcher,
                seat,
                update.time(),
                update.dx(),
                update.dy(),
                update.scale(),
                update.angle_delta(),
            ),
            GesturePinchEvent::End(end) => handle_pointer_gesture_end(
                state,
                dispatcher,
                seat,
                Pinch,
                end.time(),
                end.cancelled(),
            ),
            _ => {}
        },
        GestureEvent::Hold(hold) => match hold {
            GestureHoldEvent::Begin(begin) => handle_pointer_gesture_begin(
                state,
                dispatcher,
                seat,
                Hold,
                begin.time(),
                gesture_fingers(begin.finger_count()),
            ),
            GestureHoldEvent::End(end) => handle_pointer_gesture_end(
                state,
                dispatcher,
                seat,
                Hold,
                end.time(),
                end.cancelled(),
            ),
            _ => {}
        },
        _ => {}
    }
}

fn scale_libinput_axis(axis: LibinputScrollAxis, scroll_factor: f64) -> LibinputScrollAxis {
    if axis.value == 0.0 {
        return axis;
    }
    match axis.value120 {
        Some(v120) => {
            let (value, value120) = scale_wheel_axis(axis.value, v120, scroll_factor);
            LibinputScrollAxis { value, value120: Some(value120) }
        }
        None => LibinputScrollAxis { value: axis.value * scroll_factor, value120: None },
    }
}

#[allow(clippy::too_many_arguments)]
fn deliver_wheel_axes(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: InputTime,
    natural_scroll: bool,
    vertical: Option<LibinputScrollAxis>,
    horizontal: Option<LibinputScrollAxis>,
    scroll_factor: f64,
    smooth_scroll: bool,
) {
    let vertical = vertical.map(|axis| scale_libinput_axis(axis, scroll_factor));
    let horizontal = horizontal.map(|axis| scale_libinput_axis(axis, scroll_factor));
    if smooth_scroll {
        let to_impulse = |axis: &LibinputScrollAxis| {
            (axis.value != 0.0).then_some(SmoothScrollImpulse {
                value: axis.value,
                value120: axis.value120.unwrap_or(0.0),
            })
        };
        let vertical_impulse = vertical.as_ref().and_then(to_impulse);
        let horizontal_impulse = horizontal.as_ref().and_then(to_impulse);
        if vertical_impulse.is_some() || horizontal_impulse.is_some() {
            dispatcher.dispatch(SmoothScrollAction::Enqueue {
                seat,
                time,
                natural_scroll,
                vertical: vertical_impulse,
                horizontal: horizontal_impulse,
            });
            return;
        }
    }
    deliver_pointer_scroll(
        state,
        dispatcher,
        seat,
        time,
        PointerScrollSource::Wheel,
        natural_scroll,
        vertical,
        horizontal,
    );
}

fn deliver_wheel_scroll(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    event: &input::event::pointer::PointerScrollWheelEvent,
    scroll_factor: f64,
    smooth_scroll: bool,
) {
    deliver_wheel_axes(
        state,
        dispatcher,
        seat,
        InputTime::from_usec(event.time_usec()),
        event.device().config_scroll_natural_scroll_enabled(),
        wheel_axis(event, Axis::Vertical),
        wheel_axis(event, Axis::Horizontal),
        scroll_factor,
        smooth_scroll,
    );
}

fn deliver_smooth_scroll<E>(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    source: PointerScrollSource,
    event: &E,
    scroll_factor: f64,
) where
    E: PointerScrollEvent + PointerEventTrait + EventTrait,
{
    deliver_pointer_scroll(
        state,
        dispatcher,
        seat,
        InputTime::from_usec(event.time_usec()),
        source,
        event.device().config_scroll_natural_scroll_enabled(),
        smooth_axis(event, Axis::Vertical).map(|axis| scale_libinput_axis(axis, scroll_factor)),
        smooth_axis(event, Axis::Horizontal).map(|axis| scale_libinput_axis(axis, scroll_factor)),
    );
}

fn deliver_pointer_scroll(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: InputTime,
    source: PointerScrollSource,
    natural_scroll: bool,
    vertical: Option<LibinputScrollAxis>,
    horizontal: Option<LibinputScrollAxis>,
) {
    let Some(frame) = pointer_scroll_frame(time, source, natural_scroll, vertical, horizontal)
    else {
        return;
    };
    log::debug!(
        "libinput pointer scroll source={:?} vertical={:?} horizontal={:?} time={}",
        frame.source,
        frame.vertical,
        frame.horizontal,
        frame.time.msec()
    );
    seat::handle_pointer_scroll(state, dispatcher, seat, frame);
}

fn wheel_axis(
    event: &input::event::pointer::PointerScrollWheelEvent,
    axis: Axis,
) -> Option<LibinputScrollAxis> {
    event.has_axis(axis).then(|| LibinputScrollAxis {
        value: event.scroll_value(axis),
        value120: Some(event.scroll_value_v120(axis)),
    })
}

fn smooth_axis<E: PointerScrollEvent>(event: &E, axis: Axis) -> Option<LibinputScrollAxis> {
    event
        .has_axis(axis)
        .then(|| LibinputScrollAxis { value: event.scroll_value(axis), value120: None })
}

fn set_logger(libinput: &input::Libinput) {
    #[link(name = "input")]
    extern "C" {
        pub fn libinput_log_set_handler(
            libinput: *mut libc::c_void,
            log_handler: *mut libc::c_void,
        );
    }

    unsafe {
        libinput_log_set_handler(libinput.as_raw() as *mut _, log_handler as _);

        input::ffi::libinput_log_set_priority(
            libinput.as_raw() as *mut _,
            input::ffi::libinput_log_priority_LIBINPUT_LOG_PRIORITY_DEBUG,
        );
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{
            deliver_wheel_axes, pointer_scroll_frame, scale_libinput_axis, LibinputScrollAxis,
        },
        crate::{
            runner::Dispatcher,
            seat::{
                InputTime, PointerAxisChange, PointerScrollDirection, PointerScrollFrame,
                PointerScrollSource,
            },
            seats::SeatId,
            smooth_scroll::SmoothScrollAction,
            test_support::state_for_tests,
        },
    };

    fn axis(value: f64, value120: Option<f64>) -> LibinputScrollAxis {
        LibinputScrollAxis { value, value120 }
    }

    fn frame(
        source: PointerScrollSource,
        natural_scroll: bool,
        vertical: Option<LibinputScrollAxis>,
        horizontal: Option<LibinputScrollAxis>,
    ) -> Option<PointerScrollFrame> {
        pointer_scroll_frame(
            crate::seat::InputTime::from_msec(12),
            source,
            natural_scroll,
            vertical,
            horizontal,
        )
    }

    #[test]
    fn wheel_click_carries_degrees_and_value120() {
        let frame = frame(PointerScrollSource::Wheel, false, Some(axis(-15.0, Some(-120.0))), None)
            .expect("wheel click");
        assert_eq!(
            frame.vertical,
            Some(PointerAxisChange::Scroll {
                value: -15.0,
                discrete: Some(-1),
                value120: Some(-120),
                relative_direction: Some(PointerScrollDirection::Identical),
            })
        );
        assert!(frame.horizontal.is_none());
    }

    #[test]
    fn natural_scroll_marks_the_logical_direction_inverted() {
        let frame = frame(PointerScrollSource::Wheel, true, None, Some(axis(15.0, Some(120.0))))
            .expect("horizontal wheel");
        assert_eq!(
            frame.horizontal,
            Some(PointerAxisChange::Scroll {
                value: 15.0,
                discrete: Some(1),
                value120: Some(120),
                relative_direction: Some(PointerScrollDirection::Inverted),
            })
        );
    }

    #[test]
    fn partial_high_resolution_wheel_omits_a_whole_click() {
        let frame = frame(PointerScrollSource::Wheel, false, Some(axis(-3.75, Some(-30.0))), None)
            .expect("partial wheel");
        assert_eq!(
            frame.vertical,
            Some(PointerAxisChange::Scroll {
                value: -3.75,
                discrete: None,
                value120: Some(-30),
                relative_direction: Some(PointerScrollDirection::Identical),
            })
        );
    }

    #[test]
    fn two_wheel_clicks_keep_both_step_counts() {
        let frame = frame(PointerScrollSource::Wheel, false, Some(axis(30.0, Some(240.0))), None)
            .expect("two clicks");
        assert_eq!(
            frame.vertical,
            Some(PointerAxisChange::Scroll {
                value: 30.0,
                discrete: Some(2),
                value120: Some(240),
                relative_direction: Some(PointerScrollDirection::Identical),
            })
        );
    }

    #[test]
    fn finger_motion_stays_smooth_and_a_zero_axis_stops() {
        let frame =
            frame(PointerScrollSource::Finger, false, Some(axis(0.0, None)), Some(axis(4.5, None)))
                .expect("finger frame");
        assert_eq!(frame.vertical, Some(PointerAxisChange::Stop));
        assert_eq!(
            frame.horizontal,
            Some(PointerAxisChange::Scroll {
                value: 4.5,
                discrete: None,
                value120: None,
                relative_direction: Some(PointerScrollDirection::Identical),
            })
        );
    }

    #[test]
    fn continuous_stop_only_frame_has_no_distance() {
        let frame = frame(PointerScrollSource::Continuous, true, Some(axis(0.0, None)), None)
            .expect("continuous stop");
        assert_eq!(frame.vertical, Some(PointerAxisChange::Stop));
        assert!(frame.horizontal.is_none());
    }

    #[test]
    fn an_event_with_no_reported_axis_is_dropped() {
        assert!(frame(PointerScrollSource::Wheel, false, None, None).is_none());
    }

    #[test]
    fn wheel_scroll_applies_scroll_factor_to_value_and_value120() {
        let scaled = scale_libinput_axis(axis(15.0, Some(120.0)), 0.5);
        let frame = frame(PointerScrollSource::Wheel, false, Some(scaled), None)
            .expect("scaled wheel frame");
        assert_eq!(
            frame.vertical,
            Some(PointerAxisChange::Scroll {
                value: 7.5,
                discrete: None,
                value120: Some(60),
                relative_direction: Some(PointerScrollDirection::Identical),
            })
        );
        assert!(frame.horizontal.is_none());
    }

    #[test]
    fn smooth_scroll_axis_preserves_zero_stop_when_scaled() {
        let scaled = scale_libinput_axis(axis(0.0, None), 2.5);
        let frame = frame(PointerScrollSource::Finger, false, Some(scaled), None)
            .expect("scaled stop frame");
        assert_eq!(frame.vertical, Some(PointerAxisChange::Stop));
        assert!(frame.horizontal.is_none());
    }

    #[test]
    fn wheel_scroll_with_smooth_scroll_enqueues_smooth_scroll_action() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();

        deliver_wheel_axes(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            InputTime::from_msec(42),
            true,
            Some(axis(15.0, Some(120.0))),
            None,
            0.5,
            true,
        );

        let mut enqueued = Vec::new();
        dispatcher.test_for_each_queued_action::<SmoothScrollAction>(|action| {
            if let SmoothScrollAction::Enqueue {
                seat,
                time,
                natural_scroll,
                vertical,
                horizontal,
            } = action
            {
                enqueued.push((*seat, time.msec(), *natural_scroll, *vertical, *horizontal));
            }
        });
        assert_eq!(enqueued.len(), 1);
        let (seat, time_msec, natural_scroll, vertical, horizontal) = enqueued[0];
        assert_eq!(seat, SeatId::SEAT0);
        assert_eq!(time_msec, 42);
        assert!(natural_scroll);
        let vertical = vertical.expect("vertical impulse");
        assert_eq!(vertical.value, 7.5);
        assert_eq!(vertical.value120, 60.0);
        assert!(horizontal.is_none());
    }

    #[test]
    fn flush_pending_motion_batch_preserves_order_and_barrier_crossing_does_not_refocus() {
        use {
            super::{flush_pending_motion_batch, push_pointer_motion_step},
            crate::{
                clients::{ClientAction, ClientId},
                eis::{
                    barriers::{enable_capture, is_capturing, register_session, set_barriers},
                    client::EisClientId,
                    control::EisControlConnId,
                    BarrierSpec, EisSessionMode,
                },
                protocol_generated::WlSurfaceId,
                scheduler::{output_scheduler_id, OutputSchedulerAction, RequestFrameReason},
                seat::SeatClientEvent,
                state::ObjectId,
                test_support::{
                    mark_test_xwayland_shown, test_client_and_dispatcher, test_output_drm1_crtc,
                },
                wayland_objects::wl_surface::WlSurface,
            },
        };

        let mut state = state_for_tests();
        let left = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1000, 1000));
        let right = state.insert_output(test_output_drm1_crtc(2, 1000, 0, 1000, 1000));
        let seat1 = state.seats.insert_test_seat("seat1");
        state.seats[seat1].pointer_devices = 1;
        let mut dispatcher = Dispatcher::default();

        // Map one surface on `left` (targeted by SEAT0) and one on `right` (targeted by seat1).
        let (mut client_a, _) = test_client_and_dispatcher(10);
        let (surface_a, _) = client_a.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(10), ClientId::from_raw(10), 6),
        );
        surface_a.try_ref_mut(&mut state).unwrap().test_map(
            ObjectId::from(100usize),
            100,
            100,
            200,
            200,
        );
        state.register_root_surface(surface_a);
        mark_test_xwayland_shown(&mut state, surface_a);

        let (mut client_b, _) = test_client_and_dispatcher(11);
        let (surface_b, _) = client_b.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(11), ClientId::from_raw(11), 6),
        );
        surface_b.try_ref_mut(&mut state).unwrap().test_map(
            ObjectId::from(101usize),
            1100,
            100,
            200,
            200,
        );
        state.register_root_surface(surface_b);
        mark_test_xwayland_shown(&mut state, surface_b);

        state.seats[SeatId::SEAT0].pointer_pos = (50.0, 50.0);
        state.seats[seat1].pointer_pos = (1050.0, 50.0);

        let mut pending = None;
        // Two consecutive steps on SEAT0 moving onto surface_a (150, 150).
        push_pointer_motion_step(
            &mut pending,
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            50.0,
            50.0,
            50.0,
            50.0,
            10,
            10_000,
        );
        push_pointer_motion_step(
            &mut pending,
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            50.0,
            50.0,
            50.0,
            50.0,
            11,
            11_000,
        );
        // Nothing flushed yet for SEAT0.
        assert!(state.seats[SeatId::SEAT0].pointer_focus.is_none());

        // Switching to seat1 flushes SEAT0 first, leaving seat1 pending.
        push_pointer_motion_step(
            &mut pending,
            &mut state,
            &mut dispatcher,
            seat1,
            100.0,
            100.0,
            100.0,
            100.0,
            12,
            12_000,
        );
        assert_eq!(
            state.seats[SeatId::SEAT0]
                .pointer_focus
                .map(|f| f.target.surface),
            Some(surface_a)
        );
        assert!(state.seats[seat1].pointer_focus.is_none());

        flush_pending_motion_batch(&mut pending, &mut state, &mut dispatcher);
        assert_eq!(state.seats[seat1].pointer_focus.map(|f| f.target.surface), Some(surface_b));

        // Verify ClientAction::SeatEvent order: SEAT0 (client 10) preceded seat1 (client 11).
        let mut seat_event_order = Vec::new();
        dispatcher.test_for_each_queued_action::<ClientAction>(|action| {
            if let ClientAction::SeatEvent { seat, event: SeatClientEvent::PointerEnter { .. } } =
                action
            {
                seat_event_order.push(*seat);
            }
        });
        assert_eq!(seat_event_order, vec![SeatId::SEAT0, seat1]);

        // Now test BarrierCrossed after traversing from `left` into `right` and crossing x=2000.
        const SESSION_ID: u64 = 77;
        register_session(
            &mut state,
            SESSION_ID,
            EisControlConnId::from(1),
            EisClientId::from(SESSION_ID),
            SeatId::SEAT0,
            EisSessionMode::Receiver,
        );
        let failed = set_barriers(
            &mut state,
            SESSION_ID,
            &[BarrierSpec { id: 1, x1: 2000, y1: 0, x2: 2000, y2: 1000 }],
        )
        .unwrap();
        assert!(failed.is_empty());
        enable_capture(&mut state, SESSION_ID).unwrap();

        let mut barrier_dispatcher = Dispatcher::default();
        let mut barrier_pending = None;
        state.seats[SeatId::SEAT0].pointer_pos = (500.0, 150.0);
        // Step 1 moves onto `right` inside `surface_b` (at 1200, 150), buffered in batch.
        push_pointer_motion_step(
            &mut barrier_pending,
            &mut state,
            &mut barrier_dispatcher,
            SeatId::SEAT0,
            700.0,
            0.0,
            700.0,
            0.0,
            20,
            20_000,
        );
        // Step 2 crosses the outer-right barrier at x=2000.
        push_pointer_motion_step(
            &mut barrier_pending,
            &mut state,
            &mut barrier_dispatcher,
            SeatId::SEAT0,
            900.0,
            0.0,
            900.0,
            0.0,
            21,
            21_000,
        );
        assert!(barrier_pending.is_none());
        flush_pending_motion_batch(&mut barrier_pending, &mut state, &mut barrier_dispatcher);

        assert!(is_capturing(&state, SeatId::SEAT0));
        assert!(state.seats[SeatId::SEAT0].pointer_focus.is_none());
        assert!(!state.seats[SeatId::SEAT0].cursor_is_visible());
        assert!(!barrier_dispatcher.test_has_queued_action::<ClientAction>(|action| matches!(
            action,
            ClientAction::SeatEvent {
                seat,
                event: SeatClientEvent::PointerEnter { .. } | SeatClientEvent::PointerMotion { .. }
            } if *seat == SeatId::SEAT0
        )));

        let requested = |output| {
            barrier_dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
                output_scheduler_id(output),
                |action| {
                    matches!(
                        action,
                        OutputSchedulerAction::RequestFrame {
                            reason: RequestFrameReason::CursorOnly
                        }
                    )
                },
            )
        };
        assert!(requested(left));
        assert!(requested(right));
    }
}

#[cfg(test)]
mod device_stop_tests {
    use super::*;

    #[test]
    fn stop_queues_session_fd_close_and_clears_seat_device_state() {
        let mut libinput = Libinput::new();
        let fd: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        libinput.dev_to_fd.lock().unwrap().insert(7, fd);
        let mut state = crate::test_support::state_for_tests();
        state.seats.seat0.pointer_button_count = 2;
        let mut dispatcher = Dispatcher::default();

        libinput
            .process(&mut state, LibinputAction::Stop, &mut dispatcher)
            .unwrap();

        assert!(dispatcher.test_has_queued_action(|action: &LibinputAction| {
            matches!(action, LibinputAction::CloseSessionFds)
        }));
        assert_eq!(state.seats.seat0.pointer_button_count, 0);
        assert_eq!(libinput.dev_to_fd.lock().unwrap().len(), 1);

        libinput
            .process(&mut state, LibinputAction::CloseSessionFds, &mut dispatcher)
            .unwrap();
        assert!(libinput.dev_to_fd.lock().unwrap().is_empty());
    }

    #[test]
    fn quiesce_closes_the_session_fd_and_an_inactive_open_stays_parked() {
        let mut libinput = Libinput::new();
        let fd: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        libinput.insert_device_fd(fd, 4);
        let mut state = crate::test_support::state_for_tests();
        let mut dispatcher = Dispatcher::default();
        libinput
            .process(&mut state, LibinputAction::Quiesce { devnum: 4 }, &mut dispatcher)
            .unwrap();
        assert!(libinput.dev_to_fd.lock().unwrap().get(&4).is_none());

        state.session_active = false;
        let parked: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        libinput
            .process(
                &mut state,
                LibinputAction::OpenInput { devnode: "/dev/null".into(), fd: parked, devnum: 9 },
                &mut dispatcher,
            )
            .unwrap();
        assert!(libinput.inputs.is_empty());
        assert!(libinput.dev_to_fd.lock().unwrap().contains_key(&9));
        assert!(libinput.pending_open.contains_key(&9));

        state.session_active = true;
        libinput
            .process(&mut state, LibinputAction::SessionActive, &mut dispatcher)
            .unwrap();
        assert!(libinput.pending_open.is_empty());
        assert!(!dispatcher.shutdown_requested());
        assert!(dispatcher.test_has_queued_action(|action: &DbusAction| {
            matches!(action, DbusAction::ReleaseDevice { devnum: 9 })
        }));
        assert!(dispatcher.test_has_queued_action(|action: &LibinputAction| {
            matches!(action, LibinputAction::CloseFailedFd { devnum: 9 })
        }));
        assert!(dispatcher.test_has_queued_action(|action: &UdevAction| {
            matches!(action, UdevAction::InputLost { devnum: 9 })
        }));
    }
}

#[cfg(test)]
mod fault_tests {
    use std::os::fd::AsRawFd;

    use crate::{
        runner::{Dispatcher, Model, ModelFailure, ShutdownReason},
        test_support::state_for_tests,
    };

    use super::{Libinput, LibinputAction};

    #[test]
    fn a_poll_failure_shuts_the_session_down() {
        let mut input = Libinput::new();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let error = input
            .process(
                &mut state,
                LibinputAction::PollFailed { message: "input closed".into() },
                &mut dispatcher,
            )
            .expect_err("poll failure is fatal");
        assert!(matches!(
            error,
            ModelFailure::Shutdown(ShutdownReason::Fatal { source: "libinput", .. })
        ));
    }

    #[test]
    fn a_dispatch_failure_leaves_the_session_running() {
        let mut input = Libinput::new();
        let null = std::fs::File::open("/dev/null").unwrap();
        let fd = input.libinput.as_raw_fd();
        assert_eq!(unsafe { libc::dup2(null.as_raw_fd(), fd) }, fd);
        input.dispatch().expect_err("libinput fd was replaced");

        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        input
            .process(&mut state, LibinputAction::Event, &mut dispatcher)
            .expect("a dispatch error is recoverable");
        assert!(!dispatcher.shutdown_requested());
    }
}
