//! Compositor-side Application Not Responding (ANR) ping/pong tracker.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use crate::{
    anr_timer::AnrTimerAction,
    clients::{ClientAction, ClientId, ClientManagerAction, ProcessInfo, Resolved},
    protocol_generated::{WlSurfaceId, XdgWmBaseId},
    runner::Dispatcher,
    state::State,
    window::WindowId,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnrWindowInfo {
    pub window_id: WindowId,
    pub app_id: String,
    pub title: String,
    pub pid: Option<u32>,
    pub xwayland: bool,
    pub snoozed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingPing {
    serial: u32,
    deadline: Instant,
}

#[derive(Default, Debug)]
pub struct AnrState {
    pending: BTreeMap<WindowId, PendingPing>,
    /// Retains the ping serial so a late pong still clears unresponsive state.
    unresponsive: BTreeMap<WindowId, u32>,
    snoozed_until: BTreeMap<WindowId, Instant>,
    next_serial: u32,
}

impl AnrState {
    fn allocate_serial(&mut self) -> u32 {
        let mut serial = self.next_serial.wrapping_add(1);
        if serial == 0 {
            serial = 1;
        }
        self.next_serial = serial;
        serial
    }

    fn earliest_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|ping| ping.deadline).min()
    }
}

pub(crate) const ANR_BUSY_CURSOR_ICONS: &[&str] = &["wait", "watch", "clock"];

/// Linear-light 3×3 matrix combining ~24% dimming (`0.76`) and ~55% Rec. 709
/// desaturation (`sat = 0.45`, luma weights `0.2126, 0.7152, 0.0722`).
pub(crate) const ANR_DIM_DESAT_MATRIX: [[f64; 3]; 3] = [
    [0.76 * (0.45 + 0.55 * 0.2126), 0.76 * (0.55 * 0.7152), 0.76 * (0.55 * 0.0722)],
    [0.76 * (0.55 * 0.2126), 0.76 * (0.45 + 0.55 * 0.7152), 0.76 * (0.55 * 0.0722)],
    [0.76 * (0.55 * 0.2126), 0.76 * (0.55 * 0.7152), 0.76 * (0.45 + 0.55 * 0.0722)],
];

pub(crate) fn is_window_unresponsive(state: &State, window: WindowId) -> bool {
    state.anr.unresponsive.contains_key(&window)
}

pub(crate) fn is_surface_unresponsive(state: &State, surface: Resolved<WlSurfaceId>) -> bool {
    let root = state.root_surface_for_surface(surface).unwrap_or(surface);
    state
        .window_for_root(root)
        .is_some_and(|window| is_window_unresponsive(state, window))
}

fn sync_anr_pointer_cursors(state: &mut State, dispatcher: &mut Dispatcher) {
    for seat in state.seats.ids() {
        crate::seat::sync_anr_pointer_cursor(state, dispatcher, seat);
    }
}

fn request_all_outputs_redraw(state: &mut State, dispatcher: &mut Dispatcher) {
    let outputs: Vec<crate::state::OutputId> = state
        .outputs
        .iter()
        .filter_map(|(output_id, output)| output.enabled.then_some(output_id))
        .collect();
    crate::drm::request_outputs(state, outputs, dispatcher);
}

fn sync_timer(state: &State, dispatcher: &mut Dispatcher) {
    if let Some(at) = state.anr.earliest_deadline() {
        dispatcher.dispatch(AnrTimerAction::Arm { at });
    } else {
        dispatcher.dispatch(AnrTimerAction::Disarm);
    }
}

/// Ping `window` if ANR detection is enabled and `window` is not already in flight,
/// unresponsive, or snoozed.
pub(crate) fn ping_window(
    state: &mut State,
    window: WindowId,
    now: Instant,
    dispatcher: &mut Dispatcher,
) {
    let timeout_ms = state.config.general.anr_timeout_ms;
    if timeout_ms == 0 {
        return;
    }
    if state.anr.pending.contains_key(&window) {
        return;
    }
    let unsnoozed = if let Some(&until) = state.anr.snoozed_until.get(&window) {
        if until > now {
            return;
        }
        state.anr.snoozed_until.remove(&window);
        true
    } else {
        false
    };
    if state.anr.unresponsive.contains_key(&window) {
        if unsnoozed {
            crate::ipc::mark_dirty_topics(state, dispatcher, crate::ipc::TopicMask::ANR);
        }
        return;
    }

    enum PingTarget {
        Xwayland,
        Wayland(Resolved<XdgWmBaseId>),
    }

    let Some(toplevel) = state.toplevel(window) else {
        return;
    };
    let target = if toplevel.is_xwayland() {
        PingTarget::Xwayland
    } else {
        let Some(xdg_toplevel) = state.window_xdg_toplevel(window) else {
            return;
        };
        let Some(xdg_surface) = xdg_toplevel
            .try_ref(state)
            .map(|toplevel| toplevel.xdg_surface())
        else {
            return;
        };
        let Some(wm_base) = xdg_surface
            .try_ref(state)
            .map(|surface| surface.xdg_wm_base())
        else {
            return;
        };
        PingTarget::Wayland(wm_base)
    };

    let serial = state.anr.allocate_serial();
    let deadline = now + Duration::from_millis(u64::from(timeout_ms));
    state
        .anr
        .pending
        .insert(window, PendingPing { serial, deadline });
    match target {
        PingTarget::Xwayland => {
            if let Some(toplevel) = state.toplevel(window) {
                toplevel.request_xwayland_ping(serial, dispatcher);
            }
        }
        PingTarget::Wayland(wm_base) => {
            dispatcher
                .dispatch_to(wm_base.client_id(), ClientAction::SendWmBasePing { wm_base, serial });
        }
    }
    sync_timer(state, dispatcher);
}

fn finish_pong(
    state: &mut State,
    pending_changed: bool,
    unresponsive_changed: bool,
    dispatcher: &mut Dispatcher,
) {
    if pending_changed {
        sync_timer(state, dispatcher);
    }
    if unresponsive_changed {
        crate::ipc::mark_dirty_topics(state, dispatcher, crate::ipc::TopicMask::ANR);
        sync_anr_pointer_cursors(state, dispatcher);
        request_all_outputs_redraw(state, dispatcher);
    }
}

/// Clear any pending or unresponsive entry whose `serial` matches for windows of `client_id`.
pub(crate) fn on_wayland_pong(
    state: &mut State,
    client_id: ClientId,
    serial: u32,
    dispatcher: &mut Dispatcher,
) {
    let matching_pending: Vec<WindowId> = state
        .anr
        .pending
        .iter()
        .filter(|(&window, ping)| {
            ping.serial == serial
                && state
                    .window_root_surface(window)
                    .is_some_and(|root| root.client_id() == client_id)
        })
        .map(|(&window, _)| window)
        .collect();
    let pending_changed = !matching_pending.is_empty();
    for window in matching_pending {
        state.anr.pending.remove(&window);
    }

    let matching_unresponsive: Vec<WindowId> = state
        .anr
        .unresponsive
        .iter()
        .filter(|(&window, &unresp_serial)| {
            unresp_serial == serial
                && state
                    .window_root_surface(window)
                    .is_some_and(|root| root.client_id() == client_id)
        })
        .map(|(&window, _)| window)
        .collect();
    let unresponsive_changed = !matching_unresponsive.is_empty();
    for window in matching_unresponsive {
        state.anr.unresponsive.remove(&window);
        state.anr.snoozed_until.remove(&window);
    }

    finish_pong(state, pending_changed, unresponsive_changed, dispatcher);
}

/// Clear any pending or unresponsive entry for XWayland `window` whose `serial` matches.
pub(crate) fn on_xwayland_pong(
    state: &mut State,
    window: WindowId,
    serial: u32,
    dispatcher: &mut Dispatcher,
) {
    let pending_changed = state
        .anr
        .pending
        .get(&window)
        .is_some_and(|ping| ping.serial == serial);
    if pending_changed {
        state.anr.pending.remove(&window);
    }

    let unresponsive_changed = state.anr.unresponsive.get(&window).copied() == Some(serial);
    if unresponsive_changed {
        state.anr.unresponsive.remove(&window);
        state.anr.snoozed_until.remove(&window);
    }

    finish_pong(state, pending_changed, unresponsive_changed, dispatcher);
}

/// Promote expired pending pings into `unresponsive` and re-arm or disarm `AnrTimer`.
pub(crate) fn on_timer_fired(state: &mut State, now: Instant, dispatcher: &mut Dispatcher) {
    let expired: Vec<(WindowId, u32)> = state
        .anr
        .pending
        .iter()
        .filter(|(_, ping)| ping.deadline <= now)
        .map(|(&window, ping)| (window, ping.serial))
        .collect();

    let mut moved_any = false;
    for (window, serial) in expired {
        state.anr.pending.remove(&window);
        if state.windows.contains_key(&window) {
            state.anr.unresponsive.insert(window, serial);
            moved_any = true;
        }
    }

    if moved_any {
        crate::ipc::mark_dirty_topics(state, dispatcher, crate::ipc::TopicMask::ANR);
        sync_anr_pointer_cursors(state, dispatcher);
        request_all_outputs_redraw(state, dispatcher);
    }
    sync_timer(state, dispatcher);
}

/// Snooze the ANR modal for `window` for one timeout period while keeping the
/// window marked unresponsive (so dimming, busy cursor, and corner badge stay
/// visible until the application actually pongs).
pub(crate) fn wait_window(
    state: &mut State,
    window: WindowId,
    now: Instant,
    dispatcher: &mut Dispatcher,
) {
    let pending_removed = state.anr.pending.remove(&window).is_some();
    let is_unresponsive = state.anr.unresponsive.contains_key(&window);
    let timeout_ms = state.config.general.anr_timeout_ms;
    if timeout_ms > 0 {
        state
            .anr
            .snoozed_until
            .insert(window, now + Duration::from_millis(u64::from(timeout_ms)));
    } else {
        state.anr.snoozed_until.remove(&window);
    }
    if pending_removed {
        sync_timer(state, dispatcher);
    }
    if is_unresponsive {
        crate::ipc::mark_dirty_topics(state, dispatcher, crate::ipc::TopicMask::ANR);
    }
}

/// Remove all ANR tracking state for `window`. Returns `true` if it was unresponsive.
pub(crate) fn remove_window(state: &mut State, window: WindowId) -> bool {
    state.anr.pending.remove(&window);
    state.anr.snoozed_until.remove(&window);
    state.anr.unresponsive.remove(&window).is_some()
}

/// Force-terminate `window`: X11 `KillClient` for XWayland (never `SIGKILL`ing `Xwayland`),
/// or `SIGKILL` on the client PID + `ClientManagerAction::Close` for Wayland windows.
pub(crate) fn kill_window(
    state: &mut State,
    window: WindowId,
    dispatcher: &mut Dispatcher,
) -> bool {
    let Some(toplevel) = state.toplevel(window) else {
        return false;
    };
    if toplevel.is_xwayland() {
        toplevel.request_xwayland_kill(dispatcher);
    } else if let Some(client_id) = state
        .window_root_surface(window)
        .map(|root| root.client_id())
    {
        let pid = state
            .client_process_info
            .get(&client_id)
            .and_then(|info| info.as_deref())
            .and_then(ProcessInfo::pid);
        if let Some(pid) = pid
            .and_then(|p| libc::pid_t::try_from(p).ok())
            .filter(|&p| p > 0)
        {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        dispatcher.dispatch(ClientManagerAction::Close { id: client_id });
    }
    let pending_changed = state.anr.pending.contains_key(&window);
    let unresponsive_removed = remove_window(state, window);
    if pending_changed {
        sync_timer(state, dispatcher);
    }
    if unresponsive_removed {
        sync_anr_pointer_cursors(state, dispatcher);
        request_all_outputs_redraw(state, dispatcher);
    }
    crate::ipc::mark_dirty_topics(state, dispatcher, crate::ipc::TopicMask::ANR);
    true
}

pub(crate) fn has_unresponsive(state: &State) -> bool {
    !state.anr.unresponsive.is_empty()
}

/// Live unresponsive windows visible to IPC/shell (hidden while session lock gates input).
pub(crate) fn active_unresponsive(state: &State) -> Vec<AnrWindowInfo> {
    if state.session_lock.input_gated() {
        return Vec::new();
    }
    state
        .anr
        .unresponsive
        .keys()
        .filter_map(|&window| {
            let toplevel = state.toplevel(window)?;
            let xwayland = toplevel.is_xwayland();
            let pid = if xwayland {
                toplevel.xwayland_pid()
            } else {
                let root_surface = state.window_root_surface(window)?;
                state
                    .client_process_info
                    .get(&root_surface.client_id())
                    .and_then(|info| info.as_deref())
                    .and_then(ProcessInfo::pid)
            };
            Some(AnrWindowInfo {
                window_id: window,
                app_id: toplevel.app_id().to_string(),
                title: toplevel.title().to_string(),
                pid,
                xwayland,
                snoozed: state.anr.snoozed_until.contains_key(&window),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{
        rc::Rc,
        time::{Duration, Instant},
    };

    use {
        super::*,
        crate::{
            clients::{Client, ClientAction, ClientId, ProcessInfo, Resolved},
            object::WaylandObject,
            protocol_generated::{WlSurfaceId, XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            runner::Dispatcher,
            session_lock::SessionLockPhase,
            state::State,
            test_support::{raw_request_from_event, state_for_tests},
            wayland_objects::{
                wl_surface::{Role, WlSurface},
                xdg_surface::{xdg_toplevel::XdgToplevel, XdgSurface},
                xdg_wm_base::XdgWmBase,
            },
        },
    };

    fn insert_wayland_window(
        state: &mut State,
        client_id: ClientId,
        wm_base_raw: u32,
        surface_raw: u32,
        app_id: &str,
        title: &str,
        pid: Option<libc::pid_t>,
    ) -> (WindowId, Resolved<XdgWmBaseId>) {
        if let Some(pid) = pid {
            state.set_client_process_info(
                client_id,
                Some(Rc::new(ProcessInfo::for_tests(app_id, pid))),
            );
        }

        let wm_base_id = XdgWmBaseId::from(wm_base_raw);
        let wm_base_oid = state.insert_object(XdgWmBase::new(wm_base_id));
        let wm_base = Resolved::new(client_id, wm_base_id, wm_base_oid);

        let wl_id = WlSurfaceId::from(surface_raw);
        let wl_oid = state.insert_object(WlSurface::new(wl_id, client_id, 6));
        let wl_surface = Resolved::new(client_id, wl_id, wl_oid);
        state.register_root_surface(wl_surface);

        let client = Client::new_for_tests(client_id);
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        wl_surface
            .ref_mut(state)
            .set_role(Role::XdgSurface, &mut client_dispatcher)
            .unwrap();

        let xdg_id = XdgSurfaceId::from(surface_raw + 100);
        let xdg_oid = state.insert_object(XdgSurface::new(xdg_id, wm_base, wl_surface, 7));
        let xdg_surface = Resolved::new(client_id, xdg_id, xdg_oid);
        wl_surface.ref_mut(state).set_xdg_surface_impl(xdg_surface);

        let window = state.allocate_window_id();
        let toplevel_id = XdgToplevelId::from(surface_raw + 200);
        let toplevel_obj = XdgToplevel::new(toplevel_id, xdg_surface, 7, window);
        let toplevel_oid = state.insert_object(toplevel_obj);
        let toplevel = Resolved::new(client_id, toplevel_id, toplevel_oid);
        toplevel.ref_mut(state).bind_object_id(toplevel_oid);
        xdg_surface
            .ref_mut(state)
            .test_assign_toplevel_role(toplevel);
        state.insert_window(window, wl_surface, toplevel_oid);

        let mut client_for_toplevel = Client::new_for_tests(client_id);
        let dispatcher_client = Client::new_for_tests(client_id);
        let mut toplevel_cd = dispatcher_client.test_dispatcher(&mut dispatcher);

        let mut title_raw = crate::clients::RawEvent::new(toplevel.wayland_id().into(), 2, 1);
        title_raw.string(title);
        XdgToplevel::on(
            toplevel,
            &mut client_for_toplevel,
            state,
            raw_request_from_event(title_raw),
            &mut toplevel_cd,
        )
        .unwrap();

        let mut app_id_raw = crate::clients::RawEvent::new(toplevel.wayland_id().into(), 3, 1);
        app_id_raw.string(app_id);
        XdgToplevel::on(
            toplevel,
            &mut client_for_toplevel,
            state,
            raw_request_from_event(app_id_raw),
            &mut toplevel_cd,
        )
        .unwrap();

        (window, wm_base)
    }

    fn queued_pings(
        dispatcher: &Dispatcher,
        client_id: ClientId,
    ) -> Vec<(Resolved<XdgWmBaseId>, u32)> {
        let mut pings = Vec::new();
        dispatcher.test_matching_actions_for::<ClientAction, ClientId>(client_id, |action| {
            if let ClientAction::SendWmBasePing { wm_base, serial } = action {
                pings.push((*wm_base, *serial));
            }
        });
        pings
    }

    #[test]
    fn ping_times_out_into_unresponsive_and_clears_on_late_pong() {
        let mut state = state_for_tests();
        state.ipc_enabled = true;
        let client_id = ClientId::from_raw(1);
        let (window, wm_base) =
            insert_wayland_window(&mut state, client_id, 10, 20, "foot", "Terminal", Some(4242));

        let t0 = Instant::now();
        let mut dispatcher = Dispatcher::default();
        ping_window(&mut state, window, t0, &mut dispatcher);

        let pings = queued_pings(&dispatcher, client_id);
        assert_eq!(pings.len(), 1);
        assert_eq!(pings[0].0, wm_base);
        let serial = pings[0].1;
        assert_ne!(serial, 0);
        assert!(dispatcher.test_has_queued_action::<AnrTimerAction>(|action| {
            matches!(action, AnrTimerAction::Arm { at } if *at == t0 + Duration::from_millis(5000))
        }));

        // Duplicate ping while in flight is ignored.
        let mut dispatcher2 = Dispatcher::default();
        ping_window(&mut state, window, t0 + Duration::from_millis(100), &mut dispatcher2);
        assert!(queued_pings(&dispatcher2, client_id).is_empty());

        // Not due yet at 4999ms.
        let mut dispatcher3 = Dispatcher::default();
        on_timer_fired(&mut state, t0 + Duration::from_millis(4999), &mut dispatcher3);
        assert!(!has_unresponsive(&state));
        assert!(active_unresponsive(&state).is_empty());

        // Expires at 5000ms.
        let mut dispatcher4 = Dispatcher::default();
        on_timer_fired(&mut state, t0 + Duration::from_millis(5000), &mut dispatcher4);
        assert!(has_unresponsive(&state));
        assert!(state.ipc_dirty_topics.contains(crate::ipc::TopicMask::ANR));
        assert_eq!(
            active_unresponsive(&state),
            vec![AnrWindowInfo {
                window_id: window,
                app_id: "foot".to_string(),
                title: "Terminal".to_string(),
                pid: Some(4242),
                xwayland: false,
                snoozed: false,
            }]
        );
        assert!(dispatcher4.test_has_queued_action::<AnrTimerAction>(|action| {
            matches!(action, AnrTimerAction::Disarm)
        }));

        // Wrong client or wrong serial does not clear unresponsive state.
        state.ipc_dirty_topics = crate::ipc::TopicMask::empty();
        let mut dispatcher5 = Dispatcher::default();
        on_wayland_pong(&mut state, ClientId::from_raw(99), serial, &mut dispatcher5);
        on_wayland_pong(&mut state, client_id, serial.wrapping_add(1), &mut dispatcher5);
        assert!(has_unresponsive(&state));
        assert!(state.ipc_dirty_topics.is_empty());

        // Matching late pong via xdg_wm_base request handler clears unresponsive state.
        let client = Client::new_for_tests(client_id);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher5);
        let mut raw = crate::clients::RawEvent::new(wm_base.wayland_id().into(), 3, 1);
        raw.uint(serial);
        let req = raw_request_from_event(raw);
        XdgWmBase::on(
            wm_base,
            &mut Client::new_for_tests(client_id),
            &mut state,
            req,
            &mut client_dispatcher,
        )
        .unwrap();
        assert!(!has_unresponsive(&state));
        assert!(active_unresponsive(&state).is_empty());
        assert!(state.ipc_dirty_topics.contains(crate::ipc::TopicMask::ANR));
    }

    #[test]
    fn wait_window_snoozes_modal_while_keeping_unresponsive_until_pong() {
        let mut state = state_for_tests();
        state.ipc_enabled = true;
        let client_id = ClientId::from_raw(2);
        let (window, _) =
            insert_wayland_window(&mut state, client_id, 11, 21, "firefox", "Browser", Some(9001));

        let t0 = Instant::now();
        let mut dispatcher = Dispatcher::default();
        ping_window(&mut state, window, t0, &mut dispatcher);
        let serial = queued_pings(&dispatcher, client_id)[0].1;
        on_timer_fired(&mut state, t0 + Duration::from_millis(5000), &mut dispatcher);
        assert!(has_unresponsive(&state));
        assert!(!active_unresponsive(&state)[0].snoozed);

        state.ipc_dirty_topics = crate::ipc::TopicMask::empty();
        let t1 = t0 + Duration::from_millis(6000);
        let mut wait_dispatcher = Dispatcher::default();
        wait_window(&mut state, window, t1, &mut wait_dispatcher);
        assert!(has_unresponsive(&state));
        let active = active_unresponsive(&state);
        assert_eq!(active.len(), 1);
        assert!(active[0].snoozed);
        assert!(state.ipc_dirty_topics.contains(crate::ipc::TopicMask::ANR));

        // Snoozed for one timeout period (5000ms): ping_window does not unsnooze early.
        state.ipc_dirty_topics = crate::ipc::TopicMask::empty();
        let mut during_snooze = Dispatcher::default();
        ping_window(&mut state, window, t1 + Duration::from_millis(4999), &mut during_snooze);
        assert!(queued_pings(&during_snooze, client_id).is_empty());
        assert!(active_unresponsive(&state)[0].snoozed);
        assert!(state.ipc_dirty_topics.is_empty());

        // Snooze expires at t1 + 5000ms: ping_window unsnoozes so the modal can re-open.
        let mut after_snooze = Dispatcher::default();
        ping_window(&mut state, window, t1 + Duration::from_millis(5000), &mut after_snooze);
        assert!(!active_unresponsive(&state)[0].snoozed);
        assert!(state.ipc_dirty_topics.contains(crate::ipc::TopicMask::ANR));

        // Late pong clears both unresponsive and snoozed state.
        wait_window(&mut state, window, t1 + Duration::from_millis(5100), &mut after_snooze);
        assert!(active_unresponsive(&state)[0].snoozed);
        let mut pong_dispatcher = Dispatcher::default();
        on_wayland_pong(&mut state, client_id, serial, &mut pong_dispatcher);
        assert!(!has_unresponsive(&state));
        assert!(active_unresponsive(&state).is_empty());
    }

    #[test]
    fn anr_timeout_zero_disables_pinging() {
        let mut state = state_for_tests();
        state.config.general.anr_timeout_ms = 0;
        let client_id = ClientId::from_raw(3);
        let (window, _) =
            insert_wayland_window(&mut state, client_id, 12, 22, "kitty", "Shell", None);

        let mut dispatcher = Dispatcher::default();
        ping_window(&mut state, window, Instant::now(), &mut dispatcher);

        assert!(queued_pings(&dispatcher, client_id).is_empty());
        assert!(!dispatcher.test_has_queued_action::<AnrTimerAction>(|_| true));
        assert!(!has_unresponsive(&state));
    }

    #[test]
    fn active_unresponsive_hidden_while_session_locked() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(4);
        let (window, _) =
            insert_wayland_window(&mut state, client_id, 13, 23, "gedit", "Notes", Some(77));

        let t0 = Instant::now();
        let mut dispatcher = Dispatcher::default();
        ping_window(&mut state, window, t0, &mut dispatcher);
        on_timer_fired(&mut state, t0 + Duration::from_millis(5000), &mut dispatcher);

        assert_eq!(active_unresponsive(&state).len(), 1);

        state
            .session_lock
            .set_phase_for_tests(SessionLockPhase::Locked);
        assert!(has_unresponsive(&state));
        assert!(active_unresponsive(&state).is_empty());

        state
            .session_lock
            .set_phase_for_tests(SessionLockPhase::Unlocked);
        assert_eq!(active_unresponsive(&state).len(), 1);
    }

    #[test]
    fn kill_window_on_xwayland_never_sigkills_server_pid() {
        use std::cell::Cell;

        struct FakeXToplevel {
            window: WindowId,
            pid: Option<u32>,
            kill_requested: Rc<Cell<bool>>,
        }

        impl crate::window::Toplevel for FakeXToplevel {
            fn window(&self) -> WindowId {
                self.window
            }
            fn title(&self) -> &str {
                "XApp"
            }
            fn app_id(&self) -> &str {
                "xapp"
            }
            fn parent_window(&self) -> Option<WindowId> {
                None
            }
            fn size_constraints(&self) -> crate::window::InteractiveSizeConstraints {
                crate::window::InteractiveSizeConstraints::new(None, None)
            }
            fn minimum_size(&self) -> Option<(i32, i32)> {
                None
            }
            fn is_maximized(&self) -> bool {
                false
            }
            fn is_fullscreen_requested(&self) -> bool {
                false
            }
            fn decoration_mode(&self) -> crate::window::ToplevelDecorationMode {
                crate::window::ToplevelDecorationMode::ServerSide
            }
            fn request_close(&self, _dispatcher: &mut Dispatcher) {}
            fn is_xwayland(&self) -> bool {
                true
            }
            fn xwayland_pid(&self) -> Option<u32> {
                self.pid
            }
            fn request_xwayland_kill(&self, _dispatcher: &mut Dispatcher) {
                self.kill_requested.set(true);
            }
            fn interactive_resize(
                &self,
                _dispatcher: &mut Dispatcher,
                _size: (i32, i32),
                _resizing: bool,
            ) {
            }
            fn set_requested_fullscreen(&mut self, _fullscreen: bool) {}
        }

        impl crate::object::Object for FakeXToplevel {
            fn as_toplevel(&self) -> Option<&dyn crate::window::Toplevel> {
                Some(self)
            }
            fn as_toplevel_mut(&mut self) -> Option<&mut dyn crate::window::Toplevel> {
                Some(self)
            }
        }

        let mut state = state_for_tests();
        state.ipc_enabled = true;
        let xwayland_client = ClientId::from_raw(50);
        // Use our own PID as Xwayland's server PID: if kill_window ever sent SIGKILL
        // to the Wayland client PID for an XWayland window, this test process would die.
        state.set_client_process_info(
            xwayland_client,
            Some(Rc::new(ProcessInfo::for_tests("Xwayland", std::process::id() as libc::pid_t))),
        );

        let wl_id = WlSurfaceId::from(30);
        let wl_oid = state.insert_object(WlSurface::new(wl_id, xwayland_client, 6));
        let wl_surface = Resolved::new(xwayland_client, wl_id, wl_oid);
        state.register_root_surface(wl_surface);

        let window = state.allocate_window_id();
        let kill_requested = Rc::new(Cell::new(false));
        let toplevel_oid = state.insert_object(FakeXToplevel {
            window,
            pid: Some(98765),
            kill_requested: Rc::clone(&kill_requested),
        });
        state.insert_window(window, wl_surface, toplevel_oid);

        let t0 = Instant::now();
        let mut dispatcher = Dispatcher::default();
        ping_window(&mut state, window, t0, &mut dispatcher);
        on_timer_fired(&mut state, t0 + Duration::from_millis(5000), &mut dispatcher);
        assert_eq!(
            active_unresponsive(&state),
            vec![AnrWindowInfo {
                window_id: window,
                app_id: "xapp".to_string(),
                title: "XApp".to_string(),
                pid: Some(98765),
                xwayland: true,
                snoozed: false,
            }]
        );

        state.ipc_dirty_topics = crate::ipc::TopicMask::empty();
        let mut kill_dispatcher = Dispatcher::default();
        assert!(kill_window(&mut state, window, &mut kill_dispatcher));
        assert!(kill_requested.get());
        assert!(!kill_dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::Close { id } if *id == xwayland_client)
        }));
        assert!(!has_unresponsive(&state));
        assert!(state.ipc_dirty_topics.contains(crate::ipc::TopicMask::ANR));
        assert!(!kill_window(&mut state, WindowId::for_tests(9999), &mut kill_dispatcher));
    }

    #[test]
    fn anr_dim_desat_matrix_preserves_neutral_gray_luminance_at_76_percent() {
        let apply = |rgb: [f64; 3]| -> [f64; 3] {
            [
                ANR_DIM_DESAT_MATRIX[0][0] * rgb[0]
                    + ANR_DIM_DESAT_MATRIX[0][1] * rgb[1]
                    + ANR_DIM_DESAT_MATRIX[0][2] * rgb[2],
                ANR_DIM_DESAT_MATRIX[1][0] * rgb[0]
                    + ANR_DIM_DESAT_MATRIX[1][1] * rgb[1]
                    + ANR_DIM_DESAT_MATRIX[1][2] * rgb[2],
                ANR_DIM_DESAT_MATRIX[2][0] * rgb[0]
                    + ANR_DIM_DESAT_MATRIX[2][1] * rgb[1]
                    + ANR_DIM_DESAT_MATRIX[2][2] * rgb[2],
            ]
        };

        let white = apply([1.0, 1.0, 1.0]);
        for channel in white {
            assert!((channel - 0.76).abs() < 1e-12, "expected 0.76, got {channel}");
        }

        let red = apply([1.0, 0.0, 0.0]);
        assert!(red[0] > red[1]);
        assert!((red[1] - red[2]).abs() < 1e-12);
        assert!(red[1] > 0.0, "expected partial desaturation to lift green/blue");
        let chroma = red[0] - red[1];
        assert!((chroma - 0.76 * 0.45).abs() < 1e-12, "expected chroma 0.76 * 0.45, got {chroma}");
    }
}
