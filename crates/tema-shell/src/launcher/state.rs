use crate::{
    ctl::LauncherMode,
    ui::{TextInput, TextInputEvent},
    wayland::xkb::KeyModifiers,
};

use super::{
    run_query, DesktopAction, EffectiveMode, LauncherItem, LauncherItemKind, QueryContext,
};

const XKB_KEY_TAB: u32 = 0xff09;
const XKB_KEY_RETURN: u32 = 0xff0d;
const XKB_KEY_ESCAPE: u32 = 0xff1b;
const XKB_KEY_UP: u32 = 0xff52;
const XKB_KEY_DOWN: u32 = 0xff54;
const XKB_KEY_KP_ENTER: u32 = 0xff8d;

const MAX_VISIBLE_ROWS: usize = 50;

/// Action requested by [`LauncherState::handle_key`].
#[derive(Clone, Debug, PartialEq)]
pub enum LauncherCommand {
    None,
    Redraw,
    Close,
    Activate {
        item: LauncherItem,
        /// When `Some(idx)`, invokes `DesktopEntry.actions[idx]` on an `App` item.
        action_idx: Option<usize>,
    },
}

/// Keyboard, selection, scroll, and actions-popover controller for the launcher.
#[derive(Clone, Debug)]
pub struct LauncherState {
    pub input: TextInput,
    pub base_mode: LauncherMode,
    pub effective_mode: EffectiveMode,
    pub items: Vec<LauncherItem>,
    pub selected: usize,
    pub scroll_offset: usize,
    pub visible_rows: usize,
    pub actions_popover_open: bool,
    pub action_selected: usize,
    /// Active tab for `bento` layout (M15c); defaults to `EffectiveMode::All`.
    pub bento_tab: EffectiveMode,
}

impl LauncherState {
    /// Create a new [`LauncherState`] for `base_mode` with `visible_rows` clamped to `1..=50`.
    pub fn new(base_mode: LauncherMode, visible_rows: usize) -> Self {
        let initial_mode = launcher_mode_to_effective(base_mode);
        Self {
            input: TextInput::default(),
            base_mode,
            effective_mode: initial_mode,
            items: Vec::new(),
            selected: 0,
            scroll_offset: 0,
            visible_rows: visible_rows.clamp(1, MAX_VISIBLE_ROWS),
            actions_popover_open: false,
            action_selected: 0,
            bento_tab: initial_mode,
        }
    }

    /// Switch the launcher's base mode and reset selection, scroll, and popover state.
    pub fn set_mode(&mut self, mode: LauncherMode) {
        let mapped = launcher_mode_to_effective(mode);
        self.base_mode = mode;
        self.effective_mode = mapped;
        self.actions_popover_open = false;
        self.action_selected = 0;
        self.selected = 0;
        self.scroll_offset = 0;
        self.bento_tab = mapped;
    }

    /// Re-run the launcher query while preserving the selected item's `id` when present.
    pub fn refresh(&mut self, ctx: &QueryContext<'_>) {
        let prev_id = self.selected_item().map(|item| item.id.clone());
        let output = run_query(self.input.text(), self.base_mode, ctx);
        self.effective_mode = output.effective_mode;
        self.items = output.items;

        if self.items.is_empty() {
            self.selected = 0;
        } else if let Some(prev_id) = prev_id {
            if let Some(idx) = self.items.iter().position(|item| item.id == prev_id) {
                self.selected = idx;
            } else {
                self.selected = self.selected.min(self.items.len() - 1);
            }
        } else {
            self.selected = self.selected.min(self.items.len() - 1);
        }

        let action_len = self.selected_app_actions().len();
        if action_len == 0 {
            self.actions_popover_open = false;
            self.action_selected = 0;
        } else {
            self.action_selected = self.action_selected.min(action_len - 1);
        }

        self.ensure_selected_visible();
    }

    pub fn selected_item(&self) -> Option<&LauncherItem> {
        self.items.get(self.selected)
    }

    pub fn selected_app_actions(&self) -> &[DesktopAction] {
        match self.selected_item().map(|item| &item.kind) {
            Some(LauncherItemKind::App { actions, .. }) => actions.as_slice(),
            _ => &[],
        }
    }

    /// Select `idx` if in bounds, closing the actions popover if selection changed.
    pub fn select_index(&mut self, idx: usize) -> bool {
        if idx >= self.items.len() {
            return false;
        }
        let prev_selected = self.selected;
        let prev_scroll = self.scroll_offset;
        if idx != self.selected {
            self.selected = idx;
            self.actions_popover_open = false;
            self.action_selected = 0;
        }
        self.ensure_selected_visible();
        self.selected != prev_selected || self.scroll_offset != prev_scroll
    }

    /// Scroll the result viewport by `delta_rows`, clamping to valid offsets.
    pub fn scroll_by(&mut self, delta_rows: i32) -> bool {
        let max_offset = self.items.len().saturating_sub(self.visible_rows);
        let next = if delta_rows >= 0 {
            self.scroll_offset
                .saturating_add(delta_rows as usize)
                .min(max_offset)
        } else {
            self.scroll_offset
                .saturating_sub(delta_rows.unsigned_abs() as usize)
                .min(max_offset)
        };
        if next == self.scroll_offset {
            return false;
        }
        self.scroll_offset = next;
        true
    }

    /// Handle a keyboard event and return the resulting [`LauncherCommand`].
    pub fn handle_key(
        &mut self,
        keysym: u32,
        utf8: &str,
        pressed: bool,
        modifiers: KeyModifiers,
        ctx: &QueryContext<'_>,
    ) -> LauncherCommand {
        if !pressed {
            return LauncherCommand::None;
        }

        if keysym == XKB_KEY_ESCAPE {
            if self.actions_popover_open {
                self.actions_popover_open = false;
                self.action_selected = 0;
                return LauncherCommand::Redraw;
            }
            return LauncherCommand::Close;
        }

        if keysym == XKB_KEY_TAB {
            if !self.selected_app_actions().is_empty() {
                self.actions_popover_open = !self.actions_popover_open;
                self.action_selected = 0;
                return LauncherCommand::Redraw;
            }
            return LauncherCommand::None;
        }

        let is_up = keysym == XKB_KEY_UP
            || (modifiers.ctrl
                && (keysym == 0x0070 || keysym == 0x0050 || keysym == 0x006b || keysym == 0x004b));
        if is_up {
            if self.actions_popover_open {
                self.action_selected = self.action_selected.saturating_sub(1);
            } else {
                self.selected = self.selected.saturating_sub(1);
                self.ensure_selected_visible();
            }
            return LauncherCommand::Redraw;
        }

        let is_down = keysym == XKB_KEY_DOWN
            || (modifiers.ctrl
                && (keysym == 0x006e || keysym == 0x004e || keysym == 0x006a || keysym == 0x004a));
        if is_down {
            if self.actions_popover_open {
                let max_action = self.selected_app_actions().len().saturating_sub(1);
                self.action_selected = (self.action_selected + 1).min(max_action);
            } else {
                let max_item = self.items.len().saturating_sub(1);
                self.selected = (self.selected + 1).min(max_item);
                self.ensure_selected_visible();
            }
            return LauncherCommand::Redraw;
        }

        if keysym == XKB_KEY_RETURN || keysym == XKB_KEY_KP_ENTER {
            if let Some(item) = self.selected_item().cloned() {
                let action_idx = if self.actions_popover_open
                    && self.action_selected < self.selected_app_actions().len()
                {
                    Some(self.action_selected)
                } else {
                    None
                };
                return LauncherCommand::Activate { item, action_idx };
            }
            return LauncherCommand::None;
        }

        match self.input.handle_key(keysym, utf8, modifiers) {
            TextInputEvent::Changed => {
                self.actions_popover_open = false;
                self.action_selected = 0;
                self.refresh(ctx);
                self.selected = 0;
                self.scroll_offset = 0;
                LauncherCommand::Redraw
            }
            TextInputEvent::CursorMoved => LauncherCommand::Redraw,
            TextInputEvent::None => LauncherCommand::None,
        }
    }

    fn ensure_selected_visible(&mut self) {
        let max_offset = self.items.len().saturating_sub(self.visible_rows);
        if self.scroll_offset > max_offset {
            self.scroll_offset = max_offset;
        }
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + self.visible_rows {
            self.scroll_offset = self.selected + 1 - self.visible_rows;
        }
        self.scroll_offset = self.scroll_offset.min(max_offset);
    }
}

fn launcher_mode_to_effective(mode: LauncherMode) -> EffectiveMode {
    match mode {
        LauncherMode::All => EffectiveMode::All,
        LauncherMode::Apps => EffectiveMode::Apps,
        LauncherMode::Windows => EffectiveMode::Windows,
        LauncherMode::Calc => EffectiveMode::Calc,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::launcher::{DesktopEntry, FrecencyStore};

    use super::*;

    const NO_MODS: KeyModifiers =
        KeyModifiers { ctrl: false, alt: false, shift: false, logo: false };
    const CTRL: KeyModifiers = KeyModifiers { ctrl: true, alt: false, shift: false, logo: false };

    fn empty_frecency() -> FrecencyStore {
        FrecencyStore::load(PathBuf::from("/nonexistent/tema-shell-state-test-frecency.json"))
    }

    fn sample_entry(id: &str, name: &str, actions: Vec<DesktopAction>) -> DesktopEntry {
        DesktopEntry {
            id: id.to_string(),
            name: name.to_string(),
            generic_name: None,
            comment: None,
            icon: None,
            exec: id.to_string(),
            working_dir: None,
            terminal: false,
            keywords: Vec::new(),
            categories: Vec::new(),
            startup_wm_class: None,
            actions,
        }
    }

    #[test]
    fn navigates_results_scrolls_and_activates_selected() {
        let entries = vec![
            sample_entry("app-a", "Alpha", Vec::new()),
            sample_entry("app-b", "Beta", Vec::new()),
            sample_entry("app-c", "Charlie", Vec::new()),
            sample_entry("app-d", "Delta", Vec::new()),
            sample_entry("app-e", "Echo", Vec::new()),
        ];
        let frecency = empty_frecency();
        let ctx = QueryContext {
            entries: &entries,
            windows: &[],
            workspaces: &[],
            frecency: &frecency,
            show_actions: true,
            now_unix_secs: 1_700_000_000,
        };

        let mut state = LauncherState::new(LauncherMode::Apps, 2);
        assert_eq!(state.visible_rows, 2);
        assert_eq!(state.bento_tab, EffectiveMode::Apps);
        assert_eq!(LauncherState::new(LauncherMode::All, 0).visible_rows, 1);
        assert_eq!(LauncherState::new(LauncherMode::Calc, 100).visible_rows, 50);

        state.refresh(&ctx);
        assert_eq!(state.items.len(), 5);
        assert_eq!(state.selected, 0);
        assert_eq!(state.scroll_offset, 0);

        // Key releases are ignored.
        assert_eq!(state.handle_key(XKB_KEY_DOWN, "", false, NO_MODS, &ctx), LauncherCommand::None);

        // Down / Ctrl+N / Ctrl+J advance selection and update scroll_offset.
        assert_eq!(
            state.handle_key(XKB_KEY_DOWN, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.selected, 1);
        assert_eq!(state.scroll_offset, 0);

        assert_eq!(state.handle_key(0x006e, "", true, CTRL, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.selected, 2);
        assert_eq!(state.scroll_offset, 1);

        assert_eq!(state.handle_key(0x004a, "", true, CTRL, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.selected, 3);
        assert_eq!(state.scroll_offset, 2);

        // Clamp at last item.
        assert_eq!(
            state.handle_key(XKB_KEY_DOWN, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.selected, 4);
        assert_eq!(state.scroll_offset, 3);
        assert_eq!(
            state.handle_key(XKB_KEY_DOWN, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.selected, 4);

        // Refresh preserves selected ID even if the list reorders/shrinks.
        let narrowed = vec![
            sample_entry("app-d", "Delta", Vec::new()),
            sample_entry("app-e", "Echo", Vec::new()),
        ];
        let narrowed_ctx = QueryContext { entries: &narrowed, ..ctx };
        state.refresh(&narrowed_ctx);
        assert_eq!(state.selected_item().map(|i| i.id.as_str()), Some("app:app-e"));
        assert_eq!(state.selected, 1);
        assert_eq!(state.scroll_offset, 0);

        // Refresh clamps selected when previously selected ID vanishes.
        let single = vec![sample_entry("app-a", "Alpha", Vec::new())];
        let single_ctx = QueryContext { entries: &single, ..ctx };
        state.refresh(&single_ctx);
        assert_eq!(state.selected, 0);
        assert_eq!(state.selected_item().map(|i| i.id.as_str()), Some("app:app-a"));

        // Restore full list, test Up / Ctrl+P / Ctrl+K, scroll_by, select_index, and Return.
        state.refresh(&ctx);
        assert!(state.select_index(3));
        assert_eq!(state.selected, 3);
        assert_eq!(state.scroll_offset, 2);
        assert!(!state.select_index(3));
        assert!(!state.select_index(99));

        assert_eq!(state.handle_key(0x0070, "", true, CTRL, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.selected, 2);
        assert_eq!(state.handle_key(0x004b, "", true, CTRL, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.selected, 1);
        assert_eq!(state.scroll_offset, 1);
        assert_eq!(state.handle_key(XKB_KEY_UP, "", true, NO_MODS, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.selected, 0);
        assert_eq!(state.scroll_offset, 0);
        assert_eq!(state.handle_key(XKB_KEY_UP, "", true, NO_MODS, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.selected, 0);

        assert!(state.scroll_by(10));
        assert_eq!(state.scroll_offset, 3);
        assert!(!state.scroll_by(1));
        assert!(state.scroll_by(-10));
        assert_eq!(state.scroll_offset, 0);

        // Activate selected item with Return and KP_Enter.
        assert!(state.select_index(1));
        let expected_item = state.selected_item().unwrap().clone();
        assert_eq!(
            state.handle_key(XKB_KEY_RETURN, "\r", true, NO_MODS, &ctx),
            LauncherCommand::Activate { item: expected_item.clone(), action_idx: None }
        );
        assert_eq!(
            state.handle_key(XKB_KEY_KP_ENTER, "\r", true, NO_MODS, &ctx),
            LauncherCommand::Activate { item: expected_item, action_idx: None }
        );

        // Typing refreshes and resets selected and scroll_offset to 0.
        assert_eq!(state.handle_key(0x0065, "e", true, NO_MODS, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.selected, 0);
        assert_eq!(state.scroll_offset, 0);
        assert_eq!(state.selected_item().map(|i| i.id.as_str()), Some("app:app-e"));

        // set_mode maps bento_tab and resets state.
        state.set_mode(LauncherMode::Windows);
        assert_eq!(state.bento_tab, EffectiveMode::Windows);
        assert_eq!(state.base_mode, LauncherMode::Windows);
        assert_eq!(state.selected, 0);
    }

    #[test]
    fn tab_toggles_actions_popover_and_escape_closes_popover_first() {
        let firefox_actions = vec![
            DesktopAction {
                id: "new-window".to_string(),
                name: "Open a New Window".to_string(),
                icon: None,
                exec: "firefox --new-window".to_string(),
            },
            DesktopAction {
                id: "private".to_string(),
                name: "Open a New Private Window".to_string(),
                icon: None,
                exec: "firefox --private-window".to_string(),
            },
        ];
        let entries = vec![
            sample_entry("firefox", "Firefox", firefox_actions),
            sample_entry("bare", "Bare App", Vec::new()),
        ];
        let frecency = empty_frecency();
        let ctx = QueryContext {
            entries: &entries,
            windows: &[],
            workspaces: &[],
            frecency: &frecency,
            show_actions: false,
            now_unix_secs: 1_700_000_000,
        };

        let mut state = LauncherState::new(LauncherMode::Apps, 6);
        state.refresh(&ctx);

        // Selected item ("bare" comes before "firefox" alphabetically) has no actions: Tab is a no-op.
        assert_eq!(state.selected_item().map(|i| i.id.as_str()), Some("app:bare"));
        assert_eq!(state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx), LauncherCommand::None);
        assert!(!state.actions_popover_open);

        // Select Firefox which has 2 DesktopActions.
        assert!(state.select_index(1));
        assert_eq!(state.selected_app_actions().len(), 2);

        // Tab opens the popover.
        assert_eq!(
            state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert!(state.actions_popover_open);
        assert_eq!(state.action_selected, 0);

        // Down / Up navigate popover actions and clamp within 0..2.
        assert_eq!(
            state.handle_key(XKB_KEY_DOWN, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.action_selected, 1);
        assert_eq!(
            state.handle_key(XKB_KEY_DOWN, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.action_selected, 1);

        // Refresh while popover is open clamps action_selected when actions shrink.
        let one_action_entries = vec![sample_entry(
            "firefox",
            "Firefox",
            vec![DesktopAction {
                id: "new-window".to_string(),
                name: "Open a New Window".to_string(),
                icon: None,
                exec: "firefox --new-window".to_string(),
            }],
        )];
        let one_action_ctx = QueryContext { entries: &one_action_entries, ..ctx };
        state.refresh(&one_action_ctx);
        assert!(state.actions_popover_open);
        assert_eq!(state.action_selected, 0);

        // Restore 2 actions, navigate to index 1, activate with Return.
        state.refresh(&ctx);
        assert_eq!(
            state.handle_key(XKB_KEY_DOWN, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.action_selected, 1);
        let firefox_item = state.selected_item().unwrap().clone();
        assert_eq!(
            state.handle_key(XKB_KEY_RETURN, "\r", true, NO_MODS, &ctx),
            LauncherCommand::Activate { item: firefox_item, action_idx: Some(1) }
        );

        // First Escape closes popover without closing the launcher.
        assert_eq!(
            state.handle_key(XKB_KEY_ESCAPE, "\x1b", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert!(!state.actions_popover_open);
        assert_eq!(state.action_selected, 0);

        // Second Escape closes the launcher itself.
        assert_eq!(
            state.handle_key(XKB_KEY_ESCAPE, "\x1b", true, NO_MODS, &ctx),
            LauncherCommand::Close
        );

        // Tab toggles open and closed; refresh with empty actions closes popover.
        assert_eq!(
            state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert!(state.actions_popover_open);
        let no_action_entries = vec![sample_entry("firefox", "Firefox", Vec::new())];
        let no_action_ctx = QueryContext { entries: &no_action_entries, ..ctx };
        state.refresh(&no_action_ctx);
        assert!(!state.actions_popover_open);
        assert_eq!(state.action_selected, 0);
    }
}
