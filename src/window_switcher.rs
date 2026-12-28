use xkbcommon::xkb;

use crate::{
    capture, ipc, runner::Dispatcher, seats::SeatId, state::State,
    wayland_objects::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
    window::WindowId,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WindowSwitcherSession {
    pub seat: SeatId,
    /// XKB modifier mask of non-Shift trigger modifiers (`0` = no modifier-release auto-commit).
    pub trigger_mods: u32,
    /// Mapped windows in MRU order (newest first).
    pub window_ids: Vec<WindowId>,
    /// Index into `window_ids`.
    pub selected: usize,
    /// Active output name on the triggering seat when the switcher opened.
    pub output: Option<String>,
}

impl WindowSwitcherSession {
    pub(crate) fn selected_window(&self) -> Option<WindowId> {
        self.window_ids.get(self.selected).copied()
    }

    pub(crate) fn to_ipc_state(&self) -> tema_ipc::WindowSwitcherState {
        tema_ipc::WindowSwitcherState {
            active: true,
            selected_id: self.selected_window().map(WindowId::as_u64),
            window_ids: self
                .window_ids
                .iter()
                .copied()
                .map(WindowId::as_u64)
                .collect(),
            output: self.output.clone(),
            current_workspace_index: None,
            include_other_workspaces: false,
        }
    }
}

fn is_modifier_keysym(keysym: u32) -> bool {
    matches!(
        keysym,
        xkb::keysyms::KEY_Shift_L..=xkb::keysyms::KEY_Hyper_R
            | xkb::keysyms::KEY_ISO_Lock..=xkb::keysyms::KEY_ISO_Last_Group_Lock
            | xkb::keysyms::KEY_Mode_switch
            | xkb::keysyms::KEY_Num_Lock
    )
}

pub(crate) fn mru_mapped_window_ids(state: &State, seat: SeatId) -> Vec<WindowId> {
    let mapped = capture::mapped_window_ids(state);
    let mut ordered = Vec::with_capacity(mapped.len());
    if state.seats.contains(seat) {
        for focus in state.seats[seat].keyboard_focus_history() {
            let Some(root) = state.root_surface_for_surface(focus.surface) else {
                continue;
            };
            let Some(window) = state.window_for_root(root) else {
                continue;
            };
            if mapped.contains(&window) && !ordered.contains(&window) {
                ordered.push(window);
            }
        }
    }
    for window in mapped {
        if !ordered.contains(&window) {
            ordered.push(window);
        }
    }
    ordered
}

pub(crate) fn strip_shift_modifier(state: &State, mods: u32) -> u32 {
    let shift_idx = state.xkb.keymap().mod_get_index(xkb::MOD_NAME_SHIFT);
    if shift_idx < u32::BITS {
        mods & !(1u32 << shift_idx)
    } else {
        mods
    }
}

pub(crate) fn open_or_step(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    delta: isize,
    raw_trigger_mods: u32,
) {
    if state.session_lock.input_gated() {
        return;
    }
    if let Some(session) = state.window_switcher.as_mut() {
        if session.seat != seat || session.window_ids.is_empty() {
            return;
        }
        let len = session.window_ids.len() as isize;
        session.selected = (session.selected as isize + delta).rem_euclid(len) as usize;
        ipc::mark_dirty(state, dispatcher);
        return;
    }

    let window_ids = mru_mapped_window_ids(state, seat);
    if window_ids.is_empty() {
        return;
    }
    let selected = if window_ids.len() == 1 {
        0
    } else if delta >= 0 {
        1
    } else {
        window_ids.len() - 1
    };
    let output = state
        .active_output_id_for_seat(seat)
        .and_then(|id| state.outputs.try_get(id))
        .map(|o| o.name.clone());
    state.window_switcher = Some(WindowSwitcherSession {
        seat,
        trigger_mods: strip_shift_modifier(state, raw_trigger_mods),
        window_ids,
        selected,
        output,
    });
    ipc::mark_dirty(state, dispatcher);
}

pub(crate) fn cancel(state: &mut State, dispatcher: &mut Dispatcher) -> Option<SeatId> {
    let session = state.window_switcher.take()?;
    ipc::mark_dirty(state, dispatcher);
    Some(session.seat)
}

pub(crate) fn commit(state: &mut State, dispatcher: &mut Dispatcher) -> bool {
    let Some(session) = state.window_switcher.take() else {
        return false;
    };
    ipc::mark_dirty(state, dispatcher);
    let prev_focused = state.focused_window_for_seat(session.seat);
    let Some(target) = session.selected_window() else {
        return false;
    };
    if prev_focused == Some(target) {
        return false;
    }
    let Some(key) = capture::toplevel_key_for_window(state, target) else {
        return false;
    };
    ZwlrForeignToplevelHandleV1::activate(key, state, dispatcher, session.seat);
    true
}

pub(crate) fn prune_unmapped_window(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    window: WindowId,
) {
    let Some(session) = state.window_switcher.as_mut() else {
        return;
    };
    let Some(idx) = session.window_ids.iter().position(|w| *w == window) else {
        return;
    };
    session.window_ids.remove(idx);
    if session.window_ids.is_empty() {
        state.window_switcher = None;
    } else if idx < session.selected {
        session.selected -= 1;
    } else {
        session.selected = session.selected.min(session.window_ids.len() - 1);
    }
    ipc::mark_dirty(state, dispatcher);
}

pub(crate) fn handle_key(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    key: u32,
    key_state: u32,
) -> bool {
    let Some(trigger_mods) = state
        .window_switcher
        .as_ref()
        .filter(|s| s.seat == seat)
        .map(|s| s.trigger_mods)
    else {
        return false;
    };

    if key_state == 0 {
        if trigger_mods != 0
            && (state.seats[seat].keyboard.modifiers().mods_depressed & trigger_mods) == 0
        {
            return commit(state, dispatcher);
        }
        return true;
    }

    if key_state != 1 {
        return true;
    }

    let keysym = state.seats[seat].keyboard.key_get_one_sym(key).raw();
    if !is_modifier_keysym(keysym) {
        state.seats[seat].intercept_keyboard_key(key);
    }

    match keysym {
        xkb::keysyms::KEY_Escape => {
            cancel(state, dispatcher);
        }
        xkb::keysyms::KEY_Return | xkb::keysyms::KEY_KP_Enter => {
            commit(state, dispatcher);
        }
        xkb::keysyms::KEY_Tab | xkb::keysyms::KEY_Right | xkb::keysyms::KEY_Down => {
            open_or_step(state, dispatcher, seat, 1, 0);
        }
        xkb::keysyms::KEY_ISO_Left_Tab | xkb::keysyms::KEY_Left | xkb::keysyms::KEY_Up => {
            open_or_step(state, dispatcher, seat, -1, 0);
        }
        _ => {}
    }

    true
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            capture,
            clients::{Client, ClientAction, ClientId, Resolved},
            config::RuntimeConfig,
            input::{set_keyboard_focus, SurfaceFocus},
            protocol_generated::{WlSurfaceId, XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            runner::Dispatcher,
            seat::{handle_keyboard_key, quiesce_for_session_pause, SeatClientEvent},
            state::ObjectId,
            test_support::{
                get_toplevel_request, state_for_tests_with_config, test_client_and_dispatcher,
                test_output_drm0_wh,
            },
            wayland_objects::{
                wl_surface::{Role, WlSurface},
                xdg_surface::XdgSurface,
            },
        },
    };

    const KEY_TAB: u32 = 15;
    const KEY_ENTER: u32 = 28;
    const KEY_A: u32 = 30;
    const KEY_ESC: u32 = 1;
    const KEY_LSHIFT: u32 = 42;
    const KEY_LALT: u32 = 56;

    fn switcher_config(state: &State) -> RuntimeConfig {
        RuntimeConfig::parse_for_test(
            r#"
            binds {
                "Alt+Tab" { window-switcher-next; }
                "Alt+Shift+Tab" { window-switcher-prev; }
            }
            "#,
            &state.xkb,
        )
        .unwrap()
    }

    struct TestApp {
        state: State,
        dispatcher: Dispatcher,
        client: Client,
    }

    impl TestApp {
        fn new() -> Self {
            let mut state = state_for_tests_with_config(RuntimeConfig::default());
            state.config = switcher_config(&state);
            state.insert_output(test_output_drm0_wh(1920, 1080));
            let (client, dispatcher) = test_client_and_dispatcher(1);
            Self { state, dispatcher, client }
        }

        fn open_and_map_window(&mut self, base_id: u32) -> (WindowId, Resolved<WlSurfaceId>) {
            let wl_id = WlSurfaceId::from(base_id);
            let xdg_id = XdgSurfaceId::from(base_id + 1);
            let toplevel_id = XdgToplevelId::from(base_id + 2);
            let (root, _) = self
                .client
                .insert_object(&mut self.state, WlSurface::new(wl_id, self.client.client_id(), 6));
            {
                let mut cd = self.client.test_dispatcher(&mut self.dispatcher);
                root.ref_mut(&mut self.state)
                    .set_role(Role::XdgSurface, &mut cd)
                    .unwrap();
            }
            self.state.register_root_surface(root);
            let (xdg_surface, _) = self.client.insert_object(
                &mut self.state,
                XdgSurface::new(
                    xdg_id,
                    Resolved::new(
                        self.client.client_id(),
                        XdgWmBaseId::from(1),
                        ObjectId::from(1_000_000usize),
                    ),
                    root,
                    7,
                ),
            );
            root.ref_mut(&mut self.state)
                .set_xdg_surface_impl(xdg_surface);
            {
                let mut cd = self.client.test_dispatcher(&mut self.dispatcher);
                self.client
                    .dispatch_request_for_tests(
                        xdg_id,
                        &mut self.state,
                        get_toplevel_request(xdg_id, toplevel_id),
                        &mut cd,
                    )
                    .unwrap();
            }
            let window = self.state.window_for_root(root).unwrap();
            root.ref_mut(&mut self.state).test_map(
                ObjectId::from(base_id as usize + 500),
                0,
                0,
                100,
                100,
            );
            capture::map_window(&mut self.state, &mut self.dispatcher, window);
            (window, root)
        }

        fn focus(&mut self, root: Resolved<WlSurfaceId>) {
            set_keyboard_focus(
                &mut self.state,
                &mut self.dispatcher,
                SeatId::SEAT0,
                Some(SurfaceFocus::new(root)),
            );
        }

        fn key(&mut self, key: u32, pressed: bool, time: u32) {
            handle_keyboard_key(
                &mut self.state,
                &mut self.dispatcher,
                SeatId::SEAT0,
                key,
                u32::from(pressed),
                time,
            );
        }

        fn client_saw_key_event(&self, key: u32, key_state: Option<u32>) -> bool {
            self.dispatcher
                .test_has_queued_action_for::<ClientAction, ClientId>(
                    self.client.client_id(),
                    |action| {
                        matches!(
                            action,
                            ClientAction::SeatEvent {
                                seat: _,
                                event: SeatClientEvent::KeyboardKey {
                                    key: event_key,
                                    state: event_state,
                                    ..
                                },
                            } if *event_key == key
                                && key_state.is_none_or(|expected| *event_state == expected)
                        )
                    },
                )
        }
    }

    #[test]
    fn mru_order_and_zero_window_noop() {
        let mut app = TestApp::new();
        assert!(mru_mapped_window_ids(&app.state, SeatId::SEAT0).is_empty());

        // Zero windows: Alt+Tab is a no-op and does not start a session.
        app.key(KEY_LALT, true, 10);
        app.key(KEY_TAB, true, 11);
        assert!(app.state.window_switcher.is_none());
        app.key(KEY_TAB, false, 12);
        app.key(KEY_LALT, false, 13);

        let (w1, r1) = app.open_and_map_window(20);
        let (w2, r2) = app.open_and_map_window(30);
        let (w3, _r3) = app.open_and_map_window(40);

        // Focus w2 then w1 so MRU head is [w1, w2], with never-focused w3 appended.
        app.focus(r2);
        app.focus(r1);
        assert_eq!(mru_mapped_window_ids(&app.state, SeatId::SEAT0), vec![w1, w2, w3]);

        // Unmapped w2 leaves [w1, w3].
        capture::unmap_window(&mut app.state, &mut app.dispatcher, w2);
        assert_eq!(mru_mapped_window_ids(&app.state, SeatId::SEAT0), vec![w1, w3]);
    }

    #[test]
    fn alt_tab_cycles_and_commits_on_alt_release() {
        let mut app = TestApp::new();
        let (w1, r1) = app.open_and_map_window(20);
        let (w2, r2) = app.open_and_map_window(30);
        let (w3, r3) = app.open_and_map_window(40);

        // Focus w3, then w2, then w1 => MRU is [w1, w2, w3].
        app.focus(r3);
        app.focus(r2);
        app.focus(r1);
        assert_eq!(app.state.focused_window_for_seat(SeatId::SEAT0), Some(w1));

        // Alt+Tab opens switcher with index 1 (w2) selected and Shift stripped from trigger_mods.
        app.key(KEY_LALT, true, 10);
        app.key(KEY_TAB, true, 11);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert_eq!(session.window_ids, vec![w1, w2, w3]);
        assert_eq!(session.selected, 1);
        assert_eq!(session.output.as_deref(), Some("test-output"));
        assert_ne!(session.trigger_mods, 0);

        // Drain queued client actions so we can verify client forwarding during grab.
        let _ = app.dispatcher.test_take_queued_actions::<ClientAction>();

        // Typing 'a' while grab is active is swallowed and does not reach clients.
        app.key(KEY_A, true, 12);
        app.key(KEY_A, false, 13);
        assert!(!app.client_saw_key_event(KEY_A, None));

        // Release Tab, press Shift+Tab (steps backward from 1 -> 0), then Shift+Tab again (0 -> 2 = w3).
        app.key(KEY_TAB, false, 14);
        app.key(KEY_LSHIFT, true, 15);
        app.key(KEY_TAB, true, 16);
        assert_eq!(app.state.window_switcher.as_ref().unwrap().selected, 0);
        app.key(KEY_TAB, false, 17);
        app.key(KEY_TAB, true, 18);
        assert_eq!(app.state.window_switcher.as_ref().unwrap().selected, 2);

        // Releasing Shift alone does NOT commit because Shift was stripped from trigger_mods.
        app.key(KEY_LSHIFT, false, 19);
        assert!(app.state.window_switcher.is_some());

        // Quick tap / rollover: release Alt BEFORE releasing Tab!
        app.key(KEY_LALT, false, 20);
        assert!(app.state.window_switcher.is_none());
        assert_eq!(app.state.focused_window_for_seat(SeatId::SEAT0), Some(w3));

        // Subsequent Tab release must be swallowed by take_intercepted_keyboard_key.
        let _ = app.dispatcher.test_take_queued_actions::<ClientAction>();
        app.key(KEY_TAB, false, 21);
        assert!(!app.client_saw_key_event(KEY_TAB, None));
    }

    #[test]
    fn escape_cancels_and_session_pause_cancels_before_key_replay() {
        let mut app = TestApp::new();
        let (w1, r1) = app.open_and_map_window(20);
        let (_w2, r2) = app.open_and_map_window(30);
        app.focus(r2);
        app.focus(r1);

        // Escape cancels without changing focus.
        app.key(KEY_LALT, true, 10);
        app.key(KEY_TAB, true, 11);
        assert!(app.state.window_switcher.is_some());
        app.key(KEY_ESC, true, 12);
        assert!(app.state.window_switcher.is_none());
        assert_eq!(app.state.focused_window_for_seat(SeatId::SEAT0), Some(w1));
        app.key(KEY_ESC, false, 13);
        app.key(KEY_TAB, false, 14);
        app.key(KEY_LALT, false, 15);

        // Session pause cancels BEFORE replaying synthetic Alt release so it doesn't commit w2.
        app.key(KEY_LALT, true, 20);
        app.key(KEY_TAB, true, 21);
        assert_eq!(app.state.window_switcher.as_ref().unwrap().selected, 1);
        app.state.session_active = false;
        quiesce_for_session_pause(&mut app.state, &mut app.dispatcher);
        assert!(app.state.window_switcher.is_none());
        // Focus was cleared by quiesce, not switched to w2 in focus history.
        let history = app.state.seats[SeatId::SEAT0].keyboard_focus_history();
        assert_eq!(history.first().map(|f| f.surface), Some(r1));
    }

    #[test]
    fn same_window_commit_returns_false_to_forward_alt_release() {
        let mut app = TestApp::new();
        let (w1, r1) = app.open_and_map_window(20);
        let (_w2, r2) = app.open_and_map_window(30);
        app.focus(r2);
        app.focus(r1);

        app.key(KEY_LALT, true, 10);
        app.key(KEY_TAB, true, 11);
        app.key(KEY_TAB, false, 12);
        // Step once more with 2 windows: wraps from 1 back to 0 (same window w1).
        app.key(KEY_TAB, true, 13);
        app.key(KEY_TAB, false, 14);
        assert_eq!(
            app.state
                .window_switcher
                .as_ref()
                .unwrap()
                .selected_window(),
            Some(w1)
        );

        let _ = app.dispatcher.test_take_queued_actions::<ClientAction>();

        // Releasing Alt commits same window: handle_key returns false so Alt release forwards.
        app.key(KEY_LALT, false, 15);
        assert!(app.state.window_switcher.is_none());
        assert_eq!(app.state.focused_window_for_seat(SeatId::SEAT0), Some(w1));
        assert!(app.client_saw_key_event(KEY_LALT, Some(0)));
        assert_eq!(
            app.state.seats[SeatId::SEAT0]
                .keyboard
                .modifiers()
                .mods_depressed,
            0
        );

        // Return also commits when switcher is open.
        app.key(KEY_LALT, true, 20);
        app.key(KEY_TAB, true, 21);
        app.key(KEY_ENTER, true, 22);
        assert!(app.state.window_switcher.is_none());
        assert_ne!(app.state.focused_window_for_seat(SeatId::SEAT0), Some(w1));
        app.key(KEY_ENTER, false, 23);
        app.key(KEY_TAB, false, 24);
        app.key(KEY_LALT, false, 25);
    }

    #[test]
    fn unmapping_window_prunes_and_closes_when_empty() {
        let mut app = TestApp::new();
        let (w1, r1) = app.open_and_map_window(20);
        let (w2, r2) = app.open_and_map_window(30);
        let (w3, r3) = app.open_and_map_window(40);
        app.focus(r3);
        app.focus(r2);
        app.focus(r1);

        // Open switcher: [w1, w2, w3], selected = 1 (w2). Step to selected = 2 (w3).
        app.key(KEY_LALT, true, 10);
        app.key(KEY_TAB, true, 11);
        app.key(KEY_TAB, false, 12);
        app.key(KEY_TAB, true, 13);
        assert_eq!(app.state.window_switcher.as_ref().unwrap().selected, 2);

        // Unmapping w1 (before selected) decrements selected so w3 stays selected.
        capture::unmap_window(&mut app.state, &mut app.dispatcher, w1);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert_eq!(session.window_ids, vec![w2, w3]);
        assert_eq!(session.selected, 1);
        assert_eq!(session.selected_window(), Some(w3));

        // Unmapping w3 (at tail) clamps selected to 0 (w2).
        capture::unmap_window(&mut app.state, &mut app.dispatcher, w3);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert_eq!(session.window_ids, vec![w2]);
        assert_eq!(session.selected, 0);
        assert_eq!(session.selected_window(), Some(w2));

        // Unmapping final window w2 closes the switcher cleanly.
        capture::unmap_window(&mut app.state, &mut app.dispatcher, w2);
        assert!(app.state.window_switcher.is_none());
    }
}
