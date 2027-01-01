//! IPC for clients that need compositor state Wayland does not expose.
//!
//! [`proto`] is the wire format. `temactl` compiles that file by path, so it
//! depends only on `std`, `serde`, and `serde_json`. [`snapshot`] reads
//! compositor state. [`server`] accepts connections and [`connection`] answers
//! one client.

pub(crate) mod connection;
pub(crate) use tema_ipc as proto;
pub(crate) mod server;
pub(crate) mod snapshot;

pub(crate) use server::{IpcServer, IpcServerAction};

use std::time::{Duration, Instant};

use crate::{runner::Dispatcher, state::State, window::WindowId};

bitflags::bitflags! {
    /// Bitmask over the 10 snapshot-backed `tema_ipc::Topic` variants.
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub(crate) struct TopicMask: u16 {
        const FOCUSED_WINDOW  = 1 << 0;
        const WORKSPACES      = 1 << 1;
        const OUTPUTS         = 1 << 2;
        const NIGHT_LIGHT     = 1 << 3;
        const WINDOWS         = 1 << 4;
        const WINDOW_SWITCHER = 1 << 5;
        const CONFIG_ERRORS   = 1 << 6;
        const ANR             = 1 << 7;
        const SESSION_LOCK    = 1 << 8;
        const KEYBOARD_STATE  = 1 << 9;

        const DEFAULT_SNAPSHOT =
            Self::FOCUSED_WINDOW.bits()
            | Self::WORKSPACES.bits()
            | Self::OUTPUTS.bits()
            | Self::NIGHT_LIGHT.bits();
        const ALL =
            Self::FOCUSED_WINDOW.bits()
            | Self::WORKSPACES.bits()
            | Self::OUTPUTS.bits()
            | Self::NIGHT_LIGHT.bits()
            | Self::WINDOWS.bits()
            | Self::WINDOW_SWITCHER.bits()
            | Self::CONFIG_ERRORS.bits()
            | Self::ANR.bits()
            | Self::SESSION_LOCK.bits()
            | Self::KEYBOARD_STATE.bits();
    }
}

impl TopicMask {
    pub(crate) fn from_topic(topic: tema_ipc::Topic) -> Self {
        match topic {
            tema_ipc::Topic::FocusedWindow => Self::FOCUSED_WINDOW,
            tema_ipc::Topic::Workspaces => Self::WORKSPACES,
            tema_ipc::Topic::Outputs => Self::OUTPUTS,
            tema_ipc::Topic::NightLight => Self::NIGHT_LIGHT,
            tema_ipc::Topic::Windows => Self::WINDOWS,
            tema_ipc::Topic::WindowSwitcher => Self::WINDOW_SWITCHER,
            tema_ipc::Topic::ConfigErrors => Self::CONFIG_ERRORS,
            tema_ipc::Topic::Anr => Self::ANR,
            tema_ipc::Topic::SessionLock => Self::SESSION_LOCK,
            tema_ipc::Topic::KeyboardState => Self::KEYBOARD_STATE,
            tema_ipc::Topic::Bell | tema_ipc::Topic::GlobalShortcuts => Self::empty(),
        }
    }

    pub(crate) fn for_subscriber(topics: &std::collections::BTreeSet<tema_ipc::Topic>) -> Self {
        if topics.is_empty() {
            Self::DEFAULT_SNAPSHOT
        } else {
            topics
                .iter()
                .copied()
                .fold(Self::empty(), |acc, t| acc | Self::from_topic(t))
        }
    }
}

/// Coalesce every IPC-visible change in this runner turn into one [`IpcServerAction::Refresh`].
pub(crate) fn mark_dirty_topics(state: &mut State, dispatcher: &mut Dispatcher, topics: TopicMask) {
    if !state.ipc_enabled || topics.is_empty() {
        return;
    }
    // Temporary Phase 1 bridge so tests that reset `state.ipc_dirty = false`
    // directly keep passing until Phase 2 removes `ipc_dirty: bool`.
    if !state.ipc_dirty {
        state.ipc_dirty_topics = TopicMask::empty();
    }
    let was_empty = state.ipc_dirty_topics.is_empty();
    state.ipc_dirty_topics |= topics;
    state.ipc_dirty = true;
    if was_empty {
        dispatcher.dispatch(IpcServerAction::Refresh);
    }
}

/// Coalesce every IPC-visible change in this runner turn into one [`IpcServerAction::Refresh`].
pub(crate) fn mark_dirty(state: &mut State, dispatcher: &mut Dispatcher) {
    mark_dirty_topics(state, dispatcher, TopicMask::ALL);
}

/// One `bell` event per window per 100 ms. `None` is a ring with no surface.
pub(crate) fn bell(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    window: Option<WindowId>,
    now: Instant,
) {
    if !state.ipc_enabled {
        return;
    }
    if let Some(last) = state.bell_last.get(&window) {
        if now.saturating_duration_since(*last) < Duration::from_millis(100) {
            return;
        }
    }
    state.bell_last.insert(window, now);
    dispatcher.dispatch(IpcServerAction::Bell { window: window.map(WindowId::as_u64) });
}

#[cfg(test)]
mod tests {
    use crate::runner::Dispatcher;

    use super::IpcServerAction;

    #[test]
    fn display_name_matches_the_wayland_socket() {
        assert_eq!(super::proto::DISPLAY_NAME, crate::clients::WAYLAND_DISPLAY_NAME);
    }

    #[test]
    fn mark_dirty_queues_one_refresh_until_the_flag_clears() {
        let mut state = crate::test_support::state_for_tests();
        let mut dispatcher = Dispatcher::default();
        super::mark_dirty(&mut state, &mut dispatcher);
        assert!(!state.ipc_dirty);
        assert_eq!(dispatcher.test_count_queued_action::<IpcServerAction>(|_| true), 0);

        state.ipc_enabled = true;
        super::mark_dirty(&mut state, &mut dispatcher);
        super::mark_dirty(&mut state, &mut dispatcher);
        assert!(state.ipc_dirty);
        assert_eq!(
            dispatcher.test_count_queued_action::<IpcServerAction>(|action| {
                matches!(action, IpcServerAction::Refresh)
            }),
            1
        );

        state.ipc_dirty = false;
        super::mark_dirty(&mut state, &mut dispatcher);
        assert_eq!(
            dispatcher.test_count_queued_action::<IpcServerAction>(|action| {
                matches!(action, IpcServerAction::Refresh)
            }),
            2
        );
    }

    #[test]
    fn bell_throttles_per_window_and_destroy_clears_the_entry() {
        use std::time::Duration;

        let mut state = crate::test_support::state_for_tests();
        state.ipc_enabled = true;
        let mut dispatcher = Dispatcher::default();
        let start = std::time::Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let window_a = crate::window::WindowId::for_tests(4);
        let window_b = crate::window::WindowId::for_tests(9);

        super::bell(&mut state, &mut dispatcher, None, at(0));
        super::bell(&mut state, &mut dispatcher, None, at(99));
        super::bell(&mut state, &mut dispatcher, Some(window_a), at(0));
        super::bell(&mut state, &mut dispatcher, Some(window_a), at(50));
        super::bell(&mut state, &mut dispatcher, Some(window_b), at(50));
        assert_eq!(
            bell_windows(&mut dispatcher),
            vec![None, Some(window_a.as_u64()), Some(window_b.as_u64())]
        );

        super::bell(&mut state, &mut dispatcher, Some(window_a), at(100));
        assert_eq!(bell_windows(&mut dispatcher), vec![Some(window_a.as_u64())]);

        state.destroy_window(window_a);
        super::bell(&mut state, &mut dispatcher, Some(window_a), at(150));
        assert_eq!(bell_windows(&mut dispatcher), vec![Some(window_a.as_u64())]);
    }

    fn bell_windows(dispatcher: &mut Dispatcher) -> Vec<Option<u64>> {
        dispatcher
            .test_take_queued_actions::<IpcServerAction>()
            .into_iter()
            .map(|action| match action {
                IpcServerAction::Bell { window } => window,
                other => panic!("unexpected ipc action {other:?}"),
            })
            .collect()
    }
}
