use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
    time::Instant,
};

use crate::{
    clients::{
        active_cursor_surface_refresh_params, active_dnd_icon_surface_refresh_params,
        root_surface_outputs_at, Client, ClientAction, ClientId, Resolved,
    },
    config,
    cursor::{CursorSourceRef, CursorState},
    drm::{request_cursor_outputs_for_points, request_outputs_for_points},
    input::{
        apply_pointer_press_keyboard_focus, maybe_dismiss_popup_grab_on_button,
        popup_keyboard_focus, refresh_drag_focus, set_keyboard_focus, ActiveGrabState, ImeState,
        PointerInteractiveGrab, ScenePick, SurfaceFocusPick, ToplevelDragEnd, ToplevelDragState,
        WindowHit,
    },
    protocol_generated::{
        Array, ExtDataControlDeviceV1Id, WaylandId, WlDataDeviceId, WlDataOfferId, WlDataSourceId,
        WlKeyboardId, WlPointerId, WlSeatId, WlSurfaceId, XdgPopupId, XdgToplevelId,
        ZwlrDataControlDeviceV1Id, ZwpConfinedPointerV1Id, ZwpLockedPointerV1Id,
        ZwpPrimarySelectionDeviceV1Id, ZwpRelativePointerV1Id,
    },
    root_geometry::WindowTargetGeometry,
    runner::Dispatcher,
    seats::SeatId,
    state::{
        DragNegotiationState, DragPhase, DragState, DragTargetState, OutputId,
        PrimarySelectionSourceState, SelectionSourceState, State, WorkspaceId,
    },
    tiling::SplitDragPair,
    wayland_objects::{
        xdg_surface::xdg_toplevel::{InteractiveSizeConstraints, ToplevelDecorationMode},
        zwlr_layer_surface_v1::LayerLayoutObjectSnapshot,
    },
    xkb::{KeyboardModifiers, KeymapBlob},
};

pub use crate::input::SurfaceFocus;
#[cfg(test)]
pub(crate) use crate::input::{
    surface_focus_pick_at, types::PointerFocus, CompositorZone, SurfaceRect,
};

const POINTER_MOVE_CURSOR_ICON_NAMES: &[&str] = &["grab", "grabbing", "move"];
const POINTER_RESIZE_NW_CURSOR_ICON_NAMES: &[&str] = &["nw-resize", "size_fdiag"];
const POINTER_RESIZE_NE_CURSOR_ICON_NAMES: &[&str] = &["ne-resize", "size_bdiag"];
const POINTER_RESIZE_SW_CURSOR_ICON_NAMES: &[&str] = &["sw-resize", "size_bdiag"];
const POINTER_RESIZE_SE_CURSOR_ICON_NAMES: &[&str] = &["se-resize", "size_fdiag"];
const POINTER_RESIZE_N_CURSOR_ICON_NAMES: &[&str] = &["n-resize", "size_ver"];
const POINTER_RESIZE_S_CURSOR_ICON_NAMES: &[&str] = &["s-resize", "size_ver"];
const POINTER_RESIZE_W_CURSOR_ICON_NAMES: &[&str] = &["w-resize", "size_hor"];
const POINTER_RESIZE_E_CURSOR_ICON_NAMES: &[&str] = &["e-resize", "size_hor"];

/// Time of one input event, in microseconds on CLOCK_MONOTONIC (libinput's
/// clock and resolution). `wl_pointer` and `wl_keyboard` events carry
/// `msec()`; `zwp_input_timestamps_v1.timestamp` carries the full value.
/// A source that only has milliseconds (virtual devices, compositor-made
/// events) uses `from_msec`, so its full value is `msec * 1_000_000` ns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputTime {
    usec: u64,
}

impl InputTime {
    pub const fn from_usec(usec: u64) -> Self {
        Self { usec }
    }

    pub const fn from_msec(msec: u32) -> Self {
        Self { usec: msec as u64 * 1000 }
    }

    /// `usec` when it truncates to `msec`, else `from_msec(msec)`, so the
    /// 32-bit wire time stays exactly what the caller computed.
    pub fn from_msec_and_usec(msec: u32, usec: u64) -> Self {
        let precise = Self::from_usec(usec);
        if precise.msec() == msec {
            precise
        } else {
            Self::from_msec(msec)
        }
    }

    /// Now, on libinput's clock (CLOCK_MONOTONIC) at microsecond resolution.
    pub fn now() -> Self {
        Self::from_usec(monotonic_time_usec())
    }

    pub const fn usec(self) -> u64 {
        self.usec
    }

    /// Milliseconds truncated to 32 bits, like `libinput_event_*_get_time`.
    pub const fn msec(self) -> u32 {
        (self.usec / 1000) as u32
    }

    /// `(tv_sec_hi, tv_sec_lo, tv_nsec)` for `zwp_input_timestamps_v1.timestamp`.
    pub const fn timestamp_parts(self) -> (u32, u32, u32) {
        let secs = self.usec / 1_000_000;
        let nsec = (self.usec % 1_000_000) * 1000;
        ((secs >> 32) as u32, secs as u32, nsec as u32)
    }
}

#[derive(Clone, Debug)]
pub enum SeatClientEvent {
    PointerEnter {
        serial: u32,
        surface: Resolved<WlSurfaceId>,
        x: f32,
        y: f32,
    },
    PointerLeave {
        serial: u32,
        surface: Resolved<WlSurfaceId>,
    },
    PointerMotion {
        time: InputTime,
        x: f32,
        y: f32,
    },
    /// Compositor-caused pointer relocation. Version 11 pointers receive `wl_pointer.warp`;
    /// older pointers receive `wl_pointer.motion` so they still learn the position.
    PointerWarp {
        time: InputTime,
        x: f32,
        y: f32,
    },
    PointerButton {
        serial: u32,
        time: InputTime,
        button: u32,
        state: u32,
    },
    /// One hardware scroll, expanded per pointer version into a single logical frame.
    PointerScroll(PointerScrollFrame),
    PointerFrame,
    PointerLockLocked {
        lock: Resolved<ZwpLockedPointerV1Id>,
    },
    PointerLockUnlocked {
        lock: Resolved<ZwpLockedPointerV1Id>,
    },
    PointerConfineConfined {
        confine: Resolved<ZwpConfinedPointerV1Id>,
    },
    PointerConfineUnconfined {
        confine: Resolved<ZwpConfinedPointerV1Id>,
    },
    /// Unclipped relative motion for `zwp_relative_pointer_v1` resources of the focused client.
    RelativePointerMotion {
        utime_hi: u32,
        utime_lo: u32,
        dx: f32,
        dy: f32,
        dx_unaccel: f32,
        dy_unaccel: f32,
    },
    /// `begin` for the focused client's gesture objects of `kind`.
    PointerGestureBegin {
        kind: crate::input::gesture::PointerGestureKind,
        serial: u32,
        time: u32,
        surface: Resolved<WlSurfaceId>,
        fingers: u32,
    },
    /// Logical deltas; the client applies its wire scale.
    PointerGestureSwipeUpdate {
        time: u32,
        dx: f32,
        dy: f32,
    },
    /// `scale` is absolute since `begin`; `rotation` is degrees clockwise since the previous event.
    PointerGesturePinchUpdate {
        time: u32,
        dx: f32,
        dy: f32,
        scale: f32,
        rotation: f32,
    },
    PointerGestureEnd {
        kind: crate::input::gesture::PointerGestureKind,
        serial: u32,
        time: u32,
        cancelled: bool,
    },
    KeyboardEnter {
        serial: u32,
        surface: Resolved<WlSurfaceId>,
        keys: Array,
    },
    KeyboardLeave {
        serial: u32,
        surface: Resolved<WlSurfaceId>,
    },
    KeyboardKey {
        serial: u32,
        time: InputTime,
        key: u32,
        state: u32,
    },
    KeyboardModifiers {
        serial: u32,
        mods_depressed: u32,
        mods_latched: u32,
        mods_locked: u32,
        group: u32,
    },
    /// The focused client is on a different keymap. `keys` empty means send
    /// the keymap while the client stays entered. Otherwise `leave`, keymap,
    /// `enter(keys)`.
    KeyboardKeymap {
        serial: u32,
        surface: Resolved<WlSurfaceId>,
        keymap: Rc<KeymapBlob>,
        keys: Array,
        mods_depressed: u32,
        mods_latched: u32,
        mods_locked: u32,
        group: u32,
    },
}

/// Physical source of one scroll frame. Device configuration such as natural scrolling stays in
/// libinput; this only names the source reported to the client.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerScrollSource {
    Wheel,
    Finger,
    Continuous,
    WheelTilt,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerScrollAxis {
    Vertical,
    Horizontal,
}

/// Physical motion compared with the logical axis value. Version 9 pointers receive this beside
/// the matching `wl_pointer.axis` event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerScrollDirection {
    Identical,
    Inverted,
}

/// One axis inside a scroll frame. A stop carries no distance: `axis_value120` must not be zero,
/// and a stop is not coupled to an axis event.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PointerAxisChange {
    Scroll {
        value: f32,
        /// Wheel steps for `wl_pointer` versions 5 through 7. Versions 8 and newer use `value120`.
        discrete: Option<i32>,
        /// High-resolution wheel distance in multiples of 120. Zero is omitted.
        value120: Option<i32>,
        relative_direction: Option<PointerScrollDirection>,
    },
    Stop,
}

/// Scroll data shared by every pointer resource of the focused client.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerScrollFrame {
    pub time: InputTime,
    pub source: PointerScrollSource,
    pub vertical: Option<PointerAxisChange>,
    pub horizontal: Option<PointerAxisChange>,
}

/// Version-independent scroll events. [`pointer_scroll_protocol_events`] drops the ones a pointer
/// version cannot receive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PointerScrollWireEvent {
    Source(PointerScrollSource),
    Discrete { axis: PointerScrollAxis, discrete: i32 },
    Value120 { axis: PointerScrollAxis, value120: i32 },
    RelativeDirection { axis: PointerScrollAxis, direction: PointerScrollDirection },
    Axis { time: u32, axis: PointerScrollAxis, value_bits: u32 },
    Stop { time: u32, axis: PointerScrollAxis },
    Frame,
}

pub(crate) fn pointer_scroll_protocol_events(
    version: u32,
    frame: &PointerScrollFrame,
) -> Vec<PointerScrollWireEvent> {
    use crate::protocol_generated::wl_pointer::{
        AXIS_RELATIVE_DIRECTION_SINCE, AXIS_SOURCE_SINCE, AXIS_STOP_SINCE, AXIS_VALUE120_SINCE,
        FRAME_SINCE,
    };

    let present = [
        frame
            .vertical
            .map(|change| (PointerScrollAxis::Vertical, change)),
        frame
            .horizontal
            .map(|change| (PointerScrollAxis::Horizontal, change)),
    ];
    if present.iter().all(Option::is_none) {
        return Vec::new();
    }

    let mut events = Vec::new();
    if version >= AXIS_SOURCE_SINCE {
        events.push(PointerScrollWireEvent::Source(frame.source));
    }
    for change in present.into_iter().flatten() {
        let (axis, PointerAxisChange::Scroll { value, discrete, value120, relative_direction }) =
            change
        else {
            continue;
        };
        if (AXIS_SOURCE_SINCE..AXIS_VALUE120_SINCE).contains(&version) {
            if let Some(discrete) = discrete.filter(|discrete| *discrete != 0) {
                events.push(PointerScrollWireEvent::Discrete { axis, discrete });
            }
        }
        if version >= AXIS_VALUE120_SINCE {
            if let Some(value120) = value120.filter(|value120| *value120 != 0) {
                events.push(PointerScrollWireEvent::Value120 { axis, value120 });
            }
        }
        if version >= AXIS_RELATIVE_DIRECTION_SINCE {
            if let Some(direction) = relative_direction {
                events.push(PointerScrollWireEvent::RelativeDirection { axis, direction });
            }
        }
        events.push(PointerScrollWireEvent::Axis {
            time: frame.time.msec(),
            axis,
            value_bits: value.to_bits(),
        });
    }
    if version >= AXIS_STOP_SINCE {
        for (axis, change) in present.into_iter().flatten() {
            if matches!(change, PointerAxisChange::Stop) {
                events.push(PointerScrollWireEvent::Stop { time: frame.time.msec(), axis });
            }
        }
    }
    if version >= FRAME_SINCE
        && events
            .iter()
            .any(|event| !matches!(event, PointerScrollWireEvent::Source(_)))
    {
        events.push(PointerScrollWireEvent::Frame);
    } else if version < FRAME_SINCE {
        events.retain(|event| matches!(event, PointerScrollWireEvent::Axis { .. }));
    }
    events
}

#[derive(Clone, Debug)]
struct PopupGrabState {
    client_id: ClientId,
    popup_stack: Vec<(Resolved<XdgPopupId>, Resolved<WlSurfaceId>)>,
}

#[derive(Clone, Copy, Debug)]
struct PointerPressState {
    serial: u32,
    focus: SurfaceFocus,
}

#[derive(Clone, Copy, Debug)]
struct PointerEnterState {
    serial: u32,
    client_id: ClientId,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SeatClientRemovalResult {
    pub cursor_changed: bool,
    pub interactive_grab_cleared: bool,
    pub keyboard_focus_cleared: bool,
    /// The removed client owned the clipboard through an X selection source.
    pub selection_cleared: bool,
    /// The removed client owned the primary selection through an X selection source.
    pub primary_selection_cleared: bool,
}

#[derive(Clone, Copy, Debug)]
struct KeyboardTriggerState {
    serial: u32,
    focus: SurfaceFocus,
}

/// The latest button and key serials this seat sent, all to one client. An
/// event sent to another client starts over, so the serials stay recent.
#[derive(Clone, Copy, Debug)]
struct PopupTriggerState {
    client_id: ClientId,
    /// Latest button press, button release, key press and key release. A click
    /// is often over before the client asks for its grab with the press serial.
    serials: [Option<u32>; 4],
}

#[derive(Clone, Copy, Debug)]
struct SerialRange {
    lo: u32,
    hi: u32,
}

const MAX_TRACKED_SERIAL_RANGES: usize = 32;
const MAX_KEYBOARD_FOCUS_HISTORY: usize = 64;

pub struct SeatState {
    id: crate::seats::SeatId,
    name: String,
    /// Set while `remove_seat` releases this seat: focus normalization yields
    /// `None` and pointer focus refresh does nothing.
    pub(crate) retiring: bool,
    /// Shared with every other seat, see `Seats::serial_counter`.
    serial: Rc<std::cell::Cell<u32>>,
    /// xkb state, pressed keys and modifiers of this seat. Keymap: `State::xkb`.
    pub(crate) keyboard: crate::xkb::KeyboardState,
    pub(crate) pointer_pos: (f64, f64),
    pointer_positioned: bool,
    pub(crate) pointer_focus: Option<SurfaceFocusPick>,
    last_pointer_enter: Option<PointerEnterState>,
    pub(crate) keyboard_focus: Option<SurfaceFocus>,
    keyboard_focus_history: VecDeque<SurfaceFocus>,
    pub(crate) pointer_button_count: u32,
    /// Surface that received the first button press and keeps pointer focus
    /// until the last release, wherever the pointer goes. Read through
    /// `input::focus::implicit_pointer_grab_pick`, which drops a stale one.
    pub(crate) implicit_pointer_grab: Option<SurfaceFocus>,
    /// Buttons held on this seat, each with the press id that took it down.
    pressed_buttons: BTreeMap<u32, u64>,
    /// Source of press ids. Bumped for every press the seat accepts.
    button_press_epoch: u64,
    last_pointer_press: Option<PointerPressState>,
    last_keyboard_trigger: Option<KeyboardTriggerState>,
    last_popup_trigger: Option<PopupTriggerState>,
    cursor: CursorState,
    popup_grab: Option<PopupGrabState>,
    pub(crate) pointer_interactive_grab: Option<ActiveGrabState>,
    /// Tiles to snap on the relayout that follows release of a tiled resize.
    /// The grab is already cleared by then. Emptied once the animation pump
    /// has applied that relayout.
    pub(crate) tiled_resize_snap_windows: BTreeSet<crate::window::WindowId>,
    /// Layout cloned before a tiled drag left the tree. Dropped without restore
    /// when the dragged surface is gone.
    pub(crate) tiled_drag_origin: Option<crate::tiling::ExtractedTiledLeaf>,
    client_serials: BTreeMap<ClientId, VecDeque<SerialRange>>,
    data_device_resources: BTreeMap<ClientId, Vec<Resolved<WlDataDeviceId>>>,
    data_control_devices: BTreeMap<ClientId, Vec<Resolved<ZwlrDataControlDeviceV1Id>>>,
    ext_data_control_devices: BTreeMap<ClientId, Vec<Resolved<ExtDataControlDeviceV1Id>>>,
    primary_selection_devices: BTreeMap<ClientId, Vec<Resolved<ZwpPrimarySelectionDeviceV1Id>>>,
    selection_source: Option<SelectionSourceState>,
    selection_serial: u32,
    primary_selection_source: Option<PrimarySelectionSourceState>,
    primary_selection_serial: u32,
    active_drag: Option<DragState>,
    /// `xdg_toplevel_drag_v1` riding on `active_drag`, when the source has one.
    pub(crate) toplevel_drag: Option<ToplevelDragState>,
    pointer_resources: BTreeMap<ClientId, Vec<Resolved<WlPointerId>>>,
    relative_pointers: BTreeMap<Resolved<WlPointerId>, Vec<Resolved<ZwpRelativePointerV1Id>>>,
    /// `zwp_pointer_gesture_*_v1` objects, per `wl_pointer` they were created for.
    pointer_gestures:
        BTreeMap<Resolved<WlPointerId>, Vec<crate::input::gesture::PointerGestureResource>>,
    /// The libinput gesture in progress, if any. `target` is the client that got `begin`.
    pub(crate) active_pointer_gesture: Option<crate::input::gesture::ActivePointerGesture>,
    pub(crate) active_pointer_lock: Option<Resolved<ZwpLockedPointerV1Id>>,
    pub(crate) active_pointer_confine: Option<Resolved<ZwpConfinedPointerV1Id>>,
    keyboard_resources: BTreeMap<ClientId, Vec<Resolved<WlKeyboardId>>>,
    /// `zwp_input_timestamps_v1` subscriptions per `wl_keyboard`/`wl_pointer`.
    pub(crate) input_timestamps: crate::input::timestamps::InputTimestampsRegistry,
    /// Keymap last sent to each client. Absent means the hardware keymap, id 0.
    client_keymaps: BTreeMap<ClientId, Rc<KeymapBlob>>,
    intercepted_keyboard_keys: BTreeSet<u32>,
    intercepted_pointer_buttons: BTreeSet<u32>,
    pub(crate) ime: ImeState,
    /// Last real input event on this seat (libinput or a virtual pointer).
    /// Absent until the first one.
    /// A held key or button does not refresh it, and neither do synthetic
    /// pause releases or focus changes.
    last_real_input: Option<Instant>,
    /// Last (surface, outputs) for which an icon or cursor tree refresh was
    /// dispatched on pointer motion. Motion skips the refresh when this is unchanged.
    cursor_outputs_hint: Option<(Resolved<WlSurfaceId>, Vec<OutputId>)>,
    dnd_icon_outputs_hint: Option<(Resolved<WlSurfaceId>, Vec<OutputId>)>,
    /// Live zwlr_virtual_pointer_v1 objects driving this seat.
    pub(crate) virtual_pointers: u32,
    /// Keyboard focus of this seat when a session lock started (seat0 keeps
    /// `SessionLock`'s `PreLockFocus`).
    pub(crate) pre_lock_keyboard_focus: Option<SurfaceFocus>,
    origin: crate::seats::SeatOrigin,
    /// This seat's `wl_seat` global. `None` for seat0 (advertised by
    /// `Globals::initialize`) and for seats created in unit tests.
    global: Option<crate::globals::GlobalName>,
    /// libinput devices with the pointer capability assigned to this seat.
    pub(crate) pointer_devices: u32,
}

impl SeatState {
    pub(crate) fn new(
        id: crate::seats::SeatId,
        name: String,
        serial: Rc<std::cell::Cell<u32>>,
        keyboard: crate::xkb::KeyboardState,
    ) -> Self {
        let mut cursor = CursorState::default();
        let _ = cursor.ensure_default_named_cursor();
        Self {
            id,
            name,
            retiring: false,
            serial,
            keyboard,
            pointer_pos: (0.0, 0.0),
            pointer_positioned: false,
            pointer_focus: None,
            last_pointer_enter: None,
            keyboard_focus: None,
            keyboard_focus_history: VecDeque::new(),
            pointer_button_count: 0,
            implicit_pointer_grab: None,
            pressed_buttons: BTreeMap::new(),
            button_press_epoch: 0,
            last_pointer_press: None,
            last_keyboard_trigger: None,
            last_popup_trigger: None,
            cursor,
            popup_grab: None,
            pointer_interactive_grab: None,
            tiled_resize_snap_windows: BTreeSet::new(),
            tiled_drag_origin: None,
            client_serials: BTreeMap::default(),
            data_device_resources: BTreeMap::default(),
            data_control_devices: BTreeMap::default(),
            ext_data_control_devices: BTreeMap::default(),
            primary_selection_devices: BTreeMap::default(),
            selection_source: None,
            selection_serial: 0,
            primary_selection_source: None,
            primary_selection_serial: 0,
            active_drag: None,
            toplevel_drag: None,
            pointer_resources: BTreeMap::default(),
            relative_pointers: BTreeMap::default(),
            pointer_gestures: BTreeMap::default(),
            active_pointer_gesture: None,
            active_pointer_lock: None,
            active_pointer_confine: None,
            keyboard_resources: BTreeMap::default(),
            input_timestamps: Default::default(),
            client_keymaps: BTreeMap::default(),
            intercepted_keyboard_keys: BTreeSet::default(),
            intercepted_pointer_buttons: BTreeSet::default(),
            ime: ImeState::default(),
            last_real_input: None,
            cursor_outputs_hint: None,
            dnd_icon_outputs_hint: None,
            virtual_pointers: 0,
            pre_lock_keyboard_focus: None,
            origin: crate::seats::SeatOrigin::Default,
            global: None,
            pointer_devices: 0,
        }
    }
}

#[cfg(test)]
impl Default for SeatState {
    fn default() -> Self {
        Self::new(
            crate::seats::SeatId::SEAT0,
            crate::seats::SEAT0_NAME.to_string(),
            Rc::new(std::cell::Cell::new(1)),
            crate::xkb::Xkb::new().create_keyboard_state(),
        )
    }
}

/// Install or clear the compositor-owned source for one X selection.
///
/// The seat serial advances, the previous source is cancelled, and the new
/// value is published to the focused client and to data-control devices.
pub(crate) fn install_x_selection(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    kind: crate::xwayland::SelectionKind,
    source: Option<crate::state::XSelectionSource>,
) {
    let serial = state.seats.seat0.next_serial();
    match kind {
        crate::xwayland::SelectionKind::Clipboard => {
            let previous = state
                .seats
                .seat0
                .replace_selection_source(source.map(SelectionSourceState::Xwayland), serial);
            if let Some(previous) = previous {
                previous.cancelled(dispatcher);
            }
            state
                .seats
                .seat0
                .publish_clipboard_selection(dispatcher, None);
        }
        crate::xwayland::SelectionKind::Primary => {
            let previous = state.seats.seat0.replace_primary_selection_source(
                source.map(PrimarySelectionSourceState::Xwayland),
                serial,
            );
            if let Some(previous) = previous {
                previous.cancelled(dispatcher);
            }
            state
                .seats
                .seat0
                .publish_primary_selection(dispatcher, None);
        }
    }
}

impl SeatState {
    /// Record one real input event.
    ///
    /// Idle time starts at this instant. A key or button that stays down does
    /// not call this again, so holding input does not postpone idle.
    pub(crate) fn note_real_input(&mut self, at: Instant) {
        self.last_real_input = Some(at);
    }

    pub(crate) fn last_real_input(&self) -> Option<Instant> {
        self.last_real_input
    }

    /// Drop pointer and keyboard device state after input devices are removed.
    ///
    /// The activity clock stays. Device removal is not a new input, and idle
    /// time keeps running from the last real event.
    pub fn clear_device_state(&mut self) {
        self.pointer_button_count = 0;
        self.pressed_buttons.clear();
        self.last_pointer_press = None;
        self.last_keyboard_trigger = None;
        self.last_popup_trigger = None;
        self.popup_grab = None;
        self.pointer_interactive_grab = None;
        self.tiled_drag_origin = None;
        self.intercepted_keyboard_keys.clear();
        self.intercepted_pointer_buttons.clear();
        self.pointer_focus = None;
        self.keyboard_focus = None;
        self.active_pointer_lock = None;
        self.active_pointer_confine = None;
        self.keyboard_focus_history.clear();
        self.last_pointer_enter = None;
        self.active_drag = None;
        self.active_pointer_gesture = None;
    }

    pub fn register_pointer(&mut self, pointer: Resolved<WlPointerId>) {
        let resources = self
            .pointer_resources
            .entry(pointer.client_id())
            .or_default();
        if !resources.contains(&pointer) {
            resources.push(pointer);
        }
    }

    pub fn unregister_pointer(&mut self, pointer: Resolved<WlPointerId>) {
        remove_resource(&mut self.pointer_resources, pointer.client_id(), pointer);
        self.relative_pointers.remove(&pointer);
        self.pointer_gestures.remove(&pointer);
        self.input_timestamps.forget_pointer(pointer);
    }

    pub fn register_relative_pointer(
        &mut self,
        pointer: Resolved<WlPointerId>,
        relative: Resolved<ZwpRelativePointerV1Id>,
    ) {
        let resources = self.relative_pointers.entry(pointer).or_default();
        if !resources.contains(&relative) {
            resources.push(relative);
        }
    }

    pub fn unregister_relative_pointer(
        &mut self,
        pointer: Resolved<WlPointerId>,
        relative: ZwpRelativePointerV1Id,
    ) {
        let Some(resources) = self.relative_pointers.get_mut(&pointer) else {
            return;
        };
        resources.retain(|registered| registered.wayland_id() != relative);
        if resources.is_empty() {
            self.relative_pointers.remove(&pointer);
        }
    }

    pub fn relative_pointers(
        &self,
        pointer: Resolved<WlPointerId>,
    ) -> &[Resolved<ZwpRelativePointerV1Id>] {
        self.relative_pointers
            .get(&pointer)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn relative_pointers_for_client(
        &self,
        client_id: ClientId,
    ) -> Vec<Resolved<ZwpRelativePointerV1Id>> {
        self.relative_pointers
            .iter()
            .filter(|(pointer, _)| pointer.client_id() == client_id)
            .flat_map(|(_, relatives)| relatives.iter().copied())
            .collect()
    }

    pub(crate) fn register_pointer_gesture(
        &mut self,
        pointer: Resolved<WlPointerId>,
        gesture: crate::input::gesture::PointerGestureResource,
    ) {
        let resources = self.pointer_gestures.entry(pointer).or_default();
        if !resources.contains(&gesture) {
            resources.push(gesture);
        }
    }

    pub(crate) fn unregister_pointer_gesture(
        &mut self,
        pointer: Resolved<WlPointerId>,
        gesture: WaylandId,
    ) {
        let Some(resources) = self.pointer_gestures.get_mut(&pointer) else {
            return;
        };
        resources.retain(|registered| registered.wayland_id() != gesture);
        if resources.is_empty() {
            self.pointer_gestures.remove(&pointer);
        }
    }

    pub(crate) fn pointer_gestures_for_client(
        &self,
        client_id: ClientId,
        kind: crate::input::gesture::PointerGestureKind,
    ) -> Vec<crate::input::gesture::PointerGestureResource> {
        self.pointer_gestures
            .iter()
            .filter(|(pointer, _)| pointer.client_id() == client_id)
            .flat_map(|(_, gestures)| gestures.iter().copied())
            .filter(|gesture| gesture.kind() == kind)
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn pointer_gestures(
        &self,
        pointer: Resolved<WlPointerId>,
    ) -> &[crate::input::gesture::PointerGestureResource] {
        self.pointer_gestures
            .get(&pointer)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn register_keyboard(&mut self, keyboard: Resolved<WlKeyboardId>) {
        let resources = self
            .keyboard_resources
            .entry(keyboard.client_id())
            .or_default();
        if !resources.contains(&keyboard) {
            resources.push(keyboard);
        }
    }

    pub fn unregister_keyboard(&mut self, keyboard: Resolved<WlKeyboardId>) {
        remove_resource(&mut self.keyboard_resources, keyboard.client_id(), keyboard);
        self.input_timestamps.forget_keyboard(keyboard);
    }

    pub(crate) fn client_keymap(&self, client_id: ClientId) -> Option<Rc<KeymapBlob>> {
        self.client_keymaps.get(&client_id).cloned()
    }

    pub(crate) fn remember_client_keymap(&mut self, client_id: ClientId, keymap: Rc<KeymapBlob>) {
        self.client_keymaps.insert(client_id, keymap);
    }

    pub fn register_data_device(&mut self, data_device: Resolved<WlDataDeviceId>) {
        let resources = self
            .data_device_resources
            .entry(data_device.client_id())
            .or_default();
        if !resources.contains(&data_device) {
            resources.push(data_device);
        }
    }

    pub fn unregister_data_device(&mut self, data_device: Resolved<WlDataDeviceId>) {
        remove_resource(&mut self.data_device_resources, data_device.client_id(), data_device);
    }

    pub fn register_data_control_device(&mut self, device: Resolved<ZwlrDataControlDeviceV1Id>) {
        let devices = self
            .data_control_devices
            .entry(device.client_id())
            .or_default();
        if !devices.contains(&device) {
            devices.push(device);
        }
    }

    pub fn unregister_data_control_device(&mut self, device: Resolved<ZwlrDataControlDeviceV1Id>) {
        remove_resource(&mut self.data_control_devices, device.client_id(), device);
    }

    pub fn data_control_devices(
        &self,
        client_id: ClientId,
    ) -> Vec<Resolved<ZwlrDataControlDeviceV1Id>> {
        self.data_control_devices
            .get(&client_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn data_control_client_ids(&self) -> Vec<ClientId> {
        self.data_control_devices.keys().copied().collect()
    }

    pub fn register_ext_data_control_device(&mut self, device: Resolved<ExtDataControlDeviceV1Id>) {
        let devices = self
            .ext_data_control_devices
            .entry(device.client_id())
            .or_default();
        if !devices.contains(&device) {
            devices.push(device);
        }
    }

    pub fn unregister_ext_data_control_device(
        &mut self,
        device: Resolved<ExtDataControlDeviceV1Id>,
    ) {
        remove_resource(&mut self.ext_data_control_devices, device.client_id(), device);
    }

    pub fn ext_data_control_devices(
        &self,
        client_id: ClientId,
    ) -> Vec<Resolved<ExtDataControlDeviceV1Id>> {
        self.ext_data_control_devices
            .get(&client_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn ext_data_control_client_ids(&self) -> Vec<ClientId> {
        self.ext_data_control_devices.keys().copied().collect()
    }

    /// Tell the focused `wl_data_device` and every data-control device that the clipboard changed.
    /// `skip` is a client whose socket is already going away.
    pub fn publish_clipboard_selection(&self, dispatcher: &mut Dispatcher, skip: Option<ClientId>) {
        if let Some(focus) = self.keyboard_focus() {
            if skip != Some(focus.client_id()) {
                dispatcher.dispatch_to(
                    focus.client_id(),
                    ClientAction::RefreshDataDeviceSelection { seat: self.id },
                );
            }
        }
        for client_id in self.data_control_client_ids() {
            if skip == Some(client_id) {
                continue;
            }
            dispatcher.dispatch_to(
                client_id,
                ClientAction::RefreshDataControlSelection { seat: self.id },
            );
        }
        for client_id in self.ext_data_control_client_ids() {
            if skip == Some(client_id) {
                continue;
            }
            dispatcher.dispatch_to(
                client_id,
                ClientAction::RefreshExtDataControlSelection { seat: self.id },
            );
        }
        if self.id == SeatId::SEAT0 {
            dispatcher.dispatch(crate::xwayland::XwaylandAction::SelectionChanged(
                crate::xwayland::SelectionKind::Clipboard,
            ));
        }
    }

    pub fn register_primary_selection_device(
        &mut self,
        device: Resolved<ZwpPrimarySelectionDeviceV1Id>,
    ) {
        let devices = self
            .primary_selection_devices
            .entry(device.client_id())
            .or_default();
        if !devices.contains(&device) {
            devices.push(device);
        }
    }

    pub fn unregister_primary_selection_device(
        &mut self,
        device: Resolved<ZwpPrimarySelectionDeviceV1Id>,
    ) {
        remove_resource(&mut self.primary_selection_devices, device.client_id(), device);
    }

    pub fn primary_selection_devices(
        &self,
        client_id: ClientId,
    ) -> Vec<Resolved<ZwpPrimarySelectionDeviceV1Id>> {
        self.primary_selection_devices
            .get(&client_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Tell the keyboard-focused `zwp_primary_selection_device_v1` and every
    /// data-control client that the primary selection changed. Unfocused zwp
    /// devices keep their current offer until focus moves. The data-control
    /// refresh skips version-1 devices. `skip` is a client whose socket is
    /// already going away.
    pub fn publish_primary_selection(&self, dispatcher: &mut Dispatcher, skip: Option<ClientId>) {
        if let Some(focus) = self.keyboard_focus() {
            if skip != Some(focus.client_id()) {
                dispatcher.dispatch_to(
                    focus.client_id(),
                    ClientAction::RefreshPrimarySelection { seat: self.id },
                );
            }
        }
        for client_id in self.data_control_client_ids() {
            if skip == Some(client_id) {
                continue;
            }
            dispatcher.dispatch_to(
                client_id,
                ClientAction::RefreshDataControlPrimarySelection { seat: self.id },
            );
        }
        for client_id in self.ext_data_control_client_ids() {
            if skip == Some(client_id) {
                continue;
            }
            dispatcher.dispatch_to(
                client_id,
                ClientAction::RefreshExtDataControlPrimarySelection { seat: self.id },
            );
        }
        if self.id == SeatId::SEAT0 {
            dispatcher.dispatch(crate::xwayland::XwaylandAction::SelectionChanged(
                crate::xwayland::SelectionKind::Primary,
            ));
        }
    }

    pub fn primary_selection_source(&self) -> Option<PrimarySelectionSourceState> {
        self.primary_selection_source
    }

    pub fn primary_selection_serial(&self) -> u32 {
        self.primary_selection_serial
    }

    pub fn validate_primary_selection_serial(&self, serial: u32) -> bool {
        let current = self.primary_selection_serial;
        current == 0 || current.wrapping_sub(serial) >= (u32::MAX / 2)
    }

    pub fn replace_primary_selection_source(
        &mut self,
        source: Option<PrimarySelectionSourceState>,
        serial: u32,
    ) -> Option<PrimarySelectionSourceState> {
        self.primary_selection_serial = serial;
        std::mem::replace(&mut self.primary_selection_source, source)
    }

    pub fn set_primary_selection_serial(&mut self, serial: u32) {
        self.primary_selection_serial = serial;
    }

    pub fn pointer_resources(&self, client_id: ClientId) -> Vec<Resolved<WlPointerId>> {
        self.pointer_resources
            .get(&client_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn keyboard_resources(&self, client_id: ClientId) -> Vec<Resolved<WlKeyboardId>> {
        self.keyboard_resources
            .get(&client_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn data_device_resources(&self, client_id: ClientId) -> Vec<Resolved<WlDataDeviceId>> {
        self.data_device_resources
            .get(&client_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn selection_source(&self) -> Option<SelectionSourceState> {
        self.selection_source
    }

    pub fn selection_serial(&self) -> u32 {
        self.selection_serial
    }

    pub fn replace_selection_source(
        &mut self,
        source: Option<SelectionSourceState>,
        serial: u32,
    ) -> Option<SelectionSourceState> {
        self.selection_serial = serial;
        std::mem::replace(&mut self.selection_source, source)
    }

    pub fn validate_selection_serial(&self, serial: u32) -> bool {
        let current = self.selection_serial;
        current == 0 || current.wrapping_sub(serial) >= (u32::MAX / 2)
    }

    pub fn validate_data_transfer_serial(
        &self,
        origin_surface: Resolved<WlSurfaceId>,
        serial: u32,
    ) -> bool {
        self.pointer_button_count > 0
            && self.last_pointer_press.is_some_and(|press| {
                press.serial == serial && press.focus.surface == origin_surface
            })
    }

    pub fn validate_client_serial(&self, client_id: ClientId, serial: u32) -> bool {
        let Some(serials) = self.client_serials.get(&client_id) else {
            return false;
        };
        for range in serials.iter().rev() {
            if serial.wrapping_sub(range.hi) as i32 > 0 {
                return false;
            }
            if serial.wrapping_sub(range.lo) as i32 >= 0 {
                return true;
            }
        }
        false
    }

    pub fn active_drag(&self) -> Option<DragState> {
        self.active_drag.clone()
    }

    pub fn active_drag_mut(&mut self) -> Option<&mut DragState> {
        self.active_drag.as_mut()
    }

    pub fn set_active_drag(&mut self, drag: DragState) -> Option<DragState> {
        std::mem::replace(&mut self.active_drag, Some(drag))
    }

    pub fn replace_active_drag(&mut self, drag: Option<DragState>) -> Option<DragState> {
        std::mem::replace(&mut self.active_drag, drag)
    }

    pub fn clear_active_drag(&mut self) -> Option<DragState> {
        self.replace_active_drag(None)
    }

    pub fn set_active_drag_target(&mut self, target: Option<DragTargetState>) -> bool {
        let Some(drag) = self.active_drag.as_mut() else {
            return false;
        };
        if drag.target == target {
            return false;
        }
        drag.target = target;
        drag.negotiation = DragNegotiationState::default();
        drag.phase = DragPhase::Dragging;
        true
    }

    pub fn register_active_drag_offer(
        &mut self,
        target_client_id: ClientId,
        offer: Resolved<WlDataOfferId>,
        has_finish_capable_offer: bool,
    ) -> bool {
        let Some(drag) = self.active_drag.as_mut() else {
            return false;
        };
        if drag
            .target
            .is_none_or(|target| target.client_id() != target_client_id)
        {
            return false;
        }
        if drag.negotiation.offer_ids.contains(&offer) {
            return false;
        }
        drag.negotiation.offer_ids.push(offer);
        drag.negotiation.has_finish_capable_offer |= has_finish_capable_offer;
        true
    }

    pub fn unregister_active_drag_offer(
        &mut self,
        target_client_id: ClientId,
        offer: Resolved<WlDataOfferId>,
    ) -> bool {
        let Some(drag) = self.active_drag.as_mut() else {
            return false;
        };
        if drag
            .target
            .is_none_or(|target| target.client_id() != target_client_id)
        {
            return false;
        }
        let len_before = drag.negotiation.offer_ids.len();
        drag.negotiation
            .offer_ids
            .retain(|candidate| *candidate != offer);
        len_before != drag.negotiation.offer_ids.len()
    }

    pub fn active_drag_contains_offer(
        &self,
        target_client_id: ClientId,
        offer: Resolved<WlDataOfferId>,
    ) -> bool {
        self.active_drag.as_ref().is_some_and(|drag| {
            drag.target
                .is_some_and(|target| target.client_id() == target_client_id)
                && drag.negotiation.offer_ids.contains(&offer)
        })
    }

    pub fn active_drag_offer_ids(
        &self,
        target_client_id: ClientId,
    ) -> Vec<Resolved<WlDataOfferId>> {
        self.active_drag
            .as_ref()
            .and_then(|drag| {
                drag.target
                    .is_some_and(|target| target.client_id() == target_client_id)
                    .then(|| drag.negotiation.offer_ids.clone())
            })
            .unwrap_or_default()
    }

    pub fn set_active_drag_accepted_mime(
        &mut self,
        target_client_id: ClientId,
        offer: Resolved<WlDataOfferId>,
        accepted_mime: Option<String>,
    ) -> bool {
        let Some(drag) = self.active_drag.as_mut() else {
            return false;
        };
        if drag
            .target
            .is_none_or(|target| target.client_id() != target_client_id)
            || !drag.negotiation.offer_ids.contains(&offer)
        {
            return false;
        }
        if drag.negotiation.accepted_mime == accepted_mime {
            return false;
        }
        drag.negotiation.accepted_mime = accepted_mime;
        true
    }

    pub fn set_active_drag_negotiation_actions(
        &mut self,
        target_client_id: ClientId,
        offer: Resolved<WlDataOfferId>,
        destination_actions: u32,
        preferred_action: u32,
        chosen_action: u32,
    ) -> bool {
        let Some(drag) = self.active_drag.as_mut() else {
            return false;
        };
        if drag
            .target
            .is_none_or(|target| target.client_id() != target_client_id)
            || !drag.negotiation.offer_ids.contains(&offer)
        {
            return false;
        }
        if drag.negotiation.destination_actions == destination_actions
            && drag.negotiation.preferred_action == preferred_action
            && drag.negotiation.chosen_action == chosen_action
        {
            return false;
        }
        drag.negotiation.destination_actions = destination_actions;
        drag.negotiation.preferred_action = preferred_action;
        drag.negotiation.chosen_action = chosen_action;
        true
    }

    pub fn set_active_drag_chosen_action(
        &mut self,
        target_client_id: ClientId,
        chosen_action: u32,
    ) -> bool {
        let Some(drag) = self.active_drag.as_mut() else {
            return false;
        };
        if drag
            .target
            .is_none_or(|target| target.client_id() != target_client_id)
        {
            return false;
        }
        if drag.negotiation.chosen_action == chosen_action {
            return false;
        }
        drag.negotiation.chosen_action = chosen_action;
        true
    }

    pub fn set_active_drag_finished(
        &mut self,
        target_client_id: ClientId,
        offer: Resolved<WlDataOfferId>,
        finished: bool,
    ) -> bool {
        let Some(drag) = self.active_drag.as_mut() else {
            return false;
        };
        if drag
            .target
            .is_none_or(|target| target.client_id() != target_client_id)
            || !drag.negotiation.offer_ids.contains(&offer)
        {
            return false;
        }
        if drag.negotiation.finished == finished {
            return false;
        }
        drag.negotiation.finished = finished;
        true
    }

    pub fn set_active_drag_phase(&mut self, phase: DragPhase) -> bool {
        let Some(drag) = self.active_drag.as_mut() else {
            return false;
        };
        if drag.phase == phase {
            return false;
        }
        drag.phase = phase;
        true
    }

    pub fn active_drag_can_drop(&self) -> bool {
        self.active_drag.as_ref().is_some_and(|drag| {
            if drag.phase != DragPhase::Dragging || drag.target.is_none() {
                return false;
            }
            if drag.source.is_none() {
                return true;
            }
            drag.negotiation.accepted_mime.is_some() && drag.negotiation.chosen_action != 0
        })
    }

    pub(crate) fn remove_client(&mut self, client_id: ClientId) -> SeatClientRemovalResult {
        let mut result = SeatClientRemovalResult::default();
        if self.toplevel_drag.as_ref().is_some_and(|drag| {
            drag.source.client_id() == client_id
                || drag
                    .attached
                    .as_ref()
                    .is_some_and(|attached| attached.toplevel.client_id() == client_id)
        }) {
            // The client's windows are going away, so there is nothing to place.
            self.toplevel_drag = None;
        }
        self.client_serials.remove(&client_id);
        if self
            .last_popup_trigger
            .is_some_and(|trigger| trigger.client_id == client_id)
        {
            self.last_popup_trigger = None;
        }
        self.data_device_resources.remove(&client_id);
        self.data_control_devices.remove(&client_id);
        self.ext_data_control_devices.remove(&client_id);
        self.primary_selection_devices.remove(&client_id);
        self.pointer_resources.remove(&client_id);
        self.relative_pointers
            .retain(|pointer, _| pointer.client_id() != client_id);
        self.pointer_gestures
            .retain(|pointer, _| pointer.client_id() != client_id);
        if let Some(gesture) = self.active_pointer_gesture.as_mut() {
            if gesture
                .target
                .is_some_and(|surface| surface.client_id() == client_id)
            {
                gesture.target = None;
            }
        }
        if self
            .active_pointer_lock
            .is_some_and(|lock| lock.client_id() == client_id)
        {
            self.active_pointer_lock = None;
        }
        if self
            .active_pointer_confine
            .is_some_and(|confine| confine.client_id() == client_id)
        {
            self.active_pointer_confine = None;
        }
        self.keyboard_resources.remove(&client_id);
        self.input_timestamps.forget_client(client_id);
        self.client_keymaps.remove(&client_id);
        if let Some(selection) = self.selection_source {
            if selection.owner_client_id() == client_id {
                result.selection_cleared = matches!(selection, SelectionSourceState::Xwayland(_));
                self.selection_source = None;
            }
        }
        if let Some(selection) = self.primary_selection_source {
            if selection.owner_client_id() == client_id {
                result.primary_selection_cleared =
                    matches!(selection, PrimarySelectionSourceState::Xwayland(_));
                self.primary_selection_source = None;
            }
        }
        if self
            .pointer_focus
            .is_some_and(|focus| focus.target.client_id() == client_id)
        {
            self.pointer_focus = None;
        }
        if self
            .implicit_pointer_grab
            .is_some_and(|focus| focus.client_id() == client_id)
        {
            self.implicit_pointer_grab = None;
        }
        if self
            .last_pointer_enter
            .is_some_and(|enter| enter.client_id == client_id)
        {
            self.last_pointer_enter = None;
        }
        if self
            .keyboard_focus
            .is_some_and(|focus| focus.client_id() == client_id)
        {
            self.keyboard_focus = None;
            result.keyboard_focus_cleared = true;
        }
        self.keyboard_focus_history
            .retain(|focus| focus.client_id() != client_id);
        if self
            .popup_grab
            .as_ref()
            .is_some_and(|grab| grab.client_id == client_id)
        {
            self.popup_grab = None;
        }
        if self.pointer_interactive_grab.is_some_and(|grab| {
            // A split resize is not tied to one client. It ends on the next
            // motion when every drag fails to resolve.
            let root_surface = match grab {
                PointerInteractiveGrab::Move { root_surface, .. }
                | PointerInteractiveGrab::Resize { root_surface, .. } => root_surface,
                PointerInteractiveGrab::MoveTiled(session) => session.root_surface,
                PointerInteractiveGrab::ResizeSplit { .. } => return false,
            };
            root_surface.client_id() == client_id
        }) {
            self.clear_pointer_interactive_grab();
            result.interactive_grab_cleared = true;
        }
        if self
            .active_drag
            .as_ref()
            .is_some_and(|drag| drag.source.initiator_client_id() == client_id)
        {
            self.active_drag = None;
        } else if let Some(drag) = self.active_drag.as_mut() {
            if drag
                .target
                .is_some_and(|target| target.client_id() == client_id)
            {
                drag.target = None;
                drag.negotiation = DragNegotiationState::default();
                drag.phase = DragPhase::Cancelled;
            }
        }
        result.cursor_changed = self.cursor.clear_for_client(client_id);
        result
    }

    pub(crate) fn next_serial(&mut self) -> u32 {
        let serial = self.serial.get();
        self.serial.set(serial.wrapping_add(1).max(1));
        serial
    }

    /// Next serial `next_serial` would return. For logs only.
    pub(crate) fn current_serial(&self) -> u32 {
        self.serial.get()
    }

    pub fn id(&self) -> crate::seats::SeatId {
        self.id
    }

    pub fn origin(&self) -> crate::seats::SeatOrigin {
        self.origin
    }

    pub(crate) fn set_origin(&mut self, origin: crate::seats::SeatOrigin) {
        self.origin = origin;
    }

    pub(crate) fn global(&self) -> Option<crate::globals::GlobalName> {
        self.global
    }

    pub(crate) fn set_global(&mut self, global: Option<crate::globals::GlobalName>) {
        self.global = global;
    }

    /// A device or virtual pointer is present; whether seat0 draws its cursor is
    /// `drm::seat0_draws_cursor`.
    pub(crate) fn has_pointer(&self) -> bool {
        self.pointer_devices > 0 || self.virtual_pointers > 0
    }

    pub(crate) fn popup_grab_contains_popup(&self, popup: Resolved<XdgPopupId>) -> bool {
        self.popup_grab
            .as_ref()
            .is_some_and(|grab| grab.popup_stack.iter().any(|(entry, _)| *entry == popup))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// A pointer press `start_drag` will accept for `focus`.
    #[cfg(test)]
    pub(crate) fn test_arm_drag_serial(&mut self, focus: SurfaceFocus) -> u32 {
        let serial = self.next_serial();
        self.record_pointer_button(1, serial, Some(focus));
        serial
    }

    fn record_pointer_button(&mut self, state: u32, serial: u32, focus: Option<SurfaceFocus>) {
        if state == 1 {
            self.pointer_button_count = self.pointer_button_count.saturating_add(1);
            self.last_pointer_press = focus.map(|focus| PointerPressState { serial, focus });
        } else {
            self.pointer_button_count = self.pointer_button_count.saturating_sub(1);
            if self.pointer_button_count == 0 {
                self.last_pointer_press = None;
            }
        }
    }

    fn record_keyboard_trigger(&mut self, serial: u32, focus: SurfaceFocus) {
        self.last_keyboard_trigger = Some(KeyboardTriggerState { serial, focus });
    }

    /// A button (`key == false`) or key event was sent to `client_id`.
    fn record_popup_trigger(&mut self, client_id: ClientId, key: bool, pressed: bool, serial: u32) {
        let fresh = PopupTriggerState { client_id, serials: [None; 4] };
        let trigger = self.last_popup_trigger.get_or_insert(fresh);
        if trigger.client_id != client_id {
            *trigger = fresh;
        }
        trigger.serials[usize::from(key) * 2 + usize::from(pressed)] = Some(serial);
    }

    /// `xdg_popup.grab` needs the serial of a latest button or key event this
    /// seat sent to `client_id`, with no such event sent to another client since.
    /// The client must also still hold a focus of this seat or its popup grab.
    pub(crate) fn validate_popup_grab_serial(&self, client_id: ClientId, serial: u32) -> bool {
        let holds_seat = self.popup_grab_client() == Some(client_id)
            || self
                .pointer_focus
                .is_some_and(|focus| focus.target.client_id() == client_id)
            || self
                .keyboard_focus
                .is_some_and(|focus| focus.client_id() == client_id);
        holds_seat
            && self.last_popup_trigger.is_some_and(|trigger| {
                trigger.client_id == client_id && trigger.serials.contains(&Some(serial))
            })
    }

    /// Keyboard focus on `focus` and a button press sent to its client, whose
    /// serial `xdg_popup.grab` accepts.
    #[cfg(test)]
    pub(crate) fn test_arm_popup_grab_serial(&mut self, focus: SurfaceFocus) -> u32 {
        let serial = self.next_serial();
        self.keyboard_focus = Some(focus);
        self.record_popup_trigger(focus.client_id(), false, true, serial);
        serial
    }

    pub(crate) fn record_client_serial(&mut self, client_id: ClientId, serial: u32) {
        let serials = self.client_serials.entry(client_id).or_default();
        let mut idx = serials.len();
        while idx > 0 && (serial.wrapping_sub(serials[idx - 1].hi) as i32) <= 0 {
            if (serial.wrapping_sub(serials[idx - 1].lo) as i32) >= 0 {
                return;
            }
            idx -= 1;
        }
        let merge_left = idx > 0 && serials[idx - 1].hi.wrapping_add(1) == serial;
        let merge_right = idx < serials.len() && serial.wrapping_add(1) == serials[idx].lo;
        match (merge_left, merge_right) {
            (true, true) => {
                serials[idx - 1].hi = serials[idx].hi;
                serials.remove(idx);
            }
            (true, false) => {
                serials[idx - 1].hi = serial;
            }
            (false, true) => {
                serials[idx].lo = serial;
            }
            (false, false) => {
                if serials.len() == MAX_TRACKED_SERIAL_RANGES {
                    if idx == 0 {
                        return;
                    }
                    serials.pop_front();
                    idx -= 1;
                }
                serials.insert(idx, SerialRange { lo: serial, hi: serial });
            }
        }
    }

    pub(crate) fn record_pointer_enter(&mut self, client_id: ClientId, serial: u32) {
        self.last_pointer_enter = Some(PointerEnterState { client_id, serial });
    }

    pub(crate) fn clear_pointer_enter(&mut self) {
        self.last_pointer_enter = None;
    }

    /// `serial` is the latest `wl_pointer.enter` serial, and that enter went to
    /// `client_id`. The enter is recorded when it is queued, so a newer enter the
    /// client has not read yet makes its older serial fail (intended).
    pub(crate) fn pointer_enter_serial_matches(&self, client_id: ClientId, serial: u32) -> bool {
        self.last_pointer_enter
            .is_some_and(|enter| enter.client_id == client_id && enter.serial == serial)
    }

    pub fn pointer_cursor_request_allowed(&self, client_id: ClientId, serial: u32) -> bool {
        if !self
            .pointer_focus
            .is_some_and(|focus| focus.target.client_id() == client_id)
        {
            return false;
        }
        self.last_pointer_enter
            .is_some_and(|enter| enter.client_id == client_id && enter.serial == serial)
            || (self.pointer_button_count > 0
                && self.last_pointer_press.is_some_and(|press| {
                    press.focus.client_id() == client_id && press.serial == serial
                }))
    }

    pub fn set_named_cursor(&mut self, client_id: ClientId, icon_names: &[&'static str]) -> bool {
        self.cursor.set_named_cursor(client_id, icon_names)
    }

    pub fn set_compositor_named_cursor(&mut self, icon_names: &[&'static str]) -> bool {
        self.cursor.set_compositor_named_cursor(icon_names)
    }

    pub fn set_default_cursor(&mut self) -> bool {
        self.cursor.ensure_default_named_cursor()
    }

    /// Unconditionally resets the seat cursor to the compositor default icon
    /// (replacing any client cursor or compositor resize/decoration icon).
    pub fn reset_default_cursor(&mut self) -> bool {
        self.cursor.set_default_named_cursor()
    }

    pub(crate) fn invalidate_implicit_grabs(&mut self) {
        self.pointer_button_count = 0;
        self.pressed_buttons.clear();
        self.last_pointer_press = None;
        self.last_keyboard_trigger = None;
        self.last_popup_trigger = None;
        self.client_serials.clear();
        self.intercepted_keyboard_keys.clear();
        self.intercepted_pointer_buttons.clear();
    }

    pub(crate) fn replace_cursor_outputs_hint(
        &mut self,
        hint: Option<(Resolved<WlSurfaceId>, Vec<OutputId>)>,
    ) -> bool {
        if self.cursor_outputs_hint == hint {
            return false;
        }
        self.cursor_outputs_hint = hint;
        true
    }

    pub(crate) fn replace_dnd_icon_outputs_hint(
        &mut self,
        hint: Option<(Resolved<WlSurfaceId>, Vec<OutputId>)>,
    ) -> bool {
        if self.dnd_icon_outputs_hint == hint {
            return false;
        }
        self.dnd_icon_outputs_hint = hint;
        true
    }

    pub(crate) fn clear_dnd_icon_outputs_hint(&mut self) {
        self.dnd_icon_outputs_hint = None;
    }

    pub fn set_cursor_surface(
        &mut self,
        surface: Resolved<WlSurfaceId>,
        hotspot_x: i32,
        hotspot_y: i32,
    ) -> bool {
        self.cursor
            .set_surface_cursor(surface, hotspot_x, hotspot_y)
    }

    pub fn clear_cursor_for_client(&mut self, client_id: ClientId) -> bool {
        self.cursor.clear_for_client(client_id)
    }

    pub fn clear_cursor_surface(&mut self, surface: Resolved<WlSurfaceId>) -> bool {
        self.cursor.clear_surface(surface)
    }

    pub fn apply_cursor_surface_offset(
        &mut self,
        surface: Resolved<WlSurfaceId>,
        dx: i32,
        dy: i32,
    ) -> bool {
        self.cursor.apply_surface_offset(surface, dx, dy)
    }

    pub fn visible_cursor_source_at(&self, now_msec: u32) -> Option<CursorSourceRef<'_>> {
        self.cursor.source_at(now_msec)
    }

    pub fn visible_cursor_source(&self) -> Option<CursorSourceRef<'_>> {
        self.cursor.source()
    }

    pub fn cursor_is_visible(&self) -> bool {
        self.cursor.is_visible()
    }

    pub fn cursor_owner_client_id(&self) -> Option<ClientId> {
        self.cursor.owner_client_id()
    }

    pub fn clear_cursor(&mut self) -> bool {
        self.cursor.clear()
    }

    pub fn set_cursor_theme(&mut self, theme_name: String, theme_size: u32) -> bool {
        self.cursor.set_theme(theme_name, theme_size)
    }

    pub fn set_cursor_theme_with_palette(
        &mut self,
        theme_name: String,
        theme_size: u32,
        palette: crate::svg_cursor::CursorPalette,
    ) -> bool {
        self.cursor
            .set_theme_with_palette(theme_name, theme_size, palette)
    }

    pub(crate) fn default_cursor_image(&mut self) -> Option<crate::cursor::CursorImage> {
        self.cursor.default_image()
    }

    /// The theme's default cursor at `size` pixels. The seat's own cursor stays
    /// at the configured theme size.
    pub(crate) fn default_cursor_image_at(
        &mut self,
        size: u32,
    ) -> Option<crate::cursor::CursorImage> {
        self.cursor.image_at(size)
    }

    pub(crate) fn theme_cursor_size(&self) -> u32 {
        self.cursor.theme_size()
    }

    /// The visible named cursor nearest to `size` pixels. A surface cursor returns nothing.
    pub(crate) fn named_cursor_frame_at(
        &mut self,
        size: u32,
        now_msec: u32,
    ) -> Option<(crate::cursor::CursorImage, Option<u32>)> {
        self.cursor.frame_at_size(size, now_msec)
    }

    #[cfg(test)]
    pub(crate) fn test_block_cursor_icons(&mut self, names: &[&str]) {
        self.cursor.test_block_icons(names);
    }

    #[cfg(test)]
    pub(crate) fn test_cache_cursor_icon(&mut self, name: &str, image: crate::cursor::CursorImage) {
        self.cursor.test_cache_frames(name, vec![image]);
    }

    pub fn pointer_position(&self) -> (f64, f64) {
        self.pointer_pos
    }

    pub(crate) fn set_pointer_position(&mut self, pos: (f64, f64)) {
        self.pointer_pos = pos;
        self.pointer_positioned = true;
    }

    pub fn keyboard_focus(&self) -> Option<SurfaceFocus> {
        self.keyboard_focus
    }

    pub(crate) fn keyboard_focus_history(&self) -> Vec<SurfaceFocus> {
        self.keyboard_focus_history.iter().copied().collect()
    }

    pub(crate) fn remember_keyboard_focus(&mut self, focus: SurfaceFocus) {
        self.keyboard_focus_history
            .retain(|candidate| *candidate != focus);
        self.keyboard_focus_history.push_front(focus);
        while self.keyboard_focus_history.len() > MAX_KEYBOARD_FOCUS_HISTORY {
            let _ = self.keyboard_focus_history.pop_back();
        }
    }

    #[cfg(test)]
    pub fn last_keyboard_trigger_serial(&self) -> Option<u32> {
        self.last_keyboard_trigger.map(|trigger| trigger.serial)
    }

    #[cfg(test)]
    pub(crate) fn test_install_default_cursor(&mut self) -> bool {
        self.cursor.test_install_default_cursor()
    }

    pub(crate) fn intercept_keyboard_key(&mut self, key: u32) {
        self.intercepted_keyboard_keys.insert(key);
    }

    fn take_intercepted_keyboard_key(&mut self, key: u32) -> bool {
        self.intercepted_keyboard_keys.remove(&key)
    }

    /// Pressed keys visible to clients: excludes keys intercepted by compositor bindings
    /// whose release events will also be swallowed, so `wl_keyboard.enter` never leaves a
    /// binding key stuck pressed in the newly focused client (e.g. XWayland auto-repeating).
    pub(crate) fn client_pressed_keys(&self) -> Array {
        let mut keys = self.keyboard.pressed_keys().to_u32s();
        keys.retain(|key| !self.intercepted_keyboard_keys.contains(key));
        Array::from_u32s(&keys)
    }

    fn intercept_pointer_button(&mut self, button: u32) {
        self.intercepted_pointer_buttons.insert(button);
    }

    fn take_intercepted_pointer_button(&mut self, button: u32) -> bool {
        self.intercepted_pointer_buttons.remove(&button)
    }

    /// `true` while some device holds `button` down on this seat.
    pub(crate) fn pointer_button_pressed(&self, button: u32) -> bool {
        self.pressed_buttons.contains_key(&button)
    }

    /// The press id that holds `button` down, if any. A release clears it, so
    /// a later press of the same button gets a new id.
    pub(crate) fn pointer_button_press_id(&self, button: u32) -> Option<u64> {
        self.pressed_buttons.get(&button).copied()
    }

    /// Number of buttons held down on this seat, for tests.
    #[cfg(test)]
    pub(crate) fn pointer_button_count(&self) -> u32 {
        self.pointer_button_count
    }

    pub(crate) fn validate_implicit_grab_serial(
        &self,
        client_id: ClientId,
        surface: Resolved<WlSurfaceId>,
        serial: u32,
    ) -> bool {
        (self.pointer_button_count > 0
            && self.last_pointer_press.is_some_and(|press| {
                press.serial == serial
                    && press.focus.client_id() == client_id
                    && press.focus.surface == surface
            }))
            || self.last_keyboard_trigger.is_some_and(|trigger| {
                trigger.serial == serial
                    && trigger.focus.client_id() == client_id
                    && trigger.focus.surface == surface
            })
    }

    pub(crate) fn popup_grab_client(&self) -> Option<ClientId> {
        self.popup_grab.as_ref().map(|grab| grab.client_id)
    }

    pub(crate) fn popup_keyboard_surface(&self) -> Option<Resolved<WlSurfaceId>> {
        self.popup_grab
            .as_ref()
            .and_then(|grab| grab.popup_stack.last())
            .map(|(_, surface)| *surface)
    }

    pub(crate) fn popup_grab_contains_surface(&self, surface: &Resolved<WlSurfaceId>) -> bool {
        self.popup_grab.as_ref().is_some_and(|grab| {
            grab.client_id == surface.client_id()
                && grab
                    .popup_stack
                    .iter()
                    .any(|(_, candidate)| candidate == surface)
        })
    }

    pub(crate) fn start_popup_grab(
        &mut self,
        client_id: ClientId,
        popup: Resolved<XdgPopupId>,
        popup_surface: Resolved<WlSurfaceId>,
    ) {
        let grab = self
            .popup_grab
            .get_or_insert_with(|| PopupGrabState { client_id, popup_stack: Vec::new() });
        if grab.client_id != client_id {
            *grab = PopupGrabState { client_id, popup_stack: Vec::new() };
        }
        grab.popup_stack
            .retain(|(candidate, _)| *candidate != popup);
        grab.popup_stack.push((popup, popup_surface));
    }

    pub(crate) fn remove_popup_grab(&mut self, popup: Resolved<XdgPopupId>) {
        let Some(grab) = self.popup_grab.as_mut() else {
            return;
        };
        grab.popup_stack
            .retain(|(candidate, _)| *candidate != popup);
        if grab.popup_stack.is_empty() {
            self.popup_grab = None;
        }
    }

    pub(crate) fn dismiss_popup_grab(&mut self) -> Option<(ClientId, Vec<Resolved<XdgPopupId>>)> {
        let grab = self.popup_grab.take()?;
        Some((
            grab.client_id,
            grab.popup_stack
                .into_iter()
                .map(|(popup, _)| popup)
                .collect(),
        ))
    }

    pub(crate) fn start_toplevel_move(
        &mut self,
        _client_id: ClientId,
        window: crate::window::WindowId,
        root_surface: Resolved<WlSurfaceId>,
        initial_geometry: WindowTargetGeometry,
    ) {
        self.pointer_interactive_grab = Some(PointerInteractiveGrab::Move {
            window,
            root_surface,
            initial_pointer_pos: self.pointer_pos,
            initial_geometry,
        });
    }

    pub(crate) fn start_toplevel_resize(
        &mut self,
        _client_id: ClientId,
        window: crate::window::WindowId,
        root_surface: Resolved<WlSurfaceId>,
        size_constraints: InteractiveSizeConstraints,
        edges: u32,
        initial_geometry: WindowTargetGeometry,
    ) {
        self.pointer_interactive_grab = Some(PointerInteractiveGrab::Resize {
            window,
            root_surface,
            size_constraints,
            edges,
            initial_pointer_pos: self.pointer_pos,
            initial_geometry,
            last_size: initial_geometry.resize_size,
        });
    }

    pub(crate) fn start_toplevel_tiled_resize(
        &mut self,
        workspace: WorkspaceId,
        drags: SplitDragPair,
        cursor_edges: u32,
        origin_window: Option<crate::window::WindowId>,
    ) {
        self.pointer_interactive_grab = Some(PointerInteractiveGrab::ResizeSplit {
            workspace,
            drags,
            cursor_edges,
            initial_pointer_pos: self.pointer_pos,
            origin_window,
        });
    }

    pub(crate) fn clear_pointer_interactive_grab(&mut self) {
        self.pointer_interactive_grab = None;
        self.tiled_drag_origin = None;
        self.intercepted_pointer_buttons.clear();
    }

    pub(crate) fn active_tiled_resize(&self) -> Option<(WorkspaceId, SplitDragPair)> {
        match self.pointer_interactive_grab {
            Some(PointerInteractiveGrab::ResizeSplit { workspace, drags, .. }) => {
                Some((workspace, drags))
            }
            _ => None,
        }
    }

    pub(crate) fn resize_grab_window(&self) -> Option<crate::window::WindowId> {
        match self.pointer_interactive_grab {
            Some(PointerInteractiveGrab::Resize { window, .. }) => Some(window),
            _ => None,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct PointerMotionStep {
    pub(crate) old_pos: (f64, f64),
    pub(crate) new_pos: (f64, f64),
    pub(crate) input_time: InputTime,
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) enum PointerMotionStepOutcome {
    /// EIS capture or active pointer lock consumed the motion; no cursor position change.
    Consumed,
    /// An EIS input barrier was crossed (capture activated, focus/cursor already cleared).
    BarrierCrossed,
    /// Pointer position updated from `old_pos` to `new_pos`.
    Moved(PointerMotionStep),
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_pointer_motion_step(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    dx: f64,
    dy: f64,
    dx_unaccel: f64,
    dy_unaccel: f64,
    time: u32,
    time_usec: u64,
) -> PointerMotionStepOutcome {
    if !state.seats.contains(seat) {
        return PointerMotionStepOutcome::Consumed;
    }
    if crate::eis::barriers::is_capturing(state, seat) {
        crate::eis::barriers::forward_pointer_motion(state, seat, dx, dy, dispatcher);
        return PointerMotionStepOutcome::Consumed;
    }
    let input_time = InputTime::from_msec_and_usec(time, time_usec);
    // The focused client receives the device delta before the pointer is clipped to an output.
    send_relative_pointer_motion(
        state, dispatcher, seat, dx, dy, dx_unaccel, dy_unaccel, time_usec,
    );
    if state.seats[seat].active_pointer_lock.is_some() {
        return PointerMotionStepOutcome::Consumed;
    }
    let old_pointer_pos = state.seats[seat].pointer_position();
    let raw_new_pos = (old_pointer_pos.0 + dx, old_pointer_pos.1 + dy);
    if crate::eis::barriers::check_barrier_crossing(
        state,
        seat,
        old_pointer_pos,
        raw_new_pos,
        dispatcher,
    )
    .is_some()
    {
        return PointerMotionStepOutcome::BarrierCrossed;
    }
    let seat_state = &mut state.seats[seat];
    seat_state.pointer_pos = raw_new_pos;
    seat_state.pointer_positioned = true;
    crate::input::pointer_confine::confine_pointer_motion(state, seat, old_pointer_pos);
    clamp_pointer_to_outputs(state, seat);
    let new_pointer_pos = state.seats[seat].pointer_position();
    log::debug!(
        "seat pointer motion pos=({:.1}, {:.1}) time={}",
        state.seats[seat].pointer_pos.0,
        state.seats[seat].pointer_pos.1,
        time
    );
    PointerMotionStepOutcome::Moved(PointerMotionStep {
        old_pos: old_pointer_pos,
        new_pos: new_pointer_pos,
        input_time,
    })
}

pub(crate) fn finish_pointer_motion_batch(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    input_time: InputTime,
    traversed_points: &[(f64, f64)],
) {
    if !state.seats.contains(seat) {
        return;
    }
    if !state.session_lock.input_gated() {
        crate::input::toplevel_drag::motion(state, dispatcher, seat);
        if refresh_drag_focus(state, dispatcher, seat, input_time.msec(), true) {
            refresh_visible_cursor_surface_outputs(state, dispatcher, seat);
            refresh_visible_dnd_icon_surface_outputs(state, dispatcher, seat);
            if state.seats[seat].cursor_is_visible()
                || visible_dnd_icon_owner_client(state, seat).is_some()
            {
                if seat == SeatId::SEAT0 && visible_dnd_icon_owner_client(state, seat).is_none() {
                    request_cursor_outputs_for_points(
                        state,
                        traversed_points.iter().copied(),
                        dispatcher,
                    );
                } else {
                    request_outputs_for_points(state, traversed_points.iter().copied(), dispatcher);
                }
            }
            return;
        }
        if apply_pointer_interactive_grab(state, dispatcher, seat) {
            return;
        }
    }
    refresh_pointer_focus_at(state, dispatcher, seat, input_time, true);
    refresh_visible_cursor_surface_outputs(state, dispatcher, seat);
    refresh_visible_dnd_icon_surface_outputs(state, dispatcher, seat);
    if state.seats[seat].cursor_is_visible() || visible_dnd_icon_owner_client(state, seat).is_some()
    {
        if seat == SeatId::SEAT0 && visible_dnd_icon_owner_client(state, seat).is_none() {
            request_cursor_outputs_for_points(state, traversed_points.iter().copied(), dispatcher);
        } else {
            request_outputs_for_points(state, traversed_points.iter().copied(), dispatcher);
        }
    }
}

pub fn handle_pointer_motion(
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
    match apply_pointer_motion_step(
        state, dispatcher, seat, dx, dy, dx_unaccel, dy_unaccel, time, time_usec,
    ) {
        PointerMotionStepOutcome::Moved(step) => {
            finish_pointer_motion_batch(
                state,
                dispatcher,
                seat,
                step.input_time,
                &[step.old_pos, step.new_pos],
            );
        }
        PointerMotionStepOutcome::Consumed | PointerMotionStepOutcome::BarrierCrossed => {}
    }
}

pub fn handle_pointer_button(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    button: u32,
    button_state: u32,
    time: u32,
) {
    handle_pointer_button_at(
        state,
        dispatcher,
        seat,
        button,
        button_state,
        InputTime::from_msec(time),
    );
}

pub fn handle_pointer_button_at(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    button: u32,
    button_state: u32,
    input_time: InputTime,
) {
    if !state.seats.contains(seat) {
        return;
    }
    if crate::eis::barriers::is_capturing(state, seat) {
        crate::eis::barriers::forward_pointer_button(
            state,
            seat,
            button,
            button_state == 1,
            dispatcher,
        );
        return;
    }
    let grabbed = state.seats[seat].implicit_pointer_grab.is_some();
    dispatch_pointer_button(state, dispatcher, seat, button, button_state, input_time);
    // The last release ends the implicit grab: focus goes to what is under the pointer.
    if grabbed
        && state.seats.contains(seat)
        && state.seats[seat].pointer_button_count == 0
        && state.seats[seat].pointer_interactive_grab.is_none()
        && state.seats[seat].active_drag().is_none()
    {
        state.seats[seat].implicit_pointer_grab = None;
        refresh_pointer_focus_at(state, dispatcher, seat, input_time, false);
    }
}

fn dispatch_pointer_button(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    button: u32,
    button_state: u32,
    input_time: InputTime,
) {
    let time = input_time.msec();
    if !state.session_lock.input_gated() {
        if let Some(focus) = popup_keyboard_focus(state, seat) {
            set_keyboard_focus(state, dispatcher, seat, Some(focus));
        }
    }
    let interactive_grab_active =
        !state.session_lock.input_gated() && state.seats[seat].pointer_interactive_grab.is_some();
    if !interactive_grab_active {
        refresh_pointer_focus_at(state, dispatcher, seat, input_time, false);
    }
    let pointer_focus = state.seats[seat].pointer_focus;
    log::debug!(
        "seat pointer button button={} state={} time={} focus={:?}",
        button,
        button_state,
        time,
        pointer_focus.map(|focus| focus.target)
    );

    let serial = state.seats[seat].next_serial();
    // A press of a button another device already holds is not a new press. It
    // must not add to the press count, so the one release that follows balances.
    let duplicate_press = button_state == 1 && state.seats[seat].pointer_button_pressed(button);
    if !duplicate_press {
        state.seats[seat].record_pointer_button(
            button_state,
            serial,
            pointer_focus.map(|focus| focus.target),
        );
        if button_state == 1 {
            state.seats[seat].button_press_epoch += 1;
            let epoch = state.seats[seat].button_press_epoch;
            state.seats[seat].pressed_buttons.insert(button, epoch);
        } else {
            state.seats[seat].pressed_buttons.remove(&button);
        }
    }

    if button_state != 1 && state.seats[seat].take_intercepted_pointer_button(button) {
        finish_pointer_interactive_grab(state, dispatcher, seat, time);
        return;
    }

    if let Some(drag) = state.seats[seat].active_drag() {
        if drag.phase == DragPhase::Dragging
            && button_state != 1
            && state.seats[seat].pointer_button_count == 0
        {
            complete_drag_drop(state, dispatcher, seat);
        }
        return;
    }

    if interactive_grab_active {
        if button_state != 1 && state.seats[seat].pointer_button_count == 0 {
            finish_pointer_interactive_grab(state, dispatcher, seat, time);
        }
        return;
    }

    if !state.session_lock.input_gated()
        && maybe_dismiss_popup_grab_on_button(state, dispatcher, seat, button_state, time)
    {
        return;
    }

    if !state.session_lock.input_gated() && button_state == 1 {
        if let Some(focus) = pointer_focus {
            let root_surface = state
                .root_surface_for_surface(focus.target.surface)
                .unwrap_or(focus.target.surface);
            if let Some(window) = state.window_for_root(root_surface) {
                crate::anr::ping_window(state, window, std::time::Instant::now(), dispatcher);
            }
        }
    }

    if !state.session_lock.input_gated()
        && button_state == 1
        && button == 0x110
        && begin_decoration_pointer_action(state, dispatcher, seat)
    {
        state.seats[seat].intercept_pointer_button(button);
        return;
    }

    if button_state == 1 {
        apply_pointer_press_keyboard_focus(state, dispatcher, seat, pointer_focus);
    }

    if !state.session_lock.input_gated() && button_state == 1 {
        if let Some(action) = state
            .config
            .binding_for_pointer_button(&state.seats[seat].keyboard, button)
        {
            if begin_pointer_binding(state, dispatcher, seat, action) {
                state.seats[seat].intercept_pointer_button(button);
                return;
            }
        }
    }

    let Some(pointer_focus) = state.seats[seat].pointer_focus else {
        if button_state != 1 {
            finish_pointer_interactive_grab(state, dispatcher, seat, time);
        }
        return;
    };

    state.seats[seat].record_popup_trigger(
        pointer_focus.target.client_id(),
        false,
        button_state == 1,
        serial,
    );
    state.seats[seat].record_client_serial(pointer_focus.target.client_id(), serial);
    dispatch_client_event(
        dispatcher,
        seat,
        pointer_focus.target.client_id(),
        SeatClientEvent::PointerButton { serial, time: input_time, button, state: button_state },
    );
    dispatch_client_event(
        dispatcher,
        seat,
        pointer_focus.target.client_id(),
        SeatClientEvent::PointerFrame,
    );

    // The first press a client receives starts the implicit grab. A lock
    // surface covers its output and is never grabbed.
    if button_state == 1
        && !duplicate_press
        && state.seats[seat].pointer_button_count == 1
        && !state.session_lock.input_gated()
    {
        state.seats[seat].implicit_pointer_grab = Some(pointer_focus.target);
    }

    if button_state != 1 {
        finish_pointer_interactive_grab(state, dispatcher, seat, time);
    }
}

/// Deliver one scroll frame to the pointer-focused client. Pointer resources expand it according
/// to the `wl_pointer` version they were bound with. A compositor grab that clears pointer focus
/// therefore drops the scroll.
pub fn handle_pointer_scroll(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    frame: PointerScrollFrame,
) {
    if !state.seats.contains(seat) {
        return;
    }
    if frame.vertical.is_none() && frame.horizontal.is_none() {
        return;
    }
    if crate::eis::barriers::is_capturing(state, seat) {
        crate::eis::barriers::forward_pointer_scroll(state, seat, &frame, dispatcher);
        return;
    }
    let Some(pointer_focus) = state.seats[seat].pointer_focus else {
        return;
    };
    dispatch_client_event(
        dispatcher,
        seat,
        pointer_focus.target.client_id(),
        SeatClientEvent::PointerScroll(frame),
    );
}

pub fn handle_pointer_motion_absolute(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    x: f64,
    y: f64,
    time: u32,
) {
    handle_pointer_motion_absolute_at(state, dispatcher, seat, x, y, InputTime::from_msec(time));
}

pub fn handle_pointer_motion_absolute_at(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    x: f64,
    y: f64,
    input_time: InputTime,
) {
    if !state.seats.contains(seat) {
        return;
    }
    let time = input_time.msec();
    if state.seats[seat].active_pointer_lock.is_some() {
        return;
    }
    let old_pointer_pos = state.seats[seat].pointer_position();
    state.seats[seat].pointer_pos = (x, y);
    state.seats[seat].pointer_positioned = true;
    crate::input::pointer_confine::confine_pointer_motion(state, seat, old_pointer_pos);
    clamp_pointer_to_outputs(state, seat);
    let new_pointer_pos = state.seats[seat].pointer_position();
    // log::debug!(
    //     "seat pointer motion absolute pos=({:.1}, {:.1}) time={}",
    //     state.seats[seat].pointer_pos.0,
    //     state.seats[seat].pointer_pos.1,
    //     time
    // );
    if !state.session_lock.input_gated() {
        crate::input::toplevel_drag::motion(state, dispatcher, seat);
    }
    if !state.session_lock.input_gated() && refresh_drag_focus(state, dispatcher, seat, time, true)
    {
        refresh_visible_cursor_surface_outputs(state, dispatcher, seat);
        refresh_visible_dnd_icon_surface_outputs(state, dispatcher, seat);
        if state.seats[seat].cursor_is_visible()
            || visible_dnd_icon_owner_client(state, seat).is_some()
        {
            if seat == SeatId::SEAT0 && visible_dnd_icon_owner_client(state, seat).is_none() {
                request_cursor_outputs_for_points(
                    state,
                    [old_pointer_pos, new_pointer_pos],
                    dispatcher,
                );
            } else {
                request_outputs_for_points(state, [old_pointer_pos, new_pointer_pos], dispatcher);
            }
        }
        return;
    }
    if !state.session_lock.input_gated() && apply_pointer_interactive_grab(state, dispatcher, seat)
    {
        return;
    }
    refresh_pointer_focus_at(state, dispatcher, seat, input_time, true);
    refresh_visible_cursor_surface_outputs(state, dispatcher, seat);
    refresh_visible_dnd_icon_surface_outputs(state, dispatcher, seat);
    if state.seats[seat].cursor_is_visible() || visible_dnd_icon_owner_client(state, seat).is_some()
    {
        if seat == SeatId::SEAT0 && visible_dnd_icon_owner_client(state, seat).is_none() {
            request_cursor_outputs_for_points(
                state,
                [old_pointer_pos, new_pointer_pos],
                dispatcher,
            );
        } else {
            request_outputs_for_points(state, [old_pointer_pos, new_pointer_pos], dispatcher);
        }
    }
}

/// Release stuck keys, buttons, focus, and grabs of every seat before a device pause.
pub fn gate_for_session_lock(state: &mut State, dispatcher: &mut Dispatcher) {
    crate::eis::barriers::release_all_for_lock(state, dispatcher);
    for seat in state.seats.ids() {
        release_seat_input(state, dispatcher, seat);
    }
}

/// Release every key and button `seat` holds, keeping its focus.
pub(crate) fn release_pressed_input(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    let now = InputTime::now();
    let keys = state.seats[seat].keyboard.pressed_keys().to_u32s();
    let buttons: Vec<u32> = state.seats[seat].pressed_buttons.keys().copied().collect();
    for key in keys {
        handle_keyboard_key_at(state, dispatcher, seat, key, 0, now);
    }
    for button in buttons {
        handle_pointer_button_at(state, dispatcher, seat, button, 0, now);
    }
}

/// Release one seat's keys, buttons, focus and grabs. Also used by `remove_seat`.
pub(crate) fn release_seat_input(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    crate::input::gesture::abort_owned_swipe(state, dispatcher, seat);
    cancel_active_drag(state, dispatcher, seat, None);
    if let Some((client_id, popups)) = state.seats[seat].dismiss_popup_grab() {
        dispatcher.dispatch_to(client_id, ClientAction::DismissPopupGrab { popups });
    }
    let now = InputTime::now();
    let time = now.msec();
    if state.seats[seat].pointer_interactive_grab.is_some() {
        abort_pointer_interactive_grab(state, dispatcher, seat, time);
    }
    if state
        .window_switcher
        .as_ref()
        .is_some_and(|s| s.seat == seat)
    {
        crate::window_switcher::cancel(state, dispatcher);
    }
    let keys = state.seats[seat].keyboard.pressed_keys().to_u32s();
    let buttons: Vec<u32> = state.seats[seat].pressed_buttons.keys().copied().collect();
    for key in keys {
        handle_keyboard_key_at(state, dispatcher, seat, key, 0, now);
    }
    for button in buttons {
        handle_pointer_button_at(state, dispatcher, seat, button, 0, now);
    }
    crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    set_keyboard_focus(state, dispatcher, seat, None);
    clear_pointer_focus(state, dispatcher, seat);
    let previous_cursor_owner = state.seats[seat].cursor_owner_client_id();
    let changed = state.seats[seat].reset_default_cursor();
    if changed {
        if let Some(prev_owner) = previous_cursor_owner {
            dispatch_client_action(dispatcher, prev_owner, ClientAction::RefreshSurfaceOutputs);
        }
    }
    state.seats[seat].invalidate_implicit_grabs();
}

pub fn quiesce_for_session_pause(state: &mut State, dispatcher: &mut Dispatcher) {
    for seat in state.seats.ids() {
        quiesce_seat_for_session_pause(state, dispatcher, seat);
    }
}

pub fn restore_for_session_resume(state: &mut State, dispatcher: &mut Dispatcher) {
    for seat in state.seats.ids() {
        refresh_pointer_focus_at(state, dispatcher, seat, InputTime::now(), false);
        crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
    }
}

fn quiesce_seat_for_session_pause(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    crate::input::gesture::abort_owned_swipe(state, dispatcher, seat);
    // Cancel before replaying buttons. A release would otherwise complete a drop.
    cancel_active_drag(state, dispatcher, seat, None);
    let now = InputTime::now();
    let time = now.msec();
    if state.seats[seat].pointer_interactive_grab.is_some() {
        abort_pointer_interactive_grab(state, dispatcher, seat, time);
    }
    if state
        .window_switcher
        .as_ref()
        .is_some_and(|s| s.seat == seat)
    {
        crate::window_switcher::cancel(state, dispatcher);
    }
    let keys = state.seats[seat].keyboard.pressed_keys().to_u32s();
    let buttons: Vec<u32> = state.seats[seat].pressed_buttons.keys().copied().collect();
    for key in keys {
        handle_keyboard_key_at(state, dispatcher, seat, key, 0, now);
    }
    for button in buttons {
        handle_pointer_button_at(state, dispatcher, seat, button, 0, now);
    }
    if let Some((client_id, popups)) = state.seats[seat].dismiss_popup_grab() {
        dispatcher.dispatch_to(client_id, ClientAction::DismissPopupGrab { popups });
    }
    set_keyboard_focus(state, dispatcher, seat, None);
    clear_pointer_focus(state, dispatcher, seat);
    if !state.seats[seat].cursor_is_visible() {
        state.seats[seat].set_default_cursor();
    }
    state.seats[seat].pointer_button_count = 0;
    state.seats[seat].pressed_buttons.clear();
    state.seats[seat].last_pointer_press = None;
    state.seats[seat].intercepted_keyboard_keys.clear();
    state.seats[seat].intercepted_pointer_buttons.clear();
}

pub(crate) fn clear_pointer_focus(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    crate::input::gesture::cancel_pointer_gesture(state, dispatcher, seat, monotonic_time_msec());
    crate::input::pointer_lock::release_pointer_lock_unless_surface(state, dispatcher, seat, None);
    crate::input::pointer_confine::release_pointer_confine_unless_surface(
        state, dispatcher, seat, None,
    );
    let Some(old_focus) = state.seats[seat].pointer_focus.take() else {
        state.seats[seat].clear_pointer_enter();
        return;
    };
    let serial = state.seats[seat].next_serial();
    dispatch_client_event(
        dispatcher,
        seat,
        old_focus.target.client_id(),
        SeatClientEvent::PointerLeave { serial, surface: old_focus.target.surface },
    );
    dispatch_client_event(
        dispatcher,
        seat,
        old_focus.target.client_id(),
        SeatClientEvent::PointerFrame,
    );
    state.seats[seat].clear_pointer_enter();
}

pub fn handle_keyboard_key(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    key: u32,
    key_state: u32,
    time: u32,
) {
    handle_keyboard_key_at(state, dispatcher, seat, key, key_state, InputTime::from_msec(time));
}

pub fn handle_keyboard_key_at(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    key: u32,
    key_state: u32,
    input_time: InputTime,
) {
    if !state.seats.contains(seat) {
        return;
    }
    let time = input_time.msec();
    let changed_modifiers = state.seats[seat].keyboard.update_key(key, key_state == 1);
    if changed_modifiers.is_some() && seat == SeatId::SEAT0 {
        crate::ipc::mark_dirty_topics(state, dispatcher, crate::ipc::TopicMask::KEYBOARD_STATE);
    }
    log::debug!(
        "seat keyboard key key={} state={} time={} focus_before={:?}",
        key,
        key_state,
        time,
        state.seats[seat].keyboard_focus
    );

    if key_state == 0 {
        if let Some((session_id, shortcut_id)) = state.global_shortcuts.match_release(key) {
            if state.ipc_enabled {
                dispatcher.dispatch(crate::ipc::IpcServerAction::PushEvent(
                    tema_ipc::Topic::GlobalShortcuts,
                    tema_ipc::Event::GlobalShortcutDeactivated {
                        session_id,
                        shortcut_id,
                        timestamp_ms: u64::from(time),
                    },
                ));
            }
        }
    }

    if key_state == 0 && state.seats[seat].take_intercepted_keyboard_key(key) {
        log::debug!("seat swallowed intercepted key release key={} time={}", key, time);
        return;
    }

    if key_state == 1 && state.session_active {
        if let Some(vt) = state.seats[seat].keyboard.vt_for_key(key) {
            log::info!("seat VT switch key={} vt={}", key, vt);
            state.seats[seat].intercept_keyboard_key(key);
            dispatcher.dispatch(crate::dbus::DbusAction::SwitchVt { vt });
            return;
        }
    }

    if crate::eis::barriers::is_capturing(state, seat) {
        if key_state == 1 && crate::eis::barriers::is_escape_combo(state, seat, key) {
            state.seats[seat].intercept_keyboard_key(key);
            if let Some(session_id) = crate::eis::barriers::active_session_for_seat(state, seat) {
                crate::eis::barriers::release_capture(state, session_id, None, dispatcher);
            }
            return;
        }
        crate::eis::barriers::forward_keyboard_key(
            state,
            seat,
            key,
            key_state == 1,
            changed_modifiers,
            dispatcher,
        );
        return;
    }

    if crate::window_switcher::handle_key(state, dispatcher, seat, key, key_state) {
        return;
    }

    if key_state == 1 && !state.session_lock.input_gated() {
        let inhibited =
            crate::wayland_objects::zwp_keyboard_shortcuts_inhibitor_v1::shortcuts_inhibited(
                state, seat,
            ) || crate::wayland_objects::zwp_xwayland_keyboard_grab_v1::keyboard_grabbed(
                state, seat,
            );
        if let Some((action, trigger_mods)) = state
            .config
            .binding_match_for_key(&state.seats[seat].keyboard, key)
        {
            let bypasses_inhibit =
                matches!(action, config::CompositorAction::ToggleShortcutsInhibit);
            if !bypasses_inhibit && inhibited {
                log::debug!(
                    "seat binding inhibited by the focused surface key={} action={:?}",
                    key,
                    action
                );
            } else {
                log::info!("seat executing compositor binding key={} action={:?}", key, action);
                state.seats[seat].intercept_keyboard_key(key);
                config::execute_action_with_mods(state, dispatcher, seat, action, trigger_mods);
                return;
            }
        }
        if !inhibited {
            let mods = crate::global_shortcuts::xkb_mods_to_shortcut_mods(
                state.xkb.keymap(),
                state.seats[seat].keyboard.effective_modifiers(),
            );
            let raw_keysym = state.seats[seat].keyboard.key_get_one_sym(key).raw();
            if let Some((session_id, shortcut_id)) =
                state.global_shortcuts.match_press(key, mods, raw_keysym)
            {
                state.seats[seat].intercept_keyboard_key(key);
                if state.ipc_enabled {
                    dispatcher.dispatch(crate::ipc::IpcServerAction::PushEvent(
                        tema_ipc::Topic::GlobalShortcuts,
                        tema_ipc::Event::GlobalShortcutActivated {
                            session_id,
                            shortcut_id,
                            timestamp_ms: u64::from(time),
                        },
                    ));
                }
                return;
            }
        }
    }

    if crate::input::ime::forward_hardware_key(
        state,
        dispatcher,
        seat,
        key,
        key_state,
        time,
        changed_modifiers,
    ) {
        return;
    }

    if state.session_lock.input_gated() {
        if key_state == 1 {
            let requested = state.seats[seat]
                .keyboard_focus
                .or_else(|| state.seats[seat].pointer_focus.map(|focus| focus.target));
            set_keyboard_focus(state, dispatcher, seat, requested);
        }
    } else if state.seats[seat].keyboard_focus.is_none() {
        set_keyboard_focus(
            state,
            dispatcher,
            seat,
            state.seats[seat].pointer_focus.map(|focus| focus.target),
        );
    }

    let Some(focus) = state.seats[seat].keyboard_focus else {
        return;
    };

    let keymap = state.xkb.keymap_blob();
    let modifiers = state.seats[seat].keyboard.modifiers();
    let mut held_keys = state.seats[seat].client_pressed_keys().to_u32s();
    if key_state == 1 {
        held_keys.retain(|pressed| *pressed != key);
    }
    let held = Array::from_u32s(&held_keys);
    ensure_client_keymap(state, dispatcher, seat, focus, keymap, held, modifiers);

    let serial = state.seats[seat].next_serial();
    state.seats[seat].record_keyboard_trigger(serial, focus);
    state.seats[seat].record_popup_trigger(focus.client_id(), true, key_state == 1, serial);
    state.seats[seat].record_client_serial(focus.client_id(), serial);
    log::debug!(
        "seat dispatch keyboard key client={:?} serial={} key={} state={}",
        focus.client_id(),
        serial,
        key,
        key_state
    );
    dispatch_client_event(
        dispatcher,
        seat,
        focus.client_id(),
        SeatClientEvent::KeyboardKey { serial, time: input_time, key, state: key_state },
    );

    if let Some(modifiers) = changed_modifiers {
        log::debug!(
            "seat modifiers changed client={:?} serial={} depressed={} latched={} locked={} group={}",
            focus.client_id(),
            state.seats[seat].current_serial(),
            modifiers.mods_depressed,
            modifiers.mods_latched,
            modifiers.mods_locked,
            modifiers.group
        );
        dispatch_modifiers(
            dispatcher,
            seat,
            focus.client_id(),
            state.seats[seat].next_serial(),
            modifiers,
        );
    }
}

pub fn resolve_activation_target(
    state: &State,
    surface: Resolved<WlSurfaceId>,
) -> Option<SurfaceFocus> {
    crate::input::resolve_activation_target(state, surface)
}

pub fn validate_activation_serial(
    state: &State,
    client: &Client,
    seat: Resolved<WlSeatId>,
    surface: Option<Resolved<WlSurfaceId>>,
    serial: u32,
) -> bool {
    crate::input::validate_activation_serial(state, client, seat, surface, serial)
}

pub fn set_keyboard_focus_from_surface(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    new_focus: Option<SurfaceFocus>,
) {
    crate::input::set_keyboard_focus_from_surface(state, dispatcher, seat, new_focus);
}

pub fn refresh_keyboard_focus(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    crate::input::refresh_keyboard_focus(state, dispatcher, seat);
}

pub fn refresh_keyboard_focus_with_snapshot(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) {
    crate::input::refresh_keyboard_focus_with_snapshot(state, dispatcher, seat, snapshot);
}

pub fn refresh_scene_focus(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    refresh_pointer_focus_at(state, dispatcher, seat, InputTime::now(), false);
    refresh_keyboard_focus(state, dispatcher, seat);
}

pub fn focus_after_client_disconnect(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    crate::input::focus_after_client_disconnect(state, dispatcher, seat);
}

pub fn refresh_active_drag_focus(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: u32,
) {
    crate::input::refresh_active_drag_focus(state, dispatcher, seat, time);
}

/// Send `keymap` to `focus` when that client still has a different one.
///
/// `keys` are the keys already down. An empty list keeps the client entered
/// and only sends the keymap and modifiers. A non-empty list wraps the keymap
/// in `leave` and `enter` so the client re-reads those keys with the new map.
pub(crate) fn ensure_client_keymap(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    focus: SurfaceFocus,
    keymap: Rc<KeymapBlob>,
    keys: Array,
    modifiers: KeyboardModifiers,
) {
    let current = state.seats[seat]
        .client_keymap(focus.client_id())
        .map(|keymap| keymap.id)
        .unwrap_or(0);
    if current == keymap.id {
        return;
    }
    log::debug!(
        "seat keymap switch client={:?} from={} to={}",
        focus.client_id(),
        current,
        keymap.id
    );
    state.seats[seat].remember_client_keymap(focus.client_id(), Rc::clone(&keymap));
    let serial = state.seats[seat].next_serial();
    dispatch_client_event(
        dispatcher,
        seat,
        focus.client_id(),
        SeatClientEvent::KeyboardKeymap {
            serial,
            surface: focus.surface,
            keymap,
            keys,
            mods_depressed: modifiers.mods_depressed,
            mods_latched: modifiers.mods_latched,
            mods_locked: modifiers.mods_locked,
            group: modifiers.group,
        },
    );
}

/// CLOCK_MONOTONIC milliseconds truncated to 32 bits: wraps like libinput's
/// event `time` (it used to saturate at `u32::MAX`).
pub(crate) fn monotonic_time_msec() -> u32 {
    crate::utils::monotonic_time_msec()
}

pub(crate) fn monotonic_time_usec() -> u64 {
    crate::utils::monotonic_time_usec()
}

/// Record one real input event: a libinput event, or input from a virtual
/// pointer. Idle time starts here. Synthetic releases (session pause, a
/// destroyed virtual pointer) never call this.
pub(crate) fn record_real_input(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    crate::seats::note_seat_activity(state, dispatcher, seat, Instant::now());
}

pub fn finish_active_drag(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    crate::input::toplevel_drag::end(state, dispatcher, seat, ToplevelDragEnd::Cancelled);
    let Some(drag) = state.seats[seat].clear_active_drag() else {
        return;
    };
    state.seats[seat].clear_dnd_icon_outputs_hint();
    if drag.icon_surface.is_some() {
        dispatch_client_action(
            dispatcher,
            drag.source.initiator_client_id(),
            ClientAction::RefreshSurfaceOutputs,
        );
        request_outputs_for_points(state, [state.seats[seat].pointer_position()], dispatcher);
    }
    if let Some(target) = drag.target {
        dispatcher.dispatch_to(target.client_id(), ClientAction::DataDeviceDragLeave { seat });
    }
    crate::input::pointer_lock::recheck_pointer_capture(state, dispatcher, seat);
}

pub fn cancel_active_drag(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    source: Option<Resolved<WlDataSourceId>>,
) {
    if !state.seats.contains(seat) {
        return;
    }
    crate::input::toplevel_drag::end(state, dispatcher, seat, ToplevelDragEnd::Cancelled);
    let Some(drag) = state.seats[seat].clear_active_drag() else {
        return;
    };
    state.seats[seat].clear_dnd_icon_outputs_hint();
    if drag.icon_surface.is_some() {
        dispatch_client_action(
            dispatcher,
            drag.source.initiator_client_id(),
            ClientAction::RefreshSurfaceOutputs,
        );
        request_outputs_for_points(state, [state.seats[seat].pointer_position()], dispatcher);
    }
    if let Some(target) = drag.target {
        dispatcher.dispatch_to(target.client_id(), ClientAction::DataDeviceDragLeave { seat });
    }
    let source = source.or(drag.source.resolved());
    if let Some(source) = source {
        dispatcher.dispatch_to(
            source.client_id(),
            ClientAction::DataSourceEvent {
                source,
                event: crate::clients::DataSourceClientEvent::Cancelled,
            },
        );
    }
    crate::input::pointer_lock::recheck_pointer_capture(state, dispatcher, seat);
}

fn apply_pointer_interactive_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) -> bool {
    crate::input::apply_pointer_interactive_grab(state, dispatcher, seat)
}

fn finish_pointer_interactive_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: u32,
) {
    crate::input::finish_pointer_interactive_grab(state, dispatcher, seat, time);
}

pub(crate) fn abort_pointer_interactive_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: u32,
) -> bool {
    crate::input::abort_pointer_interactive_grab(state, dispatcher, seat, time)
}

pub(crate) fn tiled_resize_active_root_surfaces(
    state: &State,
) -> BTreeSet<crate::clients::Resolved<crate::protocol_generated::WlSurfaceId>> {
    crate::input::tiled_resize_active_root_surfaces(state)
}

pub(crate) fn recover_pointer_after_interactive_grab_loss(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: u32,
) {
    crate::input::recover_pointer_after_interactive_grab_loss(state, dispatcher, seat, time);
}

fn begin_pointer_binding(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    action: config::MouseBindingAction,
) -> bool {
    crate::input::begin_pointer_binding(state, dispatcher, seat, action)
}

fn begin_decoration_pointer_action(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) -> bool {
    crate::input::begin_decoration_pointer_action(state, dispatcher, seat)
}

fn scene_pick_at(state: &State, pointer_pos: (f64, f64)) -> ScenePick {
    crate::input::scene_pick_at(state, pointer_pos)
}

fn window_hit_at(state: &State, pointer_pos: (f64, f64)) -> Option<WindowHit> {
    crate::input::window_hit_at(state, pointer_pos)
}

fn decoration_hover_cursor_icon_names(
    state: &State,
    seat: crate::seats::SeatId,
) -> Option<&'static [&'static str]> {
    crate::input::decoration_hover_cursor_icon_names(state, seat)
}

fn update_idle_pointer_cursor(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    if state.seats[seat].pointer_focus.is_some()
        || state.seats[seat].pointer_interactive_grab.is_some()
    {
        return;
    }

    let previous_cursor_owner = visible_cursor_owner_client(state, seat);
    let changed = if let Some(icon_names) = decoration_hover_cursor_icon_names(state, seat) {
        state.seats[seat].set_compositor_named_cursor(icon_names)
    } else {
        state.seats[seat].reset_default_cursor()
    };
    if !changed {
        return;
    }

    if let Some(client_id) = previous_cursor_owner {
        dispatch_client_action(dispatcher, client_id, ClientAction::RefreshSurfaceOutputs);
    }
    let pos = state.seats[seat].pointer_position();
    if seat == SeatId::SEAT0 {
        request_cursor_outputs_for_points(state, [pos], dispatcher);
    } else {
        request_outputs_for_points(state, [pos], dispatcher);
    }
}

/// Apply or clear the compositor ANR busy cursor for `seat` based on whether its
/// current pointer focus belongs to an unresponsive window.
pub(crate) fn sync_anr_pointer_cursor(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    if state.seats[seat].pointer_interactive_grab.is_some() || state.session_lock.input_gated() {
        return;
    }

    let hovering_unresponsive = state.seats[seat]
        .pointer_focus
        .is_some_and(|focus| crate::anr::is_surface_unresponsive(state, focus.target.surface));

    if hovering_unresponsive {
        let previous_cursor_owner = visible_cursor_owner_client(state, seat);
        let changed =
            state.seats[seat].set_compositor_named_cursor(crate::anr::ANR_BUSY_CURSOR_ICONS);
        if changed {
            if let Some(prev) = previous_cursor_owner {
                dispatch_client_action(dispatcher, prev, ClientAction::RefreshSurfaceOutputs);
            }
            let pos = state.seats[seat].pointer_position();
            if seat == SeatId::SEAT0 {
                request_cursor_outputs_for_points(state, [pos], dispatcher);
            } else {
                request_outputs_for_points(state, [pos], dispatcher);
            }
        }
        return;
    }

    let showing_anr_cursor = matches!(
        state.seats[seat].visible_cursor_source(),
        Some(CursorSourceRef::Named { owner_client_id: None, name, .. })
            if crate::anr::ANR_BUSY_CURSOR_ICONS.contains(&name)
    );
    if showing_anr_cursor {
        if state.seats[seat].pointer_focus.is_none() {
            if let Some(icons) = decoration_hover_cursor_icon_names(state, seat) {
                state.seats[seat].set_compositor_named_cursor(icons);
            } else {
                state.seats[seat].reset_default_cursor();
            }
        } else {
            state.seats[seat].reset_default_cursor();
        }
        let pos = state.seats[seat].pointer_position();
        if seat == SeatId::SEAT0 {
            request_cursor_outputs_for_points(state, [pos], dispatcher);
        } else {
            request_outputs_for_points(state, [pos], dispatcher);
        }
    }
}

pub(crate) fn refresh_pointer_focus(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: u32,
    send_motion: bool,
) {
    refresh_pointer_focus_at(state, dispatcher, seat, InputTime::from_msec(time), send_motion);
}

pub(crate) fn refresh_pointer_focus_at(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: InputTime,
    send_motion: bool,
) {
    crate::input::refresh_pointer_focus_at(state, dispatcher, seat, time, send_motion);
    update_idle_pointer_cursor(state, dispatcher, seat);
    sync_anr_pointer_cursor(state, dispatcher, seat);
}

fn send_relative_pointer_motion(
    state: &State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    dx: f64,
    dy: f64,
    dx_unaccel: f64,
    dy_unaccel: f64,
    time_usec: u64,
) {
    let Some(focus) = state.seats[seat].pointer_focus else {
        return;
    };
    let client_id = focus.target.client_id();
    if state.seats[seat]
        .relative_pointers_for_client(client_id)
        .is_empty()
    {
        return;
    }
    dispatch_client_event(
        dispatcher,
        seat,
        client_id,
        SeatClientEvent::RelativePointerMotion {
            utime_hi: (time_usec >> 32) as u32,
            utime_lo: time_usec as u32,
            dx: dx as f32,
            dy: dy as f32,
            dx_unaccel: dx_unaccel as f32,
            dy_unaccel: dy_unaccel as f32,
        },
    );
}

/// Place every seat whose pointer has not been positioned yet at the logical
/// center of the first enabled output in `output_ids`.
pub(crate) fn center_unpositioned_pointers(state: &mut State, output_ids: &[OutputId]) {
    let Some(center) = output_ids.iter().copied().find_map(|output_id| {
        let output = state.outputs.try_get(output_id)?;
        if !output.enabled {
            return None;
        }
        let bounds = state.output_bounds(output_id)?;
        (bounds.width > 0 && bounds.height > 0).then_some((
            bounds.x as f64 + bounds.width as f64 / 2.0,
            bounds.y as f64 + bounds.height as f64 / 2.0,
        ))
    }) else {
        return;
    };

    for seat_id in state.seats.ids() {
        let seat = &mut state.seats[seat_id];
        if !seat.pointer_positioned {
            seat.pointer_pos = center;
            seat.pointer_positioned = true;
        }
    }
}

pub(crate) fn clamp_pointer_to_outputs(state: &mut State, seat: crate::seats::SeatId) {
    let x = state.seats[seat].pointer_pos.0.round() as i32;
    let y = state.seats[seat].pointer_pos.1.round() as i32;
    let Some((clamped_x, clamped_y)) = state.clamp_point_to_outputs(x, y) else {
        return;
    };
    state.seats[seat].pointer_pos.0 = clamped_x as f64;
    state.seats[seat].pointer_pos.1 = clamped_y as f64;
}

/// Cursor bookkeeping after the compositor moved the pointer without device
/// motion: the same tail as `handle_pointer_motion`, minus focus and DnD.
pub(crate) fn after_pointer_warp(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    old_pointer_pos: (f64, f64),
) {
    refresh_visible_cursor_surface_outputs(state, dispatcher, seat);
    if state.seats[seat].cursor_is_visible() {
        let new_pointer_pos = state.seats[seat].pointer_position();
        if seat == SeatId::SEAT0 && visible_dnd_icon_owner_client(state, seat).is_none() {
            request_cursor_outputs_for_points(
                state,
                [old_pointer_pos, new_pointer_pos],
                dispatcher,
            );
        } else {
            request_outputs_for_points(state, [old_pointer_pos, new_pointer_pos], dispatcher);
        }
    }
}

fn output_bounds(state: &State) -> Option<crate::region::RectI> {
    state.output_layout_bounds()
}

pub(crate) fn complete_drag_drop(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    let Some(drag) = state.seats[seat].active_drag() else {
        return;
    };
    if state.seats[seat].active_drag_can_drop() {
        let target = drag.target.expect("validated active drag target");
        state.seats[seat].set_active_drag_phase(DragPhase::DropSent);
        crate::input::toplevel_drag::end(state, dispatcher, seat, ToplevelDragEnd::Dropped);
        dispatcher.dispatch_to(target.client_id(), ClientAction::DataDeviceDragDrop { seat });
        if let Some(source) = drag.source.resolved() {
            dispatcher.dispatch_to(
                source.client_id(),
                ClientAction::DataSourceEvent {
                    source,
                    event: crate::clients::DataSourceClientEvent::DndDropPerformed,
                },
            );
        } else {
            finish_active_drag(state, dispatcher, seat);
        }
    } else {
        crate::input::toplevel_drag::end(
            state,
            dispatcher,
            seat,
            ToplevelDragEnd::ReleasedWithoutTarget,
        );
        cancel_active_drag(state, dispatcher, seat, None);
    }
}

pub(crate) fn dispatch_client_event(
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    client_id: ClientId,
    event: SeatClientEvent,
) {
    dispatcher.dispatch_to(client_id, ClientAction::SeatEvent { seat, event });
}

pub(crate) fn dispatch_client_action(
    dispatcher: &mut Dispatcher,
    client_id: ClientId,
    action: ClientAction,
) {
    dispatcher.dispatch_to(client_id, action);
}

fn visible_cursor_owner_client(state: &State, seat: crate::seats::SeatId) -> Option<ClientId> {
    match state.seats[seat].visible_cursor_source()? {
        CursorSourceRef::Named { owner_client_id, .. } => owner_client_id,
        CursorSourceRef::Surface { cursor } => Some(cursor.surface.client_id()),
    }
}

fn visible_dnd_icon_owner_client(state: &State, seat: crate::seats::SeatId) -> Option<ClientId> {
    state.seats[seat]
        .active_drag()
        .and_then(|drag| drag.icon_surface.map(|_| drag.source.initiator_client_id()))
}

/// Root bounds only, the same rectangle `collect_dnd_render_items` uses for the
/// icon. A subsurface that sticks out of the icon or cursor can get `enter` /
/// `leave` late, until its next commit. Commits already trigger a full refresh.
fn refresh_visible_cursor_surface_outputs(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    let cursor_surface = match state.seats[seat].visible_cursor_source() {
        Some(CursorSourceRef::Surface { cursor }) => Some(cursor.surface),
        _ => None,
    };
    let Some(cursor_surface) = cursor_surface else {
        state.seats[seat].replace_cursor_outputs_hint(None);
        return;
    };
    let Some((surface, base_x, base_y)) =
        active_cursor_surface_refresh_params(state, seat, cursor_surface.client_id())
    else {
        state.seats[seat].replace_cursor_outputs_hint(None);
        return;
    };
    let outputs = root_surface_outputs_at(state, surface, base_x, base_y);
    if !state.seats[seat].replace_cursor_outputs_hint(Some((surface, outputs))) {
        return;
    }
    dispatch_client_action(
        dispatcher,
        surface.client_id(),
        ClientAction::RefreshSurfaceTreeOutputs { root: surface },
    );
}

/// See [`refresh_visible_cursor_surface_outputs`] for the root-bounds limitation.
fn refresh_visible_dnd_icon_surface_outputs(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    let icon_and_owner = state.seats[seat].active_drag().and_then(|drag| {
        drag.icon_surface
            .map(|icon| (icon, drag.source.initiator_client_id()))
    });
    let Some((icon, owner)) = icon_and_owner else {
        state.seats[seat].replace_dnd_icon_outputs_hint(None);
        return;
    };
    let Some((surface, base_x, base_y)) =
        active_dnd_icon_surface_refresh_params(state, seat, owner)
    else {
        state.seats[seat].replace_dnd_icon_outputs_hint(None);
        return;
    };
    let outputs = root_surface_outputs_at(state, surface, base_x, base_y);
    if !state.seats[seat].replace_dnd_icon_outputs_hint(Some((surface, outputs))) {
        return;
    }
    dispatch_client_action(
        dispatcher,
        owner,
        ClientAction::RefreshSurfaceTreeOutputs { root: icon },
    );
}

pub fn begin_popup_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    client_id: ClientId,
    popup: Resolved<XdgPopupId>,
    popup_surface: Resolved<WlSurfaceId>,
) {
    crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    // Another client's grab is replaced: its popups are dismissed, not forgotten.
    if state.seats[seat]
        .popup_grab_client()
        .is_some_and(|holder| holder != client_id)
    {
        if let Some((holder, popups)) = state.seats[seat].dismiss_popup_grab() {
            dispatcher.dispatch_to(holder, ClientAction::DismissPopupGrab { popups });
        }
    }
    state.seats[seat].start_popup_grab(client_id, popup, popup_surface);
    if let Some(focus) = popup_keyboard_focus(state, seat) {
        set_keyboard_focus(state, dispatcher, seat, Some(focus));
    }
}

pub fn request_popup_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    client_id: ClientId,
    parent_surface: Resolved<WlSurfaceId>,
    serial: u32,
    popup: Resolved<XdgPopupId>,
    popup_surface: Resolved<WlSurfaceId>,
) -> bool {
    if !state.seats.contains(seat) {
        return false;
    }
    if state.session_lock.input_gated() {
        return false;
    }
    if popup_surface.client_id() != client_id || !popup_surface.exists(state) {
        return false;
    }
    if parent_surface.client_id() != client_id
        || !state.seats[seat].validate_popup_grab_serial(client_id, serial)
    {
        return false;
    }
    begin_popup_grab(state, dispatcher, seat, client_id, popup, popup_surface);
    true
}

pub fn remove_popup_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    popup: Resolved<XdgPopupId>,
    fallback_focus: Option<SurfaceFocus>,
) {
    // The popup object still exists in both callers (DestroyPopup checks
    // `popup.exists`, dismiss_popup_ids checks it too).
    let popup_surface = popup
        .try_ref(state)
        .and_then(|popup| popup.xdg_surface().try_ref(state))
        .map(|xdg_surface| xdg_surface.wl_surface());
    for seat in state.seats.ids() {
        let held_grab = state.seats[seat].popup_grab_contains_popup(popup);
        let focused_popup = popup_surface.is_some_and(|surface| {
            state.seats[seat]
                .keyboard_focus()
                .is_some_and(|focus| focus.surface == surface)
        });
        if !held_grab && !focused_popup {
            continue;
        }
        state.seats[seat].remove_popup_grab(popup);
        if let Some(focus) = popup_keyboard_focus(state, seat) {
            set_keyboard_focus(state, dispatcher, seat, Some(focus));
        } else if state.seats[seat].popup_grab.is_none() {
            let fallback = fallback_focus
                .or_else(|| state.seats[seat].pointer_focus.map(|focus| focus.target));
            set_keyboard_focus(state, dispatcher, seat, fallback);
        }
        crate::input::pointer_lock::recheck_pointer_capture(state, dispatcher, seat);
    }
}

pub fn request_toplevel_move(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    client_id: ClientId,
    surface: Resolved<WlSurfaceId>,
    serial: u32,
    root_surface: Resolved<WlSurfaceId>,
    xdg_toplevel: Resolved<XdgToplevelId>,
    configure_decoration_mode: ToplevelDecorationMode,
    is_maximized: bool,
    is_fullscreen: bool,
) -> bool {
    crate::input::request_toplevel_move(
        state,
        dispatcher,
        seat,
        client_id,
        surface,
        serial,
        root_surface,
        xdg_toplevel,
        configure_decoration_mode,
        is_maximized,
        is_fullscreen,
    )
}

pub fn request_toplevel_resize(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    client_id: ClientId,
    surface: Resolved<WlSurfaceId>,
    serial: u32,
    root_surface: Resolved<WlSurfaceId>,
    xdg_toplevel: Resolved<XdgToplevelId>,
    configure_decoration_mode: ToplevelDecorationMode,
    size_constraints: InteractiveSizeConstraints,
    is_maximized: bool,
    is_fullscreen: bool,
    edges: u32,
) -> bool {
    crate::input::request_toplevel_resize(
        state,
        dispatcher,
        seat,
        client_id,
        surface,
        serial,
        root_surface,
        xdg_toplevel,
        configure_decoration_mode,
        size_constraints,
        is_maximized,
        is_fullscreen,
        edges,
    )
}

fn remove_resource<K, V>(map: &mut BTreeMap<K, Vec<V>>, key: K, value: V)
where
    K: Ord + Copy,
    V: PartialEq,
{
    let Some(resources) = map.get_mut(&key) else {
        return;
    };
    resources.retain(|resource| *resource != value);
    if resources.is_empty() {
        map.remove(&key);
    }
}

pub fn empty_keys() -> Array {
    Array::from_u32s(&[])
}

pub(crate) fn resend_keyboard_modifiers(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    let Some(focus) = state.seats[seat].keyboard_focus else {
        return;
    };
    let modifiers = state.seats[seat].keyboard.modifiers();
    dispatch_modifiers(
        dispatcher,
        seat,
        focus.client_id(),
        state.seats[seat].next_serial(),
        modifiers,
    );
}

fn dispatch_modifiers(
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    client_id: ClientId,
    serial: u32,
    modifiers: KeyboardModifiers,
) {
    dispatch_client_event(
        dispatcher,
        seat,
        client_id,
        SeatClientEvent::KeyboardModifiers {
            serial,
            mods_depressed: modifiers.mods_depressed,
            mods_latched: modifiers.mods_latched,
            mods_locked: modifiers.mods_locked,
            group: modifiers.group,
        },
    );
}

#[cfg(test)]
mod surface_tree_hit_test_tests {
    use {
        super::surface_focus_pick_at,
        crate::{
            protocol_generated::{WlSubsurfaceId, WlSurfaceId},
            state::ObjectId,
            test_support::{
                insert_root_surface as insert_surface,
                insert_wl_subsurface_client1 as insert_subsurface, resolved_wl_surface as root,
                state_for_tests,
            },
            wayland_objects::wl_surface::WlSurface,
        },
    };

    #[test]
    fn hit_test_prefers_above_then_parent_then_below() {
        let mut state = state_for_tests();
        let root_object_id = insert_surface(&mut state, 1);
        let below = insert_surface(&mut state, 2);
        let above = insert_surface(&mut state, 3);
        let root_resolved = root(&state, root_object_id);
        crate::test_support::mark_test_xwayland_shown(&mut state, root_resolved);
        let below_resolved = root(&state, below);
        let above_resolved = root(&state, above);
        let below_subsurface =
            insert_subsurface(&mut state, WlSubsurfaceId::from(31), below, root_object_id);
        let above_subsurface =
            insert_subsurface(&mut state, WlSubsurfaceId::from(32), above, root_object_id);

        {
            let root_surface = state
                .objects
                .get_mut(root_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            root_surface.test_map(ObjectId::from(200usize), 0, 0, 20, 20);
            root_surface.add_pending_child(below_resolved);
            root_surface.add_pending_child(above_resolved);
            assert!(root_surface.restack_child_relative(below_resolved, None, false));
            assert!(root_surface.restack_child_relative(above_resolved, None, true));
        }
        {
            let below_surface = state
                .objects
                .get_mut(below)
                .downcast_mut::<WlSurface>()
                .unwrap();
            below_surface.assign_subsurface(below_subsurface, root_resolved);
            below_surface.set_subsurface_position(0, 0);
            below_surface.test_map(ObjectId::from(201usize), 0, 0, 20, 20);
        }
        {
            let above_surface = state
                .objects
                .get_mut(above)
                .downcast_mut::<WlSurface>()
                .unwrap();
            above_surface.assign_subsurface(above_subsurface, root_resolved);
            above_surface.set_subsurface_position(0, 0);
            above_surface.test_map(ObjectId::from(202usize), 0, 0, 20, 20);
        }
        assert!(root_resolved.apply_pending_tree_state(&mut state));

        let hit = surface_focus_pick_at(&state, crate::seats::SeatId::SEAT0, (5.0, 5.0)).unwrap();
        assert_eq!(hit.target.surface_id(), WlSurfaceId::from(3));
    }

    #[test]
    fn hit_test_uses_nested_offsets_and_falls_back_when_child_rejects_input() {
        let mut state = state_for_tests();
        let root_object_id = insert_surface(&mut state, 1);
        let child = insert_surface(&mut state, 2);
        let grandchild = insert_surface(&mut state, 3);
        let root_resolved = root(&state, root_object_id);
        crate::test_support::mark_test_xwayland_shown(&mut state, root_resolved);
        let child_resolved = root(&state, child);
        let grandchild_resolved = root(&state, grandchild);
        let child_subsurface =
            insert_subsurface(&mut state, WlSubsurfaceId::from(41), child, root_object_id);
        let grandchild_subsurface =
            insert_subsurface(&mut state, WlSubsurfaceId::from(42), grandchild, child);

        {
            let root_surface = state
                .objects
                .get_mut(root_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            root_surface.test_map(ObjectId::from(210usize), 50, 60, 100, 100);
            root_surface.add_pending_child(child_resolved);
            assert!(root_surface.restack_child_relative(child_resolved, None, true));
        }
        {
            let child_surface = state
                .objects
                .get_mut(child)
                .downcast_mut::<WlSurface>()
                .unwrap();
            child_surface.assign_subsurface(child_subsurface, root_resolved);
            child_surface.set_subsurface_position(10, 10);
            child_surface.test_map(ObjectId::from(211usize), 0, 0, 40, 40);
            child_surface.add_pending_child(grandchild_resolved);
        }
        {
            let grandchild_surface = state
                .objects
                .get_mut(grandchild)
                .downcast_mut::<WlSurface>()
                .unwrap();
            grandchild_surface.assign_subsurface(grandchild_subsurface, child_resolved);
            grandchild_surface.set_subsurface_position(5, 6);
            grandchild_surface.test_map(ObjectId::from(212usize), 0, 0, 20, 20);
            grandchild_surface.test_set_input_region(crate::region::RegionValue::empty());
        }
        assert!(root_resolved.apply_pending_tree_state(&mut state));
        assert!(child_resolved.apply_pending_tree_state(&mut state));

        let fallback_hit =
            surface_focus_pick_at(&state, crate::seats::SeatId::SEAT0, (66.0, 77.0)).unwrap();
        assert_eq!(fallback_hit.target.surface_id(), WlSurfaceId::from(2));

        let parent_hit =
            surface_focus_pick_at(&state, crate::seats::SeatId::SEAT0, (145.0, 145.0)).unwrap();
        assert_eq!(parent_hit.target.surface_id(), WlSurfaceId::from(1));
    }

    #[test]
    fn hit_test_uses_explicit_root_surface_order() {
        let mut state = state_for_tests();
        let root_a = insert_surface(&mut state, 1);
        let root_b = insert_surface(&mut state, 2);
        let root_a_resolved = root(&state, root_a);
        let root_b_resolved = root(&state, root_b);
        crate::test_support::mark_test_xwayland_shown(&mut state, root_a_resolved);
        crate::test_support::mark_test_xwayland_shown(&mut state, root_b_resolved);

        {
            let root_a_surface = state
                .objects
                .get_mut(root_a)
                .downcast_mut::<WlSurface>()
                .unwrap();
            root_a_surface.test_map(ObjectId::from(220usize), 0, 0, 20, 20);
        }
        {
            let root_b_surface = state
                .objects
                .get_mut(root_b)
                .downcast_mut::<WlSurface>()
                .unwrap();
            root_b_surface.test_map(ObjectId::from(221usize), 0, 0, 20, 20);
        }

        state.register_root_surface(root(&state, root_a));

        let hit = surface_focus_pick_at(&state, crate::seats::SeatId::SEAT0, (5.0, 5.0)).unwrap();
        assert_eq!(hit.target.surface_id(), WlSurfaceId::from(1));
    }

    #[test]
    fn hit_test_prefers_topmost_workspace_root_from_scene_order() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(crate::test_support::test_output_drm1(0, 0, 200, 100));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let lower = insert_surface(&mut state, 11);
        let upper = insert_surface(&mut state, 12);

        {
            let surface = state
                .objects
                .get_mut(lower)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(230usize), 0, 0, 50, 50);
        }
        {
            let surface = state
                .objects
                .get_mut(upper)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(231usize), 0, 0, 50, 50);
        }

        let _ = state.assign_root_surface_to_workspace(root(&state, lower), workspace_id);
        let _ = state.assign_root_surface_to_workspace(root(&state, upper), workspace_id);
        let managed_lower = root(&state, lower);
        crate::test_support::insert_window(&mut state, managed_lower);
        let managed_upper = root(&state, upper);
        crate::test_support::insert_window(&mut state, managed_upper);
        let lower_window = state.window_for_root(managed_lower).unwrap();
        let upper_window = state.window_for_root(managed_upper).unwrap();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack = vec![lower_window, upper_window];
        state
            .managed_window_mut(root(&state, lower))
            .unwrap()
            .mapped = true;
        state
            .managed_window_mut(root(&state, upper))
            .unwrap()
            .mapped = true;

        let hit = surface_focus_pick_at(&state, crate::seats::SeatId::SEAT0, (5.0, 5.0)).unwrap();
        assert_eq!(hit.target.surface_id(), WlSurfaceId::from(12));
    }
}

#[cfg(test)]
mod xdg_seat_tests {
    use {
        super::{
            begin_popup_grab, cancel_active_drag, complete_drag_drop,
            finish_pointer_interactive_grab, handle_keyboard_key, handle_pointer_button,
            handle_pointer_motion, handle_pointer_motion_absolute, handle_pointer_scroll,
            pointer_scroll_protocol_events, quiesce_for_session_pause,
            recover_pointer_after_interactive_grab_loss, refresh_visible_cursor_surface_outputs,
            refresh_visible_dnd_icon_surface_outputs, remove_popup_grab, scene_pick_at,
            set_keyboard_focus, window_hit_at, CompositorZone, InputTime, PointerAxisChange,
            PointerScrollAxis, PointerScrollDirection, PointerScrollFrame, PointerScrollSource,
            PointerScrollWireEvent, SeatClientEvent, SeatState,
        },
        crate::{
            clients::{
                Client, ClientAction, ClientId, ClientManagerAction, DataSourceClientEvent,
                RawEvent, Resolved,
            },
            config::RuntimeConfig,
            cursor::CursorSourceRef,
            input::SurfaceFocus,
            object::Object,
            protocol_generated::{
                xdg_toplevel, zwlr_layer_surface_v1, Constants, WaylandId, WlPointerId, WlSeatId,
                WlSubsurfaceId, WlSurfaceId, XdgPopupId, XdgPositionerId, XdgSurfaceId,
                XdgToplevelId, XdgWmBaseId, ZwlrLayerShellV1Id, ZwlrLayerSurfaceV1Id,
                ZwpKeyboardShortcutsInhibitorV1Id, ZwpRelativePointerV1Id,
            },
            region::{RectI, RegionValue},
            runner::Dispatcher,
            state::{
                BackendOutputRef, DragPhase, DragSource, DragState, DragTargetState, DrmId,
                ObjectId, State, WorkspaceGroup,
            },
            test_support::{
                fake_focus, focus_for_surface, get_toplevel_request, insert_window,
                insert_wl_subsurface, raw_request_from_event, resolved_wl_surface as root,
                state_for_tests, test_client_and_dispatcher, test_output_drm1,
                test_output_with_crtc_name,
            },
            wayland_objects::{
                wl_pointer::WlPointer,
                wl_seat::WlSeat,
                wl_surface::{Role, WlSurface},
                xdg_popup::XdgPopup,
                xdg_positioner::{PositionerState, XdgPositioner},
                xdg_surface::{
                    xdg_toplevel::{ToplevelDecorationMode, XdgToplevel},
                    XdgSurface,
                },
                xdg_wm_base::XdgWmBase,
                zwlr_layer_surface_v1::{LayerShellLayer, ZwlrLayerSurfaceV1},
                zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
                zwp_relative_pointer_v1::ZwpRelativePointerV1,
            },
        },
    };

    fn assert_named_cursor_matches_any(seat: &SeatState, expected_names: &[&str]) {
        assert!(matches!(
            seat.visible_cursor_source(),
            Some(CursorSourceRef::Named { owner_client_id: None, name, .. })
                if expected_names.contains(&name)
        ));
    }

    fn insert_surface(state: &mut State, client: &mut Client, surface_id: WlSurfaceId) -> ObjectId {
        let (resolved, _) =
            client.insert_object(state, WlSurface::new(surface_id, client.client_id(), 6));
        let object_id = resolved.object_id();
        state.register_root_surface(resolved);
        object_id
    }

    fn ensure_test_root_geometry(state: &mut State, object_id: ObjectId) {
        let root_surface = root(state, object_id);
        state.mark_root_geometry_dirty(root_surface);
        let _ = state.committed_root_geometry(root_surface);
    }

    fn insert_xdg_surface(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut crate::clients::ClientDispatcher<'_>,
        wl_surface_id: WlSurfaceId,
        xdg_surface_id: XdgSurfaceId,
    ) -> (ObjectId, ObjectId) {
        let wl_surface_object_id = insert_surface(state, client, wl_surface_id);
        {
            let wl_surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            assert!(wl_surface.set_role(Role::XdgSurface, dispatcher).is_ok());
        }
        let (xdg_surface_resolved, _) = client.insert_object(
            state,
            XdgSurface::new(
                xdg_surface_id,
                crate::clients::Resolved::new(
                    client.client_id(),
                    XdgWmBaseId::from(1),
                    ObjectId::from(1usize),
                ),
                crate::clients::Resolved::new(
                    client.client_id(),
                    wl_surface_id,
                    wl_surface_object_id,
                ),
                7,
            ),
        );
        let xdg_surface_object_id = xdg_surface_resolved.object_id();
        state
            .objects
            .get_mut(wl_surface_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(crate::clients::Resolved::new(
                client.client_id(),
                xdg_surface_id,
                xdg_surface_object_id,
            ));
        (wl_surface_object_id, xdg_surface_object_id)
    }

    fn popup_grab_request(
        popup_id: XdgPopupId,
        seat_id: WlSeatId,
        serial: u32,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(popup_id.into(), 1, 2);
        event.id(seat_id);
        event.uint(serial);
        raw_request_from_event(event)
    }

    fn popup_destroy_request(popup_id: XdgPopupId) -> crate::clients::RawRequest<'static> {
        raw_request_from_event(RawEvent::new(popup_id.into(), 0, 0))
    }

    fn toplevel_move_request(
        toplevel_id: XdgToplevelId,
        seat_id: WlSeatId,
        serial: u32,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(toplevel_id.into(), 5, 2);
        event.id(seat_id);
        event.uint(serial);
        raw_request_from_event(event)
    }

    fn toplevel_resize_request(
        toplevel_id: XdgToplevelId,
        seat_id: WlSeatId,
        serial: u32,
        edges: u32,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(toplevel_id.into(), 6, 3);
        event.id(seat_id);
        event.uint(serial);
        event.uint(edges);
        raw_request_from_event(event)
    }

    fn get_popup_request(
        xdg_surface_id: XdgSurfaceId,
        popup_id: XdgPopupId,
        parent_id: XdgSurfaceId,
        positioner_id: XdgPositionerId,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(xdg_surface_id.into(), 2, 3);
        event.id(popup_id);
        event.id(parent_id);
        event.id(positioner_id);
        raw_request_from_event(event)
    }

    fn positioner_set_size_request(
        positioner_id: XdgPositionerId,
        width: i32,
        height: i32,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(positioner_id.into(), 1, 2);
        event.int(width);
        event.int(height);
        raw_request_from_event(event)
    }

    fn positioner_set_anchor_rect_request(
        positioner_id: XdgPositionerId,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(positioner_id.into(), 2, 4);
        event.int(x);
        event.int(y);
        event.int(width);
        event.int(height);
        raw_request_from_event(event)
    }

    fn assign_toplevel_role(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut crate::clients::ClientDispatcher<'_>,
        _xdg_surface_object_id: ObjectId,
        xdg_surface_id: XdgSurfaceId,
        toplevel_id: XdgToplevelId,
    ) -> ObjectId {
        let _ = client.dispatch_request_for_tests(
            xdg_surface_id,
            state,
            get_toplevel_request(xdg_surface_id, toplevel_id),
            dispatcher,
        );
        client.object_id(toplevel_id)
    }

    fn set_toplevel_window_state(
        state: &mut State,
        toplevel_object_id: ObjectId,
        maximized: bool,
        fullscreen: bool,
    ) {
        let toplevel = state
            .objects
            .get_mut(toplevel_object_id)
            .downcast_mut::<XdgToplevel>()
            .unwrap();
        toplevel.test_set_maximized(maximized);
        toplevel.test_set_fullscreen(fullscreen);
    }

    #[test]
    fn keys_on_one_seat_do_not_change_the_other_seats_modifiers() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let seat1 = state.seats.insert_test_seat("seat1");
        handle_keyboard_key(&mut state, &mut dispatcher, seat1, 42, 1, 1);
        assert_ne!(state.seats[seat1].keyboard.modifiers().mods_depressed, 0);
        assert_eq!(state.seats.seat0.keyboard.modifiers().mods_depressed, 0);
    }

    #[test]
    fn modifiers_are_sent_on_the_seat_that_changed() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let seat1 = state.seats.insert_test_seat("seat1");
        state.seats[seat1].keyboard_focus =
            Some(fake_focus(ClientId::from_raw(7), WlSurfaceId::from(50)));
        handle_keyboard_key(&mut state, &mut dispatcher, seat1, 42, 1, 1);
        assert!(
            dispatcher.test_count_queued_action::<ClientAction>(|action| matches!(
                action,
                ClientAction::SeatEvent { seat, event: SeatClientEvent::KeyboardModifiers { .. } }
                    if *seat == seat1
            )) > 0
        );
        assert_eq!(
            dispatcher.test_count_queued_action::<ClientAction>(|action| matches!(
                action,
                ClientAction::SeatEvent { seat, event: SeatClientEvent::KeyboardModifiers { .. } }
                    if *seat != seat1
            )),
            0
        );
    }

    #[test]
    fn pointer_motion_moves_only_its_seat() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        state.insert_output(test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            200,
            200,
        ));
        let seat1 = state.seats.insert_test_seat("seat1");
        handle_pointer_motion(&mut state, &mut dispatcher, seat1, 10.0, 5.0, 10.0, 5.0, 1, 1000);
        assert_eq!(state.seats[seat1].pointer_position(), (10.0, 5.0));
        assert_eq!(state.seats.seat0.pointer_position(), (0.0, 0.0));
    }

    #[test]
    fn popup_grab_with_an_untracked_serial_dismisses_the_popup() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(&mut state, WlSeat::new(WlSeatId::from(2)));

        let (_parent_wl_surface_object_id, parent_xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(10),
            XdgSurfaceId::from(20),
        );
        let _parent_toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            parent_xdg_surface_object_id,
            XdgSurfaceId::from(20),
            XdgToplevelId::from(30),
        );
        let (_popup_wl_surface_object_id, popup_xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(11),
            XdgSurfaceId::from(21),
        );

        let (popup_resolved, _) = client.insert_object(
            &mut state,
            XdgPopup::new(
                XdgPopupId::from(40),
                crate::clients::Resolved::new(
                    client.client_id(),
                    XdgSurfaceId::from(21),
                    popup_xdg_surface_object_id,
                ),
                Some(crate::clients::Resolved::new(
                    client.client_id(),
                    XdgSurfaceId::from(20),
                    parent_xdg_surface_object_id,
                )),
                PositionerState::default(),
                XdgWmBase::INTERFACE_VERSION,
            ),
        );
        let popup_object_id = popup_resolved.object_id();

        let _ = client.dispatch_request_for_tests(
            XdgPopupId::from(40),
            &mut state,
            popup_grab_request(XdgPopupId::from(40), WlSeatId::from(2), 999),
            &mut client_dispatcher,
        );

        let popup = state
            .objects
            .get(popup_object_id)
            .downcast_ref::<XdgPopup>()
            .unwrap();
        assert!(!popup.has_explicit_grab());
        assert!(state.seats.seat0.popup_grab.is_none());
        assert!(state.seats.seat0.keyboard_focus.is_none());
        // xdg_popup.popup_done (opcode 1) on the popup.
        let mut popup_done = 0;
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            if buffer.len() >= 8
                && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == 40
                && u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff == 1
            {
                popup_done += 1;
            }
        });
        assert_eq!(popup_done, 1);
    }

    #[test]
    fn popup_grab_serial_is_a_latest_key_sent_to_the_focused_client() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let seat = crate::seats::SeatId::SEAT0;
        let first = ClientId::from_raw(7);
        let second = ClientId::from_raw(8);
        state.seats.seat0.keyboard_focus = Some(fake_focus(first, WlSurfaceId::from(10)));

        // No input was sent yet: no serial is valid, not even the next one.
        let next = state.seats.seat0.serial.get();
        assert!(!state.seats.seat0.validate_popup_grab_serial(first, next));

        handle_keyboard_key(&mut state, &mut dispatcher, seat, 30, 1, 1000);
        let press = state.seats.seat0.last_keyboard_trigger_serial().unwrap();
        handle_keyboard_key(&mut state, &mut dispatcher, seat, 30, 0, 1001);
        let release = state.seats.seat0.last_keyboard_trigger_serial().unwrap();
        assert_ne!(press, release);
        assert!(state.seats.seat0.validate_popup_grab_serial(first, press));
        assert!(state.seats.seat0.validate_popup_grab_serial(first, release));
        assert!(!state
            .seats
            .seat0
            .validate_popup_grab_serial(first, release.wrapping_add(1)));
        assert!(!state.seats.seat0.validate_popup_grab_serial(second, press));

        // The client lost every focus of the seat: its serial is stale.
        state.seats.seat0.keyboard_focus = None;
        assert!(!state.seats.seat0.validate_popup_grab_serial(first, press));
        state.seats.seat0.keyboard_focus = Some(fake_focus(first, WlSurfaceId::from(10)));
        assert!(state.seats.seat0.validate_popup_grab_serial(first, press));

        // A key sent to another client ends the first client's serials for good.
        state.seats.seat0.keyboard_focus = Some(fake_focus(second, WlSurfaceId::from(11)));
        handle_keyboard_key(&mut state, &mut dispatcher, seat, 31, 1, 1002);
        state.seats.seat0.keyboard_focus = Some(fake_focus(first, WlSurfaceId::from(10)));
        assert!(!state.seats.seat0.validate_popup_grab_serial(first, press));
        assert!(!state.seats.seat0.validate_popup_grab_serial(first, release));
    }

    #[test]
    fn popup_grab_serial_is_a_latest_button_sent_to_the_client() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let seat = crate::seats::SeatId::SEAT0;
        let (mut client, _) = test_client_and_dispatcher(3);
        let (surface, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(4), ClientId::from_raw(3), 6),
        );
        surface
            .try_ref_mut(&mut state)
            .unwrap()
            .test_map(ObjectId::from(40usize), 0, 0, 100, 80);
        state.register_root_surface(surface);
        crate::test_support::attach_test_xdg_toplevel(&mut state, surface);
        state.seats.seat0.pointer_pos = (10.0, 12.0);
        let popup =
            Resolved::new(client.client_id(), XdgPopupId::from(60), ObjectId::from(60usize));

        handle_pointer_button(&mut state, &mut dispatcher, seat, 0x110, 1, 1000);
        let press = state.seats.seat0.last_pointer_press.unwrap().serial;
        handle_pointer_button(&mut state, &mut dispatcher, seat, 0x110, 0, 1001);
        assert_eq!(state.seats.seat0.pointer_button_count(), 0);

        // A serial the client never got is refused; the press serial of the
        // finished click is accepted.
        assert!(!super::request_popup_grab(
            &mut state,
            &mut dispatcher,
            seat,
            client.client_id(),
            surface,
            press.wrapping_add(7),
            popup,
            surface,
        ));
        assert!(state.seats.seat0.popup_grab_client().is_none());
        assert!(super::request_popup_grab(
            &mut state,
            &mut dispatcher,
            seat,
            client.client_id(),
            surface,
            press,
            popup,
            surface,
        ));
        assert_eq!(state.seats.seat0.popup_grab_client(), Some(client.client_id()));
    }

    #[test]
    fn popup_grab_from_another_client_dismisses_the_previous_grab() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let seat = crate::seats::SeatId::SEAT0;
        let first = ClientId::from_raw(7);
        let second = ClientId::from_raw(8);
        let first_popup = Resolved::new(first, XdgPopupId::from(60), ObjectId::from(60usize));
        let second_popup = Resolved::new(second, XdgPopupId::from(61), ObjectId::from(61usize));

        begin_popup_grab(
            &mut state,
            &mut dispatcher,
            seat,
            first,
            first_popup,
            *fake_focus(first, WlSurfaceId::from(50)),
        );
        begin_popup_grab(
            &mut state,
            &mut dispatcher,
            seat,
            second,
            second_popup,
            *fake_focus(second, WlSurfaceId::from(51)),
        );

        assert_eq!(state.seats.seat0.popup_grab_client(), Some(second));
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            first,
            |action| matches!(
                action,
                ClientAction::DismissPopupGrab { popups } if *popups == vec![first_popup]
            )
        ));
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            second,
            |action| matches!(action, ClientAction::DismissPopupGrab { .. })
        ));
    }

    #[test]
    fn popup_grab_accepts_matching_serial() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(&mut state, WlSeat::new(WlSeatId::from(2)));

        let (parent_wl_surface_object_id, parent_xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(10),
            XdgSurfaceId::from(20),
        );
        let _parent_toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            parent_xdg_surface_object_id,
            XdgSurfaceId::from(20),
            XdgToplevelId::from(30),
        );
        let (popup_wl_surface_object_id, popup_xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(11),
            XdgSurfaceId::from(21),
        );

        let (popup_resolved, _) = client.insert_object(
            &mut state,
            XdgPopup::new(
                XdgPopupId::from(40),
                crate::clients::Resolved::new(
                    client.client_id(),
                    XdgSurfaceId::from(21),
                    popup_xdg_surface_object_id,
                ),
                Some(crate::clients::Resolved::new(
                    client.client_id(),
                    XdgSurfaceId::from(20),
                    parent_xdg_surface_object_id,
                )),
                PositionerState::default(),
                XdgWmBase::INTERFACE_VERSION,
            ),
        );
        let popup_object_id = popup_resolved.object_id();

        let parent_focus = focus_for_surface(
            client.client_id(),
            WlSurfaceId::from(10),
            parent_wl_surface_object_id,
        );
        let serial = state.seats.seat0.test_arm_popup_grab_serial(parent_focus);

        let _ = client.dispatch_request_for_tests(
            XdgPopupId::from(40),
            &mut state,
            popup_grab_request(XdgPopupId::from(40), WlSeatId::from(2), serial),
            &mut client_dispatcher,
        );

        let popup = state
            .objects
            .get(popup_object_id)
            .downcast_ref::<XdgPopup>()
            .unwrap();
        assert!(popup.has_explicit_grab());
        assert_eq!(
            state.seats.seat0.popup_grab.as_ref().unwrap().popup_stack,
            vec![(
                crate::clients::Resolved::new(
                    client.client_id(),
                    XdgPopupId::from(40),
                    popup_object_id,
                ),
                crate::clients::Resolved::new(
                    client.client_id(),
                    WlSurfaceId::from(11),
                    popup_wl_surface_object_id,
                ),
            )]
        );
        assert_eq!(
            state.seats.seat0.keyboard_focus,
            Some(focus_for_surface(
                client.client_id(),
                WlSurfaceId::from(11),
                popup_wl_surface_object_id,
            ))
        );

        let parent_surface = state
            .objects
            .get(parent_wl_surface_object_id)
            .downcast_ref::<WlSurface>()
            .unwrap();
        assert_eq!(parent_surface.surface_id(), WlSurfaceId::from(10));
        let popup_xdg_surface = state
            .objects
            .get(popup_xdg_surface_object_id)
            .downcast_ref::<XdgSurface>()
            .unwrap();
        assert_eq!(popup_xdg_surface.wl_surface().wayland_id(), WlSurfaceId::from(11));
    }

    #[test]
    fn dismissed_popup_stays_alive_until_client_destroy() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (_parent_wl_surface_object_id, parent_xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(10),
            XdgSurfaceId::from(20),
        );
        let (_popup_wl_surface_object_id, popup_xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(11),
            XdgSurfaceId::from(21),
        );
        assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            parent_xdg_surface_object_id,
            XdgSurfaceId::from(20),
            XdgToplevelId::from(30),
        );

        client.insert_object(&mut state, XdgPositioner::new(XdgPositionerId::from(50)));
        let _ = client.dispatch_request_for_tests(
            XdgPositionerId::from(50),
            &mut state,
            positioner_set_size_request(XdgPositionerId::from(50), 40, 30),
            &mut client_dispatcher,
        );
        let _ = client.dispatch_request_for_tests(
            XdgPositionerId::from(50),
            &mut state,
            positioner_set_anchor_rect_request(XdgPositionerId::from(50), 0, 0, 10, 10),
            &mut client_dispatcher,
        );

        let _ = client.dispatch_request_for_tests(
            XdgSurfaceId::from(21),
            &mut state,
            get_popup_request(
                XdgSurfaceId::from(21),
                XdgPopupId::from(40),
                XdgSurfaceId::from(20),
                XdgPositionerId::from(50),
            ),
            &mut client_dispatcher,
        );

        client.dismiss_popup_ids(
            &mut state,
            &mut client_dispatcher,
            vec![crate::clients::Resolved::new(
                client.client_id(),
                XdgPopupId::from(40),
                client.object_id(XdgPopupId::from(40)),
            )],
            None,
        );

        assert!(client.contains_object(XdgPopupId::from(40), &state));
        let popup_xdg_surface = state
            .objects
            .get(popup_xdg_surface_object_id)
            .downcast_ref::<XdgSurface>()
            .unwrap();
        assert_eq!(
            popup_xdg_surface
                .popup_role()
                .map(|popup| popup.wayland_id()),
            Some(XdgPopupId::from(40))
        );

        let _ = client.dispatch_request_for_tests(
            XdgPopupId::from(40),
            &mut state,
            popup_destroy_request(XdgPopupId::from(40)),
            &mut client_dispatcher,
        );

        assert!(!client.contains_object(XdgPopupId::from(40), &state));
        let popup_xdg_surface = state
            .objects
            .get(popup_xdg_surface_object_id)
            .downcast_ref::<XdgSurface>()
            .unwrap();
        assert_eq!(popup_xdg_surface.popup_role(), None);
    }

    /// One request on `object_id`.
    fn request_on<T: Object>(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut crate::clients::ClientDispatcher<'_>,
        _object_id: ObjectId,
        request: crate::clients::RawRequest<'static>,
    ) {
        let _ = client.dispatch_request_for_tests(
            WaylandId::from(request.object_id),
            state,
            request,
            dispatcher,
        );
    }

    /// An unmapped popup `xdg_surface` 21 with `xdg_popup` 40 under `parent`
    /// (0 for none). Returns the popup's object id.
    fn insert_unmapped_popup(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut crate::clients::ClientDispatcher<'_>,
        parent: XdgSurfaceId,
    ) -> ObjectId {
        let (_, popup_xdg_surface) = insert_xdg_surface(
            state,
            client,
            dispatcher,
            WlSurfaceId::from(11),
            XdgSurfaceId::from(21),
        );
        let positioner = client
            .insert_object(state, XdgPositioner::new(XdgPositionerId::from(50)))
            .0
            .object_id();
        request_on::<XdgPositioner>(
            state,
            client,
            dispatcher,
            positioner,
            positioner_set_size_request(XdgPositionerId::from(50), 40, 30),
        );
        request_on::<XdgPositioner>(
            state,
            client,
            dispatcher,
            positioner,
            positioner_set_anchor_rect_request(XdgPositionerId::from(50), 0, 0, 10, 10),
        );
        request_on::<XdgSurface>(
            state,
            client,
            dispatcher,
            popup_xdg_surface,
            get_popup_request(
                XdgSurfaceId::from(21),
                XdgPopupId::from(40),
                parent,
                XdgPositionerId::from(50),
            ),
        );
        client.object_id(XdgPopupId::from(40))
    }

    /// `xdg_popup.grab` then `xdg_popup.destroy` on a popup whose parent was
    /// destroyed: no grab starts and the popup goes away.
    fn grab_then_destroy_orphaned_popup(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut crate::clients::ClientDispatcher<'_>,
        popup: ObjectId,
    ) {
        {
            let popup = state.objects.get(popup).downcast_ref::<XdgPopup>().unwrap();
            assert_eq!(popup.parent_surface(), None);
            assert_eq!(popup.parent_layer_surface(), None);
        }
        request_on::<XdgPopup>(
            state,
            client,
            dispatcher,
            popup,
            popup_grab_request(XdgPopupId::from(40), WlSeatId::from(2), 1),
        );
        assert!(state.seats.seat0.popup_grab_client().is_none());
        assert!(!state
            .objects
            .get(popup)
            .downcast_ref::<XdgPopup>()
            .unwrap()
            .has_explicit_grab());
        request_on::<XdgPopup>(
            state,
            client,
            dispatcher,
            popup,
            popup_destroy_request(XdgPopupId::from(40)),
        );
        assert!(!client.contains_object(XdgPopupId::from(40), state));
    }

    fn popup_done_count(dispatcher: &Dispatcher) -> usize {
        crate::capture::test_sent_opcodes(dispatcher, 40)
            .into_iter()
            .filter(|opcode| *opcode == 1)
            .count()
    }

    #[test]
    fn destroying_the_parent_xdg_surface_dismisses_its_popup() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client.insert_object(&mut state, WlSeat::new(WlSeatId::from(2)));
            let (_, parent_xdg_surface) = insert_xdg_surface(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                WlSurfaceId::from(10),
                XdgSurfaceId::from(20),
            );
            let toplevel = assign_toplevel_role(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                parent_xdg_surface,
                XdgSurfaceId::from(20),
                XdgToplevelId::from(30),
            );
            let popup = insert_unmapped_popup(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                XdgSurfaceId::from(20),
            );

            // The role object first, then its xdg_surface: legal, and the
            // popup is still alive.
            request_on::<XdgToplevel>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                toplevel,
                raw_request_from_event(RawEvent::new(XdgToplevelId::from(30).into(), 0, 0)),
            );
            request_on::<XdgSurface>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                parent_xdg_surface,
                raw_request_from_event(RawEvent::new(XdgSurfaceId::from(20).into(), 0, 0)),
            );
            assert!(!client.contains_object(XdgSurfaceId::from(20), &state));
            assert!(client.contains_object(XdgPopupId::from(40), &state));

            grab_then_destroy_orphaned_popup(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                popup,
            );
        }
        // Once when the parent died, once for the refused grab.
        assert_eq!(popup_done_count(&dispatcher), 2);
    }

    #[test]
    fn destroying_the_parent_layer_surface_dismisses_its_popup() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client.insert_object(&mut state, WlSeat::new(WlSeatId::from(2)));
            let layer_wl_surface = insert_surface(&mut state, &mut client, WlSurfaceId::from(7));
            let layer_root = root(&state, layer_wl_surface);
            let (layer, _) = client.insert_object(
                &mut state,
                ZwlrLayerSurfaceV1::new(
                    ZwlrLayerSurfaceV1Id::from(8),
                    Resolved::new(
                        client.client_id(),
                        ZwlrLayerShellV1Id::from(6),
                        ObjectId::from(6usize),
                    ),
                    4,
                    layer_root,
                    None,
                    LayerShellLayer::Overlay,
                    "panel".to_string(),
                ),
            );
            state.register_layer_surface_object(layer);
            layer_root.ref_mut(&mut state).set_layer_surface_impl(layer);
            let popup = insert_unmapped_popup(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                XdgSurfaceId::from(0),
            );

            // zwlr_layer_surface_v1.get_popup, then .destroy
            let mut get_popup = RawEvent::new(ZwlrLayerSurfaceV1Id::from(8).into(), 5, 1);
            get_popup.id(XdgPopupId::from(40));
            request_on::<ZwlrLayerSurfaceV1>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                layer.object_id(),
                raw_request_from_event(get_popup),
            );
            assert_eq!(
                state
                    .objects
                    .get(popup)
                    .downcast_ref::<XdgPopup>()
                    .unwrap()
                    .parent_layer_surface(),
                Some(layer)
            );
            request_on::<ZwlrLayerSurfaceV1>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                layer.object_id(),
                raw_request_from_event(RawEvent::new(ZwlrLayerSurfaceV1Id::from(8).into(), 7, 0)),
            );
            assert!(!client.contains_object(ZwlrLayerSurfaceV1Id::from(8), &state));
            let popup_wl_surface = client.object_id(WlSurfaceId::from(11));
            assert_eq!(
                root(&state, popup_wl_surface)
                    .rref(&state)
                    .popup_parent_layer_surface(),
                None
            );

            grab_then_destroy_orphaned_popup(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                popup,
            );
        }
        assert_eq!(popup_done_count(&dispatcher), 2);
    }

    /// `wl_surface.destroy` before the role objects leaves them inert: a layer
    /// surface cannot adopt a popup whose surface is gone, and later requests on
    /// the popup and its xdg_surface do nothing.
    #[test]
    fn requests_on_role_objects_after_wl_surface_destroy_are_ignored() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client.insert_object(&mut state, WlSeat::new(WlSeatId::from(2)));
            let layer_wl_surface = insert_surface(&mut state, &mut client, WlSurfaceId::from(7));
            let layer_root = root(&state, layer_wl_surface);
            let (layer, _) = client.insert_object(
                &mut state,
                ZwlrLayerSurfaceV1::new(
                    ZwlrLayerSurfaceV1Id::from(8),
                    Resolved::new(
                        client.client_id(),
                        ZwlrLayerShellV1Id::from(6),
                        ObjectId::from(6usize),
                    ),
                    4,
                    layer_root,
                    None,
                    LayerShellLayer::Overlay,
                    "panel".to_string(),
                ),
            );
            state.register_layer_surface_object(layer);
            layer_root.ref_mut(&mut state).set_layer_surface_impl(layer);
            let popup = insert_unmapped_popup(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                XdgSurfaceId::from(0),
            );

            // The popup's wl_surface goes first.
            let popup_wl_surface = client.object_id(WlSurfaceId::from(11));
            request_on::<WlSurface>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                popup_wl_surface,
                raw_request_from_event(RawEvent::new(WlSurfaceId::from(11).into(), 0, 0)),
            );
            assert!(!client.contains_object(WlSurfaceId::from(11), &state));

            // zwlr_layer_surface_v1.get_popup used to panic here.
            let mut get_popup = RawEvent::new(ZwlrLayerSurfaceV1Id::from(8).into(), 5, 1);
            get_popup.id(XdgPopupId::from(40));
            request_on::<ZwlrLayerSurfaceV1>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                layer.object_id(),
                raw_request_from_event(get_popup),
            );
            assert_eq!(
                state
                    .objects
                    .get(popup)
                    .downcast_ref::<XdgPopup>()
                    .unwrap()
                    .parent_layer_surface(),
                None
            );

            // Grab, reposition and xdg_surface requests are ignored.
            request_on::<XdgPopup>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                popup,
                popup_grab_request(XdgPopupId::from(40), WlSeatId::from(2), 1),
            );
            assert!(state.seats.seat0.popup_grab_client().is_none());
            let xdg_surface = client.object_id(XdgSurfaceId::from(21));
            let mut ack = RawEvent::new(XdgSurfaceId::from(21).into(), 4, 1);
            ack.uint(1);
            request_on::<XdgSurface>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                xdg_surface,
                raw_request_from_event(ack),
            );

            // Destroying the role objects still works.
            request_on::<XdgPopup>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                popup,
                popup_destroy_request(XdgPopupId::from(40)),
            );
            assert!(!client.contains_object(XdgPopupId::from(40), &state));
            request_on::<XdgSurface>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                xdg_surface,
                raw_request_from_event(RawEvent::new(XdgSurfaceId::from(21).into(), 0, 0)),
            );
            assert!(!client.contains_object(XdgSurfaceId::from(21), &state));
        }
        // No protocol error was sent for the ignored requests.
        assert!(!crate::capture::test_sent_opcodes(&dispatcher, 1).contains(&0));
    }

    /// A layer surface whose wl_surface is destroyed first is closed.
    #[test]
    fn destroying_the_wl_surface_closes_the_layer_surface() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let layer_wl_surface = insert_surface(&mut state, &mut client, WlSurfaceId::from(7));
            let layer_root = root(&state, layer_wl_surface);
            let (layer, _) = client.insert_object(
                &mut state,
                ZwlrLayerSurfaceV1::new(
                    ZwlrLayerSurfaceV1Id::from(8),
                    Resolved::new(
                        client.client_id(),
                        ZwlrLayerShellV1Id::from(6),
                        ObjectId::from(6usize),
                    ),
                    4,
                    layer_root,
                    None,
                    LayerShellLayer::Overlay,
                    "panel".to_string(),
                ),
            );
            state.register_layer_surface_object(layer);
            layer_root.ref_mut(&mut state).set_layer_surface_impl(layer);
            request_on::<WlSurface>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                layer_wl_surface,
                raw_request_from_event(RawEvent::new(WlSurfaceId::from(7).into(), 0, 0)),
            );
            // set_size is ignored, destroy still works.
            let mut set_size = RawEvent::new(ZwlrLayerSurfaceV1Id::from(8).into(), 0, 2);
            set_size.uint(10);
            set_size.uint(10);
            request_on::<ZwlrLayerSurfaceV1>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                layer.object_id(),
                raw_request_from_event(set_size),
            );
            request_on::<ZwlrLayerSurfaceV1>(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                layer.object_id(),
                raw_request_from_event(RawEvent::new(ZwlrLayerSurfaceV1Id::from(8).into(), 7, 0)),
            );
            assert!(!client.contains_object(ZwlrLayerSurfaceV1Id::from(8), &state));
        }
        // zwlr_layer_surface_v1.closed
        assert!(crate::capture::test_sent_opcodes(&dispatcher, 8).contains(&1));
    }

    #[test]
    fn popup_parent_click_dismisses_grab() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);

        let parent_focus = fake_focus(ClientId::from_raw(7), WlSurfaceId::from(50));
        let popup_focus = fake_focus(ClientId::from_raw(7), WlSurfaceId::from(51));

        begin_popup_grab(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            parent_focus.client_id(),
            crate::clients::Resolved::new(
                parent_focus.client_id(),
                XdgPopupId::from(60),
                ObjectId::from(60usize),
            ),
            *popup_focus,
        );
        state.seats.seat0.pointer_focus = Some(super::PointerFocus {
            target: parent_focus,
            rect: super::SurfaceRect { x: 0, y: 0, width: 100, height: 100 },
        });

        assert!(super::maybe_dismiss_popup_grab_on_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            1,
            1000
        ));
        assert!(state.seats.seat0.popup_grab.is_none());
    }

    struct MappedPopup {
        parent_object_id: ObjectId,
        popup_object_id: ObjectId,
        popup_surface: crate::clients::Resolved<WlSurfaceId>,
        popup_role: crate::clients::Resolved<XdgPopupId>,
    }

    fn map_toplevel_popup(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut Dispatcher,
    ) -> MappedPopup {
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        let (parent_object_id, parent_xdg_object_id) = insert_xdg_surface(
            state,
            client,
            &mut client_dispatcher,
            WlSurfaceId::from(170),
            XdgSurfaceId::from(180),
        );
        let (popup_object_id, popup_xdg_object_id) = insert_xdg_surface(
            state,
            client,
            &mut client_dispatcher,
            WlSurfaceId::from(171),
            XdgSurfaceId::from(181),
        );
        state
            .objects
            .get_mut(parent_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(900usize), 0, 0, 400, 300);
        state
            .objects
            .get_mut(popup_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(901usize), 0, 0, 80, 60);

        let parent_xdg = crate::clients::Resolved::new(
            client.client_id(),
            XdgSurfaceId::from(180),
            parent_xdg_object_id,
        );
        let parent_surface = crate::clients::Resolved::new(
            client.client_id(),
            WlSurfaceId::from(170),
            parent_object_id,
        );
        let parent_window = insert_window(state, parent_surface);
        let (parent_toplevel, _) = client.insert_object(
            state,
            XdgToplevel::new(XdgToplevelId::from(183), parent_xdg, 7, parent_window),
        );
        parent_toplevel
            .ref_mut(state)
            .bind_object_id(parent_toplevel.object_id());
        state
            .objects
            .get_mut(parent_xdg_object_id)
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_assign_toplevel_role(parent_toplevel);
        let popup_xdg = crate::clients::Resolved::new(
            client.client_id(),
            XdgSurfaceId::from(181),
            popup_xdg_object_id,
        );
        let popup_role_object_id = state.insert_object(XdgPopup::new(
            XdgPopupId::from(182),
            popup_xdg,
            Some(parent_xdg),
            PositionerState::default(),
            7,
        ));
        let popup_role = crate::clients::Resolved::new(
            client.client_id(),
            XdgPopupId::from(182),
            popup_role_object_id,
        );
        state
            .objects
            .get_mut(popup_role_object_id)
            .downcast_mut::<XdgPopup>()
            .unwrap()
            .apply_acked_configure(RectI { x: 100, y: 80, width: 80, height: 60 });
        {
            let popup_xdg_surface = state
                .objects
                .get_mut(popup_xdg_object_id)
                .downcast_mut::<XdgSurface>()
                .unwrap();
            popup_xdg_surface.test_set_current_window_geometry(Some(RectI {
                x: 0,
                y: 0,
                width: 80,
                height: 60,
            }));
            popup_xdg_surface.test_set_popup_role(popup_role);
        }
        state
            .objects
            .get_mut(parent_xdg_object_id)
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .add_popup_child(popup_role);

        MappedPopup {
            parent_object_id,
            popup_object_id,
            popup_surface: crate::clients::Resolved::new(
                client.client_id(),
                WlSurfaceId::from(171),
                popup_object_id,
            ),
            popup_role,
        }
    }

    #[test]
    fn pointer_press_on_ungrabbed_popup_keeps_keyboard_on_toplevel() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mapped = map_toplevel_popup(&mut state, &mut client, &mut dispatcher);
        let parent_focus =
            focus_for_surface(client.client_id(), WlSurfaceId::from(170), mapped.parent_object_id);
        set_keyboard_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(parent_focus),
        );
        state.seats.seat0.pointer_pos = (120.0, 100.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert_eq!(state.seats.seat0.keyboard_focus, Some(parent_focus));
        assert_eq!(
            state
                .seats
                .seat0
                .pointer_focus
                .map(|focus| focus.target.surface_id()),
            Some(WlSurfaceId::from(171))
        );
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| matches!(
                action,
                ClientAction::SeatEvent {
                    seat: _,
                    event: SeatClientEvent::PointerButton { button: 0x110, state: 1, .. },
                }
            )
        ));
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| matches!(
                action,
                ClientAction::SeatEvent { seat: _, event: SeatClientEvent::KeyboardLeave { .. } }
            )
        ));
    }

    #[test]
    fn pointer_press_on_a_keyboard_none_layer_keeps_focus() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            200,
            200,
        ));
        let (mut app, mut dispatcher) = test_client_and_dispatcher(1);
        let window_object = insert_surface(&mut state, &mut app, WlSurfaceId::from(5));
        root(&state, window_object).ref_mut(&mut state).test_map(
            ObjectId::from(5usize),
            10,
            10,
            40,
            40,
        );
        let window_focus = focus_for_surface(app.client_id(), WlSurfaceId::from(5), window_object);
        set_keyboard_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(window_focus),
        );

        let (mut osk, _) = test_client_and_dispatcher(2);
        let layer_object = insert_surface(&mut state, &mut osk, WlSurfaceId::from(7));
        let layer_root = root(&state, layer_object);
        layer_root
            .ref_mut(&mut state)
            .test_map(ObjectId::from(7usize), 10, 80, 120, 40);
        let mut layer = ZwlrLayerSurfaceV1::new(
            ZwlrLayerSurfaceV1Id::from(8),
            Resolved::new(osk.client_id(), ZwlrLayerShellV1Id::from(6), ObjectId::from(6usize)),
            4,
            layer_root,
            Some(output_id),
            LayerShellLayer::Overlay,
            "osk".to_string(),
        );
        layer.test_set_mapped(true);
        let (layer_resolved, _) = osk.insert_object(&mut state, layer);
        state.register_layer_surface_object(layer_resolved);
        layer_root
            .ref_mut(&mut state)
            .set_layer_surface_impl(layer_resolved);

        let layer_focus = focus_for_surface(osk.client_id(), WlSurfaceId::from(7), layer_object);
        set_keyboard_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(layer_focus),
        );
        assert_eq!(state.seats.seat0.keyboard_focus, None);
        set_keyboard_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(window_focus),
        );

        state.seats.seat0.pointer_pos = (20.0, 90.0);
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert_eq!(state.seats.seat0.keyboard_focus, Some(window_focus));
        assert_eq!(
            state
                .seats
                .seat0
                .pointer_focus
                .map(|focus| focus.target.surface_id()),
            Some(WlSurfaceId::from(7))
        );
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            osk.client_id(),
            |action| matches!(
                action,
                ClientAction::SeatEvent {
                    seat: _,
                    event: SeatClientEvent::PointerButton { button: 0x110, state: 1, .. },
                }
            )
        ));

        layer_resolved
            .ref_mut(&mut state)
            .test_set_keyboard_interactivity(
                zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand as u32,
            );
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            120,
        );
        assert_eq!(state.seats.seat0.keyboard_focus.map(|focus| focus.surface), Some(layer_root));
    }

    #[test]
    fn pointer_press_on_ungrabbed_popup_subsurface_keeps_keyboard_on_toplevel() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mapped = map_toplevel_popup(&mut state, &mut client, &mut dispatcher);
        let child_object_id = insert_surface(&mut state, &mut client, WlSurfaceId::from(172));
        let child_surface = crate::clients::Resolved::new(
            client.client_id(),
            WlSurfaceId::from(172),
            child_object_id,
        );
        state.unregister_root_surface(child_surface);
        {
            let popup = state
                .objects
                .get_mut(mapped.popup_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            popup.test_set_input_region(RegionValue::empty());
            popup.add_pending_child(child_surface);
        }
        {
            let child = state
                .objects
                .get_mut(child_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            child.test_mark_subsurface_at(mapped.popup_surface, (0, 0));
            child.test_map(ObjectId::from(902usize), 0, 0, 80, 60);
        }
        assert!(mapped.popup_surface.apply_pending_tree_state(&mut state));

        let parent_focus =
            focus_for_surface(client.client_id(), WlSurfaceId::from(170), mapped.parent_object_id);
        set_keyboard_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(parent_focus),
        );
        state.seats.seat0.pointer_pos = (120.0, 100.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert_eq!(state.seats.seat0.keyboard_focus, Some(parent_focus));
        assert_eq!(
            state
                .seats
                .seat0
                .pointer_focus
                .map(|focus| focus.target.surface_id()),
            Some(WlSurfaceId::from(172))
        );
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| matches!(
                action,
                ClientAction::SeatEvent {
                    seat: _,
                    event: SeatClientEvent::PointerButton { button: 0x110, state: 1, .. },
                }
            )
        ));
    }

    #[test]
    fn pointer_press_inside_popup_grab_keeps_keyboard_on_popup() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mapped = map_toplevel_popup(&mut state, &mut client, &mut dispatcher);
        begin_popup_grab(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            client.client_id(),
            mapped.popup_role,
            mapped.popup_surface,
        );
        state.seats.seat0.pointer_pos = (120.0, 100.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert_eq!(
            state.seats.seat0.keyboard_focus.map(|focus| focus.surface),
            Some(mapped.popup_surface)
        );
        assert_eq!(
            state
                .seats
                .seat0
                .pointer_focus
                .map(|focus| focus.target.surface_id()),
            Some(WlSurfaceId::from(171))
        );
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| matches!(
                action,
                ClientAction::SeatEvent {
                    seat: _,
                    event: SeatClientEvent::PointerButton { button: 0x110, state: 1, .. },
                }
            )
        ));
    }

    #[test]
    fn compositor_mouse_move_binding_starts_drag_and_swallows_button_events() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(170),
            XdgSurfaceId::from(180),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(180),
            XdgToplevelId::from(190),
        );

        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(900usize), 40, 50, 120, 80);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        state.config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:left" { move-window; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard.update_key(125, true);
        state.seats.seat0.pointer_pos = (70.0, 80.0);
        assert!(state.seats.seat0.set_cursor_surface(
            crate::clients::Resolved::new(
                client.client_id(),
                WlSurfaceId::from(999),
                ObjectId::from(998usize),
            ),
            2,
            3,
        ));

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Move { .. })
        ));
        assert_eq!(
            state.seats.seat0.keyboard_focus,
            Some(focus_for_surface(
                client.client_id(),
                WlSurfaceId::from(170),
                wl_surface_object_id,
            ))
        );
        assert!(state.seats.seat0.pointer_focus.is_none());
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| {
                matches!(
                    action,
                    ClientAction::SeatEvent { seat: _,
                        event: SeatClientEvent::PointerLeave { surface, .. },
                    } if surface.wayland_id() == WlSurfaceId::from(170)
                )
            }
        ));
        assert!(!matches!(
            state.seats.seat0.visible_cursor_source(),
            Some(CursorSourceRef::Surface { cursor })
                if cursor.surface.client_id() == client.client_id()
        ));
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| {
                matches!(
                    action,
                    ClientAction::SeatEvent { seat: _,
                        event: SeatClientEvent::PointerButton { button, .. },
                    } if *button == 0x110
                )
            }
        ));

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x111,
            1,
            105,
        );
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x111,
            0,
            106,
        );

        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| {
                matches!(
                    action,
                    ClientAction::SeatEvent { seat: _,
                        event: SeatClientEvent::PointerButton { button, .. },
                    } if *button == 0x111
                )
            }
        ));

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            110,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.seats.seat0.pointer_focus.is_some());
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| {
                matches!(
                    action,
                    ClientAction::SeatEvent { seat: _,
                        event: SeatClientEvent::PointerButton { button, state, .. },
                    } if *button == 0x110 && *state == 0
                )
            }
        ));
    }

    #[test]
    fn decoration_top_border_press_starts_resize_without_client_pointer_focus() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 12;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(171),
            XdgSurfaceId::from(181),
        );
        let toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(181),
            XdgToplevelId::from(191),
        );
        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_decoration_mode(ToplevelDecorationMode::ServerSide);
        }
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(950usize), 40, 50, 120, 80);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        state.seats.seat0.pointer_pos = (80.0, 44.0);
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Resize { edges, .. })
                if edges == xdg_toplevel::ResizeEdge::Top as u32
        ));
        assert_eq!(
            state
                .seats
                .seat0
                .keyboard_focus
                .map(|focus| focus.surface_id()),
            Some(WlSurfaceId::from(171))
        );
        assert!(state.seats.seat0.pointer_focus.is_none());
        assert!(state
            .seats
            .seat0
            .intercepted_pointer_buttons
            .contains(&0x110));
    }

    #[test]
    fn compositor_mouse_resize_binding_uses_pointer_thirds_for_edges() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(200),
            XdgSurfaceId::from(210),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(210),
            XdgToplevelId::from(220),
        );

        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(901usize), 10, 20, 80, 60);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        state.config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:right" { resize-window; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard.update_key(125, true);
        state.seats.seat0.pointer_pos = (85.0, 50.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x111,
            1,
            100,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Resize { edges, .. })
                if edges == xdg_toplevel::ResizeEdge::Right as u32
        ));
    }

    #[test]
    fn decoration_left_border_press_starts_resize_with_left_edge() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 12;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(201),
            XdgSurfaceId::from(211),
        );
        let toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(211),
            XdgToplevelId::from(221),
        );
        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_decoration_mode(ToplevelDecorationMode::ServerSide);
        }
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(951usize), 40, 50, 120, 80);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        state.seats.seat0.pointer_pos = (35.0, 90.0);
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Resize { edges, .. })
                if edges == xdg_toplevel::ResizeEdge::Left as u32
        ));
        assert!(state
            .seats
            .seat0
            .intercepted_pointer_buttons
            .contains(&0x110));
    }

    #[test]
    fn csd_window_geometry_extends_window_pointer_target_bounds() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(230),
            XdgSurfaceId::from(240),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(240),
            XdgToplevelId::from(250),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(952usize), 40, 50, 120, 80);
        }
        let (child_resolved_insert, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(231), client.client_id(), 6),
        );
        let child_object_id = child_resolved_insert.object_id();
        let child_resolved = root(&state, child_object_id);
        {
            let root_surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            root_surface.add_pending_child(child_resolved);
            assert!(root_surface.restack_child_relative(child_resolved, None, true));
        }
        let child_subsurface = insert_wl_subsurface(
            &mut state,
            ClientId::from_raw(1),
            WlSubsurfaceId::from(232),
            child_object_id,
            wl_surface_object_id,
        );
        let parent_resolved = root(&state, wl_surface_object_id);
        {
            let child_surface = state
                .objects
                .get_mut(child_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            child_surface.assign_subsurface(child_subsurface, parent_resolved);
            child_surface.set_subsurface_position(-6, -12);
            child_surface.test_map(ObjectId::from(954usize), 0, 0, 126, 92);
        }
        assert!(parent_resolved.apply_pending_tree_state(&mut state));
        {
            let xdg_surface = state
                .objects
                .get_mut(xdg_surface_object_id)
                .downcast_mut::<XdgSurface>()
                .unwrap();
            xdg_surface.test_set_current_window_geometry(Some(RectI {
                x: -6,
                y: -12,
                width: 126,
                height: 92,
            }));
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        let target = scene_pick_at(&state, (36.0, 44.0))
            .window_target
            .expect("target on CSD chrome");
        assert_eq!(target.root_surface.object_id(), wl_surface_object_id);
        assert_eq!(target.geometry.target_rect, RectI::new(34, 38, 126, 92).unwrap());
        assert_eq!(target.geometry.binding_rect, RectI::new(40, 50, 120, 80).unwrap());

        let hit = window_hit_at(&state, (36.0, 44.0)).expect("shadow-area hit");
        assert_eq!(hit.binding_resize_edges, 0);
    }

    #[test]
    fn positive_origin_csd_titlebar_still_builds_window_target() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(8);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(330),
            XdgSurfaceId::from(340),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(340),
            XdgToplevelId::from(350),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(962usize), 40, 50, 800, 600);
        }
        {
            let xdg_surface = state
                .objects
                .get_mut(xdg_surface_object_id)
                .downcast_mut::<XdgSurface>()
                .unwrap();
            xdg_surface.test_set_current_window_geometry(Some(RectI {
                x: 0,
                y: 32,
                width: 800,
                height: 568,
            }));
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        let target = scene_pick_at(&state, (100.0, 60.0))
            .window_target
            .expect("target on positive-origin CSD titlebar");
        assert_eq!(target.root_surface.object_id(), wl_surface_object_id);
        assert_eq!(target.geometry.target_rect, RectI::new(40, 50, 800, 600).unwrap());
    }

    #[test]
    fn scene_pick_keeps_focus_and_window_target_on_the_same_topmost_root_surface() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 12;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (lower_surface_object_id, lower_xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(268),
            XdgSurfaceId::from(278),
        );
        let lower_toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            lower_xdg_surface_object_id,
            XdgSurfaceId::from(278),
            XdgToplevelId::from(288),
        );
        let (upper_surface_object_id, upper_xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(269),
            XdgSurfaceId::from(279),
        );
        let upper_toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            upper_xdg_surface_object_id,
            XdgSurfaceId::from(279),
            XdgToplevelId::from(289),
        );
        for toplevel_object_id in [lower_toplevel_object_id, upper_toplevel_object_id] {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_decoration_mode(ToplevelDecorationMode::ServerSide);
        }
        {
            let lower_surface = state
                .objects
                .get_mut(lower_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            lower_surface.test_map(ObjectId::from(959usize), 40, 50, 120, 80);
        }
        ensure_test_root_geometry(&mut state, lower_surface_object_id);
        {
            let upper_surface = state
                .objects
                .get_mut(upper_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            upper_surface.test_map(ObjectId::from(960usize), 60, 60, 120, 80);
        }
        ensure_test_root_geometry(&mut state, upper_surface_object_id);

        let pick = scene_pick_at(&state, (90.0, 55.0));

        assert!(pick.surface_focus.is_none());
        assert_eq!(
            pick.window_target
                .expect("top decoration hit should still target the top window")
                .root_surface
                .object_id(),
            upper_surface_object_id
        );
    }

    #[test]
    fn unmapped_window_geometry_does_not_create_a_window_target() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(270),
            XdgSurfaceId::from(280),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(280),
            XdgToplevelId::from(290),
        );
        {
            let xdg_surface = state
                .objects
                .get_mut(xdg_surface_object_id)
                .downcast_mut::<XdgSurface>()
                .unwrap();
            xdg_surface.test_set_current_window_geometry(Some(RectI {
                x: 0,
                y: 0,
                width: 120,
                height: 80,
            }));
        }
        let root_surface =
            Resolved::new(client.client_id(), WlSurfaceId::from(270), wl_surface_object_id);
        state.mark_root_geometry_dirty(root_surface);
        let _ = state.committed_root_geometry(root_surface);

        let pick = scene_pick_at(&state, (10.0, 10.0));

        assert!(pick.surface_focus.is_none());
        assert!(pick.window_target.is_none());
    }

    #[test]
    fn window_pointer_hit_classifies_content_hits() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(245),
            XdgSurfaceId::from(255),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(255),
            XdgToplevelId::from(265),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(955usize), 40, 50, 120, 80);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        let hit = window_hit_at(&state, (80.0, 90.0)).expect("content hit");
        assert_eq!(hit.target.root_surface.object_id(), wl_surface_object_id);
        assert!(hit.zone.is_none());
    }

    #[test]
    fn window_hit_caches_binding_resize_edges_for_content_hits() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(246),
            XdgSurfaceId::from(256),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(256),
            XdgToplevelId::from(266),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(957usize), 10, 20, 90, 60);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        let hit = window_hit_at(&state, (85.0, 50.0)).expect("content hit");
        assert!(hit.zone.is_none());
        assert_eq!(hit.binding_resize_edges, xdg_toplevel::ResizeEdge::Right as u32);
    }

    #[test]
    fn window_pointer_hit_classifies_decoration_border_resize_hits() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 12;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(266),
            XdgSurfaceId::from(276),
        );
        let toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(276),
            XdgToplevelId::from(286),
        );
        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_decoration_mode(ToplevelDecorationMode::ServerSide);
        }
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(956usize), 40, 50, 120, 80);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        let top_border_hit = window_hit_at(&state, (80.0, 44.0)).expect("top border hit");
        assert_eq!(
            top_border_hit.zone,
            Some(CompositorZone::WindowResize {
                target: top_border_hit.target,
                edges: xdg_toplevel::ResizeEdge::Top as u32,
            })
        );

        let resize_hit = window_hit_at(&state, (35.0, 90.0)).expect("resize hit");
        assert_eq!(
            resize_hit.zone,
            Some(CompositorZone::WindowResize {
                target: resize_hit.target,
                edges: xdg_toplevel::ResizeEdge::Left as u32,
            })
        );
    }

    #[test]
    fn client_side_border_and_rounded_corner_resize() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 12;
        state.config.decorations.rounding = 18;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(268),
            XdgSurfaceId::from(278),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(278),
            XdgToplevelId::from(288),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(959usize), 40, 50, 120, 200);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        let border_hit = window_hit_at(&state, (34.0, 90.0)).expect("client-side border hit");
        assert_eq!(
            border_hit.zone,
            Some(CompositorZone::WindowResize {
                target: border_hit.target,
                edges: xdg_toplevel::ResizeEdge::Left as u32,
            })
        );

        let corner_hit = window_hit_at(&state, (34.0, 44.0)).expect("outer-corner hit");
        assert_eq!(
            corner_hit.zone,
            Some(CompositorZone::WindowResize {
                target: corner_hit.target,
                edges: xdg_toplevel::ResizeEdge::TopLeft as u32,
            })
        );

        state.seats.seat0.pointer_pos = (34.0, 90.0);
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );
        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Resize { edges, .. })
                if edges == xdg_toplevel::ResizeEdge::Left as u32
        ));
    }

    #[test]
    fn rounded_decoration_corner_resizes() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 12;
        state.config.decorations.rounding = 18;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(267),
            XdgSurfaceId::from(277),
        );
        let toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(277),
            XdgToplevelId::from(287),
        );
        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_decoration_mode(ToplevelDecorationMode::ServerSide);
        }
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(958usize), 40, 50, 120, 80);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        let corner_hit = window_hit_at(&state, (34.0, 38.0)).expect("corner hit");
        assert_eq!(
            corner_hit.zone,
            Some(CompositorZone::WindowResize {
                target: corner_hit.target,
                edges: xdg_toplevel::ResizeEdge::TopLeft as u32,
            })
        );

        let curved = window_hit_at(&state, (41.0, 51.0)).expect("curved content corner");
        assert_eq!(
            curved.zone,
            Some(CompositorZone::WindowResize {
                target: curved.target,
                edges: xdg_toplevel::ResizeEdge::TopLeft as u32,
            })
        );
        assert!(scene_pick_at(&state, (41.0, 51.0)).surface_focus.is_none());
    }

    #[test]
    fn floating_corner_zone_uses_rounding_and_border() {
        let mut state = state_for_tests();
        state.config.decorations.rounding = 20;
        state.config.decorations.border.size = 10;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(261),
            XdgSurfaceId::from(271),
        );
        let toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(271),
            XdgToplevelId::from(281),
        );
        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_decoration_mode(ToplevelDecorationMode::ServerSide);
        }
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(961usize), 40, 50, 200, 160);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        let layout = state
            .root_surface_decoration_layout(root(&state, wl_surface_object_id))
            .unwrap();
        let corner = (f64::from(layout.frame_rect.x) + 1.0, f64::from(layout.frame_rect.y) + 1.0);
        let hit = window_hit_at(&state, corner).expect("corner");
        assert!(matches!(
            hit.zone,
            Some(CompositorZone::WindowResize { edges, .. })
                if edges == xdg_toplevel::ResizeEdge::TopLeft as u32
        ));

        let interior = (
            f64::from(layout.client_window_rect.x) + 80.0,
            f64::from(layout.client_window_rect.y) + 60.0,
        );
        assert!(window_hit_at(&state, interior).unwrap().zone.is_none());

        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_maximized(true);
        }
        assert!(window_hit_at(&state, corner).unwrap().zone.is_none());
    }

    #[test]
    fn hover_cursor_matches_the_press_zone() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 12;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(262),
            XdgSurfaceId::from(272),
        );
        let toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(272),
            XdgToplevelId::from(282),
        );
        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_decoration_mode(ToplevelDecorationMode::ServerSide);
        }
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(963usize), 40, 50, 120, 80);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);
        let frame = state
            .root_surface_decoration_layout(root(&state, wl_surface_object_id))
            .unwrap()
            .frame_rect;

        let mut y = f64::from(frame.y) + 0.5;
        while y < f64::from(frame.y2()) {
            let mut x = f64::from(frame.x) + 0.5;
            while x < f64::from(frame.x2()) {
                state.seats.seat0.pointer_pos = (x, y);
                let hover =
                    super::decoration_hover_cursor_icon_names(&state, crate::seats::SeatId::SEAT0);
                let zone = window_hit_at(&state, (x, y)).and_then(|hit| hit.zone);
                let started = super::begin_decoration_pointer_action(
                    &mut state,
                    &mut dispatcher,
                    crate::seats::SeatId::SEAT0,
                );
                match zone {
                    None => {
                        assert!(hover.is_none());
                        assert!(!started);
                    }
                    Some(CompositorZone::WindowResize { edges, .. }) => {
                        assert_eq!(hover, Some(crate::input::resize_cursor_icon_names(edges)));
                        assert!(started);
                        assert!(matches!(
                            state.seats.seat0.pointer_interactive_grab,
                            Some(super::PointerInteractiveGrab::Resize { edges: grab_edges, .. })
                                if grab_edges == edges
                        ));
                        crate::input::abort_pointer_interactive_grab(
                            &mut state,
                            &mut dispatcher,
                            crate::seats::SeatId::SEAT0,
                            0,
                        );
                    }
                    Some(CompositorZone::SplitResize { .. }) => {
                        panic!("floating window produced a split zone")
                    }
                }
                x += 24.0;
            }
            y += 24.0;
        }
    }

    #[test]
    fn tiled_outer_border_is_not_a_zone_and_a_shared_border_is() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 8;
        state.config.general.inner_gap = 0;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let left = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(263),
            XdgSurfaceId::from(273),
            XdgToplevelId::from(283),
            964,
            0,
            0,
            200,
            200,
        );
        let _right = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(264),
            XdgSurfaceId::from(274),
            XdgToplevelId::from(284),
            965,
            0,
            0,
            200,
            200,
        );
        let layout = state
            .root_surface_decoration_layout(root(&state, left))
            .unwrap();
        let mid_y = f64::from(layout.frame_rect.y) + f64::from(layout.frame_rect.height) / 2.0;
        let outer = (f64::from(layout.frame_rect.x) + 1.0, mid_y);
        let outer_hit = window_hit_at(&state, outer).expect("outer border");
        assert!(outer_hit.zone.is_none());
        state.seats.seat0.pointer_pos = outer;
        assert!(!super::begin_decoration_pointer_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0
        ));

        let content = (
            f64::from(layout.client_window_rect.x) + 4.0,
            f64::from(layout.client_window_rect.y) + 4.0,
        );
        let content_pick = scene_pick_at(&state, content);
        assert!(content_pick.zone.is_none());
        assert!(content_pick.surface_focus.is_some());

        let shared = (f64::from(layout.frame_rect.x2()) - 1.0, mid_y);
        assert!(matches!(
            window_hit_at(&state, shared).and_then(|hit| hit.zone),
            Some(CompositorZone::SplitResize { .. })
        ));
    }

    #[test]
    fn floating_extent_over_a_tiled_window_is_a_resize_zone() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 10;
        state.config.decorations.resize_grab_extent = 10;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let _left = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(301),
            XdgSurfaceId::from(311),
            XdgToplevelId::from(321),
            1001,
            0,
            0,
            200,
            200,
        );
        let _right = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(302),
            XdgSurfaceId::from(312),
            XdgToplevelId::from(322),
            1002,
            0,
            0,
            200,
            200,
        );
        let floating = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(303),
            XdgSurfaceId::from(313),
            XdgToplevelId::from(323),
            1003,
            0,
            0,
            200,
            200,
        );
        let floating_root = root(&state, floating);
        let floating_window = state.window_for_root(floating_root).unwrap();
        assert!(state.set_window_floating(floating_window, true));
        state
            .objects
            .get_mut(floating)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_root_position(400, 200);
        ensure_test_root_geometry(&mut state, floating);
        let frame = state
            .committed_root_geometry(floating_root)
            .unwrap()
            .frame_rect_global();
        let outside =
            (f64::from(frame.x) - 5.0, f64::from(frame.y) + f64::from(frame.height) / 2.0);
        let pick = scene_pick_at(&state, outside);
        assert!(pick.surface_focus.is_none());
        assert!(matches!(
            pick.zone,
            Some(CompositorZone::WindowResize { target, edges })
                if target.root_surface == floating_root
                    && edges == xdg_toplevel::ResizeEdge::Left as u32
        ));
    }

    #[test]
    fn popup_inside_a_floating_extent_keeps_focus_and_has_no_zone() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 10;
        state.config.decorations.resize_grab_extent = 10;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let _tiled = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(304),
            XdgSurfaceId::from(314),
            XdgToplevelId::from(324),
            1004,
            0,
            0,
            200,
            200,
        );
        let floating = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(305),
            XdgSurfaceId::from(315),
            XdgToplevelId::from(325),
            1005,
            0,
            0,
            200,
            200,
        );
        let floating_root = root(&state, floating);
        assert!(state.set_window_floating(state.window_for_root(floating_root).unwrap(), true));
        state
            .objects
            .get_mut(floating)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_root_position(400, 200);
        ensure_test_root_geometry(&mut state, floating);
        let frame = state
            .committed_root_geometry(floating_root)
            .unwrap()
            .frame_rect_global();
        let parent_origin = state
            .objects
            .get(floating)
            .downcast_ref::<WlSurface>()
            .unwrap()
            .root_position();
        let popup_origin = (frame.x - 8, frame.y + frame.height / 2);
        let (popup_wl, popup_xdg) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(306),
            XdgSurfaceId::from(316),
        );
        state
            .objects
            .get_mut(popup_wl)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(1006usize), 0, 0, 6, 6);
        let parent_xdg = floating_root
            .try_ref(&state)
            .unwrap()
            .xdg_surface()
            .unwrap();
        let popup_xdg_resolved =
            Resolved::new(client.client_id(), XdgSurfaceId::from(316), popup_xdg);
        let popup_object_id = state.insert_object(XdgPopup::new(
            XdgPopupId::from(326),
            popup_xdg_resolved,
            Some(parent_xdg),
            PositionerState::default(),
            7,
        ));
        let popup = Resolved::new(client.client_id(), XdgPopupId::from(326), popup_object_id);
        state
            .objects
            .get_mut(popup_object_id)
            .downcast_mut::<XdgPopup>()
            .unwrap()
            .apply_acked_configure(RectI {
                x: popup_origin.0 - parent_origin.0,
                y: popup_origin.1 - parent_origin.1,
                width: 6,
                height: 6,
            });
        state
            .objects
            .get_mut(popup_xdg)
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_current_window_geometry(Some(RectI { x: 0, y: 0, width: 6, height: 6 }));
        state
            .objects
            .get_mut(popup_xdg)
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_popup_role(popup);
        state
            .objects
            .get_mut(parent_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .add_popup_child(popup);

        let pick = scene_pick_at(
            &state,
            (f64::from(popup_origin.0) + 2.0, f64::from(popup_origin.1) + 2.0),
        );
        assert!(pick.zone.is_none());
        assert_eq!(
            pick.surface_focus
                .map(|focus| focus.target.surface.object_id()),
            Some(popup_wl)
        );
    }

    #[test]
    fn gap_between_tiles_resizes_until_a_floating_window_covers_it() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 8;
        state.config.general.inner_gap = 10;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let left = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(307),
            XdgSurfaceId::from(317),
            XdgToplevelId::from(327),
            1007,
            0,
            0,
            200,
            200,
        );
        let right = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(308),
            XdgSurfaceId::from(318),
            XdgToplevelId::from(328),
            1008,
            0,
            0,
            200,
            200,
        );
        let left_frame = state
            .committed_root_geometry(root(&state, left))
            .unwrap()
            .frame_rect_global();
        let right_frame = state
            .committed_root_geometry(root(&state, right))
            .unwrap()
            .frame_rect_global();
        let gap = gap_midpoint(left_frame, right_frame);
        let pick = scene_pick_at(&state, gap);
        assert!(pick.surface_focus.is_none());
        assert!(pick.window_target.is_none());
        assert!(matches!(pick.zone, Some(CompositorZone::SplitResize { .. })));
        state.seats.seat0.pointer_pos = gap;
        assert!(super::decoration_hover_cursor_icon_names(&state, crate::seats::SeatId::SEAT0)
            .is_some());
        drop(client_dispatcher);
        assert!(super::begin_decoration_pointer_action(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0
        ));
        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::ResizeSplit { origin_window: None, .. })
        ));
        crate::input::abort_pointer_interactive_grab(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0,
        );
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let floating = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(309),
            XdgSurfaceId::from(319),
            XdgToplevelId::from(329),
            1009,
            0,
            0,
            200,
            200,
        );
        let floating_root = root(&state, floating);
        assert!(state.set_window_floating(state.window_for_root(floating_root).unwrap(), true));
        let left_frame = state
            .committed_root_geometry(root(&state, left))
            .unwrap()
            .frame_rect_global();
        let right_frame = state
            .committed_root_geometry(root(&state, right))
            .unwrap()
            .frame_rect_global();
        let gap = gap_midpoint(left_frame, right_frame);
        state.set_root_surface_position(
            floating_root,
            (gap.0.round() as i32 - 40, gap.1.round() as i32 - 40),
        );
        ensure_test_root_geometry(&mut state, floating);
        let covered = scene_pick_at(&state, gap);
        assert!(covered.zone.is_none());
        assert_eq!(covered.surface_focus.map(|focus| focus.target.surface), Some(floating_root));
    }

    #[test]
    fn top_layer_over_a_gap_wins() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 8;
        state.config.general.inner_gap = 10;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let left = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(331),
            XdgSurfaceId::from(341),
            XdgToplevelId::from(351),
            1011,
            0,
            0,
            200,
            200,
        );
        let right = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(332),
            XdgSurfaceId::from(342),
            XdgToplevelId::from(352),
            1012,
            0,
            0,
            200,
            200,
        );
        let left_frame = state
            .committed_root_geometry(root(&state, left))
            .unwrap()
            .frame_rect_global();
        let right_frame = state
            .committed_root_geometry(root(&state, right))
            .unwrap()
            .frame_rect_global();
        let gap = gap_midpoint(left_frame, right_frame);
        let output_id = state.outputs.iter().next().unwrap().0;
        let layer_object = insert_surface(&mut state, &mut client, WlSurfaceId::from(333));
        let layer_root = root(&state, layer_object);
        layer_root.ref_mut(&mut state).test_map(
            ObjectId::from(1013usize),
            gap.0.round() as i32 - 20,
            gap.1.round() as i32 - 20,
            40,
            40,
        );
        let mut layer = ZwlrLayerSurfaceV1::new(
            ZwlrLayerSurfaceV1Id::from(334),
            Resolved::new(client.client_id(), ZwlrLayerShellV1Id::from(6), ObjectId::from(6usize)),
            4,
            layer_root,
            Some(output_id),
            LayerShellLayer::Top,
            "bar".to_string(),
        );
        layer.test_set_mapped(true);
        let (layer_resolved, _) = client.insert_object(&mut state, layer);
        state.register_layer_surface_object(layer_resolved);
        layer_root
            .ref_mut(&mut state)
            .set_layer_surface_impl(layer_resolved);

        let pick = scene_pick_at(&state, gap);
        assert!(pick.zone.is_none());
        assert_eq!(pick.surface_focus.map(|focus| focus.target.surface), Some(layer_root));
    }

    #[test]
    fn zero_border_floating_extent_is_outside_the_content() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 0;
        state.config.decorations.resize_grab_extent = 10;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(335),
            XdgSurfaceId::from(345),
        );
        assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(345),
            XdgToplevelId::from(355),
        );
        state
            .objects
            .get_mut(wl_surface_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(1014usize), 40, 50, 200, 160);
        ensure_test_root_geometry(&mut state, wl_surface_object_id);
        let content = state
            .committed_root_geometry(root(&state, wl_surface_object_id))
            .unwrap()
            .content_rect_global();
        let inside_extent =
            (f64::from(content.x) - 5.0, f64::from(content.y) + f64::from(content.height) / 2.0);
        let pick = scene_pick_at(&state, inside_extent);
        assert!(pick.surface_focus.is_none());
        assert!(matches!(
            pick.zone,
            Some(CompositorZone::WindowResize { edges, .. })
                if edges == xdg_toplevel::ResizeEdge::Left as u32
        ));
        let outside_extent =
            (f64::from(content.x) - 11.0, f64::from(content.y) + f64::from(content.height) / 2.0);
        assert!(scene_pick_at(&state, outside_extent).zone.is_none());
    }

    #[test]
    fn decoration_hover_uses_resize_cursors_before_click() {
        let mut state = state_for_tests();
        state.config.decorations.border.size = 12;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(260),
            XdgSurfaceId::from(270),
        );
        let toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(270),
            XdgToplevelId::from(280),
        );
        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_decoration_mode(ToplevelDecorationMode::ServerSide);
        }
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(953usize), 40, 50, 120, 80);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        handle_pointer_motion_absolute(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            35.0,
            90.0,
            100,
        );
        assert_named_cursor_matches_any(
            &state.seats.seat0,
            super::POINTER_RESIZE_W_CURSOR_ICON_NAMES,
        );

        handle_pointer_motion_absolute(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            80.0,
            40.0,
            110,
        );
        assert_named_cursor_matches_any(
            &state.seats.seat0,
            super::POINTER_RESIZE_N_CURSOR_ICON_NAMES,
        );

        handle_pointer_motion_absolute(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            162.0,
            90.0,
            120,
        );
        assert_named_cursor_matches_any(
            &state.seats.seat0,
            super::POINTER_RESIZE_E_CURSOR_ICON_NAMES,
        );

        handle_pointer_motion_absolute(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            80.0,
            132.0,
            130,
        );
        assert_named_cursor_matches_any(
            &state.seats.seat0,
            super::POINTER_RESIZE_S_CURSOR_ICON_NAMES,
        );

        handle_pointer_motion_absolute(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            80.0,
            44.0,
            140,
        );
        assert_named_cursor_matches_any(
            &state.seats.seat0,
            super::POINTER_RESIZE_N_CURSOR_ICON_NAMES,
        );
        assert!(state.seats.seat0.pointer_focus.is_none());
    }

    #[test]
    fn compositor_mouse_move_binding_uses_window_bounds_without_pointer_focus() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(230),
            XdgSurfaceId::from(240),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(240),
            XdgToplevelId::from(250),
        );

        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(902usize), 15, 25, 100, 80);
            surface.test_set_input_region(crate::region::RegionValue::empty());
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        state.config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:left" { move-window; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard.update_key(125, true);
        state.seats.seat0.pointer_pos = (60.0, 55.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert!(state.seats.seat0.pointer_focus.is_none());
        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Move { .. })
        ));
    }

    #[test]
    fn compositor_mouse_move_binding_accept_maximized_windows() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(260),
            XdgSurfaceId::from(270),
        );
        let toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(270),
            XdgToplevelId::from(280),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(903usize), 20, 30, 120, 90);
        }
        set_toplevel_window_state(&mut state, toplevel_object_id, true, false);
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        state.config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:left" { move-window; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard.update_key(125, true);
        state.seats.seat0.pointer_pos = (80.0, 70.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Move { .. })
        ));
    }

    #[test]
    fn compositor_mouse_move_binding_accepts_tiled_maximized_hint() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(262),
            XdgSurfaceId::from(272),
        );
        let toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(272),
            XdgToplevelId::from(282),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(905usize), 15, 25, 100, 80);
            surface.test_set_input_region(crate::region::RegionValue::empty());
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);
        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.apply_acked_configure(
                100,
                80,
                vec![
                    crate::protocol_generated::xdg_toplevel::State::Maximized as u32,
                    crate::protocol_generated::xdg_toplevel::State::TiledLeft as u32,
                    crate::protocol_generated::xdg_toplevel::State::TiledRight as u32,
                    crate::protocol_generated::xdg_toplevel::State::TiledTop as u32,
                    crate::protocol_generated::xdg_toplevel::State::TiledBottom as u32,
                ],
                ToplevelDecorationMode::ServerSide,
            );
            assert!(!toplevel.is_maximized());
        }

        state.config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:left" { move-window; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard.update_key(125, true);
        state.seats.seat0.pointer_pos = (60.0, 55.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Move { .. })
        ));
    }

    #[test]
    fn compositor_mouse_move_binding_uses_restored_floating_origin_after_tiled_promotion() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            1280,
            720,
        ));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(261),
            XdgSurfaceId::from(271),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(271),
            XdgToplevelId::from(281),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(904usize), 20, 30, 120, 90);
        }
        if state.root_surface_workspace(root(&state, wl_surface_object_id)) != Some(workspace_id) {
            assert!(state.assign_root_surface_to_workspace(
                root(&state, wl_surface_object_id),
                workspace_id
            ));
        }

        assert!(state.set_root_surface_floating(root(&state, wl_surface_object_id), true));
        state.set_root_surface_position(root(&state, wl_surface_object_id), (250, 180));
        state.mark_root_geometry_dirty(root(&state, wl_surface_object_id));
        let _ = state.committed_root_geometry(root(&state, wl_surface_object_id));
        assert!(state.set_root_surface_floating(root(&state, wl_surface_object_id), false));

        state.config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:left" { move-window; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.config.decorations.border.size = 0;
        state.seats.seat0.keyboard.update_key(125, true);
        state.seats.seat0.pointer_pos = (70.0, 80.0);

        let tile = state
            .committed_root_geometry(root(&state, wl_surface_object_id))
            .unwrap()
            .layout_rect_global;
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        let (preview_width, preview_height) = scaled_preview_size(&state, tile);
        let expected_origin = preview_origin((70.0, 80.0), (preview_width, preview_height));
        let surface = state
            .objects
            .try_ref_object::<WlSurface>(wl_surface_object_id)
            .unwrap();
        assert_eq!(surface.root_position(), expected_origin);
        assert_eq!(
            window_goal(&state, wl_surface_object_id),
            RectI {
                x: expected_origin.0,
                y: expected_origin.1,
                width: preview_width,
                height: preview_height,
            }
        );
        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::MoveTiled(session)) if session.picked_up
        ));
        assert!(state.is_floating_root_surface(root(&state, wl_surface_object_id)));
        assert!(!state.is_tiled_root_surface(root(&state, wl_surface_object_id)));
        let remembered = state
            .managed_root_surface_state(root(&state, wl_surface_object_id))
            .unwrap()
            .remembered_floating_state;
        assert_eq!(
            remembered.map(|state| (state.root_pos, state.configure_size)),
            Some(((250, 180), (120, 90)))
        );
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| matches!(action, ClientAction::InteractiveResizeConfigure { .. })
        ));
    }

    fn enable_move_window_binding(state: &mut State) {
        state.config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:left" { move-window; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        // Reloading the config restores the runtime 1px border. These drag tests
        // are about the move binding, so keep the zero-frame baseline.
        state.config.decorations.border.size = 0;
        state.seats.seat0.keyboard.update_key(125, true);
    }

    fn map_toplevel_on_active_output(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut crate::clients::ClientDispatcher<'_>,
        wl_surface_id: WlSurfaceId,
        xdg_surface_id: XdgSurfaceId,
        toplevel_id: XdgToplevelId,
        buffer_id: usize,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> ObjectId {
        let existing_output = state.outputs.iter().next().map(|(output_id, _)| output_id);
        let output_id = existing_output.unwrap_or_else(|| {
            state.insert_output(test_output_with_crtc_name(
                BackendOutputRef::new(DrmId::from(1usize)),
                1,
                0,
                0,
                1280,
                720,
            ))
        });
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let (wl_surface_object_id, xdg_surface_object_id) =
            insert_xdg_surface(state, client, dispatcher, wl_surface_id, xdg_surface_id);
        assign_toplevel_role(
            state,
            client,
            dispatcher,
            xdg_surface_object_id,
            xdg_surface_id,
            toplevel_id,
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(buffer_id), x, y, width, height);
        }
        if state.root_surface_workspace(root(state, wl_surface_object_id)) != Some(workspace_id) {
            assert!(state
                .assign_root_surface_to_workspace(root(state, wl_surface_object_id), workspace_id));
        }
        state.relayout_dirty_workspaces();
        ensure_test_root_geometry(state, wl_surface_object_id);
        wl_surface_object_id
    }

    fn output_bounds_for_surface(state: &State, surface: Resolved<WlSurfaceId>) -> RectI {
        let workspace_id = state.root_surface_workspace(surface).unwrap();
        let output_id = state.workspace_output_id(workspace_id).unwrap();
        state.output_bounds(output_id).unwrap()
    }

    fn scaled_preview_size(state: &State, tile: RectI) -> (i32, i32) {
        let scale = f64::from(state.config.tiling.drag.preview_scale.get());
        (
            ((tile.width.max(0) as f64) * scale).floor().max(1.0) as i32,
            ((tile.height.max(0) as f64) * scale).floor().max(1.0) as i32,
        )
    }

    fn preview_origin(pointer: (f64, f64), size: (i32, i32)) -> (i32, i32) {
        (
            (pointer.0 - size.0 as f64 / 2.0).round() as i32,
            (pointer.1 - size.1 as f64 / 2.0).round() as i32,
        )
    }

    fn gap_midpoint(first: RectI, second: RectI) -> (f64, f64) {
        if first.x2() <= second.x {
            (
                f64::from(first.x2() + second.x) / 2.0,
                f64::from(first.y) + f64::from(first.height) / 2.0,
            )
        } else if second.x2() <= first.x {
            (
                f64::from(second.x2() + first.x) / 2.0,
                f64::from(second.y) + f64::from(second.height) / 2.0,
            )
        } else if first.y2() <= second.y {
            (
                f64::from(first.x) + f64::from(first.width) / 2.0,
                f64::from(first.y2() + second.y) / 2.0,
            )
        } else {
            (
                f64::from(second.x) + f64::from(second.width) / 2.0,
                f64::from(second.y2() + first.y) / 2.0,
            )
        }
    }

    fn layout_rect(state: &State, object_id: ObjectId) -> RectI {
        state
            .committed_root_geometry(root(state, object_id))
            .unwrap()
            .layout_rect_global
    }

    fn move_pointer_to(state: &mut State, dispatcher: &mut Dispatcher, x: f64, y: f64, time: u32) {
        let current = state.seats.seat0.pointer_pos;
        handle_pointer_motion(
            state,
            dispatcher,
            crate::seats::SeatId::SEAT0,
            x - current.0,
            y - current.1,
            x - current.0,
            y - current.1,
            time,
            u64::from(time) * 1000,
        );
    }

    fn tiled_split(
        state: &State,
        surface: Resolved<WlSurfaceId>,
    ) -> (crate::tiling::SplitAxis, Vec<(Resolved<WlSurfaceId>, f64)>) {
        let window = state.window_for_root(surface).unwrap();
        let workspace_id = state.root_surface_workspace(surface).unwrap();
        let layout = &state.workspaces.try_get(workspace_id).unwrap().layout;
        let leaf_id = layout.window_leaves[&window];
        let crate::tiling::LayoutNode::Leaf(leaf) = &layout.nodes[&leaf_id] else {
            panic!("tiled drag surface is not a leaf");
        };
        let parent_id = leaf.parent.expect("dropped window has a split parent");
        let crate::tiling::LayoutNode::Container(container) = &layout.nodes[&parent_id] else {
            panic!("split parent is a container");
        };
        let children = container
            .children
            .iter()
            .map(|child| {
                let crate::tiling::LayoutNode::Leaf(leaf) = &layout.nodes[&child.node_id] else {
                    panic!("drag split child is a leaf");
                };
                (state.window_root_surface(leaf.window).unwrap(), child.weight)
            })
            .collect();
        (container.axis, children)
    }

    fn map_drag_pair(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut crate::clients::ClientDispatcher<'_>,
    ) -> (ObjectId, ObjectId) {
        let stayed = map_toplevel_on_active_output(
            state,
            client,
            dispatcher,
            WlSurfaceId::from(301),
            XdgSurfaceId::from(311),
            XdgToplevelId::from(321),
            931,
            0,
            0,
            100,
            80,
        );
        let dragged = map_toplevel_on_active_output(
            state,
            client,
            dispatcher,
            WlSurfaceId::from(302),
            XdgSurfaceId::from(312),
            XdgToplevelId::from(322),
            932,
            0,
            0,
            100,
            80,
        );
        (stayed, dragged)
    }

    fn set_server_side_decoration(state: &mut State, object_id: ObjectId) {
        let toplevel_object_id = state
            .window_for_root(root(state, object_id))
            .and_then(|window| state.window_role_object(window))
            .unwrap();
        let toplevel = state
            .objects
            .get_mut(toplevel_object_id)
            .downcast_mut::<XdgToplevel>()
            .unwrap();
        toplevel.test_set_decoration_mode(ToplevelDecorationMode::ServerSide);
    }

    fn press_tiled_window(state: &mut State, dispatcher: &mut Dispatcher, object_id: ObjectId) {
        let tile = layout_rect(state, object_id);
        state.seats.seat0.pointer_pos = (tile.x as f64 + 10.0, tile.y as f64 + 10.0);
        handle_pointer_button(state, dispatcher, crate::seats::SeatId::SEAT0, 0x110, 1, 100);
    }

    #[test]
    fn tiled_drag_waits_for_the_pointer_threshold_then_floats_the_preview() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let wl_surface_object_id = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(263),
            XdgSurfaceId::from(273),
            XdgToplevelId::from(283),
            906,
            0,
            0,
            200,
            100,
        );
        enable_move_window_binding(&mut state);
        state.config.tiling.drag.threshold = 30;
        let tile = state
            .committed_root_geometry(root(&state, wl_surface_object_id))
            .unwrap()
            .layout_rect_global;
        state.seats.seat0.pointer_pos = (tile.x as f64 + 30.0, tile.y as f64 + 30.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );
        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::MoveTiled(session)) if !session.picked_up
        ));
        assert!(state.is_tiled_root_surface(root(&state, wl_surface_object_id)));

        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            10.0,
            0.0,
            10.0,
            0.0,
            101,
            101_000,
        );
        assert!(state.is_tiled_root_surface(root(&state, wl_surface_object_id)));

        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            25.0,
            0.0,
            25.0,
            0.0,
            102,
            102_000,
        );
        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::MoveTiled(session)) if session.picked_up
        ));
        assert!(state.is_floating_root_surface(root(&state, wl_surface_object_id)));
        let pointer = state.seats.seat0.pointer_pos;
        let (preview_width, preview_height) = scaled_preview_size(&state, tile);
        let expected_origin = preview_origin(pointer, (preview_width, preview_height));
        let bounds = output_bounds_for_surface(&state, root(&state, wl_surface_object_id));
        let centered = {
            let surface = state
                .objects
                .try_ref_object::<WlSurface>(wl_surface_object_id)
                .unwrap();
            surface.root_position()
        };
        assert_eq!(centered, expected_origin);
        assert_eq!(
            window_goal(&state, wl_surface_object_id),
            RectI {
                x: expected_origin.0,
                y: expected_origin.1,
                width: preview_width,
                height: preview_height,
            }
        );
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| matches!(action, ClientAction::InteractiveResizeConfigure { .. })
        ));
        let center = (
            bounds.x as f64 + bounds.width as f64 / 2.0,
            bounds.y as f64 + bounds.height as f64 / 2.0,
        );
        let current = state.seats.seat0.pointer_pos;
        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            center.0 - current.0,
            center.1 - current.1,
            center.0 - current.0,
            center.1 - current.1,
            103,
            103_000,
        );
        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            8.0,
            -3.0,
            8.0,
            -3.0,
            104,
            104_000,
        );
        let pointer = state.seats.seat0.pointer_pos;
        let moved_origin = preview_origin(pointer, (preview_width, preview_height));
        let surface = state
            .objects
            .try_ref_object::<WlSurface>(wl_surface_object_id)
            .unwrap();
        assert_eq!(surface.root_position(), moved_origin);
        assert_eq!(
            window_goal(&state, wl_surface_object_id),
            RectI {
                x: moved_origin.0,
                y: moved_origin.1,
                width: preview_width,
                height: preview_height,
            }
        );
    }

    #[test]
    fn tiled_drag_release_before_the_threshold_leaves_the_window_tiled() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let wl_surface_object_id = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(264),
            XdgSurfaceId::from(274),
            XdgToplevelId::from(284),
            907,
            0,
            0,
            180,
            120,
        );
        enable_move_window_binding(&mut state);
        state.config.tiling.drag.threshold = 40;
        let tile = state
            .committed_root_geometry(root(&state, wl_surface_object_id))
            .unwrap()
            .layout_rect_global;
        state.seats.seat0.pointer_pos = (tile.x as f64 + 20.0, tile.y as f64 + 20.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );
        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            12.0,
            9.0,
            12.0,
            9.0,
            101,
            101_000,
        );
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            110,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.is_tiled_root_surface(root(&state, wl_surface_object_id)));
    }

    #[test]
    fn tiled_drag_preview_follows_the_pointer_onto_another_output() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let window = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(303),
            XdgSurfaceId::from(313),
            XdgToplevelId::from(323),
            933,
            0,
            0,
            200,
            100,
        );
        enable_move_window_binding(&mut state);
        let bounds = output_bounds_for_surface(&state, root(&state, window));
        let tile = layout_rect(&state, window);
        let preview_size = scaled_preview_size(&state, tile);
        state.insert_output(test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(2usize)),
            2,
            bounds.x + bounds.width,
            bounds.y,
            bounds.width,
            bounds.height,
        ));
        press_tiled_window(&mut state, &mut dispatcher, window);
        move_pointer_to(
            &mut state,
            &mut dispatcher,
            (bounds.x + bounds.width + bounds.width / 2) as f64,
            (bounds.y + bounds.height / 2) as f64,
            120,
        );

        assert!(state.seats.seat0.pointer_pos.0 >= (bounds.x + bounds.width) as f64);
        let pointer = state.seats.seat0.pointer_pos;
        let surface = state.objects.try_ref_object::<WlSurface>(window).unwrap();
        let origin = preview_origin(pointer, preview_size);
        assert_eq!(surface.root_position(), origin);
        assert!(origin.0 + preview_size.0 > bounds.x + bounds.width);
    }

    #[test]
    fn tiled_drag_release_splits_a_wide_tile_by_aspect_and_keeps_remembered_geometry() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        enable_move_window_binding(&mut state);
        press_tiled_window(&mut state, &mut dispatcher, dragged);
        state.config.tiling.drag.split_ratio = crate::config::SplitRatio::sanitize(1.4);
        let stayed_tile = layout_rect(&state, stayed);
        move_pointer_to(
            &mut state,
            &mut dispatcher,
            stayed_tile.x as f64 + stayed_tile.width as f64 - 20.0,
            stayed_tile.y as f64 + stayed_tile.height as f64 / 2.0,
            130,
        );
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            140,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.seats.seat0.tiled_drag_origin.is_none());
        assert!(state.is_tiled_root_surface(root(&state, dragged)));
        assert!(state.is_tiled_root_surface(root(&state, stayed)));
        let remembered = state
            .managed_root_surface_state(root(&state, dragged))
            .unwrap()
            .remembered_floating_state;
        assert!(remembered.is_none());
        let (axis, children) = tiled_split(&state, root(&state, dragged));
        assert_eq!(axis, crate::tiling::SplitAxis::Horizontal);
        assert_eq!(children[0].0, root(&state, stayed));
        assert_eq!(children[1].0, root(&state, dragged));
        assert!((children[0].1 - 1.4).abs() < 1e-5);
        assert!((children[1].1 - 0.6).abs() < 1e-5);
    }

    #[test]
    fn tiled_drag_precise_drop_uses_the_pointer_quadrant() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        enable_move_window_binding(&mut state);
        press_tiled_window(&mut state, &mut dispatcher, dragged);
        state.config.tiling.drag.precise_mouse_move = true;
        let stayed_tile = layout_rect(&state, stayed);
        move_pointer_to(
            &mut state,
            &mut dispatcher,
            stayed_tile.x as f64 + stayed_tile.width as f64 / 2.0,
            stayed_tile.y as f64 + 5.0,
            150,
        );
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            160,
        );

        let (axis, children) = tiled_split(&state, root(&state, dragged));
        assert_eq!(axis, crate::tiling::SplitAxis::Vertical);
        assert_eq!(children[0].0, root(&state, dragged));
        assert_eq!(children[1].0, root(&state, stayed));
    }

    #[test]
    fn tiled_drag_release_over_empty_space_splits_the_nearest_tile() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        enable_move_window_binding(&mut state);
        state.config.general.outer_gap = 80;
        let workspace_id = state.root_surface_workspace(root(&state, stayed)).unwrap();
        crate::tiling::mark_workspace_dirty(&mut state, workspace_id);
        state.relayout_dirty_workspaces();
        ensure_test_root_geometry(&mut state, stayed);
        ensure_test_root_geometry(&mut state, dragged);
        press_tiled_window(&mut state, &mut dispatcher, dragged);
        move_pointer_to(&mut state, &mut dispatcher, 1.0, 1.0, 170);
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            180,
        );

        assert!(state.is_tiled_root_surface(root(&state, dragged)));
        let (axis, children) = tiled_split(&state, root(&state, dragged));
        assert_eq!(axis, crate::tiling::SplitAxis::Horizontal);
        assert_eq!(children[0].0, root(&state, dragged));
        assert_eq!(children[1].0, root(&state, stayed));
    }

    #[test]
    fn tiled_drag_cancel_restores_the_previous_split() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        enable_move_window_binding(&mut state);
        let before = layout_rect(&state, stayed).width;
        press_tiled_window(&mut state, &mut dispatcher, dragged);
        assert!(layout_rect(&state, stayed).width > before);
        super::abort_pointer_interactive_grab(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            190,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.seats.seat0.tiled_drag_origin.is_none());
        assert_eq!(layout_rect(&state, stayed).width, before);
        assert!(state.is_tiled_root_surface(root(&state, dragged)));
    }

    #[test]
    fn tiled_drag_session_lock_restores_the_previous_split() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        enable_move_window_binding(&mut state);
        let before = layout_rect(&state, stayed).width;
        press_tiled_window(&mut state, &mut dispatcher, dragged);
        super::gate_for_session_lock(&mut state, &mut dispatcher);

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert_eq!(layout_rect(&state, stayed).width, before);
        assert!(state.is_tiled_root_surface(root(&state, dragged)));
    }

    #[test]
    fn tiled_drag_session_pause_restores_the_previous_split() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        enable_move_window_binding(&mut state);
        let before = layout_rect(&state, stayed).width;
        press_tiled_window(&mut state, &mut dispatcher, dragged);
        super::quiesce_for_session_pause(&mut state, &mut dispatcher);

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert_eq!(layout_rect(&state, stayed).width, before);
        assert!(state.is_tiled_root_surface(root(&state, dragged)));
    }

    fn arm_settled_window_geometry(state: &mut State) {
        state.config.animations.set_open_duration_msec(0);
        state.advance_visual_animations(std::time::Instant::now());
    }

    fn enable_window_move_animation(state: &mut State) {
        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::Windows, 200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::Windows);
        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::WindowsMove, 200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WindowsMove);
    }

    fn window_visual(state: &State, object_id: ObjectId) -> RectI {
        state
            .managed_window(root(state, object_id))
            .unwrap()
            .geometry_animation
            .visual_rect()
            .unwrap()
    }

    fn window_goal(state: &State, object_id: ObjectId) -> RectI {
        state
            .managed_window(root(state, object_id))
            .unwrap()
            .geometry_animation
            .goal_rect()
            .unwrap()
    }

    #[test]
    fn tiled_drag_pickup_follows_pointer_smoothly_then_warps_once_settled() {
        use std::time::{Duration, Instant};

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let window = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(401),
            XdgSurfaceId::from(411),
            XdgToplevelId::from(421),
            941,
            0,
            0,
            200,
            100,
        );
        arm_settled_window_geometry(&mut state);
        enable_window_move_animation(&mut state);
        enable_move_window_binding(&mut state);
        let tile = layout_rect(&state, window);
        press_tiled_window(&mut state, &mut dispatcher, window);
        let preview = window_goal(&state, window);
        assert!(preview.width < tile.width);

        let now = Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));
        let midway = window_visual(&state, window);
        assert!(midway.width < tile.width && midway.width > preview.width);

        // Moving the pointer mid-pickup updates the goal without snapping immediately.
        let pointer = state.seats.seat0.pointer_pos;
        move_pointer_to(&mut state, &mut dispatcher, pointer.0 + 80.0, pointer.1, 150);
        state.advance_visual_animations(now + Duration::from_millis(120));
        let following = window_visual(&state, window);
        assert_ne!(following, window_goal(&state, window));
        assert!(following.width > preview.width);

        // Once the pickup animation settles, it reaches the moved target, stays at the
        // preview scale instead of reverting to 100%, and subsequent motion tracks 1:1.
        state.advance_visual_animations(now + Duration::from_secs(2));
        assert_eq!(window_visual(&state, window), window_goal(&state, window));
        assert_eq!(window_visual(&state, window).width, preview.width);

        move_pointer_to(&mut state, &mut dispatcher, pointer.0 + 140.0, pointer.1, 160);
        assert_eq!(window_visual(&state, window), window_goal(&state, window));
    }

    #[test]
    fn tiled_drag_drop_animates_from_the_preview_into_the_tile() {
        use std::time::{Duration, Instant};

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let window = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(402),
            XdgSurfaceId::from(412),
            XdgToplevelId::from(422),
            942,
            0,
            0,
            200,
            100,
        );
        arm_settled_window_geometry(&mut state);
        enable_window_move_animation(&mut state);
        enable_move_window_binding(&mut state);
        let tile = layout_rect(&state, window);
        press_tiled_window(&mut state, &mut dispatcher, window);
        let now = Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));
        let midway = window_visual(&state, window);
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            180,
        );

        assert!(state.is_tiled_root_surface(root(&state, window)));
        assert_eq!(layout_rect(&state, window), tile);
        let dropped = Instant::now();
        state.advance_visual_animations(dropped);
        state.advance_visual_animations(dropped + Duration::from_millis(100));
        let visual = window_visual(&state, window);
        assert!(visual.width > midway.width && visual.width < tile.width);
    }

    #[test]
    fn tiled_drag_cancel_snaps_the_window_and_lets_the_neighbor_animate() {
        use std::time::{Duration, Instant};

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        arm_settled_window_geometry(&mut state);
        enable_window_move_animation(&mut state);
        enable_move_window_binding(&mut state);
        let before = layout_rect(&state, stayed);
        press_tiled_window(&mut state, &mut dispatcher, dragged);
        let now = Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));
        super::abort_pointer_interactive_grab(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            190,
        );
        state.advance_visual_animations(Instant::now());

        assert_eq!(layout_rect(&state, stayed).width, before.width);
        assert_eq!(window_visual(&state, dragged), layout_rect(&state, dragged));
        assert_ne!(window_visual(&state, stayed).width, layout_rect(&state, stayed).width);
    }

    #[test]
    fn tiled_drag_motion_warps_the_preview_onto_the_neighbor_output() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let window = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(403),
            XdgSurfaceId::from(413),
            XdgToplevelId::from(423),
            943,
            0,
            0,
            200,
            100,
        );
        arm_settled_window_geometry(&mut state);
        enable_window_move_animation(&mut state);
        enable_move_window_binding(&mut state);
        let workspace = state.root_surface_workspace(root(&state, window)).unwrap();
        let bounds = output_bounds_for_surface(&state, root(&state, window));
        state.insert_output(test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(2usize)),
            2,
            bounds.x + bounds.width,
            bounds.y,
            bounds.width,
            bounds.height,
        ));
        press_tiled_window(&mut state, &mut dispatcher, window);
        let target_x = (bounds.x + bounds.width + bounds.width / 2) as f64;
        let target_y = (bounds.y + bounds.height / 2) as f64;
        move_pointer_to(&mut state, &mut dispatcher, target_x, target_y, 160);
        let now = std::time::Instant::now();
        // Motion during pickup updates the goal smoothly instead of snapping immediately.
        state.advance_visual_animations(now);
        assert_ne!(window_visual(&state, window), window_goal(&state, window));
        // Once the pickup animation finishes, the preview arrives on the neighbor output
        // and subsequent motion tracks 1:1.
        state.advance_visual_animations(now + std::time::Duration::from_secs(2));
        let visual = window_visual(&state, window);
        assert_eq!(visual, window_goal(&state, window));
        assert!(visual.x + visual.width > bounds.x + bounds.width);
        assert_eq!(state.root_surface_workspace(root(&state, window)), Some(workspace));

        move_pointer_to(&mut state, &mut dispatcher, target_x + 25.0, target_y, 170);
        assert_eq!(window_visual(&state, window), window_goal(&state, window));
    }

    #[test]
    fn tiled_drag_pickup_during_a_drop_warps_to_the_new_preview() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let window = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(404),
            XdgSurfaceId::from(414),
            XdgToplevelId::from(424),
            944,
            0,
            0,
            200,
            100,
        );
        arm_settled_window_geometry(&mut state);
        enable_window_move_animation(&mut state);
        enable_move_window_binding(&mut state);
        let tile = layout_rect(&state, window);
        press_tiled_window(&mut state, &mut dispatcher, window);
        let bounds = output_bounds_for_surface(&state, root(&state, window));
        move_pointer_to(
            &mut state,
            &mut dispatcher,
            bounds.x as f64 + bounds.width as f64 / 2.0,
            bounds.y as f64 + bounds.height as f64 / 2.0,
            150,
        );
        let now = std::time::Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + std::time::Duration::from_millis(100));
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            180,
        );
        let geometry = state.committed_root_geometry(root(&state, window)).unwrap();
        let surface = geometry.surface_bounds_global().unwrap();
        let visual_now = window_visual(&state, window);
        let pointer =
            crate::render::RectMapping { logical: geometry.layout_rect_global, visual: visual_now }
                .map_point((
                    surface.x as f64 + surface.width as f64 / 2.0,
                    surface.y as f64 + surface.height as f64 / 2.0,
                ));
        state.seats.seat0.pointer_pos = pointer;
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            200,
        );
        assert!(
            state.seats.seat0.pointer_interactive_grab.is_some(),
            "second press missed the window"
        );
        move_pointer_to(&mut state, &mut dispatcher, pointer.0 + 90.0, pointer.1, 210);
        state.advance_visual_animations(now + std::time::Duration::from_millis(120));
        state.advance_visual_animations(now + std::time::Duration::from_secs(2));

        let visual = window_visual(&state, window);
        assert_eq!(visual, window_goal(&state, window));
        assert!(visual.width < tile.width);
        assert!(state.is_floating_root_surface(root(&state, window)));
    }

    #[test]
    fn tiled_drag_client_loss_does_not_restore_the_preview_into_the_tree() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        enable_move_window_binding(&mut state);
        press_tiled_window(&mut state, &mut dispatcher, dragged);
        let expanded = layout_rect(&state, stayed).width;
        state.seats.seat0.remove_client(client.client_id());

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.seats.seat0.tiled_drag_origin.is_none());
        assert!(!state.is_tiled_root_surface(root(&state, dragged)));
        assert_eq!(layout_rect(&state, stayed).width, expanded);
    }

    #[test]
    fn tiled_drag_release_of_the_only_window_tiles_it_again() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let window = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(304),
            XdgSurfaceId::from(314),
            XdgToplevelId::from(324),
            934,
            0,
            0,
            160,
            90,
        );
        enable_move_window_binding(&mut state);
        press_tiled_window(&mut state, &mut dispatcher, window);
        assert!(state.is_floating_root_surface(root(&state, window)));
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            200,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.is_tiled_root_surface(root(&state, window)));
        assert!(state
            .managed_root_surface_state(root(&state, window))
            .unwrap()
            .remembered_floating_state
            .is_none());
    }

    #[test]
    fn tiled_drag_press_drops_back_into_the_source_split() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        enable_move_window_binding(&mut state);
        state.config.decorations.border.size = 12;
        set_server_side_decoration(&mut state, dragged);
        let workspace_id = state.root_surface_workspace(root(&state, dragged)).unwrap();
        crate::tiling::mark_workspace_dirty(&mut state, workspace_id);
        state.relayout_dirty_workspaces();
        ensure_test_root_geometry(&mut state, stayed);
        ensure_test_root_geometry(&mut state, dragged);
        let frame = layout_rect(&state, dragged);
        state.seats.seat0.pointer_pos =
            (frame.x as f64 + frame.width as f64 / 2.0, frame.y as f64 + frame.height as f64 / 2.0);
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            210,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::MoveTiled(session)) if session.picked_up
        ));
        let stayed_tile = layout_rect(&state, stayed);
        move_pointer_to(
            &mut state,
            &mut dispatcher,
            stayed_tile.x as f64 + stayed_tile.width as f64 - 20.0,
            stayed_tile.y as f64 + stayed_tile.height as f64 / 2.0,
            220,
        );
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            230,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.is_tiled_root_surface(root(&state, dragged)));
        let (axis, children) = tiled_split(&state, root(&state, dragged));
        assert_eq!(axis, crate::tiling::SplitAxis::Horizontal);
        assert_eq!(children.len(), 2);
        assert_eq!(children[1].0, root(&state, dragged));
    }

    #[test]
    fn tiled_drag_release_wraps_a_nested_destination() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let first = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(305),
            XdgSurfaceId::from(315),
            XdgToplevelId::from(325),
            935,
            0,
            0,
            100,
            80,
        );
        let second = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(306),
            XdgSurfaceId::from(316),
            XdgToplevelId::from(326),
            936,
            0,
            0,
            100,
            80,
        );
        let nested = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(307),
            XdgSurfaceId::from(317),
            XdgToplevelId::from(327),
            937,
            0,
            0,
            100,
            80,
        );
        enable_move_window_binding(&mut state);
        let (before_axis, before_children) = tiled_split(&state, root(&state, nested));
        assert_eq!(before_axis, crate::tiling::SplitAxis::Vertical);
        assert_eq!(before_children.len(), 2);
        press_tiled_window(&mut state, &mut dispatcher, nested);
        let destination = layout_rect(&state, first);
        move_pointer_to(
            &mut state,
            &mut dispatcher,
            destination.x as f64 + destination.width as f64 / 2.0,
            destination.y as f64 + destination.height as f64 - 10.0,
            240,
        );
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            250,
        );

        assert!(state.is_tiled_root_surface(root(&state, first)));
        assert!(state.is_tiled_root_surface(root(&state, second)));
        let (axis, children) = tiled_split(&state, root(&state, nested));
        assert_eq!(axis, crate::tiling::SplitAxis::Vertical);
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].0, root(&state, first));
        assert_eq!(children[1].0, root(&state, nested));
    }

    #[test]
    fn tiled_drag_gaps_still_split_the_tile_under_the_pointer() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        enable_move_window_binding(&mut state);
        state.config.general.outer_gap = 20;
        state.config.general.inner_gap = 12;
        let workspace_id = state.root_surface_workspace(root(&state, stayed)).unwrap();
        crate::tiling::mark_workspace_dirty(&mut state, workspace_id);
        state.relayout_dirty_workspaces();
        ensure_test_root_geometry(&mut state, stayed);
        ensure_test_root_geometry(&mut state, dragged);
        press_tiled_window(&mut state, &mut dispatcher, dragged);
        let stayed_tile = layout_rect(&state, stayed);
        move_pointer_to(
            &mut state,
            &mut dispatcher,
            stayed_tile.x as f64 + stayed_tile.width as f64 - 20.0,
            stayed_tile.y as f64 + stayed_tile.height as f64 / 2.0,
            260,
        );
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            270,
        );

        assert!(state.is_tiled_root_surface(root(&state, dragged)));
        let (axis, children) = tiled_split(&state, root(&state, dragged));
        assert_eq!(axis, crate::tiling::SplitAxis::Horizontal);
        assert_eq!(children.len(), 2);
        assert_eq!(children[1].0, root(&state, dragged));
    }

    #[test]
    fn tiled_drag_release_on_another_output_stays_on_the_source_workspace() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        enable_move_window_binding(&mut state);
        let workspace_id = state.root_surface_workspace(root(&state, dragged)).unwrap();
        let bounds = output_bounds_for_surface(&state, root(&state, dragged));
        state.insert_output(test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(2usize)),
            2,
            bounds.x + bounds.width,
            bounds.y,
            bounds.width,
            bounds.height,
        ));
        press_tiled_window(&mut state, &mut dispatcher, dragged);
        move_pointer_to(
            &mut state,
            &mut dispatcher,
            (bounds.x + bounds.width + bounds.width / 2) as f64,
            (bounds.y + bounds.height / 2) as f64,
            280,
        );
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            290,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert_eq!(state.root_surface_workspace(root(&state, dragged)), Some(workspace_id));
        assert!(state.is_tiled_root_surface(root(&state, dragged)));
        assert!(state.is_tiled_root_surface(root(&state, stayed)));
        let (_, children) = tiled_split(&state, root(&state, dragged));
        assert_eq!(children.len(), 2);
    }

    #[test]
    fn tiled_drag_preview_clamps_to_max_size() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (_stayed, dragged) = map_drag_pair(&mut state, &mut client, &mut client_dispatcher);
        let dragged_toplevel = state
            .window_for_root(root(&state, dragged))
            .and_then(|window| state.window_role_object(window))
            .unwrap();
        {
            let toplevel = state
                .objects
                .get_mut(dragged_toplevel)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_interactive_size_constraints(None, Some((80, 60)));
        }
        enable_move_window_binding(&mut state);
        let tile = layout_rect(&state, dragged);
        let expected_size = scaled_preview_size(&state, tile);
        press_tiled_window(&mut state, &mut dispatcher, dragged);

        assert!(state.is_floating_root_surface(root(&state, dragged)));
        let goal = window_goal(&state, dragged);
        assert_eq!((goal.width, goal.height), expected_size);
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| matches!(action, ClientAction::InteractiveResizeConfigure { .. })
        ));
    }

    #[test]
    fn tiled_drag_pickup_lets_the_other_tile_fill_the_old_slot_and_clamps_to_min_size() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let stayed = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(265),
            XdgSurfaceId::from(275),
            XdgToplevelId::from(285),
            908,
            0,
            0,
            100,
            80,
        );
        let dragged = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(266),
            XdgSurfaceId::from(276),
            XdgToplevelId::from(286),
            909,
            0,
            0,
            100,
            80,
        );
        let dragged_toplevel = state
            .window_for_root(root(&state, dragged))
            .and_then(|window| state.window_role_object(window))
            .unwrap();
        {
            let toplevel = state
                .objects
                .get_mut(dragged_toplevel)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_interactive_size_constraints(Some((900, 1)), None);
        }
        enable_move_window_binding(&mut state);
        let stayed_before = state
            .committed_root_geometry(root(&state, stayed))
            .unwrap()
            .layout_rect_global
            .width;
        let dragged_tile = state
            .committed_root_geometry(root(&state, dragged))
            .unwrap()
            .layout_rect_global;
        let expected_size = scaled_preview_size(&state, dragged_tile);
        state.seats.seat0.pointer_pos =
            (dragged_tile.x as f64 + 10.0, dragged_tile.y as f64 + 10.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );

        assert!(state.is_floating_root_surface(root(&state, dragged)));
        assert!(state.is_tiled_root_surface(root(&state, stayed)));
        let stayed_after = state
            .committed_root_geometry(root(&state, stayed))
            .unwrap()
            .layout_rect_global
            .width;
        assert!(stayed_after > stayed_before);
        let goal = window_goal(&state, dragged);
        assert_eq!((goal.width, goal.height), expected_size);
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| matches!(action, ClientAction::InteractiveResizeConfigure { .. })
        ));
    }

    #[test]
    fn tiled_drag_preview_scale_one_keeps_full_tile_size_without_resize_configure() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let window = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(405),
            XdgSurfaceId::from(415),
            XdgToplevelId::from(425),
            945,
            0,
            0,
            200,
            100,
        );
        enable_move_window_binding(&mut state);
        state.config.tiling.drag.preview_scale = crate::config::PreviewScale::sanitize(1.0);
        let tile = layout_rect(&state, window);
        press_tiled_window(&mut state, &mut dispatcher, window);

        let goal = window_goal(&state, window);
        assert_eq!((goal.width, goal.height), (tile.width, tile.height));
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| matches!(action, ClientAction::InteractiveResizeConfigure { .. })
        ));
    }

    #[test]
    fn an_interactive_move_on_one_seat_ignores_the_other_seats_pointer() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let wl_surface_object_id = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(267),
            XdgSurfaceId::from(277),
            XdgToplevelId::from(287),
            910,
            0,
            0,
            100,
            80,
        );
        assert!(state.set_root_surface_floating(root(&state, wl_surface_object_id), true));
        state.set_root_surface_position(root(&state, wl_surface_object_id), (40, 50));
        state.mark_root_geometry_dirty(root(&state, wl_surface_object_id));
        let _ = state.committed_root_geometry(root(&state, wl_surface_object_id));
        enable_move_window_binding(&mut state);
        let seat1 = state.seats.insert_test_seat("seat1");
        state.seats[seat1].keyboard.update_key(125, true);
        state.seats[seat1].pointer_pos = (50.0, 60.0);
        state.seats.seat0.pointer_pos = (300.0, 300.0);

        handle_pointer_button(&mut state, &mut dispatcher, seat1, 0x110, 1, 100);
        assert!(matches!(
            state.seats[seat1].pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Move { .. })
        ));
        assert!(state.seats.seat0.pointer_interactive_grab.is_none());

        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            12.0,
            -4.0,
            12.0,
            -4.0,
            110,
            110_000,
        );
        {
            let surface = state
                .objects
                .try_ref_object::<WlSurface>(wl_surface_object_id)
                .unwrap();
            assert_eq!(surface.root_position(), (40, 50));
        }

        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            seat1,
            12.0,
            -4.0,
            12.0,
            -4.0,
            111,
            111_000,
        );
        handle_pointer_button(&mut state, &mut dispatcher, seat1, 0x110, 0, 120);

        assert!(state.seats[seat1].pointer_interactive_grab.is_none());
        let surface = state
            .objects
            .try_ref_object::<WlSurface>(wl_surface_object_id)
            .unwrap();
        assert_eq!(surface.root_position(), (52, 46));
    }

    #[test]
    fn a_drag_on_seat1_does_not_end_on_seat0_release() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let seat1 = state.seats.insert_test_seat("seat1");
        let client_id = client.client_id();
        let object_id = insert_surface(&mut state, &mut client, WlSurfaceId::from(170));
        let origin = root(&state, object_id);
        state.seats[seat1].set_active_drag(DragState {
            source: DragSource::None { initiator_client_id: client_id },
            origin_surface: origin,
            icon_surface: None,
            target: None,
            negotiation: Default::default(),
            phase: DragPhase::Dragging,
        });
        state.seats.seat0.pointer_pos = (300.0, 300.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            120,
        );

        assert!(state.seats[seat1].active_drag().is_some());

        handle_pointer_button(&mut state, &mut dispatcher, seat1, 0x110, 0, 120);

        assert!(state.seats[seat1].active_drag().is_none());
    }

    #[test]
    fn floating_move_keeps_its_size_and_follows_the_pointer() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let wl_surface_object_id = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(267),
            XdgSurfaceId::from(277),
            XdgToplevelId::from(287),
            910,
            0,
            0,
            100,
            80,
        );
        assert!(state.set_root_surface_floating(root(&state, wl_surface_object_id), true));
        state.set_root_surface_position(root(&state, wl_surface_object_id), (40, 50));
        state.mark_root_geometry_dirty(root(&state, wl_surface_object_id));
        let _ = state.committed_root_geometry(root(&state, wl_surface_object_id));
        enable_move_window_binding(&mut state);
        state.seats.seat0.pointer_pos = (50.0, 60.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );
        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Move { .. })
        ));
        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            12.0,
            -4.0,
            12.0,
            -4.0,
            110,
            110_000,
        );
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            120,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        let surface = state
            .objects
            .try_ref_object::<WlSurface>(wl_surface_object_id)
            .unwrap();
        assert_eq!(surface.root_position(), (52, 46));
        assert!(state.is_floating_root_surface(root(&state, wl_surface_object_id)));
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| matches!(action, ClientAction::InteractiveResizeConfigure { .. })
        ));
    }

    #[test]
    fn protocol_move_of_a_tiled_window_does_not_float_it() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client.insert_object(&mut state, WlSeat::new(WlSeatId::from(8)));
        let wl_surface_object_id = map_toplevel_on_active_output(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(268),
            XdgSurfaceId::from(278),
            XdgToplevelId::from(288),
            911,
            0,
            0,
            90,
            70,
        );
        let focus =
            focus_for_surface(client.client_id(), WlSurfaceId::from(268), wl_surface_object_id);
        let serial = state.seats.seat0.next_serial();
        state
            .seats
            .seat0
            .record_pointer_button(1, serial, Some(focus));
        let _ = client.dispatch_request_for_tests(
            XdgToplevelId::from(288),
            &mut state,
            toplevel_move_request(XdgToplevelId::from(288), WlSeatId::from(8), serial),
            &mut client_dispatcher,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Move { .. })
        ));
        assert!(state.is_tiled_root_surface(root(&state, wl_surface_object_id)));
        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            15.0,
            8.0,
            15.0,
            8.0,
            130,
            130_000,
        );
        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Move { .. })
        ));
        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            0,
            140,
        );
        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.is_tiled_root_surface(root(&state, wl_surface_object_id)));
        assert!(!state.is_floating_root_surface(root(&state, wl_surface_object_id)));
    }

    #[test]
    fn compositor_mouse_resize_binding_rejects_fullscreen_windows() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(290),
            XdgSurfaceId::from(300),
        );
        let toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(300),
            XdgToplevelId::from(310),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(904usize), 0, 0, 200, 150);
        }
        let workspace_id = state.create_workspace(None, None);
        let group_id = state.workspace_groups.insert(WorkspaceGroup {
            outputs: Default::default(),
            workspaces: vec![workspace_id],
            active_workspace: Some(workspace_id),
            transition: None,
        });
        state.workspaces.try_get_mut(workspace_id).unwrap().group = Some(group_id);
        assert!(state
            .assign_root_surface_to_workspace(root(&state, wl_surface_object_id), workspace_id));
        set_toplevel_window_state(&mut state, toplevel_object_id, false, true);
        assert!(state.set_root_surface_fullscreen(root(&state, wl_surface_object_id), true));

        state.config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:right" { resize-window; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard.update_key(125, true);
        state.seats.seat0.pointer_pos = (150.0, 100.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x111,
            1,
            100,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| {
                matches!(
                    action,
                    ClientAction::SeatEvent { seat: _,
                        event: SeatClientEvent::PointerButton { button, state, .. },
                    } if *button == 0x111 && *state == 1
                )
            }
        ));
    }

    #[test]
    fn compositor_mouse_resize_binding_uses_compositor_fullscreen_state() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (first_surface_object_id, first_xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(320),
            XdgSurfaceId::from(330),
        );
        let first_toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            first_xdg_surface_object_id,
            XdgSurfaceId::from(330),
            XdgToplevelId::from(340),
        );
        let (second_surface_object_id, second_xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(350),
            XdgSurfaceId::from(360),
        );
        let second_toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            second_xdg_surface_object_id,
            XdgSurfaceId::from(360),
            XdgToplevelId::from(370),
        );
        {
            let first_surface = state
                .objects
                .get_mut(first_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            first_surface.test_map(ObjectId::from(905usize), 0, 0, 200, 150);
        }
        {
            let second_surface = state
                .objects
                .get_mut(second_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            second_surface.test_map(ObjectId::from(906usize), 240, 0, 200, 150);
        }
        let workspace_id = state.create_workspace(None, None);
        let group_id = state.workspace_groups.insert(WorkspaceGroup {
            outputs: Default::default(),
            workspaces: vec![workspace_id],
            active_workspace: Some(workspace_id),
            transition: None,
        });
        state.workspaces.try_get_mut(workspace_id).unwrap().group = Some(group_id);
        assert!(state
            .assign_root_surface_to_workspace(root(&state, first_surface_object_id), workspace_id));
        assert!(state.assign_root_surface_to_workspace(
            root(&state, second_surface_object_id),
            workspace_id
        ));
        assert!(state.set_root_surface_floating(root(&state, first_surface_object_id), true));
        set_toplevel_window_state(&mut state, first_toplevel_object_id, false, true);
        set_toplevel_window_state(&mut state, second_toplevel_object_id, false, false);
        assert!(state.set_root_surface_fullscreen(root(&state, first_surface_object_id), true));
        assert!(state.set_root_surface_fullscreen(root(&state, second_surface_object_id), true));
        assert!(state.set_root_surface_fullscreen(root(&state, second_surface_object_id), false));

        state.config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:right" { resize-window; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard.update_key(125, true);
        state.seats.seat0.pointer_pos = (150.0, 100.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x111,
            1,
            100,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Resize { .. })
        ));
    }

    #[test]
    fn compositor_mouse_grab_surface_loss_runs_full_teardown() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(320),
            XdgSurfaceId::from(330),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(330),
            XdgToplevelId::from(340),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(905usize), 30, 40, 120, 90);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        state.config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:left" { move-window; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard.update_key(125, true);
        state.seats.seat0.pointer_pos = (60.0, 70.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );
        assert!(state.seats.seat0.pointer_interactive_grab.is_some());
        assert!(state.remove_object(wl_surface_object_id).is_some());

        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            5.0,
            0.0,
            5.0,
            0.0,
            110,
            110_000,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.seats.seat0.intercepted_pointer_buttons.is_empty());
        assert!(matches!(
            state.seats.seat0.visible_cursor_source(),
            Some(CursorSourceRef::Named { owner_client_id: None, .. })
        ));
        assert!(state.seats.seat0.pointer_focus.is_none());
    }

    #[test]
    fn removing_grab_client_clears_intercepted_buttons_and_recovers_cursor() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(350),
            XdgSurfaceId::from(360),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(360),
            XdgToplevelId::from(370),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(906usize), 10, 10, 100, 80);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);

        state.config = RuntimeConfig::parse_for_test(
            r#"
            mouse-binds {
                "Super+mouse:left" { move-window; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard.update_key(125, true);
        state.seats.seat0.pointer_pos = (50.0, 50.0);

        handle_pointer_button(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x110,
            1,
            100,
        );
        assert!(state.seats.seat0.pointer_interactive_grab.is_some());
        assert!(!state.seats.seat0.intercepted_pointer_buttons.is_empty());

        let removal = state.seats.seat0.remove_client(client.client_id());
        assert!(removal.interactive_grab_cleared);
        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.seats.seat0.intercepted_pointer_buttons.is_empty());

        recover_pointer_after_interactive_grab_loss(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0,
        );

        assert!(matches!(
            state.seats.seat0.visible_cursor_source(),
            Some(CursorSourceRef::Named { owner_client_id: None, .. })
        ));
    }

    #[test]
    fn split_resize_grab_survives_client_removal() {
        let mut state = state_for_tests();
        let (client, _dispatcher) = test_client_and_dispatcher(7);

        state.seats.seat0.pointer_interactive_grab =
            Some(super::PointerInteractiveGrab::ResizeSplit {
                workspace: crate::state::WorkspaceId::from_parts(0, 1),
                drags: crate::tiling::SplitDragPair::default(),
                cursor_edges: xdg_toplevel::ResizeEdge::Right as u32,
                initial_pointer_pos: (10.0, 20.0),
                origin_window: Some(crate::window::WindowId::for_tests(1)),
            });
        state.seats.seat0.intercepted_pointer_buttons.insert(0x111);

        let removal = state.seats.seat0.remove_client(client.client_id());

        assert!(!removal.interactive_grab_cleared);
        assert!(state.seats.seat0.pointer_interactive_grab.is_some());
        assert!(state
            .seats
            .seat0
            .intercepted_pointer_buttons
            .contains(&0x111));
    }

    #[test]
    fn tiled_resize_release_dispatches_workspace_state_changed() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);

        state.seats.seat0.pointer_interactive_grab =
            Some(super::PointerInteractiveGrab::ResizeSplit {
                workspace: crate::state::WorkspaceId::from_parts(0, 1),
                drags: crate::tiling::SplitDragPair::default(),
                cursor_edges: xdg_toplevel::ResizeEdge::Right as u32,
                initial_pointer_pos: (10.0, 20.0),
                origin_window: Some(crate::window::WindowId::for_tests(1)),
            });

        finish_pointer_interactive_grab(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.pending_layout.workspace);
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::ReconcileLayout)
        }));
    }

    #[test]
    fn compositor_binding_swallows_key_press_and_release() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);

        state.config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+Return" { spawn ":"; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard_focus =
            Some(fake_focus(ClientId::from_raw(7), WlSurfaceId::from(10)));

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 1, 10);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 1, 20);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 0, 30);

        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId::from_raw(7),
            |action| {
                matches!(
                    action,
                    ClientAction::SeatEvent { seat: _,
                        event: SeatClientEvent::KeyboardKey { key, .. },
                    } if *key == 28
                )
            }
        ));
    }

    fn queued_switch_vts(dispatcher: &Dispatcher) -> Vec<u32> {
        let mut vts = Vec::new();
        dispatcher.test_for_each_queued_action(|action: &crate::dbus::DbusAction| {
            if let crate::dbus::DbusAction::SwitchVt { vt } = action {
                vts.push(*vt);
            }
        });
        vts
    }

    fn client_saw_key(dispatcher: &Dispatcher, key: u32) -> bool {
        dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId::from_raw(7),
            |action| {
                matches!(
                    action,
                    ClientAction::SeatEvent { seat: _,
                        event: SeatClientEvent::KeyboardKey { key: event_key, .. },
                    } if *event_key == key
                )
            },
        )
    }

    fn press_ctrl_alt(state: &mut State, dispatcher: &mut Dispatcher) {
        handle_keyboard_key(state, dispatcher, crate::seats::SeatId::SEAT0, 29, 1, 10);
        handle_keyboard_key(state, dispatcher, crate::seats::SeatId::SEAT0, 56, 1, 11);
    }

    /// Real surface `surface_id` of `client`, registered as a window root, focused.
    fn focused_window_surface(
        state: &mut State,
        client: &mut Client,
        surface_id: u32,
    ) -> Resolved<WlSurfaceId> {
        let (surface, _) = client.insert_object(
            state,
            WlSurface::new(WlSurfaceId::from(surface_id), client.client_id(), 6),
        );
        insert_window(state, surface);
        state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(surface));
        surface
    }

    /// Focused window surface 10 with inhibitor 11 attached, `user_enabled = enabled`.
    fn inhibited_focus(
        state: &mut State,
        client: &mut Client,
        enabled: bool,
    ) -> (Resolved<WlSurfaceId>, Resolved<ZwpKeyboardShortcutsInhibitorV1Id>) {
        let surface = focused_window_surface(state, client, 10);
        let (inhibitor, _) = client.insert_object(
            state,
            ZwpKeyboardShortcutsInhibitorV1::new(
                ZwpKeyboardShortcutsInhibitorV1Id::from(11),
                surface,
                enabled,
            ),
        );
        surface
            .ref_mut(state)
            .set_shortcuts_inhibitor(crate::seats::SeatId::SEAT0, inhibitor);
        (surface, inhibitor)
    }

    fn quit_binding_state(state: &mut State) {
        state.config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+Return" { quit; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
    }

    #[test]
    fn an_inhibited_surface_receives_a_bound_chord() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        quit_binding_state(&mut state);
        inhibited_focus(&mut state, &mut client, true);

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 1, 10);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 1, 20);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 0, 30);

        assert!(!dispatcher.shutdown_requested());
        assert_eq!(
            dispatcher.test_count_queued_action::<ClientAction>(|action| {
                matches!(
                    action,
                    ClientAction::SeatEvent {
                        seat: _,
                        event: SeatClientEvent::KeyboardKey { key: 28, .. }
                    }
                )
            }),
            2
        );
    }

    #[test]
    fn a_disabled_inhibitor_lets_the_binding_run() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        quit_binding_state(&mut state);
        inhibited_focus(&mut state, &mut client, false);

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 1, 10);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 1, 20);

        assert!(dispatcher.shutdown_requested());
        assert!(!client_saw_key(&dispatcher, 28));
    }

    #[test]
    fn an_inhibitor_on_another_surface_does_not_inhibit() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        quit_binding_state(&mut state);
        inhibited_focus(&mut state, &mut client, true);
        focused_window_surface(&mut state, &mut client, 12);

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 1, 10);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 1, 20);

        assert!(dispatcher.shutdown_requested());
    }

    #[test]
    fn vt_switch_still_works_while_inhibited() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        quit_binding_state(&mut state);
        inhibited_focus(&mut state, &mut client, true);

        press_ctrl_alt(&mut state, &mut dispatcher);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 59, 1, 20);

        assert_eq!(queued_switch_vts(&dispatcher), vec![1]);
        assert!(!client_saw_key(&dispatcher, 59));
    }

    #[test]
    fn a_removed_inhibitor_no_longer_inhibits() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        quit_binding_state(&mut state);
        let (surface, inhibitor) = inhibited_focus(&mut state, &mut client, true);
        surface
            .ref_mut(&mut state)
            .clear_shortcuts_inhibitor(inhibitor);

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 1, 10);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 1, 20);

        assert!(dispatcher.shutdown_requested());
        assert!(!client_saw_key(&dispatcher, 28));
    }

    #[test]
    fn a_surface_without_a_window_does_not_inhibit() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        quit_binding_state(&mut state);
        let (surface, _) = inhibited_focus(&mut state, &mut client, true);
        let window = state.window_for_root(surface).unwrap();
        state.destroy_window(window);

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 1, 10);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 1, 20);

        assert!(dispatcher.shutdown_requested());
    }

    fn toggle_binding_state(state: &mut State) {
        state.config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+Return" { quit; }
                "Super+Shift+Escape" { toggle-shortcuts-inhibit; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
    }

    /// `active` values of every queued `ShortcutsInhibitorState` for client 7, in order.
    fn queued_inhibitor_states(dispatcher: &Dispatcher) -> Vec<bool> {
        let mut states = Vec::new();
        dispatcher.test_matching_actions_for::<ClientAction, ClientId>(
            ClientId::from_raw(7),
            |action| {
                if let ClientAction::ShortcutsInhibitorState { active, .. } = action {
                    states.push(*active);
                }
            },
        );
        states
    }

    fn toggle_chord(state: &mut State, dispatcher: &mut Dispatcher, time: u32) {
        handle_keyboard_key(state, dispatcher, crate::seats::SeatId::SEAT0, 125, 1, time); // Super down
        handle_keyboard_key(state, dispatcher, crate::seats::SeatId::SEAT0, 42, 1, time + 1); // Shift down
        handle_keyboard_key(state, dispatcher, crate::seats::SeatId::SEAT0, 1, 1, time + 2); // Escape down: toggle
        handle_keyboard_key(state, dispatcher, crate::seats::SeatId::SEAT0, 1, 0, time + 3); // Escape up (swallowed)
        handle_keyboard_key(state, dispatcher, crate::seats::SeatId::SEAT0, 42, 0, time + 4); // Shift up
        handle_keyboard_key(state, dispatcher, crate::seats::SeatId::SEAT0, 125, 0, time + 5);
        // Super up
    }

    #[test]
    fn the_toggle_runs_while_inhibited_and_restores_bindings() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        toggle_binding_state(&mut state);
        let (surface, inhibitor) = inhibited_focus(&mut state, &mut client, true);

        toggle_chord(&mut state, &mut dispatcher, 10);

        assert!(!inhibitor.rref(&state).user_enabled());
        assert!(surface
            .rref(&state)
            .shortcuts_inhibit_denied(crate::seats::SeatId::SEAT0));
        assert_eq!(queued_inhibitor_states(&dispatcher), vec![false]);
        assert!(!client_saw_key(&dispatcher, 1));

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 1, 20);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 1, 21);
        assert!(dispatcher.shutdown_requested());
    }

    #[test]
    fn toggling_twice_reactivates() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        toggle_binding_state(&mut state);
        let (surface, inhibitor) = inhibited_focus(&mut state, &mut client, true);

        toggle_chord(&mut state, &mut dispatcher, 10);
        toggle_chord(&mut state, &mut dispatcher, 20);

        assert!(inhibitor.rref(&state).user_enabled());
        assert!(!surface
            .rref(&state)
            .shortcuts_inhibit_denied(crate::seats::SeatId::SEAT0));
        assert_eq!(queued_inhibitor_states(&dispatcher), vec![false, true]);

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 1, 30);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 1, 31);
        assert!(!dispatcher.shutdown_requested());
        assert!(client_saw_key(&dispatcher, 28));
    }

    #[test]
    fn the_toggle_without_an_inhibitor_does_nothing() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        toggle_binding_state(&mut state);
        let surface = focused_window_surface(&mut state, &mut client, 10);

        toggle_chord(&mut state, &mut dispatcher, 10);

        assert!(queued_inhibitor_states(&dispatcher).is_empty());
        assert!(!client_saw_key(&dispatcher, 1));
        assert!(!surface
            .rref(&state)
            .shortcuts_inhibit_denied(crate::seats::SeatId::SEAT0));
    }

    #[test]
    fn a_recreated_inhibitor_stays_denied() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        toggle_binding_state(&mut state);
        let (surface, inhibitor11) = inhibited_focus(&mut state, &mut client, true);
        toggle_chord(&mut state, &mut dispatcher, 10);

        // The client destroys inhibitor 11 and creates 12, as the manager does.
        surface
            .ref_mut(&mut state)
            .clear_shortcuts_inhibitor(inhibitor11);
        let granted = !surface
            .rref(&state)
            .shortcuts_inhibit_denied(crate::seats::SeatId::SEAT0);
        assert!(!granted);
        let (inhibitor12, _) = client.insert_object(
            &mut state,
            ZwpKeyboardShortcutsInhibitorV1::new(
                ZwpKeyboardShortcutsInhibitorV1Id::from(12),
                surface,
                granted,
            ),
        );
        surface
            .ref_mut(&mut state)
            .set_shortcuts_inhibitor(crate::seats::SeatId::SEAT0, inhibitor12);

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 1, 20);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 1, 21);
        assert!(dispatcher.shutdown_requested());
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 0, 22);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 0, 23);

        toggle_chord(&mut state, &mut dispatcher, 30);
        assert!(inhibitor12.rref(&state).user_enabled());
        assert_eq!(queued_inhibitor_states(&dispatcher), vec![false, true]);
    }

    #[test]
    fn a_release_after_toggling_off_reaches_the_client() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        toggle_binding_state(&mut state);
        inhibited_focus(&mut state, &mut client, true);

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 1, 10);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 1, 11);
        assert!(client_saw_key(&dispatcher, 28));
        assert!(!dispatcher.shutdown_requested());

        // Shift and Escape toggle the inhibitor off while Super and Return are held.
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 42, 1, 12);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 1, 1, 13);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 0, 14);

        assert_eq!(
            dispatcher.test_count_queued_action::<ClientAction>(|action| {
                matches!(
                    action,
                    ClientAction::SeatEvent {
                        seat: _,
                        event: SeatClientEvent::KeyboardKey { key: 28, .. }
                    }
                )
            }),
            2
        );
        assert!(!dispatcher.shutdown_requested());
    }

    #[test]
    fn ctrl_alt_f1_switches_vt_and_swallows_the_key() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);
        state.seats.seat0.keyboard_focus =
            Some(fake_focus(ClientId::from_raw(7), WlSurfaceId::from(10)));

        press_ctrl_alt(&mut state, &mut dispatcher);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 59, 1, 20);
        assert_eq!(queued_switch_vts(&dispatcher), vec![1]);
        assert!(!client_saw_key(&dispatcher, 59));

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 59, 0, 30);
        assert_eq!(queued_switch_vts(&dispatcher), vec![1]);
        assert!(!client_saw_key(&dispatcher, 59));
    }

    #[test]
    fn ctrl_alt_f1_switches_vt_while_the_session_is_locked() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);
        state.seats.seat0.keyboard_focus =
            Some(fake_focus(ClientId::from_raw(7), WlSurfaceId::from(10)));
        state
            .session_lock
            .set_phase_for_tests(crate::session_lock::SessionLockPhase::Locked);

        press_ctrl_alt(&mut state, &mut dispatcher);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 59, 1, 20);
        assert_eq!(queued_switch_vts(&dispatcher), vec![1]);
        assert!(!client_saw_key(&dispatcher, 59));
    }

    #[test]
    fn ctrl_alt_f1_does_not_switch_vt_while_the_session_is_paused() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);
        state.seats.seat0.keyboard_focus =
            Some(fake_focus(ClientId::from_raw(7), WlSurfaceId::from(10)));
        state.session_active = false;

        press_ctrl_alt(&mut state, &mut dispatcher);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 59, 1, 20);
        assert!(queued_switch_vts(&dispatcher).is_empty());
        assert!(client_saw_key(&dispatcher, 59));
    }

    #[test]
    fn vt_switch_runs_before_a_binding_on_the_same_chord() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);
        state.config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Ctrl+Alt+XF86Switch_VT_1" { quit; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard_focus =
            Some(fake_focus(ClientId::from_raw(7), WlSurfaceId::from(10)));

        press_ctrl_alt(&mut state, &mut dispatcher);
        assert_eq!(
            state
                .config
                .binding_for_key(&state.seats.seat0.keyboard, 59),
            Some(crate::config::CompositorAction::Quit)
        );
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 59, 1, 20);
        assert_eq!(queued_switch_vts(&dispatcher), vec![1]);
        assert!(!dispatcher.shutdown_requested());
        assert!(!client_saw_key(&dispatcher, 59));
    }

    #[test]
    fn plain_f1_reaches_the_focused_client() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);
        state.seats.seat0.keyboard_focus =
            Some(fake_focus(ClientId::from_raw(7), WlSurfaceId::from(10)));

        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 59, 1, 20);
        assert!(queued_switch_vts(&dispatcher).is_empty());
        assert!(client_saw_key(&dispatcher, 59));
    }

    #[test]
    fn seat_input_handlers_do_not_record_activity() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 30, 1, 10);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 30, 0, 20);
        handle_pointer_button(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 272, 1, 10);
        handle_pointer_button(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 272, 0, 20);
        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            4.0,
            -2.0,
            4.0,
            -2.0,
            10,
            10_000,
        );
        handle_pointer_motion_absolute(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            12.0,
            8.0,
            10,
        );
        handle_pointer_scroll(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            PointerScrollFrame {
                time: InputTime::from_msec(10),
                source: PointerScrollSource::Wheel,
                vertical: None,
                horizontal: None,
            },
        );
        crate::input::set_keyboard_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(fake_focus(ClientId::from_raw(7), WlSurfaceId::from(10))),
        );
        assert!(state.seats.seat0.last_real_input().is_none());
    }

    #[test]
    fn a_held_button_does_not_move_the_activity_clock() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let at = std::time::Instant::now() - std::time::Duration::from_secs(30);
        state.seats.seat0.note_real_input(at);
        handle_pointer_button(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 272, 1, 10);
        assert_eq!(state.seats.seat0.pointer_button_count, 1);
        assert_eq!(state.seats.seat0.last_real_input(), Some(at));
    }

    #[test]
    fn pause_releases_do_not_move_the_activity_clock() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let at = std::time::Instant::now();
        state.seats.seat0.note_real_input(at);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 30, 1, 10);
        handle_pointer_button(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 272, 1, 10);
        state.session_active = false;
        quiesce_for_session_pause(&mut state, &mut dispatcher);
        assert_eq!(state.seats.seat0.last_real_input(), Some(at));
        assert!(state.seats.seat0.keyboard.pressed_keys().0.is_empty());
        assert!(state.seats.seat0.pressed_buttons.is_empty());
    }

    #[test]
    fn clearing_device_state_keeps_the_activity_clock() {
        let mut state = state_for_tests();
        let at = std::time::Instant::now();
        state.seats.seat0.note_real_input(at);
        state.seats.seat0.clear_device_state();
        assert_eq!(state.seats.seat0.last_real_input(), Some(at));
    }

    #[test]
    fn a_swallowed_binding_keeps_activity_recorded_before_routing() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);
        state.config = RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Super+Return" { spawn ":"; }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.seats.seat0.keyboard_focus =
            Some(fake_focus(ClientId::from_raw(7), WlSurfaceId::from(10)));
        let at = std::time::Instant::now();
        state.seats.seat0.note_real_input(at);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 125, 1, 10);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 1, 20);
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 28, 0, 30);
        assert_eq!(state.seats.seat0.last_real_input(), Some(at));
    }

    #[test]
    fn removing_last_popup_grab_restores_parent_focus() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);

        let parent_surface_id = WlSurfaceId::from(50);
        let popup_surface_id = WlSurfaceId::from(51);
        let parent_surface_object_id = insert_surface(&mut state, &mut client, parent_surface_id);
        let popup_surface_object_id = insert_surface(&mut state, &mut client, popup_surface_id);
        let parent_focus =
            focus_for_surface(client.client_id(), parent_surface_id, parent_surface_object_id);
        let popup_focus =
            focus_for_surface(client.client_id(), popup_surface_id, popup_surface_object_id);

        state.seats.seat0.keyboard_focus = Some(parent_focus);
        begin_popup_grab(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            parent_focus.client_id(),
            crate::clients::Resolved::new(
                parent_focus.client_id(),
                XdgPopupId::from(60),
                ObjectId::from(60usize),
            ),
            *popup_focus,
        );
        state.seats.seat0.keyboard_focus = Some(popup_focus);

        remove_popup_grab(
            &mut state,
            &mut dispatcher,
            crate::clients::Resolved::new(
                parent_focus.client_id(),
                XdgPopupId::from(60),
                ObjectId::from(60usize),
            ),
            Some(parent_focus),
        );

        assert!(state.seats.seat0.popup_grab.is_none());
        assert_eq!(state.seats.seat0.keyboard_focus, Some(parent_focus));
    }

    #[test]
    fn toplevel_resize_rejects_none_edge_without_starting_grab() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(&mut state, WlSeat::new(WlSeatId::from(3)));

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(70),
            XdgSurfaceId::from(80),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(80),
            XdgToplevelId::from(90),
        );

        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(500usize), 40, 50, 120, 80);
        }

        let focus =
            focus_for_surface(client.client_id(), WlSurfaceId::from(70), wl_surface_object_id);
        let serial = state.seats.seat0.next_serial();
        state
            .seats
            .seat0
            .record_pointer_button(1, serial, Some(focus));

        let _ = client.dispatch_request_for_tests(
            XdgToplevelId::from(90),
            &mut state,
            toplevel_resize_request(
                XdgToplevelId::from(90),
                WlSeatId::from(3),
                serial,
                xdg_toplevel::ResizeEdge::None as u32,
            ),
            &mut client_dispatcher,
        );

        assert!(state.seats.seat0.pointer_interactive_grab.is_none());

        let _ = client.dispatch_request_for_tests(
            XdgToplevelId::from(90),
            &mut state,
            toplevel_resize_request(
                XdgToplevelId::from(90),
                WlSeatId::from(3),
                serial,
                xdg_toplevel::ResizeEdge::Right as u32,
            ),
            &mut client_dispatcher,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Resize { edges, .. })
                if edges == xdg_toplevel::ResizeEdge::Right as u32
        ));
    }

    #[test]
    fn toplevel_resize_accepts_keyboard_trigger_serial() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(&mut state, WlSeat::new(WlSeatId::from(4)));

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(100),
            XdgSurfaceId::from(110),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(110),
            XdgToplevelId::from(120),
        );

        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(700usize), 10, 20, 80, 60);
        }

        let focus =
            focus_for_surface(client.client_id(), WlSurfaceId::from(100), wl_surface_object_id);
        let serial = state.seats.seat0.next_serial();
        state.seats.seat0.record_keyboard_trigger(serial, focus);

        let _ = client.dispatch_request_for_tests(
            XdgToplevelId::from(120),
            &mut state,
            toplevel_resize_request(
                XdgToplevelId::from(120),
                WlSeatId::from(4),
                serial,
                xdg_toplevel::ResizeEdge::BottomRight as u32,
            ),
            &mut client_dispatcher,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Resize { edges, .. })
                if edges == xdg_toplevel::ResizeEdge::BottomRight as u32
        ));
    }

    #[test]
    fn toplevel_move_accepts_pointer_trigger_serial() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(&mut state, WlSeat::new(WlSeatId::from(6)));

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(101),
            XdgSurfaceId::from(111),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(111),
            XdgToplevelId::from(121),
        );

        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(701usize), 20, 30, 90, 70);
        }

        let focus =
            focus_for_surface(client.client_id(), WlSurfaceId::from(101), wl_surface_object_id);
        let serial = state.seats.seat0.next_serial();
        state
            .seats
            .seat0
            .record_pointer_button(1, serial, Some(focus));

        let _ = client.dispatch_request_for_tests(
            XdgToplevelId::from(121),
            &mut state,
            toplevel_move_request(XdgToplevelId::from(121), WlSeatId::from(6), serial),
            &mut client_dispatcher,
        );

        assert!(matches!(
            state.seats.seat0.pointer_interactive_grab,
            Some(super::PointerInteractiveGrab::Move { .. })
        ));
    }

    #[test]
    fn interactive_resize_clamps_left_edge_to_toplevel_constraints() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        client.insert_object(&mut state, WlSeat::new(WlSeatId::from(5)));

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(130),
            XdgSurfaceId::from(140),
        );
        let toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(140),
            XdgToplevelId::from(150),
        );

        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(800usize), 40, 50, 100, 80);
        }

        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            toplevel.test_set_interactive_size_constraints(Some((90, 0)), Some((110, 0)));
        }

        let focus =
            focus_for_surface(client.client_id(), WlSurfaceId::from(130), wl_surface_object_id);
        let serial = state.seats.seat0.next_serial();
        state
            .seats
            .seat0
            .record_pointer_button(1, serial, Some(focus));
        state.seats.seat0.pointer_pos = (40.0, 90.0);

        let _ = client.dispatch_request_for_tests(
            XdgToplevelId::from(150),
            &mut state,
            toplevel_resize_request(
                XdgToplevelId::from(150),
                WlSeatId::from(5),
                serial,
                xdg_toplevel::ResizeEdge::Left as u32,
            ),
            &mut client_dispatcher,
        );

        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            60.0,
            0.0,
            60.0,
            0.0,
            110,
            110_000,
        );

        let surface = state
            .objects
            .get(wl_surface_object_id)
            .downcast_ref::<WlSurface>()
            .unwrap();
        assert_eq!(surface.root_position(), (40, 50));
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| {
                matches!(
                    action,
                    ClientAction::InteractiveResizeConfigure {
                        xdg_toplevel,
                        width,
                        height,
                        resizing,
                    } if xdg_toplevel.wayland_id() == XdgToplevelId::from(150)
                        && *width == 90
                        && *height == 80
                        && *resizing
                )
            }
        ));
    }

    #[test]
    fn get_popup_allows_null_parent_for_layer_shell_workflows() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (_wl_surface_object_id, _xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(130),
            XdgSurfaceId::from(140),
        );
        client.insert_object(&mut state, XdgPositioner::new(XdgPositionerId::from(150)));

        let _ = client.dispatch_request_for_tests(
            XdgPositionerId::from(150),
            &mut state,
            positioner_set_size_request(XdgPositionerId::from(150), 40, 30),
            &mut client_dispatcher,
        );
        let _ = client.dispatch_request_for_tests(
            XdgPositionerId::from(150),
            &mut state,
            positioner_set_anchor_rect_request(XdgPositionerId::from(150), 0, 0, 10, 10),
            &mut client_dispatcher,
        );

        let _ = client.dispatch_request_for_tests(
            XdgSurfaceId::from(140),
            &mut state,
            get_popup_request(
                XdgSurfaceId::from(140),
                XdgPopupId::from(160),
                XdgSurfaceId::from(0),
                XdgPositionerId::from(150),
            ),
            &mut client_dispatcher,
        );

        assert!(client.contains_object(XdgPopupId::from(160), &state));

        let _ = client.dispatch_request_for_tests(
            XdgSurfaceId::from(140),
            &mut state,
            get_toplevel_request(XdgSurfaceId::from(140), XdgToplevelId::from(170)),
            &mut client_dispatcher,
        );

        assert!(!client.contains_object(XdgToplevelId::from(170), &state));
    }

    #[test]
    fn no_focus_fallback_installs_default_cursor() {
        let mut seat = SeatState::default();
        assert!(seat.set_cursor_surface(
            crate::clients::Resolved::new(
                ClientId::from_raw(7),
                WlSurfaceId::from(50),
                ObjectId::from(80usize),
            ),
            4,
            5,
        ));

        assert!(matches!(
            seat.visible_cursor_source(),
            Some(CursorSourceRef::Surface { cursor })
                if cursor.surface.client_id() == ClientId::from_raw(7)
                    && cursor.surface.object_id() == ObjectId::from(80usize)
        ));

        assert!(seat.test_install_default_cursor());
        assert!(matches!(
            seat.visible_cursor_source(),
            Some(CursorSourceRef::Named { owner_client_id: None, .. })
        ));
    }

    #[test]
    fn explicit_client_cursor_clear_can_be_followed_by_default_fallback() {
        let mut seat = SeatState::default();
        seat.test_install_default_cursor();
        assert!(seat.set_cursor_surface(
            crate::clients::Resolved::new(
                ClientId::from_raw(7),
                WlSurfaceId::from(50),
                ObjectId::from(80usize),
            ),
            4,
            5,
        ));

        assert!(seat.clear_cursor_for_client(ClientId::from_raw(7)));
        assert!(seat.visible_cursor_source().is_none());

        assert!(seat.test_install_default_cursor());
        assert!(matches!(
            seat.visible_cursor_source(),
            Some(CursorSourceRef::Named { owner_client_id: None, .. })
        ));
    }

    #[test]
    fn reset_default_cursor_replaces_compositor_resize_icon_with_default() {
        let mut seat = SeatState::default();
        seat.test_cache_cursor_icon(
            "default",
            crate::cursor::CursorImage::new(
                "default".to_string(),
                16,
                16,
                1,
                1,
                16,
                vec![0xff; 16 * 16 * 4],
            ),
        );
        seat.test_cache_cursor_icon(
            "ew-resize",
            crate::cursor::CursorImage::new(
                "ew-resize".to_string(),
                16,
                16,
                8,
                8,
                16,
                vec![0xaa; 16 * 16 * 4],
            ),
        );
        assert!(seat.set_compositor_named_cursor(&["ew-resize"]));
        assert!(seat.reset_default_cursor());
        assert!(matches!(
            seat.visible_cursor_source(),
            Some(CursorSourceRef::Named { owner_client_id: None, name: "default", .. })
        ));
        assert_eq!(seat.cursor_owner_client_id(), None);
    }

    #[test]
    fn client_cursor_stays_visible_without_default_fallback() {
        let mut seat = SeatState::default();
        assert!(seat.set_cursor_surface(
            crate::clients::Resolved::new(
                ClientId::from_raw(7),
                WlSurfaceId::from(50),
                ObjectId::from(80usize),
            ),
            4,
            5,
        ));

        assert!(matches!(
            seat.visible_cursor_source(),
            Some(CursorSourceRef::Surface { cursor })
                if cursor.surface.client_id() == ClientId::from_raw(7)
                    && cursor.surface.object_id() == ObjectId::from(80usize)
        ));
    }

    #[test]
    fn pointer_cursor_request_accepts_exact_enter_serial() {
        let mut seat = SeatState::default();
        seat.pointer_focus = Some(super::PointerFocus {
            target: fake_focus(ClientId::from_raw(7), WlSurfaceId::from(50)),
            rect: super::SurfaceRect { x: 0, y: 0, width: 100, height: 100 },
        });
        seat.record_pointer_enter(ClientId::from_raw(7), 100);

        assert!(seat.pointer_cursor_request_allowed(ClientId::from_raw(7), 100));
        assert!(!seat.pointer_cursor_request_allowed(ClientId::from_raw(7), 99));
    }

    #[test]
    fn pointer_cursor_request_rejects_wrong_enter_serial() {
        let mut seat = SeatState::default();
        seat.pointer_focus = Some(super::PointerFocus {
            target: fake_focus(ClientId::from_raw(7), WlSurfaceId::from(50)),
            rect: super::SurfaceRect { x: 0, y: 0, width: 100, height: 100 },
        });
        seat.record_pointer_enter(ClientId::from_raw(7), 100);

        assert!(!seat.pointer_cursor_request_allowed(ClientId::from_raw(7), 200));
    }

    #[test]
    fn pointer_enter_serial_matches_only_the_latest_enter_of_that_client() {
        let mut seat = SeatState::default();
        assert!(!seat.pointer_enter_serial_matches(ClientId::from_raw(7), 100));

        seat.record_pointer_enter(ClientId::from_raw(7), 100);
        assert!(seat.pointer_enter_serial_matches(ClientId::from_raw(7), 100));
        assert!(!seat.pointer_enter_serial_matches(ClientId::from_raw(7), 99));
        assert!(!seat.pointer_enter_serial_matches(ClientId::from_raw(8), 100));

        seat.record_pointer_enter(ClientId::from_raw(8), 101);
        assert!(!seat.pointer_enter_serial_matches(ClientId::from_raw(7), 100));
        assert!(seat.pointer_enter_serial_matches(ClientId::from_raw(8), 101));

        seat.clear_pointer_enter();
        assert!(!seat.pointer_enter_serial_matches(ClientId::from_raw(8), 101));
    }

    #[test]
    fn pointer_cursor_request_accepts_active_grab_serial_for_focused_client() {
        let mut seat = SeatState::default();
        let focus = fake_focus(ClientId::from_raw(7), WlSurfaceId::from(50));
        seat.pointer_focus = Some(super::PointerFocus {
            target: focus,
            rect: super::SurfaceRect { x: 0, y: 0, width: 100, height: 100 },
        });
        seat.record_pointer_enter(ClientId::from_raw(7), 10);
        seat.record_pointer_button(1, 20, Some(focus));

        assert!(seat.pointer_cursor_request_allowed(ClientId::from_raw(7), 20));
        assert!(!seat.pointer_cursor_request_allowed(ClientId::from_raw(7), 19));
    }

    #[test]
    fn local_drag_drop_without_source_finishes_immediately() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);
        let target_client_id = ClientId::from_raw(42);

        state.seats.seat0.set_active_drag(DragState {
            source: DragSource::None { initiator_client_id: target_client_id },
            origin_surface: crate::clients::Resolved::new(
                target_client_id,
                WlSurfaceId::from(10),
                ObjectId::from(10usize),
            ),
            icon_surface: None,
            target: Some(DragTargetState {
                surface: crate::clients::Resolved::new(
                    target_client_id,
                    WlSurfaceId::from(11),
                    ObjectId::from(0usize),
                ),
            }),
            negotiation: Default::default(),
            phase: DragPhase::Dragging,
        });

        complete_drag_drop(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0);

        assert!(state.seats.seat0.active_drag().is_none());
        assert!(dispatcher
            .test_has_queued_action_for::<ClientAction, ClientId>(target_client_id, |action| {
                matches!(action, ClientAction::DataDeviceDragDrop { .. })
            }));
    }

    #[test]
    fn invalid_drag_drop_cancels_source() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);
        let source_client_id = ClientId::from_raw(50);
        let target_client_id = ClientId::from_raw(51);
        let source_id = crate::protocol_generated::WlDataSourceId::from(12);

        state.seats.seat0.set_active_drag(DragState {
            source: DragSource::DataSource {
                source: crate::clients::Resolved::new(
                    source_client_id,
                    source_id,
                    ObjectId::from(0usize),
                ),
            },
            origin_surface: crate::clients::Resolved::new(
                source_client_id,
                WlSurfaceId::from(20),
                ObjectId::from(20usize),
            ),
            icon_surface: None,
            target: Some(DragTargetState {
                surface: crate::clients::Resolved::new(
                    target_client_id,
                    WlSurfaceId::from(21),
                    ObjectId::from(0usize),
                ),
            }),
            negotiation: Default::default(),
            phase: DragPhase::Dragging,
        });

        complete_drag_drop(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0);

        assert!(state.seats.seat0.active_drag().is_none());
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            source_client_id,
            |action| {
                matches!(
                    action,
                    ClientAction::DataSourceEvent {
                        source: queued_source,
                        event: DataSourceClientEvent::Cancelled,
                    } if queued_source.wayland_id() == source_id
                )
            }
        ));
    }

    #[test]
    fn cancelling_drag_with_icon_refreshes_source_outputs() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);
        let source_client_id = ClientId::from_raw(60);

        state.seats.seat0.set_active_drag(DragState {
            source: DragSource::None { initiator_client_id: source_client_id },
            origin_surface: crate::clients::Resolved::new(
                source_client_id,
                WlSurfaceId::from(30),
                ObjectId::from(30usize),
            ),
            icon_surface: Some(crate::clients::Resolved::new(
                source_client_id,
                WlSurfaceId::from(31),
                ObjectId::from(123usize),
            )),
            target: None,
            negotiation: Default::default(),
            phase: DragPhase::Dragging,
        });

        cancel_active_drag(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, None);

        assert!(state.seats.seat0.active_drag().is_none());
        assert!(dispatcher
            .test_has_queued_action_for::<ClientAction, ClientId>(source_client_id, |action| {
                matches!(action, ClientAction::RefreshSurfaceOutputs)
            }));
    }

    fn mapped_pointer_surface(
        state: &mut State,
        client_id: ClientId,
        surface_id: u32,
        width: i32,
        height: i32,
    ) -> Resolved<WlSurfaceId> {
        let mut client = Client::new_for_tests(client_id);
        let wayland_id = WlSurfaceId::from(surface_id);
        let (surface, _) = client.insert_object(state, WlSurface::new(wayland_id, client_id, 6));
        surface.ref_mut(state).test_map(
            ObjectId::from(surface_id as usize + 500),
            0,
            0,
            width,
            height,
        );
        surface
    }

    fn drag_with_icon(state: &mut State, client_id: ClientId, icon: Resolved<WlSurfaceId>) {
        state.seats.seat0.set_active_drag(DragState {
            source: DragSource::None { initiator_client_id: client_id },
            origin_surface: Resolved::new(
                client_id,
                WlSurfaceId::from(30),
                ObjectId::from(30usize),
            ),
            icon_surface: Some(icon),
            target: None,
            negotiation: Default::default(),
            phase: DragPhase::Dragging,
        });
    }

    fn tree_refresh_queued(
        dispatcher: &Dispatcher,
        client_id: ClientId,
        icon: Resolved<WlSurfaceId>,
    ) -> bool {
        dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(client_id, |action| {
            matches!(action, ClientAction::RefreshSurfaceTreeOutputs { root } if *root == icon)
        })
    }

    #[test]
    fn drag_motion_refreshes_only_icon_tree() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);
        let source_client_id = ClientId::from_raw(60);
        state.insert_output(test_output_drm1(0, 0, 200, 120));
        let icon = mapped_pointer_surface(&mut state, source_client_id, 31, 20, 20);
        state.seats.seat0.pointer_pos = (50.0, 50.0);
        drag_with_icon(&mut state, source_client_id, icon);

        refresh_visible_dnd_icon_surface_outputs(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
        );

        assert!(tree_refresh_queued(&dispatcher, source_client_id, icon));
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            source_client_id,
            |action| matches!(action, ClientAction::RefreshSurfaceOutputs)
        ));
    }

    #[test]
    fn dnd_icon_refresh_skipped_while_outputs_unchanged() {
        let mut state = state_for_tests();
        let source_client_id = ClientId::from_raw(60);
        state.insert_output(test_output_drm1(0, 0, 200, 120));
        let icon = mapped_pointer_surface(&mut state, source_client_id, 31, 20, 20);
        state.seats.seat0.pointer_pos = (50.0, 50.0);
        drag_with_icon(&mut state, source_client_id, icon);

        let mut dispatcher = Dispatcher::default();
        refresh_visible_dnd_icon_surface_outputs(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
        );
        assert!(tree_refresh_queued(&dispatcher, source_client_id, icon));

        state.seats.seat0.pointer_pos = (60.0, 60.0);
        let mut dispatcher = Dispatcher::default();
        refresh_visible_dnd_icon_surface_outputs(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
        );
        assert!(!tree_refresh_queued(&dispatcher, source_client_id, icon));
    }

    #[test]
    fn dnd_icon_refresh_when_crossing_outputs() {
        let mut state = state_for_tests();
        let source_client_id = ClientId::from_raw(60);
        state.insert_output(test_output_drm1(0, 0, 200, 120));
        state.insert_output(test_output_drm1(200, 0, 200, 120));
        let icon = mapped_pointer_surface(&mut state, source_client_id, 31, 20, 20);
        drag_with_icon(&mut state, source_client_id, icon);

        for (x, expect_refresh) in [(50.0, true), (190.0, true), (300.0, true), (310.0, false)] {
            state.seats.seat0.pointer_pos = (x, 50.0);
            let mut dispatcher = Dispatcher::default();
            refresh_visible_dnd_icon_surface_outputs(
                &mut state,
                &mut dispatcher,
                crate::seats::SeatId::SEAT0,
            );
            assert_eq!(
                tree_refresh_queued(&dispatcher, source_client_id, icon),
                expect_refresh,
                "pointer x={x}"
            );
        }
    }

    #[test]
    fn new_drag_does_not_reuse_previous_icon_hint() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = test_client_and_dispatcher(7);
        let source_client_id = ClientId::from_raw(60);
        state.insert_output(test_output_drm1(0, 0, 200, 120));
        let icon = mapped_pointer_surface(&mut state, source_client_id, 31, 20, 20);
        state.seats.seat0.pointer_pos = (50.0, 50.0);
        drag_with_icon(&mut state, source_client_id, icon);
        refresh_visible_dnd_icon_surface_outputs(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
        );
        assert!(tree_refresh_queued(&dispatcher, source_client_id, icon));

        cancel_active_drag(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, None);
        drag_with_icon(&mut state, source_client_id, icon);
        state.seats.seat0.clear_dnd_icon_outputs_hint();

        let mut dispatcher = Dispatcher::default();
        refresh_visible_dnd_icon_surface_outputs(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
        );
        assert!(tree_refresh_queued(&dispatcher, source_client_id, icon));
    }

    #[test]
    fn cursor_refresh_skipped_while_outputs_unchanged() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(60);
        state.insert_output(test_output_drm1(0, 0, 200, 120));
        let cursor = mapped_pointer_surface(&mut state, client_id, 31, 20, 20);
        state.seats.seat0.set_cursor_surface(cursor, 0, 0);
        state.seats.seat0.pointer_pos = (50.0, 50.0);

        let mut dispatcher = Dispatcher::default();
        refresh_visible_cursor_surface_outputs(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
        );
        assert!(tree_refresh_queued(&dispatcher, client_id, cursor));

        state.seats.seat0.pointer_pos = (60.0, 60.0);
        let mut dispatcher = Dispatcher::default();
        refresh_visible_cursor_surface_outputs(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
        );
        assert!(!tree_refresh_queued(&dispatcher, client_id, cursor));
    }

    fn axis_bits(axis: PointerScrollAxis, value: f32) -> PointerScrollWireEvent {
        PointerScrollWireEvent::Axis { time: 40, axis, value_bits: value.to_bits() }
    }

    fn wheel_scroll() -> PointerScrollFrame {
        PointerScrollFrame {
            time: InputTime::from_msec(40),
            source: PointerScrollSource::Wheel,
            vertical: Some(PointerAxisChange::Scroll {
                value: -15.0,
                discrete: Some(-1),
                value120: Some(-120),
                relative_direction: Some(PointerScrollDirection::Inverted),
            }),
            horizontal: Some(PointerAxisChange::Scroll {
                value: 15.0,
                discrete: Some(1),
                value120: Some(120),
                relative_direction: Some(PointerScrollDirection::Identical),
            }),
        }
    }

    #[test]
    fn scroll_versions_keep_one_ordered_frame() {
        use PointerScrollWireEvent::*;

        let frame = wheel_scroll();
        assert_eq!(
            pointer_scroll_protocol_events(4, &frame),
            vec![
                axis_bits(PointerScrollAxis::Vertical, -15.0),
                axis_bits(PointerScrollAxis::Horizontal, 15.0),
            ]
        );
        assert_eq!(
            pointer_scroll_protocol_events(5, &frame),
            vec![
                Source(PointerScrollSource::Wheel),
                Discrete { axis: PointerScrollAxis::Vertical, discrete: -1 },
                axis_bits(PointerScrollAxis::Vertical, -15.0),
                Discrete { axis: PointerScrollAxis::Horizontal, discrete: 1 },
                axis_bits(PointerScrollAxis::Horizontal, 15.0),
                Frame,
            ]
        );
        assert_eq!(
            pointer_scroll_protocol_events(8, &frame),
            vec![
                Source(PointerScrollSource::Wheel),
                Value120 { axis: PointerScrollAxis::Vertical, value120: -120 },
                axis_bits(PointerScrollAxis::Vertical, -15.0),
                Value120 { axis: PointerScrollAxis::Horizontal, value120: 120 },
                axis_bits(PointerScrollAxis::Horizontal, 15.0),
                Frame,
            ]
        );
        assert_eq!(
            pointer_scroll_protocol_events(9, &frame),
            vec![
                Source(PointerScrollSource::Wheel),
                Value120 { axis: PointerScrollAxis::Vertical, value120: -120 },
                RelativeDirection {
                    axis: PointerScrollAxis::Vertical,
                    direction: PointerScrollDirection::Inverted,
                },
                axis_bits(PointerScrollAxis::Vertical, -15.0),
                Value120 { axis: PointerScrollAxis::Horizontal, value120: 120 },
                RelativeDirection {
                    axis: PointerScrollAxis::Horizontal,
                    direction: PointerScrollDirection::Identical,
                },
                axis_bits(PointerScrollAxis::Horizontal, 15.0),
                Frame,
            ]
        );
    }

    #[test]
    fn scroll_stop_frame_has_no_axis_distance() {
        use PointerScrollWireEvent::*;

        let frame = PointerScrollFrame {
            time: InputTime::from_msec(40),
            source: PointerScrollSource::Finger,
            vertical: Some(PointerAxisChange::Stop),
            horizontal: Some(PointerAxisChange::Scroll {
                value: 2.0,
                discrete: None,
                value120: Some(0),
                relative_direction: None,
            }),
        };
        assert!(pointer_scroll_protocol_events(4, &frame)
            .iter()
            .all(|event| matches!(event, Axis { .. })));
        assert_eq!(
            pointer_scroll_protocol_events(5, &frame),
            vec![
                Source(PointerScrollSource::Finger),
                axis_bits(PointerScrollAxis::Horizontal, 2.0),
                Stop { time: 40, axis: PointerScrollAxis::Vertical },
                Frame,
            ]
        );
        let stopped = PointerScrollFrame {
            time: InputTime::from_msec(40),
            source: PointerScrollSource::Finger,
            vertical: Some(PointerAxisChange::Stop),
            horizontal: Some(PointerAxisChange::Stop),
        };
        assert!(pointer_scroll_protocol_events(4, &stopped).is_empty());
        assert_eq!(
            pointer_scroll_protocol_events(8, &stopped),
            vec![
                Source(PointerScrollSource::Finger),
                Stop { time: 40, axis: PointerScrollAxis::Vertical },
                Stop { time: 40, axis: PointerScrollAxis::Horizontal },
                Frame,
            ]
        );
        assert!(pointer_scroll_protocol_events(
            9,
            &PointerScrollFrame { vertical: None, horizontal: None, ..stopped }
        )
        .is_empty());
    }

    #[test]
    fn scroll_is_delivered_only_to_the_pointer_focus() {
        let mut state = state_for_tests();
        let mut dispatcher = crate::runner::Dispatcher::default();
        let client_id = ClientId::from_raw(7);
        let frame = wheel_scroll();

        handle_pointer_scroll(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, frame);
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client_id,
            |action| matches!(action, ClientAction::SeatEvent { seat: _, .. })
        ));

        state.seats.seat0.pointer_focus = Some(super::PointerFocus {
            target: fake_focus(client_id, WlSurfaceId::from(50)),
            rect: super::SurfaceRect { x: 0, y: 0, width: 10, height: 10 },
        });
        handle_pointer_scroll(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, frame);
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client_id,
            |action| {
                matches!(
                    action,
                    ClientAction::SeatEvent { seat: _, event: SeatClientEvent::PointerScroll(scroll) }
                        if *scroll == frame
                )
            }
        ));
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client_id,
            |action| matches!(
                action,
                ClientAction::SeatEvent { seat: _, event: SeatClientEvent::PointerFrame }
            )
        ));
    }

    fn register_relative_pointer(
        state: &mut State,
        client: &mut Client,
        pointer_id: u32,
        relative_id: u32,
    ) -> Resolved<ZwpRelativePointerV1Id> {
        let (pointer, _) =
            client.insert_object(state, WlPointer::new(WlPointerId::from(pointer_id), 9));
        let (relative, _) = client.insert_object(
            state,
            ZwpRelativePointerV1::new(ZwpRelativePointerV1Id::from(relative_id), pointer),
        );
        state
            .seats
            .seat0
            .register_relative_pointer(pointer, relative);
        relative
    }

    #[test]
    fn relative_motion_reaches_only_the_focused_client_with_the_unclipped_delta() {
        let mut state = state_for_tests();
        state.insert_output(crate::test_support::test_output_drm0_wh(100, 80));
        let (mut focused, mut dispatcher) = test_client_and_dispatcher(7);
        let (mut other, _) = test_client_and_dispatcher(8);
        register_relative_pointer(&mut state, &mut focused, 5, 7);
        register_relative_pointer(&mut state, &mut other, 6, 8);
        state.seats.seat0.pointer_pos = (99.0, 10.0);
        state.seats.seat0.pointer_focus = Some(super::PointerFocus {
            target: fake_focus(ClientId::from_raw(7), WlSurfaceId::from(50)),
            rect: super::SurfaceRect { x: 0, y: 0, width: 20, height: 20 },
        });

        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            40.0,
            -2.25,
            3.0,
            -0.5,
            20,
            (1u64 << 32) | 5,
        );

        assert_eq!(state.seats.seat0.pointer_pos.0, 99.0);
        assert_eq!(state.seats.seat0.pointer_pos.1, 8.0);
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId::from_raw(7),
            |action| matches!(
                action,
                ClientAction::SeatEvent { seat: _,
                    event: SeatClientEvent::RelativePointerMotion {
                        utime_hi: 1,
                        utime_lo: 5,
                        dx,
                        dy,
                        dx_unaccel,
                        dy_unaccel,
                    }
                } if *dx == 40.0 && *dy == -2.25 && *dx_unaccel == 3.0 && *dy_unaccel == -0.5
            )
        ));
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId::from_raw(8),
            |action| matches!(
                action,
                ClientAction::SeatEvent {
                    seat: _,
                    event: SeatClientEvent::RelativePointerMotion { .. }
                }
            )
        ));
    }

    #[test]
    fn absolute_motion_does_not_synthesize_relative_motion() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        register_relative_pointer(&mut state, &mut client, 5, 7);
        state.seats.seat0.pointer_focus = Some(super::PointerFocus {
            target: fake_focus(ClientId::from_raw(7), WlSurfaceId::from(50)),
            rect: super::SurfaceRect { x: 0, y: 0, width: 20, height: 20 },
        });

        handle_pointer_motion_absolute(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            12.0,
            8.0,
            20,
        );

        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId::from_raw(7),
            |action| matches!(
                action,
                ClientAction::SeatEvent {
                    seat: _,
                    event: SeatClientEvent::RelativePointerMotion { .. }
                }
            )
        ));
    }

    #[test]
    fn relative_motion_stops_after_the_object_or_client_is_gone() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let relative = register_relative_pointer(&mut state, &mut client, 5, 7);
        state.seats.seat0.pointer_focus = Some(super::PointerFocus {
            target: fake_focus(ClientId::from_raw(7), WlSurfaceId::from(50)),
            rect: super::SurfaceRect { x: 0, y: 0, width: 20, height: 20 },
        });
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client
            .dispatch_request_for_tests(
                relative.wayland_id(),
                &mut state,
                crate::clients::RawRequest {
                    object_id: 7,
                    request_id: 0,
                    arguments: crate::clients::Arguments::from_words(
                        std::collections::VecDeque::new(),
                    ),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        drop(client_dispatcher);

        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            4.0,
            1.0,
            4.0,
            1.0,
            20,
            20,
        );
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId::from_raw(7),
            |action| matches!(
                action,
                ClientAction::SeatEvent {
                    seat: _,
                    event: SeatClientEvent::RelativePointerMotion { .. }
                }
            )
        ));

        register_relative_pointer(&mut state, &mut client, 6, 8);
        state.seats.seat0.remove_client(ClientId::from_raw(7));
        state.seats.seat0.pointer_focus = Some(super::PointerFocus {
            target: fake_focus(ClientId::from_raw(7), WlSurfaceId::from(50)),
            rect: super::SurfaceRect { x: 0, y: 0, width: 20, height: 20 },
        });
        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            4.0,
            1.0,
            4.0,
            1.0,
            21,
            21,
        );
        assert!(state
            .seats
            .seat0
            .relative_pointers_for_client(ClientId::from_raw(7))
            .is_empty());
        assert!(!dispatcher.test_has_queued_action(|action: &ClientAction| matches!(
            action,
            ClientAction::SeatEvent {
                seat: _,
                event: SeatClientEvent::RelativePointerMotion { utime_lo: 21, .. }
            }
        )));
    }

    #[test]
    fn session_pause_releases_buttons_and_leaves_focus() {
        let mut state = state_for_tests();
        let mut dispatcher = crate::runner::Dispatcher::default();
        let client_id = ClientId::from_raw(7);
        let surface = fake_focus(client_id, WlSurfaceId::from(50));
        state.seats.seat0.keyboard.update_key(30, true);
        state.seats.seat0.pressed_buttons.insert(0x110, 1);
        state.seats.seat0.pointer_button_count = 1;
        state.seats.seat0.keyboard_focus = Some(surface);
        state.seats.seat0.remember_keyboard_focus(surface);
        state.seats.seat0.pointer_focus = Some(super::PointerFocus {
            target: surface,
            rect: super::SurfaceRect { x: 0, y: 0, width: 10, height: 10 },
        });

        super::quiesce_for_session_pause(&mut state, &mut dispatcher);

        assert!(state.seats.seat0.keyboard.pressed_keys().0.is_empty());
        assert!(state.seats.seat0.pressed_buttons.is_empty());
        assert_eq!(state.seats.seat0.pointer_button_count, 0);
        assert!(state.seats.seat0.keyboard_focus.is_none());
        assert!(state.seats.seat0.pointer_focus.is_none());
        assert!(state
            .seats
            .seat0
            .keyboard_focus_history()
            .contains(&surface));
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client_id,
            |action| matches!(
                action,
                ClientAction::SeatEvent { seat: _, event: SeatClientEvent::KeyboardLeave { .. } }
            )
        ));
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            client_id,
            |action| matches!(
                action,
                ClientAction::SeatEvent { seat: _, event: SeatClientEvent::PointerLeave { .. } }
            )
        ));
    }

    #[test]
    fn session_resume_restores_mru_keyboard_focus_even_when_pointer_is_elsewhere() {
        let mut state = state_for_tests();
        let mut dispatcher = crate::runner::Dispatcher::default();
        let mut client = Client::new_for_tests(ClientId::from_raw(11));
        let (left_oid, right_oid) = {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let left_oid = map_toplevel_on_active_output(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                WlSurfaceId::from(10),
                XdgSurfaceId::from(11),
                XdgToplevelId::from(12),
                100,
                0,
                0,
                640,
                720,
            );
            let right_oid = map_toplevel_on_active_output(
                &mut state,
                &mut client,
                &mut client_dispatcher,
                WlSurfaceId::from(20),
                XdgSurfaceId::from(21),
                XdgToplevelId::from(22),
                200,
                640,
                0,
                640,
                720,
            );
            (left_oid, right_oid)
        };
        let left = root(&state, left_oid);
        let right = root(&state, right_oid);
        let seat = state.seats.ids()[0];

        // Focus `left` then `right` so `right` is MRU, then park pointer over `left`.
        super::set_keyboard_focus(&mut state, &mut dispatcher, seat, Some(SurfaceFocus::new(left)));
        super::set_keyboard_focus(
            &mut state,
            &mut dispatcher,
            seat,
            Some(SurfaceFocus::new(right)),
        );
        state.seats.seat0.pointer_pos = (100.0, 100.0);

        super::quiesce_for_session_pause(&mut state, &mut dispatcher);
        assert!(state.seats.seat0.keyboard_focus.is_none());
        assert!(state.seats.seat0.pointer_focus.is_none());

        super::restore_for_session_resume(&mut state, &mut dispatcher);
        assert_eq!(state.seats.seat0.keyboard_focus, Some(SurfaceFocus::new(right)));
        assert_eq!(
            state.seats.seat0.pointer_focus.map(|focus| focus.target),
            Some(SurfaceFocus::new(left))
        );
    }

    #[test]
    fn anr_unresponsive_window_overrides_pointer_cursor_to_wait_and_restores_on_leave_and_pong() {
        use crate::object::WaylandObject;

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let cursor_image = |name: &str| {
            crate::cursor::CursorImage::new(
                name.to_string(),
                16,
                16,
                1,
                1,
                16,
                vec![0xff; 16 * 16 * 4],
            )
        };
        state
            .seats
            .seat0
            .test_cache_cursor_icon("default", cursor_image("default"));
        state
            .seats
            .seat0
            .test_cache_cursor_icon("wait", cursor_image("wait"));
        assert!(state.seats.seat0.test_install_default_cursor());

        let (wl_surface_object_id, xdg_surface_object_id) = insert_xdg_surface(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            WlSurfaceId::from(350),
            XdgSurfaceId::from(360),
        );
        let _toplevel_object_id = assign_toplevel_role(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            xdg_surface_object_id,
            XdgSurfaceId::from(360),
            XdgToplevelId::from(370),
        );
        {
            let surface = state
                .objects
                .get_mut(wl_surface_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.test_map(ObjectId::from(906usize), 10, 10, 100, 80);
        }
        ensure_test_root_geometry(&mut state, wl_surface_object_id);
        let root_surface = root(&state, wl_surface_object_id);
        let window = state.window_for_root(root_surface).unwrap();

        // Mark window unresponsive via ping + timeout.
        let t0 = std::time::Instant::now();
        crate::anr::ping_window(&mut state, window, t0, &mut dispatcher);
        let mut serial = None;
        dispatcher.test_matching_actions_for::<ClientAction, ClientId>(
            client.client_id(),
            |action| {
                if let ClientAction::SendWmBasePing { serial: s, .. } = action {
                    serial = Some(*s);
                }
            },
        );
        let serial = serial.expect("ping serial");
        crate::anr::on_timer_fired(
            &mut state,
            t0 + std::time::Duration::from_millis(5000),
            &mut dispatcher,
        );
        assert!(crate::anr::is_window_unresponsive(&state, window));

        // 1. Hovering the unresponsive window overrides the cursor to "wait".
        state.seats.seat0.set_pointer_position((50.0, 50.0));
        super::refresh_pointer_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            10,
            true,
        );
        assert_eq!(state.seats.seat0.pointer_focus.map(|f| f.target.surface), Some(root_surface));
        assert_named_cursor_matches_any(&state.seats.seat0, &["wait"]);

        // Client cursor requests are ignored while hovering the unresponsive window.
        let pointer_id = WlPointerId::from(40);
        let (pointer_resolved, _) = client.insert_object(&mut state, WlPointer::new(pointer_id, 9));
        state.seats.seat0.register_pointer(pointer_resolved);
        let enter_serial = state
            .seats
            .seat0
            .last_pointer_enter
            .expect("pointer enter serial")
            .serial;
        let cursor_wl_id = WlSurfaceId::from(351);
        let _cursor_wl_oid = insert_surface(&mut state, &mut client, cursor_wl_id);
        {
            let mut set_cursor = RawEvent::new(pointer_id.into(), 0, 4);
            set_cursor.uint(enter_serial);
            set_cursor.id(cursor_wl_id);
            set_cursor.int(0);
            set_cursor.int(0);
            let mut cd = client.test_dispatcher(&mut dispatcher);
            WlPointer::on(
                pointer_resolved,
                &mut client,
                &mut state,
                raw_request_from_event(set_cursor),
                &mut cd,
            )
            .unwrap();
        }
        assert_named_cursor_matches_any(&state.seats.seat0, &["wait"]);

        // 2. Leaving onto empty desktop restores the "default" cursor.
        state.seats.seat0.set_pointer_position((500.0, 500.0));
        super::refresh_pointer_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            20,
            true,
        );
        assert!(state.seats.seat0.pointer_focus.is_none());
        assert_named_cursor_matches_any(&state.seats.seat0, &["default"]);

        // Move back onto the unresponsive window -> "wait" again.
        state.seats.seat0.set_pointer_position((50.0, 50.0));
        super::refresh_pointer_focus(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            30,
            true,
        );
        assert_named_cursor_matches_any(&state.seats.seat0, &["wait"]);

        // 3. Clearing ANR via pong while still hovering restores the "default" cursor.
        crate::anr::on_wayland_pong(&mut state, client.client_id(), serial, &mut dispatcher);
        assert!(!crate::anr::is_window_unresponsive(&state, window));
        assert_named_cursor_matches_any(&state.seats.seat0, &["default"]);
    }
}

#[cfg(test)]
mod input_time_tests {
    use {
        super::{
            handle_keyboard_key, handle_keyboard_key_at, handle_pointer_button_at,
            handle_pointer_motion, monotonic_time_msec, InputTime, SeatClientEvent,
        },
        crate::{
            clients::{Client, ClientAction, ClientId},
            input::{SurfaceFocus, SurfaceFocusPick, SurfaceRect},
            protocol_generated::WlSurfaceId,
            runner::Dispatcher,
            state::{ObjectId, State},
            test_support::{fake_focus, state_for_tests, test_client_and_dispatcher},
            wayland_objects::wl_surface::WlSurface,
        },
    };

    /// 5000 s + 123456 µs.
    const PRECISE: InputTime = InputTime::from_usec(5_000_123_456);

    fn client_got(
        dispatcher: &Dispatcher,
        client: u64,
        wanted: impl Fn(&SeatClientEvent) -> bool,
    ) -> bool {
        dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId::from_raw(client),
            |action| matches!(action, ClientAction::SeatEvent { seat: _, event } if wanted(event)),
        )
    }

    /// A mapped root surface of client 3 at (0, 0, 100, 80) with pointer focus,
    /// pointer at (10, 12). Same recipe as `pointer_lock::tests::prepare`.
    fn pointer_on_surface(state: &mut State) -> Client {
        let (mut client, _) = test_client_and_dispatcher(3);
        let (surface, _) = client
            .insert_object(state, WlSurface::new(WlSurfaceId::from(4), ClientId::from_raw(3), 6));
        surface
            .try_ref_mut(state)
            .unwrap()
            .test_map(ObjectId::from(40usize), 0, 0, 100, 80);
        state.register_root_surface(surface);
        crate::test_support::mark_test_xwayland_shown(state, surface);
        state.seats.seat0.pointer_pos = (10.0, 12.0);
        state.seats.seat0.pointer_focus = Some(SurfaceFocusPick {
            target: SurfaceFocus::new(surface),
            rect: SurfaceRect { x: 0, y: 0, width: 100, height: 80 },
        });
        client
    }

    #[test]
    fn msec_truncates_to_32_bits_like_libinput() {
        assert_eq!(PRECISE.msec(), 5_000_123);
        assert_eq!(PRECISE.usec(), 5_000_123_456);
        let wrapped = InputTime::from_usec((u64::from(u32::MAX) + 5) * 1000 + 999);
        assert_eq!(wrapped.msec(), 4);
    }

    #[test]
    fn from_msec_keeps_the_wire_time() {
        for msec in [0, 1, 40, u32::MAX] {
            let time = InputTime::from_msec(msec);
            assert_eq!(time.msec(), msec);
            assert_eq!(time.usec(), u64::from(msec) * 1000);
        }
    }

    #[test]
    fn timestamp_parts_split_seconds_and_nanoseconds() {
        assert_eq!(PRECISE.timestamp_parts(), (0, 5000, 123_456_000));
        let big = InputTime::from_usec(((1u64 << 32) + 7) * 1_000_000 + 250);
        assert_eq!(big.timestamp_parts(), (1, 7, 250_000));
        assert_eq!(InputTime::from_msec(1999).timestamp_parts(), (0, 1, 999_000_000));
    }

    #[test]
    fn from_msec_and_usec_uses_the_usec_only_when_it_matches() {
        assert_eq!(InputTime::from_msec_and_usec(5_000_123, 5_000_123_456), PRECISE);
        assert_eq!(InputTime::from_msec_and_usec(77, 5_000_123_456), InputTime::from_msec(77));
    }

    #[test]
    fn the_compositor_clock_wraps_like_input_time() {
        // Past 2^32 ms the value wraps (it used to stick at u32::MAX).
        assert_eq!(InputTime::from_usec((u64::from(u32::MAX) + 1) * 1000).msec(), 0);
        assert_eq!(InputTime::from_usec((u64::from(u32::MAX) + 2) * 1000).msec(), 1);
        let before = InputTime::now();
        let msec = monotonic_time_msec();
        let after = InputTime::now();
        assert!(before.usec() <= after.usec());
        assert!(msec.wrapping_sub(before.msec()) <= after.msec().wrapping_sub(before.msec()));
    }

    #[test]
    fn a_key_event_carries_the_full_time() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        state.seats.seat0.keyboard_focus =
            Some(fake_focus(ClientId::from_raw(7), WlSurfaceId::from(10)));

        handle_keyboard_key_at(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            30,
            1,
            PRECISE,
        );
        handle_keyboard_key(&mut state, &mut dispatcher, crate::seats::SeatId::SEAT0, 31, 1, 77);

        assert!(client_got(&dispatcher, 7, |event| matches!(
            event,
            SeatClientEvent::KeyboardKey { key: 30, time, .. } if *time == PRECISE
        )));
        assert!(client_got(&dispatcher, 7, |event| matches!(
            event,
            SeatClientEvent::KeyboardKey { key: 31, time, .. } if *time == InputTime::from_msec(77)
        )));
    }

    #[test]
    fn a_motion_keeps_the_usec_only_when_it_matches_the_msec() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let _client = pointer_on_surface(&mut state);

        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            1.0,
            0.0,
            1.0,
            0.0,
            5_000_123,
            5_000_123_456,
        );
        handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            1.0,
            0.0,
            1.0,
            0.0,
            77,
            5_000_123_456,
        );

        assert!(client_got(&dispatcher, 3, |event| matches!(
            event,
            SeatClientEvent::PointerMotion { time, .. } if *time == PRECISE
        )));
        assert!(client_got(&dispatcher, 3, |event| matches!(
            event,
            SeatClientEvent::PointerMotion { time, .. } if *time == InputTime::from_msec(77)
        )));
    }

    #[test]
    fn a_button_carries_the_full_time() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let _client = pointer_on_surface(&mut state);

        handle_pointer_button_at(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            0x111,
            1,
            PRECISE,
        );

        assert!(client_got(&dispatcher, 3, |event| matches!(
            event,
            SeatClientEvent::PointerButton { button: 0x111, state: 1, time, .. } if *time == PRECISE
        )));
    }
}

#[cfg(test)]
mod implicit_pointer_grab_tests {
    use {
        super::{begin_popup_grab, handle_pointer_button, handle_pointer_motion, SeatClientEvent},
        crate::{
            clients::{Client, ClientAction, ClientId, Resolved},
            input::SurfaceFocus,
            protocol_generated::{WlSurfaceId, XdgPopupId},
            runner::Dispatcher,
            seats::SeatId,
            session_lock::SessionLockPhase,
            state::{ObjectId, State},
            test_support::{state_for_tests, test_client_and_dispatcher},
            wayland_objects::wl_surface::WlSurface,
        },
    };

    const FIRST: u64 = 3;
    const SECOND: u64 = 4;

    fn got(
        dispatcher: &Dispatcher,
        client: u64,
        wanted: impl Fn(&SeatClientEvent) -> bool,
    ) -> bool {
        dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId::from_raw(client),
            |action| matches!(action, ClientAction::SeatEvent { seat: _, event } if wanted(event)),
        )
    }

    /// A mapped 100x80 root surface of `client` with its left edge at `x`.
    fn map_surface(
        state: &mut State,
        client: &mut Client,
        id: u32,
        x: i32,
    ) -> Resolved<WlSurfaceId> {
        let (surface, _) = client
            .insert_object(state, WlSurface::new(WlSurfaceId::from(id), client.client_id(), 6));
        surface
            .try_ref_mut(state)
            .unwrap()
            .test_map(ObjectId::from(id as usize), x, 0, 100, 80);
        state.register_root_surface(surface);
        crate::test_support::mark_test_xwayland_shown(state, surface);
        surface
    }

    struct Scene {
        state: State,
        dispatcher: Dispatcher,
        first_client: Client,
        /// Client `FIRST`, at x 0..100.
        first: Resolved<WlSurfaceId>,
        /// Client `SECOND`, at x 200..300.
        second: Resolved<WlSurfaceId>,
    }

    /// Two windows of two clients side by side, the pointer at (10, 12) on the first.
    fn scene() -> Scene {
        let mut state = state_for_tests();
        let (mut first_client, _) = test_client_and_dispatcher(FIRST);
        let (mut second_client, _) = test_client_and_dispatcher(SECOND);
        let first = map_surface(&mut state, &mut first_client, 40, 0);
        let second = map_surface(&mut state, &mut second_client, 41, 200);
        state.seats.seat0.pointer_pos = (10.0, 12.0);
        Scene {
            state,
            dispatcher: Dispatcher::default(),
            first_client,
            first,
            second,
        }
    }

    fn press(scene: &mut Scene) {
        handle_pointer_button(&mut scene.state, &mut scene.dispatcher, SeatId::SEAT0, 0x110, 1, 10);
    }

    fn release(scene: &mut Scene) {
        handle_pointer_button(&mut scene.state, &mut scene.dispatcher, SeatId::SEAT0, 0x110, 0, 30);
    }

    fn move_by(scene: &mut Scene, dx: f64) {
        handle_pointer_motion(
            &mut scene.state,
            &mut scene.dispatcher,
            SeatId::SEAT0,
            dx,
            0.0,
            dx,
            0.0,
            20,
            20_000,
        );
    }

    fn pointer_surface(scene: &Scene) -> Option<Resolved<WlSurfaceId>> {
        scene
            .state
            .seats
            .seat0
            .pointer_focus
            .map(|focus| focus.target.surface)
    }

    #[test]
    fn a_held_button_keeps_the_pointer_on_the_pressed_surface() {
        let mut scene = scene();
        press(&mut scene);
        assert_eq!(pointer_surface(&scene), Some(scene.first));

        // Over the second window with the button down: the first keeps the
        // pointer and gets the motion in its own coordinates, outside its bounds.
        move_by(&mut scene, 205.0);
        assert_eq!(pointer_surface(&scene), Some(scene.first));
        assert!(!got(&scene.dispatcher, FIRST, |event| matches!(
            event,
            SeatClientEvent::PointerLeave { .. }
        )));
        assert!(!got(&scene.dispatcher, SECOND, |_| true));
        assert!(got(&scene.dispatcher, FIRST, |event| matches!(
            event,
            SeatClientEvent::PointerMotion { x, y, .. } if *x == 215.0 && *y == 12.0
        )));

        // The release goes to the pressed surface, then focus follows the pointer.
        release(&mut scene);
        assert!(got(&scene.dispatcher, FIRST, |event| matches!(
            event,
            SeatClientEvent::PointerButton { button: 0x110, state: 0, .. }
        )));
        assert!(got(&scene.dispatcher, FIRST, |event| matches!(
            event,
            SeatClientEvent::PointerLeave { .. }
        )));
        assert!(got(&scene.dispatcher, SECOND, |event| matches!(
            event,
            SeatClientEvent::PointerEnter { .. }
        )));
        assert!(!got(&scene.dispatcher, SECOND, |event| matches!(
            event,
            SeatClientEvent::PointerButton { .. }
        )));
        assert_eq!(pointer_surface(&scene), Some(scene.second));
        assert!(scene.state.seats.seat0.implicit_pointer_grab.is_none());
    }

    #[test]
    fn the_grab_lasts_until_the_last_button_is_released() {
        let mut scene = scene();
        press(&mut scene);
        handle_pointer_button(&mut scene.state, &mut scene.dispatcher, SeatId::SEAT0, 0x111, 1, 11);
        release(&mut scene);
        move_by(&mut scene, 205.0);
        assert_eq!(pointer_surface(&scene), Some(scene.first));

        handle_pointer_button(&mut scene.state, &mut scene.dispatcher, SeatId::SEAT0, 0x111, 0, 31);
        assert!(got(&scene.dispatcher, FIRST, |event| matches!(
            event,
            SeatClientEvent::PointerButton { button: 0x111, state: 0, .. }
        )));
        assert_eq!(pointer_surface(&scene), Some(scene.second));
    }

    #[test]
    fn a_press_on_no_surface_does_not_grab() {
        let mut scene = scene();
        move_by(&mut scene, 140.0);
        assert_eq!(pointer_surface(&scene), None);
        press(&mut scene);
        assert!(scene.state.seats.seat0.implicit_pointer_grab.is_none());

        move_by(&mut scene, 65.0);
        assert_eq!(pointer_surface(&scene), Some(scene.second));
        release(&mut scene);
        assert_eq!(pointer_surface(&scene), Some(scene.second));
    }

    #[test]
    fn unmapping_the_pressed_surface_ends_the_grab() {
        let mut scene = scene();
        press(&mut scene);
        scene
            .first
            .try_ref_mut(&mut scene.state)
            .unwrap()
            .test_clear_committed_buffer();

        move_by(&mut scene, 205.0);
        assert!(scene.state.seats.seat0.implicit_pointer_grab.is_none());
        assert_eq!(pointer_surface(&scene), Some(scene.second));
    }

    #[test]
    fn a_client_that_goes_away_takes_its_grab_with_it() {
        let mut scene = scene();
        press(&mut scene);
        let _ = scene
            .state
            .seats
            .seat0
            .remove_client(scene.first_client.client_id());
        assert!(scene.state.seats.seat0.implicit_pointer_grab.is_none());
    }

    #[test]
    fn the_session_lock_takes_the_pointer_from_the_grab() {
        let mut scene = scene();
        press(&mut scene);
        scene
            .state
            .session_lock
            .set_phase_for_tests(SessionLockPhase::Locking);

        move_by(&mut scene, 20.0);
        assert_eq!(pointer_surface(&scene), None);
        assert!(scene.state.seats.seat0.implicit_pointer_grab.is_none());
        assert!(got(&scene.dispatcher, FIRST, |event| matches!(
            event,
            SeatClientEvent::PointerLeave { .. }
        )));
    }

    #[test]
    fn a_popup_grab_still_moves_the_pointer_between_its_client_surfaces() {
        let mut scene = scene();
        // A popup of the first client at x 400..500, opened by the press.
        let popup = map_surface(&mut scene.state, &mut scene.first_client, 42, 400);
        press(&mut scene);
        begin_popup_grab(
            &mut scene.state,
            &mut scene.dispatcher,
            SeatId::SEAT0,
            ClientId::from_raw(FIRST),
            Resolved::new(ClientId::from_raw(FIRST), XdgPopupId::from(60), ObjectId::from(60usize)),
            popup,
        );

        // Button still down: the popup is entered, as press-drag-release needs.
        move_by(&mut scene, 400.0);
        assert_eq!(pointer_surface(&scene), Some(popup));
        // Over another client the pointer returns to the pressed surface.
        move_by(&mut scene, -200.0);
        assert_eq!(pointer_surface(&scene), Some(scene.first));
        assert!(!got(&scene.dispatcher, SECOND, |_| true));
        assert_eq!(
            scene.state.seats.seat0.implicit_pointer_grab,
            Some(SurfaceFocus::new(scene.first))
        );
    }

    #[test]
    fn center_unpositioned_pointers_centers_on_first_enabled_output_once() {
        let mut state = state_for_tests();
        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(1usize));
        let mut disabled =
            crate::test_support::test_output_with_crtc_name(backend, 1, 0, 0, 800, 600);
        disabled.enabled = false;
        let disabled_id = state.insert_output(disabled);
        let first_id = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 2, 100, 200, 1200, 800,
        ));
        let second_id = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 3, 1300, 200, 1000, 600,
        ));

        super::center_unpositioned_pointers(&mut state, &[disabled_id, first_id]);
        assert_eq!(state.seats.seat0.pointer_position(), (700.0, 600.0));

        // Hotplugging another output must not re-warp an already positioned pointer.
        super::center_unpositioned_pointers(&mut state, &[second_id]);
        assert_eq!(state.seats.seat0.pointer_position(), (700.0, 600.0));
    }

    #[test]
    fn center_unpositioned_pointers_respects_prior_motion() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(1usize));
        let output_id = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 1, 0, 0, 1000, 600,
        ));

        super::handle_pointer_motion(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            12.0,
            34.0,
            12.0,
            34.0,
            1,
            1_000,
        );
        assert_eq!(state.seats.seat0.pointer_position(), (12.0, 34.0));

        super::center_unpositioned_pointers(&mut state, &[output_id]);
        assert_eq!(state.seats.seat0.pointer_position(), (12.0, 34.0));
    }
}

#[cfg(test)]
mod tests {
    use {
        super::MAX_TRACKED_SERIAL_RANGES,
        crate::{clients::ClientId, test_support::state_for_tests},
    };

    #[test]
    fn record_client_serial_preserves_order_and_merges_out_of_order_serials() {
        let mut state = state_for_tests();
        let seat = &mut state.seats.seat0;
        let client = ClientId::from_raw(1);

        // Out-of-order consecutive insert: N+1 then N.
        seat.record_client_serial(client, 101);
        seat.record_client_serial(client, 100);
        assert!(seat.validate_client_serial(client, 100));
        assert!(seat.validate_client_serial(client, 101));

        // Disjoint older gap filled out of order: N-5, N-3, then N-4.
        seat.record_client_serial(client, 95);
        seat.record_client_serial(client, 97);
        seat.record_client_serial(client, 96);
        for s in [95, 96, 97, 100, 101] {
            assert!(seat.validate_client_serial(client, s));
        }
        assert!(!seat.validate_client_serial(client, 98));
        assert!(!seat.validate_client_serial(client, 99));

        // Wrap-around across u32::MAX -> 0.
        let wrap_client = ClientId::from_raw(2);
        seat.record_client_serial(wrap_client, 1);
        seat.record_client_serial(wrap_client, u32::MAX - 1);
        seat.record_client_serial(wrap_client, 0);
        seat.record_client_serial(wrap_client, u32::MAX);
        for s in [u32::MAX - 1, u32::MAX, 0, 1] {
            assert!(seat.validate_client_serial(wrap_client, s));
        }
        assert!(!seat.validate_client_serial(wrap_client, u32::MAX - 2));
        assert!(!seat.validate_client_serial(wrap_client, 2));

        // Full-buffer (MAX_TRACKED_SERIAL_RANGES) eviction:
        // An even-older serial is ignored without evicting retained ranges;
        // a newer serial evicts only the oldest range.
        let evict_client = ClientId::from_raw(3);
        for i in 0..MAX_TRACKED_SERIAL_RANGES {
            seat.record_client_serial(evict_client, 100 + (i as u32) * 2);
        }
        seat.record_client_serial(evict_client, 50);
        assert!(!seat.validate_client_serial(evict_client, 50));
        assert!(seat.validate_client_serial(evict_client, 100));

        let newest = 100 + (MAX_TRACKED_SERIAL_RANGES as u32) * 2;
        seat.record_client_serial(evict_client, newest);
        assert!(!seat.validate_client_serial(evict_client, 100));
        assert!(seat.validate_client_serial(evict_client, 102));
        assert!(seat.validate_client_serial(evict_client, newest));
    }

    #[test]
    fn pointer_motion_batch_emits_each_relative_motion_and_coalesces_focus_and_outputs() {
        use {
            super::{
                apply_pointer_motion_step, finish_pointer_motion_batch, InputTime,
                PointerMotionStepOutcome, SeatClientEvent,
            },
            crate::{
                clients::{ClientAction, ClientId},
                input::{SurfaceFocus, SurfaceFocusPick, SurfaceRect},
                protocol_generated::{
                    WlPointerId, WlSurfaceId, ZwpInputTimestampsV1Id, ZwpRelativePointerV1Id,
                },
                runner::Model,
                scheduler::{output_scheduler_id, OutputSchedulerAction, RequestFrameReason},
                seats::SeatId,
                state::ObjectId,
                test_support::{
                    mark_test_xwayland_shown, state_for_tests, test_client_and_dispatcher,
                    test_output_drm0_wh,
                },
                wayland_objects::{
                    wl_pointer::WlPointer,
                    wl_surface::WlSurface,
                    zwp_input_timestamps_v1::{TimestampsTarget, ZwpInputTimestampsV1},
                    zwp_relative_pointer_v1::ZwpRelativePointerV1,
                },
            },
        };

        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(400, 300));
        let (mut client, mut dispatcher) = test_client_and_dispatcher(7);
        let (surface, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(40), ClientId::from_raw(7), 6),
        );
        surface
            .try_ref_mut(&mut state)
            .unwrap()
            .test_map(ObjectId::from(40usize), 0, 0, 400, 300);
        state.register_root_surface(surface);
        mark_test_xwayland_shown(&mut state, surface);

        let (pointer, _) =
            client.insert_object(&mut state, WlPointer::new(WlPointerId::from(5), 9));
        state.seats.seat0.register_pointer(pointer);
        let (relative, _) = client.insert_object(
            &mut state,
            ZwpRelativePointerV1::new(ZwpRelativePointerV1Id::from(7), pointer),
        );
        state
            .seats
            .seat0
            .register_relative_pointer(pointer, relative);
        let (stamps, _) = client.insert_object(
            &mut state,
            ZwpInputTimestampsV1::new(
                ZwpInputTimestampsV1Id::from(20),
                TimestampsTarget::Pointer(pointer),
            ),
        );
        state
            .seats
            .seat0
            .input_timestamps
            .add_pointer(pointer, stamps);

        state.seats.seat0.pointer_pos = (10.0, 10.0);
        state.seats.seat0.pointer_focus = Some(SurfaceFocusPick {
            target: SurfaceFocus::new(surface),
            rect: SurfaceRect { x: 0, y: 0, width: 400, height: 300 },
        });

        let steps = [
            (5.0, 2.0, 4.5, 1.5, 5_000_100, 5_000_100_111),
            (7.0, -1.0, 6.5, -0.5, 5_000_110, 5_000_110_222),
            (3.0, 4.0, 2.5, 3.5, 5_000_123, 5_000_123_456),
        ];
        let mut points = Vec::new();
        let mut last_time = InputTime::default();
        for (idx, (dx, dy, dx_u, dy_u, msec, usec)) in steps.into_iter().enumerate() {
            let outcome = apply_pointer_motion_step(
                &mut state,
                &mut dispatcher,
                SeatId::SEAT0,
                dx,
                dy,
                dx_u,
                dy_u,
                msec,
                usec,
            );
            let PointerMotionStepOutcome::Moved(step) = outcome else {
                panic!("expected Moved outcome for step {idx}");
            };
            if idx == 0 {
                points.push(step.old_pos);
            }
            points.push(step.new_pos);
            last_time = step.input_time;
        }

        assert_eq!(points, vec![(10.0, 10.0), (15.0, 12.0), (22.0, 11.0), (25.0, 15.0)]);

        let mut relative_events = Vec::new();
        dispatcher.test_for_each_queued_action::<ClientAction>(|action| {
            if let ClientAction::SeatEvent {
                seat: _,
                event:
                    SeatClientEvent::RelativePointerMotion {
                        utime_hi,
                        utime_lo,
                        dx,
                        dy,
                        dx_unaccel,
                        dy_unaccel,
                    },
            } = action
            {
                let utime = (u64::from(*utime_hi) << 32) | u64::from(*utime_lo);
                relative_events.push((utime, *dx, *dy, *dx_unaccel, *dy_unaccel));
            }
        });
        assert_eq!(
            relative_events,
            vec![
                (5_000_100_111, 5.0, 2.0, 4.5, 1.5),
                (5_000_110_222, 7.0, -1.0, 6.5, -0.5),
                (5_000_123_456, 3.0, 4.0, 2.5, 3.5),
            ]
        );
        assert_eq!(
            dispatcher.test_count_queued_action::<ClientAction>(|action| matches!(
                action,
                ClientAction::SeatEvent { seat: _, event: SeatClientEvent::PointerMotion { .. } }
            )),
            0
        );
        assert_eq!(
            dispatcher.test_count_queued_action::<OutputSchedulerAction>(|action| matches!(
                action,
                OutputSchedulerAction::RequestFrame { .. }
            )),
            0
        );

        finish_pointer_motion_batch(&mut state, &mut dispatcher, SeatId::SEAT0, last_time, &points);

        let mut pointer_motions = Vec::new();
        dispatcher.test_for_each_queued_action::<ClientAction>(|action| {
            if let ClientAction::SeatEvent {
                seat: _,
                event: SeatClientEvent::PointerMotion { time, x, y },
            } = action
            {
                pointer_motions.push((*time, *x, *y));
            }
        });
        assert_eq!(pointer_motions, vec![(InputTime::from_usec(5_000_123_456), 25.0, 15.0)]);
        let mut request_count = 0usize;
        dispatcher.test_matching_actions_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output_id),
            |action| {
                if matches!(
                    action,
                    OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::CursorOnly }
                ) {
                    request_count += 1;
                }
            },
        );
        assert_eq!(request_count, 1);

        // Verify the coalesced PointerMotion preserves microsecond InputTime precision on
        // zwp_input_timestamps_v1.timestamp right before wl_pointer.motion.
        for action in
            dispatcher.test_take_actions_for::<ClientAction, ClientId>(ClientId::from_raw(7))
        {
            if matches!(
                action,
                ClientAction::SeatEvent { event: SeatClientEvent::PointerMotion { .. }, .. }
            ) {
                client.process(&mut state, action, &mut dispatcher).unwrap();
            }
        }
        let mut wire_messages: Vec<Vec<u32>> = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            wire_messages.push(
                event
                    .buffer
                    .chunks_exact(4)
                    .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                    .collect(),
            );
        });
        assert_eq!(wire_messages.len(), 2);
        assert_eq!(wire_messages[0], vec![20, 20 << 16, 0, 5000, 123_456_000]);
        assert_eq!(wire_messages[1][0], 5);
        assert_eq!(wire_messages[1][1] & 0xffff, 2); // wl_pointer.motion
        assert_eq!(wire_messages[1][2], 5_000_123);
    }

    #[test]
    fn pointer_motion_batch_schedules_all_traversed_outputs_across_three_monitors() {
        use {
            super::{
                apply_pointer_motion_step, finish_pointer_motion_batch, PointerMotionStepOutcome,
            },
            crate::{
                runner::Dispatcher,
                scheduler::{output_scheduler_id, OutputSchedulerAction, RequestFrameReason},
                seats::SeatId,
                test_support::{state_for_tests, test_output_drm1_crtc},
            },
        };

        let mut state = state_for_tests();
        let out1 = state.insert_output(test_output_drm1_crtc(1, 0, 0, 1000, 1000));
        let out2 = state.insert_output(test_output_drm1_crtc(2, 1000, 0, 1000, 1000));
        let out3 = state.insert_output(test_output_drm1_crtc(3, 2000, 0, 1000, 1000));
        let mut dispatcher = Dispatcher::default();

        state.seats.seat0.pointer_pos = (500.0, 500.0);
        let PointerMotionStepOutcome::Moved(step1) = apply_pointer_motion_step(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            1000.0,
            0.0,
            1000.0,
            0.0,
            10,
            10_000,
        ) else {
            panic!("expected step1 Moved");
        };
        let PointerMotionStepOutcome::Moved(step2) = apply_pointer_motion_step(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            1000.0,
            0.0,
            1000.0,
            0.0,
            11,
            11_000,
        ) else {
            panic!("expected step2 Moved");
        };

        let points = [step1.old_pos, step1.new_pos, step2.new_pos];
        assert_eq!(points, [(500.0, 500.0), (1500.0, 500.0), (2500.0, 500.0)]);

        finish_pointer_motion_batch(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            step2.input_time,
            &points,
        );

        for output in [out1, out2, out3] {
            let mut request_count = 0usize;
            dispatcher.test_matching_actions_for::<OutputSchedulerAction, _>(
                output_scheduler_id(output),
                |action| {
                    if matches!(
                        action,
                        OutputSchedulerAction::RequestFrame {
                            reason: RequestFrameReason::CursorOnly
                        }
                    ) {
                        request_count += 1;
                    }
                },
            );
            assert_eq!(request_count, 1, "expected RequestFrame on traversed output {output:?}");
        }
    }

    #[test]
    fn seat0_cursor_motion_does_not_bump_scene_dirty_gen_while_dnd_and_damage_do() {
        use {
            super::{finish_pointer_motion_batch, InputTime},
            crate::{
                clients::{Client, ClientId, Resolved},
                drm::request_outputs_for_points,
                protocol_generated::WlSurfaceId,
                runner::Dispatcher,
                scheduler::{output_scheduler_id, OutputSchedulerAction, RequestFrameReason},
                seats::{create_seat, SeatId, SeatOrigin},
                state::{DragPhase, DragSource, DragState, ObjectId},
                test_support::{state_for_tests, test_output_drm0_wh},
                wayland_objects::wl_surface::WlSurface,
            },
        };

        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(400, 300));
        let mut dispatcher = Dispatcher::default();
        let gen0 = state.outputs[output_id].scene_dirty_gen();
        assert_eq!(gen0, 1);

        // Pure seat0 cursor motion dispatches CursorOnly and leaves scene_dirty_gen unchanged.
        state.seats.seat0.pointer_pos = (10.0, 10.0);
        state.seats.seat0.set_default_cursor();
        finish_pointer_motion_batch(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            InputTime::from_msec(100),
            &[(10.0, 10.0), (20.0, 20.0)],
        );
        assert_eq!(state.outputs[output_id].scene_dirty_gen(), gen0);
        let actions = dispatcher
            .test_take_actions_for::<OutputSchedulerAction, _>(output_scheduler_id(output_id));
        assert!(actions.iter().any(|action| matches!(
            action,
            OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::CursorOnly }
        )));
        assert!(!actions.iter().any(|action| matches!(
            action,
            OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage }
        )));

        // Seat0 motion while dragging a DnD icon must bump scene_dirty_gen and request Damage.
        let client_id = ClientId::from_raw(60);
        let mut client = Client::new_for_tests(client_id);
        let (icon, _) =
            client.insert_object(&mut state, WlSurface::new(WlSurfaceId::from(31), client_id, 6));
        icon.ref_mut(&mut state)
            .test_map(ObjectId::from(531usize), 0, 0, 20, 20);
        state.seats.seat0.set_active_drag(DragState {
            source: DragSource::None { initiator_client_id: client_id },
            origin_surface: Resolved::new(
                client_id,
                WlSurfaceId::from(30),
                ObjectId::from(30usize),
            ),
            icon_surface: Some(icon),
            target: None,
            negotiation: Default::default(),
            phase: DragPhase::Dragging,
        });
        finish_pointer_motion_batch(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            InputTime::from_msec(110),
            &[(20.0, 20.0), (30.0, 30.0)],
        );
        let gen1 = state.outputs[output_id].scene_dirty_gen();
        assert!(gen1 > gen0);
        let actions = dispatcher
            .test_take_actions_for::<OutputSchedulerAction, _>(output_scheduler_id(output_id));
        assert!(actions.iter().any(|action| matches!(
            action,
            OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage }
        )));

        // Secondary-seat cursor motion must bump scene_dirty_gen and request Damage.
        let seat1 = create_seat(&mut state, &mut dispatcher, "seat1", SeatOrigin::Config).unwrap();
        state.seats[seat1].pointer_pos = (40.0, 40.0);
        state.seats[seat1].set_default_cursor();
        finish_pointer_motion_batch(
            &mut state,
            &mut dispatcher,
            seat1,
            InputTime::from_msec(120),
            &[(40.0, 40.0), (50.0, 50.0)],
        );
        let gen2 = state.outputs[output_id].scene_dirty_gen();
        assert!(gen2 > gen1);
        let actions = dispatcher
            .test_take_actions_for::<OutputSchedulerAction, _>(output_scheduler_id(output_id));
        assert!(actions.iter().any(|action| matches!(
            action,
            OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage }
        )));

        // Explicit damage and force_output_redraw both advance scene_dirty_gen.
        request_outputs_for_points(&state, [(60.0, 60.0)], &mut dispatcher);
        let gen3 = state.outputs[output_id].scene_dirty_gen();
        assert!(gen3 > gen2);
        state.force_output_redraw(output_id);
        assert!(state.outputs[output_id].scene_dirty_gen() > gen3);
    }
}
