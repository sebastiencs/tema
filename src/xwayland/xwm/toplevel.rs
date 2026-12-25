//! The compositor-side role object for one managed X window.
//!
//! It lives in `state.objects` and implements [`Toplevel`](crate::window::Toplevel).
//! No client maps it, so it does not implement `WaylandObject`.

use crate::{
    object::Object,
    runner::Dispatcher,
    window::{InteractiveSizeConstraints, Toplevel, ToplevelDecorationMode, WindowId},
    wire_scale::WireScale,
    x11::{Atom, Atoms, Window},
    xwayland::XwaylandAction,
};

use super::{props::WindowProps, WmEvent};

/// ICCCM `WM_NORMAL_HINTS` flag for a usable minimum size.
const P_MIN_SIZE: u32 = 1 << 4;
/// ICCCM `WM_NORMAL_HINTS` flag for a usable maximum size.
const P_MAX_SIZE: u32 = 1 << 5;
const HINT_FLAGS: usize = 0;
const HINT_MIN_WIDTH: usize = 5;
const HINT_MIN_HEIGHT: usize = 6;
const HINT_MAX_WIDTH: usize = 7;
const HINT_MAX_HEIGHT: usize = 8;

/// Role object of one managed X window.
pub(crate) struct XToplevel {
    window: WindowId,
    x_window: Window,
    run: u64,
    title: String,
    app_id: String,
    parent: Option<WindowId>,
    /// Minimum content size in logical pixels. Raw ICCCM hints stay on
    /// `WindowProps`; the fixed-size float rule compares those raw values.
    min_size: Option<(i32, i32)>,
    /// Maximum content size in logical pixels.
    max_size: Option<(i32, i32)>,
    maximized: bool,
    fullscreen_requested: bool,
    accepts_focus: bool,
    pid: Option<u32>,
}

impl XToplevel {
    pub(super) fn new(window: WindowId, x_window: Window, run: u64) -> Self {
        Self {
            window,
            x_window,
            run,
            title: String::new(),
            app_id: String::new(),
            parent: None,
            min_size: None,
            max_size: None,
            maximized: false,
            fullscreen_requested: false,
            accepts_focus: true,
            pid: None,
        }
    }

    pub(super) fn set_pid(&mut self, pid: Option<u32>) {
        self.pid = pid;
    }

    /// Copies the fields the layout reads. Size hints are stored in logical
    /// pixels. Returns whether the logical minimum size changed.
    pub(super) fn refresh(
        &mut self,
        props: &WindowProps,
        parent: Option<WindowId>,
        atoms: &Atoms,
        scale: WireScale,
    ) -> bool {
        self.title = props.title.clone().unwrap_or_default();
        self.app_id = props.class.clone().unwrap_or_default();
        self.parent = parent;
        self.maximized = props.maximized_vert && props.maximized_horz;
        self.fullscreen_requested = props.fullscreen;
        self.accepts_focus = accepts_focus(props, atoms);
        let previous_min = self.min_size;
        let raw_min = hinted_size(&props.normal_hints, P_MIN_SIZE, HINT_MIN_WIDTH, HINT_MIN_HEIGHT);
        let raw_max = hinted_size(&props.normal_hints, P_MAX_SIZE, HINT_MAX_WIDTH, HINT_MAX_HEIGHT);
        self.min_size = raw_min
            .map(|(width, height)| (scale.size_to_logical(width), scale.size_to_logical(height)));
        self.max_size = raw_max.map(|(width, height)| {
            let min_width = self.min_size.map(|size| size.0).unwrap_or(0);
            let min_height = self.min_size.map(|size| size.1).unwrap_or(0);
            (
                scale.max_size_to_logical(width, min_width),
                scale.max_size_to_logical(height, min_height),
            )
        });
        previous_min != self.min_size
    }
}

/// A window takes keyboard focus on click when it has an input model and its type is not one
/// that only decorates a pointer action.
fn accepts_focus(props: &WindowProps, atoms: &Atoms) -> bool {
    let takes_input = props.input_hint || props.protocols.contains(&atoms.WM_TAKE_FOCUS);
    let never_focus = props
        .window_types
        .iter()
        .any(|ty| never_focus_type(*ty, atoms));
    takes_input && !never_focus
}

fn never_focus_type(atom: Atom, atoms: &Atoms) -> bool {
    atom == atoms._NET_WM_WINDOW_TYPE_COMBO
        || atom == atoms._NET_WM_WINDOW_TYPE_DND
        || atom == atoms._NET_WM_WINDOW_TYPE_DROPDOWN_MENU
        || atom == atoms._NET_WM_WINDOW_TYPE_MENU
        || atom == atoms._NET_WM_WINDOW_TYPE_NOTIFICATION
        || atom == atoms._NET_WM_WINDOW_TYPE_POPUP_MENU
        || atom == atoms._NET_WM_WINDOW_TYPE_SPLASH
        || atom == atoms._NET_WM_WINDOW_TYPE_TOOLTIP
        || atom == atoms._NET_WM_WINDOW_TYPE_UTILITY
}

/// A size pair from `WM_NORMAL_HINTS` when the flag is set and both values are positive.
fn hinted_size(
    hints: &[u32],
    flag: u32,
    width_index: usize,
    height_index: usize,
) -> Option<(i32, i32)> {
    if hints.get(HINT_FLAGS).copied().unwrap_or(0) & flag == 0 {
        return None;
    }
    let width = i32::try_from(*hints.get(width_index)?).ok()?;
    let height = i32::try_from(*hints.get(height_index)?).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

impl Toplevel for XToplevel {
    fn window(&self) -> WindowId {
        self.window
    }

    fn title(&self) -> &str {
        &self.title
    }

    fn app_id(&self) -> &str {
        &self.app_id
    }

    fn parent_window(&self) -> Option<WindowId> {
        self.parent
    }

    fn size_constraints(&self) -> InteractiveSizeConstraints {
        InteractiveSizeConstraints::new(self.min_size, self.max_size)
    }

    fn minimum_size(&self) -> Option<(i32, i32)> {
        self.min_size
    }

    fn is_maximized(&self) -> bool {
        self.maximized
    }

    fn is_fullscreen_requested(&self) -> bool {
        self.fullscreen_requested
    }

    fn decoration_mode(&self) -> ToplevelDecorationMode {
        ToplevelDecorationMode::ServerSide
    }

    fn accepts_keyboard_focus(&self) -> bool {
        self.accepts_focus
    }

    fn request_close(&self, dispatcher: &mut Dispatcher) {
        dispatcher.dispatch(XwaylandAction::Wm {
            run: self.run,
            event: WmEvent::Close { window: self.x_window },
        });
    }

    fn is_xwayland(&self) -> bool {
        true
    }

    fn xwayland_pid(&self) -> Option<u32> {
        self.pid
    }

    fn request_xwayland_ping(&self, serial: u32, dispatcher: &mut Dispatcher) {
        dispatcher.dispatch(XwaylandAction::Wm {
            run: self.run,
            event: WmEvent::Ping { window: self.x_window, serial },
        });
    }

    fn request_xwayland_kill(&self, dispatcher: &mut Dispatcher) {
        dispatcher.dispatch(XwaylandAction::Wm {
            run: self.run,
            event: WmEvent::Kill { window: self.x_window },
        });
    }

    fn interactive_resize(&self, dispatcher: &mut Dispatcher, size: (i32, i32), resizing: bool) {
        dispatcher.dispatch(XwaylandAction::Wm {
            run: self.run,
            event: WmEvent::Resize {
                window: self.x_window,
                width: size.0,
                height: size.1,
                resizing,
            },
        });
    }

    fn position_changed(&self, dispatcher: &mut Dispatcher) {
        dispatcher.dispatch(XwaylandAction::Reconfigure);
    }

    fn set_requested_fullscreen(&mut self, _fullscreen: bool) {}
}

impl Object for XToplevel {
    fn as_toplevel(&self) -> Option<&dyn Toplevel> {
        Some(self)
    }

    fn as_toplevel_mut(&mut self) -> Option<&mut dyn Toplevel> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            runner::Dispatcher,
            test_support::state_for_tests,
            x11::{Atom, Atoms, NAMES},
        },
    };

    fn test_atoms() -> Atoms {
        let values: Vec<Atom> = (0..NAMES.len() as u32).map(Atom).collect();
        Atoms::from_interned(&values)
    }

    fn sized_hints(flags: u32, min: (u32, u32), max: (u32, u32)) -> Vec<u32> {
        vec![flags, 0, 0, 0, 0, min.0, min.1, max.0, max.1]
    }

    #[test]
    fn refresh_maps_title_class_state_and_size_hints() {
        let mut toplevel = XToplevel::new(WindowId::for_tests(3), Window(9), 4);
        let parent = WindowId::for_tests(2);
        let mut props = WindowProps::default();
        props.title = Some("Term".to_string());
        props.class = Some("XTerm".to_string());
        props.maximized_vert = true;
        props.maximized_horz = true;
        props.fullscreen = true;
        props.normal_hints = sized_hints(P_MIN_SIZE | P_MAX_SIZE, (80, 40), (800, 600));

        let atoms = test_atoms();
        assert!(toplevel.refresh(&props, Some(parent), &atoms, WireScale::ONE));
        assert!(!toplevel.refresh(&props, Some(parent), &atoms, WireScale::ONE));
        assert!(toplevel.accepts_keyboard_focus());
        assert_eq!(toplevel.window(), WindowId::for_tests(3));
        assert_eq!(toplevel.title(), "Term");
        assert_eq!(toplevel.app_id(), "XTerm");
        assert_eq!(toplevel.parent_window(), Some(parent));
        assert!(toplevel.is_maximized());
        assert!(toplevel.is_fullscreen_requested());
        assert_eq!(toplevel.minimum_size(), Some((80, 40)));
        assert_eq!(toplevel.size_constraints().clamp(10, 10), (80, 40));
        assert_eq!(toplevel.size_constraints().clamp(900, 700), (800, 600));
        assert_eq!(toplevel.decoration_mode(), ToplevelDecorationMode::ServerSide);
    }

    #[test]
    fn refresh_divides_size_hints_by_the_wire_scale() {
        let mut toplevel = XToplevel::new(WindowId::for_tests(3), Window(9), 4);
        let mut props = WindowProps::default();
        props.normal_hints = sized_hints(P_MIN_SIZE | P_MAX_SIZE, (400, 300), (801, 601));

        toplevel.refresh(&props, None, &test_atoms(), WireScale::new(2));

        assert_eq!(toplevel.minimum_size(), Some((200, 150)));
        assert_eq!(toplevel.size_constraints().clamp(1, 1), (200, 150));
        assert_eq!(toplevel.size_constraints().clamp(10_000, 10_000), (400, 300));
    }

    #[test]
    fn refresh_drops_hints_without_flags_or_a_positive_pair() {
        let mut toplevel = XToplevel::new(WindowId::for_tests(1), Window(1), 1);
        let mut props = WindowProps::default();
        props.maximized_vert = true;
        props.normal_hints = sized_hints(0, (80, 40), (800, 600));

        let atoms = test_atoms();
        assert!(!toplevel.refresh(&props, None, &atoms, WireScale::ONE));
        assert_eq!(toplevel.title(), "");
        assert_eq!(toplevel.app_id(), "");
        assert!(toplevel.parent_window().is_none());
        assert!(!toplevel.is_maximized());
        assert!(!toplevel.is_fullscreen_requested());
        assert_eq!(toplevel.minimum_size(), None);
        assert_eq!(toplevel.size_constraints().clamp(900, 700), (900, 700));

        props.normal_hints = vec![P_MIN_SIZE | P_MAX_SIZE, 1, 2];
        let atoms = test_atoms();
        assert!(!toplevel.refresh(&props, None, &atoms, WireScale::ONE));
        assert_eq!(toplevel.minimum_size(), None);
        assert_eq!(toplevel.size_constraints().clamp(900, 700), (900, 700));

        props.normal_hints = sized_hints(P_MIN_SIZE | P_MAX_SIZE, (0, 40), (800, 0));
        let atoms = test_atoms();
        assert!(!toplevel.refresh(&props, None, &atoms, WireScale::ONE));
        assert_eq!(toplevel.minimum_size(), None);
        assert_eq!(toplevel.size_constraints().clamp(900, 700), (900, 700));
    }

    #[test]
    fn refresh_refuses_focus_without_input_or_for_a_never_focus_type() {
        let atoms = test_atoms();
        let mut toplevel = XToplevel::new(WindowId::for_tests(1), Window(1), 1);
        let mut props = WindowProps::default();
        props.input_hint = false;
        toplevel.refresh(&props, None, &atoms, WireScale::ONE);
        assert!(!toplevel.accepts_keyboard_focus());

        props.protocols = vec![atoms.WM_TAKE_FOCUS];
        toplevel.refresh(&props, None, &atoms, WireScale::ONE);
        assert!(toplevel.accepts_keyboard_focus());

        props.input_hint = true;
        props.protocols.clear();
        props.window_types = vec![atoms._NET_WM_WINDOW_TYPE_TOOLTIP];
        toplevel.refresh(&props, None, &atoms, WireScale::ONE);
        assert!(!toplevel.accepts_keyboard_focus());
    }

    #[test]
    fn request_close_queues_the_wm_close() {
        let toplevel = XToplevel::new(WindowId::for_tests(1), Window(12), 7);
        let mut dispatcher = Dispatcher::default();
        toplevel.request_close(&mut dispatcher);

        assert!(dispatcher.test_has_queued_action(|action: &XwaylandAction| {
            matches!(
                action,
                XwaylandAction::Wm { run: 7, event: WmEvent::Close { window } } if *window == Window(12)
            )
        }));
    }

    #[test]
    fn interactive_resize_queues_the_wm_resize() {
        let toplevel = XToplevel::new(WindowId::for_tests(1), Window(12), 7);
        let mut dispatcher = Dispatcher::default();
        toplevel.interactive_resize(&mut dispatcher, (320, 200), true);
        toplevel.interactive_resize(&mut dispatcher, (100, 80), false);

        let mut resizes = Vec::new();
        dispatcher.test_for_each_queued_action(|action: &XwaylandAction| {
            if let XwaylandAction::Wm {
                run: 7,
                event: WmEvent::Resize { window, width, height, resizing },
            } = action
            {
                assert_eq!(*window, Window(12));
                resizes.push((*width, *height, *resizing));
            }
        });
        assert_eq!(resizes, vec![(320, 200, true), (100, 80, false)]);
    }

    #[test]
    fn a_compositor_fullscreen_toggle_leaves_the_client_request() {
        let mut toplevel = XToplevel::new(WindowId::for_tests(1), Window(1), 1);
        let mut props = WindowProps::default();
        props.fullscreen = true;
        toplevel.refresh(&props, None, &test_atoms(), WireScale::ONE);

        toplevel.set_requested_fullscreen(false);
        assert!(toplevel.is_fullscreen_requested());
        toplevel.set_requested_fullscreen(true);
        assert!(toplevel.is_fullscreen_requested());
    }

    #[test]
    fn an_inserted_xtoplevel_is_reached_as_a_toplevel() {
        let mut state = state_for_tests();
        let window = WindowId::for_tests(5);
        let object_id = state.insert_object(XToplevel::new(window, Window(1), 2));

        let toplevel = state
            .objects
            .try_get(object_id)
            .and_then(|object| object.as_toplevel())
            .expect("the inserted object is a toplevel");
        assert_eq!(toplevel.window(), window);
        assert_eq!(toplevel.decoration_mode(), ToplevelDecorationMode::ServerSide);
    }
}
