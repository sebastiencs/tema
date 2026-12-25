use crate::{seats::SeatId, window::WindowId};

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
        }
    }
}
