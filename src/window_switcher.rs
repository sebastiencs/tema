use xkbcommon::xkb;

use crate::{
    capture, ipc,
    runner::Dispatcher,
    seats::SeatId,
    state::{State, WorkspaceGroupId, WorkspaceId},
    wayland_objects::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
    window::WindowId,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WindowSwitcherSession {
    pub seat: SeatId,
    /// XKB modifier mask of non-Shift trigger modifiers (`0` = no modifier-release auto-commit).
    pub trigger_mods: u32,
    /// Mapped windows in spatial order: `[left_ws..., current_ws..., right_ws...]`.
    pub window_ids: Vec<WindowId>,
    /// Index range within `window_ids` belonging to the triggering seat's active workspace.
    pub center_range: std::ops::Range<usize>,
    /// 1-based index of the triggering seat's active workspace (when grouped).
    pub current_workspace_index: Option<u32>,
    /// True when cycling spans all workspaces; false = `center_range` only.
    pub include_other_workspaces: bool,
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
            current_workspace_index: self.current_workspace_index,
            include_other_workspaces: self.include_other_workspaces,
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

fn workspace_group_and_index(
    state: &State,
    workspace_id: WorkspaceId,
) -> Option<(WorkspaceGroupId, u32)> {
    let group_id = state.workspaces.try_get(workspace_id)?.group?;
    let position = state
        .workspace_groups
        .try_get(group_id)?
        .workspaces
        .iter()
        .position(|id| *id == workspace_id)?;
    Some((group_id, u32::try_from(position + 1).unwrap_or(u32::MAX)))
}

fn spatial_window_ids(
    state: &State,
    seat: SeatId,
) -> (Vec<WindowId>, std::ops::Range<usize>, Option<u32>) {
    let mru = mru_mapped_window_ids(state, seat);
    let current_ws = state
        .active_output_id_for_seat(seat)
        .and_then(|o| state.active_workspace_for_output(o));
    let current_group_idx = current_ws.and_then(|ws| workspace_group_and_index(state, ws));

    let mut left: Vec<(u32, usize, WindowId)> = Vec::new();
    let mut center: Vec<WindowId> = Vec::new();
    let mut right: Vec<(u32, usize, WindowId)> = Vec::new();

    for (mru_rank, window) in mru.into_iter().enumerate() {
        let ws_id = state.managed_window_state(window).map(|m| m.workspace_id);
        if current_ws.is_some_and(|cur| ws_id == Some(cur)) {
            center.push(window);
            continue;
        }
        let ws_group_idx = ws_id.and_then(|ws| workspace_group_and_index(state, ws));
        match (current_group_idx, ws_group_idx) {
            (Some((cur_group, cur_idx)), Some((group_id, ws_idx)))
                if group_id == cur_group && ws_idx < cur_idx =>
            {
                left.push((ws_idx, mru_rank, window));
            }
            (Some((cur_group, cur_idx)), Some((group_id, ws_idx)))
                if group_id == cur_group && ws_idx > cur_idx =>
            {
                right.push((ws_idx, mru_rank, window));
            }
            _ => {
                right.push((u32::MAX, mru_rank, window));
            }
        }
    }

    left.sort_by_key(|&(ws_idx, mru_rank, _)| (ws_idx, mru_rank));
    right.sort_by_key(|&(ws_idx, mru_rank, _)| (ws_idx, mru_rank));

    let center_start = left.len();
    let center_end = center_start + center.len();
    let mut window_ids = Vec::with_capacity(center_end + right.len());
    window_ids.extend(left.into_iter().map(|(_, _, w)| w));
    window_ids.extend(center);
    window_ids.extend(right.into_iter().map(|(_, _, w)| w));

    let current_workspace_index = current_group_idx.map(|(_, idx)| idx);
    (window_ids, center_start..center_end, current_workspace_index)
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
        if !session.include_other_workspaces && !session.center_range.is_empty() {
            let start = session.center_range.start;
            let len = session.center_range.len() as isize;
            let rel = (session.selected.saturating_sub(start)) as isize;
            session.selected = start + (rel + delta).rem_euclid(len) as usize;
        } else {
            let len = session.window_ids.len() as isize;
            session.selected = (session.selected as isize + delta).rem_euclid(len) as usize;
        }
        ipc::mark_dirty_topics(state, dispatcher, ipc::TopicMask::WINDOW_SWITCHER);
        return;
    }

    let (window_ids, center_range, current_workspace_index) = spatial_window_ids(state, seat);
    if center_range.is_empty() {
        return;
    }
    let selected = if center_range.len() == 1 {
        center_range.start
    } else if delta >= 0 {
        center_range.start + 1
    } else {
        center_range.end - 1
    };
    let output = state
        .active_output_id_for_seat(seat)
        .and_then(|id| state.outputs.try_get(id))
        .map(|o| o.name.clone());
    state.window_switcher = Some(WindowSwitcherSession {
        seat,
        trigger_mods: strip_shift_modifier(state, raw_trigger_mods),
        window_ids,
        center_range,
        current_workspace_index,
        include_other_workspaces: false,
        selected,
        output,
    });
    ipc::mark_dirty_topics(state, dispatcher, ipc::TopicMask::WINDOW_SWITCHER);
}

pub(crate) fn toggle_other_workspaces(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
) {
    let Some(session) = state.window_switcher.as_mut().filter(|s| s.seat == seat) else {
        return;
    };
    if session.center_range.len() == session.window_ids.len() {
        return;
    }
    if !session.include_other_workspaces {
        session.include_other_workspaces = true;
    } else if !session.center_range.is_empty() {
        session.include_other_workspaces = false;
        if !session.center_range.contains(&session.selected) {
            session.selected = session.center_range.start;
        }
    } else {
        return;
    }
    ipc::mark_dirty_topics(state, dispatcher, ipc::TopicMask::WINDOW_SWITCHER);
}

pub(crate) fn cancel(state: &mut State, dispatcher: &mut Dispatcher) -> Option<SeatId> {
    let session = state.window_switcher.take()?;
    ipc::mark_dirty_topics(state, dispatcher, ipc::TopicMask::WINDOW_SWITCHER);
    Some(session.seat)
}

pub(crate) fn commit(state: &mut State, dispatcher: &mut Dispatcher) -> bool {
    let Some(session) = state.window_switcher.take() else {
        return false;
    };
    ipc::mark_dirty_topics(state, dispatcher, ipc::TopicMask::WINDOW_SWITCHER);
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
        ipc::mark_dirty_topics(state, dispatcher, ipc::TopicMask::WINDOW_SWITCHER);
        return;
    }
    if idx < session.center_range.start {
        session.center_range.start -= 1;
        session.center_range.end -= 1;
    } else if idx < session.center_range.end {
        session.center_range.end -= 1;
    }
    if !session.include_other_workspaces && session.center_range.is_empty() {
        state.window_switcher = None;
        ipc::mark_dirty_topics(state, dispatcher, ipc::TopicMask::WINDOW_SWITCHER);
        return;
    }
    if idx < session.selected {
        session.selected -= 1;
    }
    if !session.include_other_workspaces && !session.center_range.is_empty() {
        session.selected = session
            .selected
            .clamp(session.center_range.start, session.center_range.end - 1);
    } else {
        session.selected = session.selected.min(session.window_ids.len() - 1);
    }
    ipc::mark_dirty_topics(state, dispatcher, ipc::TopicMask::WINDOW_SWITCHER);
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
        xkb::keysyms::KEY_Tab | xkb::keysyms::KEY_Right => {
            open_or_step(state, dispatcher, seat, 1, 0);
        }
        xkb::keysyms::KEY_ISO_Left_Tab | xkb::keysyms::KEY_Left => {
            open_or_step(state, dispatcher, seat, -1, 0);
        }
        xkb::keysyms::KEY_space | xkb::keysyms::KEY_Down | xkb::keysyms::KEY_Up => {
            toggle_other_workspaces(state, dispatcher, seat);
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
    const KEY_SPACE: u32 = 57;
    const KEY_UP: u32 = 103;
    const KEY_LEFT: u32 = 105;
    const KEY_RIGHT: u32 = 106;
    const KEY_DOWN: u32 = 108;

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

        fn workspaces(&self) -> Vec<WorkspaceId> {
            let output_id = self.state.active_output_id_for_seat(SeatId::SEAT0).unwrap();
            let group_id = self.state.workspace_group_for_output(output_id).unwrap();
            self.state.workspace_groups[group_id].workspaces.clone()
        }

        fn open_and_map_window_on(
            &mut self,
            base_id: u32,
            workspace_id: WorkspaceId,
        ) -> (WindowId, Resolved<WlSurfaceId>) {
            let (window, root) = self.open_and_map_window(base_id);
            if self.state.root_surface_workspace(root) != Some(workspace_id) {
                assert!(self.state.assign_window_to_workspace(window, workspace_id));
            }
            assert_eq!(
                self.state
                    .managed_window_state(window)
                    .map(|m| m.workspace_id),
                Some(workspace_id)
            );
            (window, root)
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

    #[test]
    fn spatial_ordering_places_left_workspaces_left_and_right_workspaces_right() {
        let mut app = TestApp::new();
        let ws = app.workspaces();
        let (w_ws1, r_ws1) = app.open_and_map_window_on(20, ws[0]);
        let (w_ws2_a, r_ws2_a) = app.open_and_map_window_on(30, ws[1]);
        let (w_ws2_b, r_ws2_b) = app.open_and_map_window_on(40, ws[1]);
        let (w_ws3, r_ws3) = app.open_and_map_window_on(50, ws[2]);

        app.focus(r_ws3);
        app.focus(r_ws1);
        assert!(app.state.activate_workspace(ws[1]));
        app.focus(r_ws2_b);
        app.focus(r_ws2_a);

        app.key(KEY_LALT, true, 10);
        app.key(KEY_TAB, true, 11);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert_eq!(session.window_ids, vec![w_ws1, w_ws2_a, w_ws2_b, w_ws3]);
        assert_eq!(session.center_range, 1..3);
        assert_eq!(session.current_workspace_index, Some(2));
        assert!(!session.include_other_workspaces);
        assert_eq!(session.selected, 2);

        let ipc = session.to_ipc_state();
        assert_eq!(ipc.current_workspace_index, Some(2));
        assert!(!ipc.include_other_workspaces);
    }

    #[test]
    fn default_tab_cycles_current_workspace_and_space_or_arrows_unlock_all() {
        let mut app = TestApp::new();
        let ws = app.workspaces();
        let (w_ws1, r_ws1) = app.open_and_map_window_on(20, ws[0]);
        let (w_ws2_a, r_ws2_a) = app.open_and_map_window_on(30, ws[1]);
        let (_w_ws2_b, r_ws2_b) = app.open_and_map_window_on(40, ws[1]);
        let (w_ws3, r_ws3) = app.open_and_map_window_on(50, ws[2]);

        app.focus(r_ws3);
        app.focus(r_ws1);
        assert!(app.state.activate_workspace(ws[1]));
        app.focus(r_ws2_b);
        app.focus(r_ws2_a);

        // Opens on center_range (1..3), starting at selected = 2 (w_ws2_b).
        app.key(KEY_LALT, true, 10);
        app.key(KEY_TAB, true, 11);
        app.key(KEY_TAB, false, 12);
        assert_eq!(app.state.window_switcher.as_ref().unwrap().selected, 2);

        // Tab and Left/Right wrap strictly within WS 2 (1 <-> 2).
        app.key(KEY_TAB, true, 13);
        app.key(KEY_TAB, false, 14);
        assert_eq!(app.state.window_switcher.as_ref().unwrap().selected, 1);

        app.key(KEY_LEFT, true, 15);
        app.key(KEY_LEFT, false, 16);
        assert_eq!(app.state.window_switcher.as_ref().unwrap().selected, 2);

        app.key(KEY_RIGHT, true, 17);
        app.key(KEY_RIGHT, false, 18);
        assert_eq!(app.state.window_switcher.as_ref().unwrap().selected, 1);

        // Space unlocks all workspaces so Tab / Left / Right reach WS 1 and WS 3.
        app.key(KEY_SPACE, true, 19);
        app.key(KEY_SPACE, false, 20);
        assert!(
            app.state
                .window_switcher
                .as_ref()
                .unwrap()
                .include_other_workspaces
        );

        app.key(KEY_LEFT, true, 21);
        app.key(KEY_LEFT, false, 22);
        assert_eq!(
            app.state
                .window_switcher
                .as_ref()
                .unwrap()
                .selected_window(),
            Some(w_ws1)
        );

        // Re-locking via Space snaps selected back to center_range.start (1 = w_ws2_a).
        app.key(KEY_SPACE, true, 23);
        app.key(KEY_SPACE, false, 24);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert!(!session.include_other_workspaces);
        assert_eq!(session.selected, 1);
        assert_eq!(session.selected_window(), Some(w_ws2_a));

        // Down unlocks, Tab steps to 2 then Right reaches WS 3, Up re-locks and snaps back.
        app.key(KEY_DOWN, true, 25);
        app.key(KEY_DOWN, false, 26);
        assert!(
            app.state
                .window_switcher
                .as_ref()
                .unwrap()
                .include_other_workspaces
        );
        app.key(KEY_TAB, true, 27);
        app.key(KEY_TAB, false, 28);
        app.key(KEY_RIGHT, true, 29);
        app.key(KEY_RIGHT, false, 30);
        assert_eq!(
            app.state
                .window_switcher
                .as_ref()
                .unwrap()
                .selected_window(),
            Some(w_ws3)
        );

        app.key(KEY_UP, true, 31);
        app.key(KEY_UP, false, 32);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert!(!session.include_other_workspaces);
        assert_eq!(session.selected, 1);
        assert_eq!(session.selected_window(), Some(w_ws2_a));
    }

    #[test]
    fn single_window_on_current_workspace_stays_scoped_until_toggled() {
        let mut app = TestApp::new();
        let ws = app.workspaces();
        let (w_ws1, r_ws1) = app.open_and_map_window_on(20, ws[0]);
        let (w_ws2, r_ws2) = app.open_and_map_window_on(30, ws[1]);

        app.focus(r_ws1);
        assert!(app.state.activate_workspace(ws[1]));
        app.focus(r_ws2);

        app.key(KEY_LALT, true, 10);
        app.key(KEY_TAB, true, 11);
        app.key(KEY_TAB, false, 12);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert_eq!(session.window_ids, vec![w_ws1, w_ws2]);
        assert_eq!(session.center_range, 1..2);
        assert_eq!(session.current_workspace_index, Some(2));
        assert!(!session.include_other_workspaces);
        assert_eq!(session.selected, 1);
        assert_eq!(session.selected_window(), Some(w_ws2));

        // Pressing Tab again stays on the single current-workspace window.
        app.key(KEY_TAB, true, 13);
        app.key(KEY_TAB, false, 14);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert!(!session.include_other_workspaces);
        assert_eq!(session.selected, 1);
        assert_eq!(session.selected_window(), Some(w_ws2));

        // Space unlocks all workspaces, Left reaches w_ws1, Space re-locks back to w_ws2.
        app.key(KEY_SPACE, true, 15);
        app.key(KEY_SPACE, false, 16);
        assert!(
            app.state
                .window_switcher
                .as_ref()
                .unwrap()
                .include_other_workspaces
        );

        app.key(KEY_LEFT, true, 17);
        app.key(KEY_LEFT, false, 18);
        assert_eq!(
            app.state
                .window_switcher
                .as_ref()
                .unwrap()
                .selected_window(),
            Some(w_ws1)
        );

        app.key(KEY_SPACE, true, 19);
        app.key(KEY_SPACE, false, 20);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert!(!session.include_other_workspaces);
        assert_eq!(session.selected, 1);
        assert_eq!(session.selected_window(), Some(w_ws2));

        // Releasing Alt while locked keeps focus on w_ws2 without jumping workspaces.
        app.key(KEY_LALT, false, 21);
        assert!(app.state.window_switcher.is_none());
        assert_eq!(app.state.focused_window_for_seat(SeatId::SEAT0), Some(w_ws2));
        let output_id = app.state.active_output_id_for_seat(SeatId::SEAT0).unwrap();
        assert_eq!(app.state.active_workspace_for_output(output_id), Some(ws[1]));
    }

    #[test]
    fn empty_current_workspace_is_noop_even_with_windows_elsewhere() {
        let mut app = TestApp::new();
        let ws = app.workspaces();
        let (_w_ws1, r_ws1) = app.open_and_map_window_on(20, ws[0]);

        app.focus(r_ws1);
        assert!(app.state.activate_workspace(ws[1]));
        let prev_focus = app.state.focused_window_for_seat(SeatId::SEAT0);
        let output_id = app.state.active_output_id_for_seat(SeatId::SEAT0).unwrap();
        assert_eq!(app.state.active_workspace_for_output(output_id), Some(ws[1]));

        app.key(KEY_LALT, true, 10);
        app.key(KEY_TAB, true, 11);
        assert!(app.state.window_switcher.is_none());
        app.key(KEY_TAB, false, 12);
        app.key(KEY_LALT, false, 13);

        assert!(app.state.window_switcher.is_none());
        assert_eq!(app.state.focused_window_for_seat(SeatId::SEAT0), prev_focus);
        assert_eq!(app.state.active_workspace_for_output(output_id), Some(ws[1]));
    }

    #[test]
    fn prune_unmapped_window_stays_scoped_and_closes_when_current_workspace_empties() {
        let mut app = TestApp::new();
        let ws = app.workspaces();
        let (w_ws1, r_ws1) = app.open_and_map_window_on(20, ws[0]);
        let (w_ws2_a, r_ws2_a) = app.open_and_map_window_on(30, ws[1]);
        let (w_ws2_b, r_ws2_b) = app.open_and_map_window_on(40, ws[1]);
        let (w_ws2_c, r_ws2_c) = app.open_and_map_window_on(50, ws[1]);
        let (w_ws3, r_ws3) = app.open_and_map_window_on(60, ws[2]);

        app.focus(r_ws3);
        app.focus(r_ws1);
        assert!(app.state.activate_workspace(ws[1]));
        app.focus(r_ws2_c);
        app.focus(r_ws2_b);
        app.focus(r_ws2_a);

        // Open switcher and advance to the last center window w_ws2_c (index 3).
        app.key(KEY_LALT, true, 10);
        app.key(KEY_TAB, true, 11);
        app.key(KEY_TAB, false, 12);
        app.key(KEY_TAB, true, 13);
        app.key(KEY_TAB, false, 14);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert_eq!(session.window_ids, vec![w_ws1, w_ws2_a, w_ws2_b, w_ws2_c, w_ws3]);
        assert_eq!(session.center_range, 1..4);
        assert!(!session.include_other_workspaces);
        assert_eq!(session.selected, 3);

        // Unmapping w_ws2_c clamps selected inside center_range (2 = w_ws2_b) without unlocking.
        capture::unmap_window(&mut app.state, &mut app.dispatcher, w_ws2_c);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert_eq!(session.window_ids, vec![w_ws1, w_ws2_a, w_ws2_b, w_ws3]);
        assert_eq!(session.center_range, 1..3);
        assert!(!session.include_other_workspaces);
        assert_eq!(session.selected, 2);
        assert_eq!(session.selected_window(), Some(w_ws2_b));

        // Unmapping w_ws2_b leaves 1 window in center_range (1 = w_ws2_a) without unlocking.
        capture::unmap_window(&mut app.state, &mut app.dispatcher, w_ws2_b);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert_eq!(session.window_ids, vec![w_ws1, w_ws2_a, w_ws3]);
        assert_eq!(session.center_range, 1..2);
        assert!(!session.include_other_workspaces);
        assert_eq!(session.selected, 1);
        assert_eq!(session.selected_window(), Some(w_ws2_a));

        // Unmapping w_ws2_a empties center_range while !include_other_workspaces and closes switcher.
        capture::unmap_window(&mut app.state, &mut app.dispatcher, w_ws2_a);
        assert!(app.state.window_switcher.is_none());
    }

    #[test]
    fn prune_unmapped_window_keeps_session_open_when_all_workspaces_unlocked() {
        let mut app = TestApp::new();
        let ws = app.workspaces();
        let (w_ws1, r_ws1) = app.open_and_map_window_on(20, ws[0]);
        let (w_ws2, r_ws2) = app.open_and_map_window_on(30, ws[1]);
        let (w_ws3, r_ws3) = app.open_and_map_window_on(40, ws[2]);

        app.focus(r_ws3);
        app.focus(r_ws1);
        assert!(app.state.activate_workspace(ws[1]));
        app.focus(r_ws2);

        app.key(KEY_LALT, true, 10);
        app.key(KEY_TAB, true, 11);
        app.key(KEY_TAB, false, 12);
        app.key(KEY_SPACE, true, 13);
        app.key(KEY_SPACE, false, 14);
        assert!(
            app.state
                .window_switcher
                .as_ref()
                .unwrap()
                .include_other_workspaces
        );

        // Unmapping the only current-workspace window keeps the unlocked session open across WS 1 & WS 3.
        capture::unmap_window(&mut app.state, &mut app.dispatcher, w_ws2);
        let session = app.state.window_switcher.as_ref().unwrap();
        assert!(session.include_other_workspaces);
        assert!(session.center_range.is_empty());
        assert_eq!(session.window_ids, vec![w_ws1, w_ws3]);
        assert_eq!(session.selected, 1);
        assert_eq!(session.selected_window(), Some(w_ws3));
    }
}
