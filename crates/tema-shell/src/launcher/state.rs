use crate::{
    config::LauncherLayout,
    ctl::LauncherMode,
    ui::{TextInput, TextInputEvent},
    wayland::xkb::KeyModifiers,
};

use super::{
    run_query, run_query_for_mode, DesktopAction, EffectiveMode, LauncherItem, LauncherItemKind,
    QueryContext,
};

const XKB_KEY_TAB: u32 = 0xff09;
const XKB_KEY_ISO_LEFT_TAB: u32 = 0xfe20;
const XKB_KEY_RETURN: u32 = 0xff0d;
const XKB_KEY_ESCAPE: u32 = 0xff1b;
const XKB_KEY_LEFT: u32 = 0xff51;
const XKB_KEY_UP: u32 = 0xff52;
const XKB_KEY_RIGHT: u32 = 0xff53;
const XKB_KEY_DOWN: u32 = 0xff54;
const XKB_KEY_KP_ENTER: u32 = 0xff8d;

const MAX_VISIBLE_ROWS: usize = 50;

pub const BENTO_GRID_COLUMNS: usize = 4;
pub const BENTO_GRID_MAX_TILES: usize = 8;
pub const SPLIT_MAX_VISIBLE_ROWS: usize = 7;
pub const SPLIT_MAX_QUICK_ACTIONS: usize = 4;
pub const BENTO_LIST_MAX_VISIBLE_ROWS: usize = 6;
pub const MINIMAL_MAX_VISIBLE_ROWS: usize = 8;
pub const PALETTE_MAX_VISIBLE_ROWS_STATE: usize = 6;

const BENTO_TABS: [EffectiveMode; 5] = [
    EffectiveMode::All,
    EffectiveMode::Apps,
    EffectiveMode::Windows,
    EffectiveMode::Calc,
    EffectiveMode::Actions,
];

/// Return the clamped visible-row (or tile) cap for `layout` given `max_results`.
pub fn layout_visible_cap(layout: LauncherLayout, max_results: u32) -> usize {
    let cap = match layout {
        LauncherLayout::Palette => PALETTE_MAX_VISIBLE_ROWS_STATE,
        LauncherLayout::Split => SPLIT_MAX_VISIBLE_ROWS,
        LauncherLayout::Bento => BENTO_GRID_MAX_TILES,
        LauncherLayout::Minimal => MINIMAL_MAX_VISIBLE_ROWS,
    };
    (max_results as usize).clamp(1, cap)
}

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
    pub layout: LauncherLayout,
    pub split_actions_focused: bool,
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
            layout: LauncherLayout::Palette,
            split_actions_focused: false,
        }
    }

    /// Update the active launcher layout and visible-row cap, resetting action focus state.
    pub fn set_layout(&mut self, layout: LauncherLayout, max_results: u32) {
        self.layout = layout;
        self.visible_rows = layout_visible_cap(layout, max_results);
        self.actions_popover_open = false;
        self.split_actions_focused = false;
        self.action_selected = 0;
        self.ensure_selected_visible();
    }

    /// Return `true` when `Bento` should render as a 4-column icon grid rather than a list.
    pub fn is_bento_grid_active(&self) -> bool {
        self.layout == LauncherLayout::Bento
            && self.visible_rows >= BENTO_GRID_COLUMNS
            && self.input.is_empty()
            && matches!(self.bento_tab, EffectiveMode::All | EffectiveMode::Apps)
    }

    /// Return the effective number of visible items in the current layout/view mode.
    pub fn effective_visible_count(&self) -> usize {
        if self.layout == LauncherLayout::Bento && !self.is_bento_grid_active() {
            self.visible_rows.min(BENTO_LIST_MAX_VISIBLE_ROWS).max(1)
        } else {
            self.visible_rows.max(1)
        }
    }

    /// Switch the active `bento` tab, reset selection/scroll/action state, and refresh results.
    pub fn set_bento_tab(&mut self, tab: EffectiveMode, ctx: &QueryContext<'_>) {
        self.bento_tab = tab;
        self.selected = 0;
        self.scroll_offset = 0;
        self.actions_popover_open = false;
        self.split_actions_focused = false;
        self.action_selected = 0;
        self.refresh(ctx);
    }

    /// Switch the launcher's base mode and reset selection, scroll, and popover state.
    pub fn set_mode(&mut self, mode: LauncherMode) {
        let mapped = launcher_mode_to_effective(mode);
        self.base_mode = mode;
        self.effective_mode = mapped;
        self.actions_popover_open = false;
        self.split_actions_focused = false;
        self.action_selected = 0;
        self.selected = 0;
        self.scroll_offset = 0;
        self.bento_tab = mapped;
    }

    /// Re-run the launcher query while preserving the selected item's `id` when present.
    pub fn refresh(&mut self, ctx: &QueryContext<'_>) {
        let prev_id = self.selected_item().map(|item| item.id.clone());
        let output =
            if self.layout == LauncherLayout::Bento && !has_explicit_prefix(self.input.text()) {
                run_query_for_mode(self.input.text(), self.bento_tab, ctx)
            } else {
                run_query(self.input.text(), self.base_mode, ctx)
            };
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
            self.split_actions_focused = false;
            self.action_selected = 0;
        } else if self.split_actions_focused {
            let max_action = action_len.min(SPLIT_MAX_QUICK_ACTIONS).saturating_sub(1);
            self.action_selected = self.action_selected.min(max_action);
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
            self.split_actions_focused = false;
            self.action_selected = 0;
        }
        self.ensure_selected_visible();
        self.selected != prev_selected || self.scroll_offset != prev_scroll
    }

    /// Scroll the result viewport by `delta_rows`, clamping to valid offsets.
    pub fn scroll_by(&mut self, delta_rows: i32) -> bool {
        let vis = self.effective_visible_count();
        if self.is_bento_grid_active() {
            let (_, max_aligned_offset) = self.bento_grid_bounds(vis);
            let delta_items = delta_rows.saturating_mul(BENTO_GRID_COLUMNS as i32);
            let aligned_cur = (self.scroll_offset / BENTO_GRID_COLUMNS) * BENTO_GRID_COLUMNS;
            let next = if delta_items >= 0 {
                aligned_cur
                    .saturating_add(delta_items as usize)
                    .min(max_aligned_offset)
            } else {
                aligned_cur
                    .saturating_sub(delta_items.unsigned_abs() as usize)
                    .min(max_aligned_offset)
            };
            if next == self.scroll_offset {
                return false;
            }
            self.scroll_offset = next;
            return true;
        }

        let max_offset = self.items.len().saturating_sub(vis);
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
            if self.actions_popover_open || self.split_actions_focused {
                self.actions_popover_open = false;
                self.split_actions_focused = false;
                self.action_selected = 0;
                return LauncherCommand::Redraw;
            }
            return LauncherCommand::Close;
        }

        if keysym == XKB_KEY_TAB || keysym == XKB_KEY_ISO_LEFT_TAB {
            return match self.layout {
                LauncherLayout::Palette => {
                    if !self.selected_app_actions().is_empty() {
                        self.actions_popover_open = !self.actions_popover_open;
                        self.action_selected = 0;
                        LauncherCommand::Redraw
                    } else {
                        LauncherCommand::None
                    }
                }
                LauncherLayout::Split => {
                    if !self.selected_app_actions().is_empty() {
                        self.split_actions_focused = !self.split_actions_focused;
                        self.action_selected = 0;
                        LauncherCommand::Redraw
                    } else {
                        LauncherCommand::None
                    }
                }
                LauncherLayout::Bento => {
                    let pos = BENTO_TABS
                        .iter()
                        .position(|&tab| tab == self.bento_tab)
                        .unwrap_or(0);
                    let next = if modifiers.shift || keysym == XKB_KEY_ISO_LEFT_TAB {
                        BENTO_TABS[(pos + BENTO_TABS.len() - 1) % BENTO_TABS.len()]
                    } else {
                        BENTO_TABS[(pos + 1) % BENTO_TABS.len()]
                    };
                    self.set_bento_tab(next, ctx);
                    LauncherCommand::Redraw
                }
                LauncherLayout::Minimal => LauncherCommand::None,
            };
        }

        if self.layout == LauncherLayout::Bento
            && modifiers.ctrl
            && (0x0031..=0x0035).contains(&keysym)
        {
            let idx = (keysym - 0x0031) as usize;
            self.set_bento_tab(BENTO_TABS[idx], ctx);
            return LauncherCommand::Redraw;
        }

        if self.is_bento_grid_active() {
            if keysym == XKB_KEY_LEFT {
                self.selected = self.selected.saturating_sub(1);
                self.ensure_selected_visible();
                return LauncherCommand::Redraw;
            }
            if keysym == XKB_KEY_RIGHT {
                if !self.items.is_empty() {
                    self.selected = (self.selected + 1).min(self.items.len() - 1);
                    self.ensure_selected_visible();
                }
                return LauncherCommand::Redraw;
            }
        }

        let is_up = keysym == XKB_KEY_UP
            || (modifiers.ctrl
                && (keysym == 0x0070 || keysym == 0x0050 || keysym == 0x006b || keysym == 0x004b));
        if is_up {
            if self.actions_popover_open || self.split_actions_focused {
                self.action_selected = self.action_selected.saturating_sub(1);
            } else if self.is_bento_grid_active() {
                self.selected = self.selected.saturating_sub(BENTO_GRID_COLUMNS);
                self.ensure_selected_visible();
            } else {
                self.selected = self.selected.saturating_sub(1);
                self.split_actions_focused = false;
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
            } else if self.split_actions_focused {
                let max_action = self
                    .selected_app_actions()
                    .len()
                    .min(SPLIT_MAX_QUICK_ACTIONS)
                    .saturating_sub(1);
                self.action_selected = (self.action_selected + 1).min(max_action);
            } else if self.is_bento_grid_active() {
                let max_item = self.items.len().saturating_sub(1);
                self.selected = (self.selected + BENTO_GRID_COLUMNS).min(max_item);
                self.ensure_selected_visible();
            } else {
                let max_item = self.items.len().saturating_sub(1);
                self.selected = (self.selected + 1).min(max_item);
                self.split_actions_focused = false;
                self.ensure_selected_visible();
            }
            return LauncherCommand::Redraw;
        }

        if keysym == XKB_KEY_RETURN || keysym == XKB_KEY_KP_ENTER {
            if let Some(item) = self.selected_item().cloned() {
                let action_idx = if (self.actions_popover_open || self.split_actions_focused)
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
                self.split_actions_focused = false;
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

    fn bento_grid_bounds(&self, vis: usize) -> (usize, usize) {
        let visible_grid_rows = (vis / BENTO_GRID_COLUMNS).max(1);
        let max_aligned_offset = if self.items.len() <= vis {
            0
        } else {
            self.items
                .len()
                .div_ceil(BENTO_GRID_COLUMNS)
                .saturating_sub(visible_grid_rows)
                * BENTO_GRID_COLUMNS
        };
        (visible_grid_rows, max_aligned_offset)
    }

    fn ensure_selected_visible(&mut self) {
        let vis = self.effective_visible_count();
        if self.is_bento_grid_active() {
            let (visible_grid_rows, max_aligned_offset) = self.bento_grid_bounds(vis);
            self.scroll_offset = (self.scroll_offset / BENTO_GRID_COLUMNS) * BENTO_GRID_COLUMNS;
            if self.scroll_offset > max_aligned_offset {
                self.scroll_offset = max_aligned_offset;
            }
            if self.selected < self.scroll_offset {
                self.scroll_offset = (self.selected / BENTO_GRID_COLUMNS) * BENTO_GRID_COLUMNS;
            } else if self.selected >= self.scroll_offset + vis {
                self.scroll_offset = ((self.selected / BENTO_GRID_COLUMNS) + 1)
                    .saturating_sub(visible_grid_rows)
                    * BENTO_GRID_COLUMNS;
            }
            self.scroll_offset = self.scroll_offset.min(max_aligned_offset);
            return;
        }

        let max_offset = self.items.len().saturating_sub(vis);
        if self.scroll_offset > max_offset {
            self.scroll_offset = max_offset;
        }
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + vis {
            self.scroll_offset = self.selected + 1 - vis;
        }
        self.scroll_offset = self.scroll_offset.min(max_offset);
    }
}

fn has_explicit_prefix(query: &str) -> bool {
    query.starts_with('>') || query.starts_with('=') || query.starts_with("w ")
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

    #[test]
    fn split_layout_tab_focuses_actions_and_activates_action() {
        let actions = (0..6)
            .map(|i| DesktopAction {
                id: format!("act-{i}"),
                name: format!("Action {i}"),
                icon: None,
                exec: format!("app --act-{i}"),
            })
            .collect();
        let entries =
            vec![sample_entry("alpha", "Alpha", Vec::new()), sample_entry("beta", "Beta", actions)];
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
        assert_eq!(layout_visible_cap(LauncherLayout::Palette, 20), 6);
        assert_eq!(layout_visible_cap(LauncherLayout::Split, 20), 7);
        assert_eq!(layout_visible_cap(LauncherLayout::Bento, 20), 8);
        assert_eq!(layout_visible_cap(LauncherLayout::Minimal, 20), 8);
        assert_eq!(layout_visible_cap(LauncherLayout::Split, 0), 1);

        state.set_layout(LauncherLayout::Split, 20);
        assert_eq!(state.layout, LauncherLayout::Split);
        assert_eq!(state.visible_rows, SPLIT_MAX_VISIBLE_ROWS);
        state.refresh(&ctx);

        // Item without actions: Tab is a no-op.
        assert_eq!(state.selected, 0);
        assert_eq!(state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx), LauncherCommand::None);
        assert!(!state.split_actions_focused);

        // Select Beta with 6 actions; Tab focuses split quick actions without opening popover.
        assert!(state.select_index(1));
        assert_eq!(
            state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert!(state.split_actions_focused);
        assert!(!state.actions_popover_open);
        assert_eq!(state.action_selected, 0);

        // Down clamps to SPLIT_MAX_QUICK_ACTIONS (4) -> max index 3.
        for _ in 0..6 {
            assert_eq!(
                state.handle_key(XKB_KEY_DOWN, "", true, NO_MODS, &ctx),
                LauncherCommand::Redraw
            );
        }
        assert_eq!(state.action_selected, SPLIT_MAX_QUICK_ACTIONS - 1);

        // Up navigates back to index 1 and Return activates that action.
        assert_eq!(state.handle_key(XKB_KEY_UP, "", true, NO_MODS, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.handle_key(XKB_KEY_UP, "", true, NO_MODS, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.action_selected, 1);
        let beta_item = state.selected_item().unwrap().clone();
        assert_eq!(
            state.handle_key(XKB_KEY_RETURN, "\r", true, NO_MODS, &ctx),
            LauncherCommand::Activate { item: beta_item, action_idx: Some(1) }
        );

        // Escape clears split_actions_focused and action_selected without closing.
        assert_eq!(
            state.handle_key(XKB_KEY_ESCAPE, "\x1b", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert!(!state.split_actions_focused);
        assert_eq!(state.action_selected, 0);

        // Typing clears split_actions_focused.
        assert_eq!(
            state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert!(state.split_actions_focused);
        assert_eq!(state.handle_key(0x0062, "b", true, NO_MODS, &ctx), LauncherCommand::Redraw);
        assert!(!state.split_actions_focused);

        // select_index and set_layout clear split_actions_focused.
        state.input.clear();
        state.refresh(&ctx);
        assert_eq!(state.selected, 1);
        assert_eq!(
            state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert!(state.split_actions_focused);
        assert!(state.select_index(0));
        assert!(!state.split_actions_focused);

        assert!(state.select_index(1));
        assert_eq!(
            state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert!(state.split_actions_focused);
        state.set_layout(LauncherLayout::Palette, 6);
        assert!(!state.split_actions_focused);
        assert_eq!(state.action_selected, 0);
    }

    #[test]
    fn bento_layout_cycles_tabs_and_navigates_four_column_grid() {
        let entries: Vec<DesktopEntry> = (0..12)
            .map(|i| sample_entry(&format!("app-{i:02}"), &format!("App {i:02}"), Vec::new()))
            .collect();
        let frecency = empty_frecency();
        let ctx = QueryContext {
            entries: &entries,
            windows: &[],
            workspaces: &[],
            frecency: &frecency,
            show_actions: true,
            now_unix_secs: 1_700_000_000,
        };

        let mut state = LauncherState::new(LauncherMode::All, 6);
        state.set_layout(LauncherLayout::Bento, 10);
        assert_eq!(state.visible_rows, BENTO_GRID_MAX_TILES);
        state.refresh(&ctx);

        assert!(state.is_bento_grid_active());
        assert_eq!(state.effective_visible_count(), 8);
        assert_eq!(state.items.len(), 12);

        // 4-column Right/Left/Down/Up navigation and row-aligned scroll_offset.
        assert_eq!(
            state.handle_key(XKB_KEY_RIGHT, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.selected, 1);
        assert_eq!(
            state.handle_key(XKB_KEY_DOWN, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.selected, 5);
        assert_eq!(state.scroll_offset, 0);

        // Moving to row 2 (index 9) scrolls by a full 4-column row.
        assert_eq!(
            state.handle_key(XKB_KEY_DOWN, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.selected, 9);
        assert_eq!(state.scroll_offset, 4);

        // Moving back up above scroll_offset aligns scroll_offset down to row 0.
        assert_eq!(state.handle_key(XKB_KEY_UP, "", true, NO_MODS, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.selected, 5);
        assert_eq!(state.handle_key(XKB_KEY_UP, "", true, NO_MODS, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.selected, 1);
        assert_eq!(state.scroll_offset, 0);
        assert_eq!(
            state.handle_key(XKB_KEY_LEFT, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.selected, 0);

        // scroll_by in grid mode steps by 4 items and aligns unaligned offsets down first.
        assert!(state.scroll_by(1));
        assert_eq!(state.scroll_offset, 4);
        assert!(!state.scroll_by(1));
        state.scroll_offset = 6;
        state.selected = 7;
        state.ensure_selected_visible();
        assert_eq!(state.scroll_offset, 4);
        assert!(state.scroll_by(-1));
        assert_eq!(state.scroll_offset, 0);

        // Tab cycles forward through [All, Apps, Windows, Calc, Actions].
        assert_eq!(state.bento_tab, EffectiveMode::All);
        assert_eq!(
            state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.bento_tab, EffectiveMode::Apps);
        assert!(state.is_bento_grid_active());

        assert_eq!(
            state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.bento_tab, EffectiveMode::Windows);
        assert!(!state.is_bento_grid_active());

        assert_eq!(
            state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.bento_tab, EffectiveMode::Calc);

        assert_eq!(
            state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.bento_tab, EffectiveMode::Actions);
        assert!(!state.is_bento_grid_active());
        // Actions tab runs in Bento list mode capped at 6 rows even though visible_rows == 8.
        assert_eq!(state.effective_visible_count(), BENTO_LIST_MAX_VISIBLE_ROWS);
        assert!(state.items.len() > BENTO_LIST_MAX_VISIBLE_ROWS);
        assert!(state.select_index(BENTO_LIST_MAX_VISIBLE_ROWS));
        assert_eq!(state.scroll_offset, 1);

        assert_eq!(
            state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.bento_tab, EffectiveMode::All);

        // XKB_KEY_ISO_LEFT_TAB cycles backward.
        assert_eq!(
            state.handle_key(XKB_KEY_ISO_LEFT_TAB, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.bento_tab, EffectiveMode::Actions);
        assert_eq!(
            state.handle_key(XKB_KEY_ISO_LEFT_TAB, "", true, NO_MODS, &ctx),
            LauncherCommand::Redraw
        );
        assert_eq!(state.bento_tab, EffectiveMode::Calc);

        // Ctrl+1..5 jumps directly to the matching tab.
        assert_eq!(state.handle_key(0x0032, "", true, CTRL, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.bento_tab, EffectiveMode::Apps);
        assert_eq!(state.handle_key(0x0034, "", true, CTRL, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.bento_tab, EffectiveMode::Calc);
        assert_eq!(state.handle_key(0x0031, "", true, CTRL, &ctx), LauncherCommand::Redraw);
        assert_eq!(state.bento_tab, EffectiveMode::All);

        // Typing switches Bento out of grid mode into 6-row list mode, and explicit prefixes override tab.
        assert_eq!(state.handle_key(0x003d, "=", true, NO_MODS, &ctx), LauncherCommand::Redraw);
        assert!(!state.is_bento_grid_active());
        assert_eq!(state.effective_visible_count(), BENTO_LIST_MAX_VISIBLE_ROWS);
        assert_eq!(state.effective_mode, EffectiveMode::Calc);
    }

    #[test]
    fn minimal_layout_ignores_tab_popover() {
        let actions = vec![DesktopAction {
            id: "new-window".to_string(),
            name: "New Window".to_string(),
            icon: None,
            exec: "firefox --new-window".to_string(),
        }];
        let entries = vec![sample_entry("firefox", "Firefox", actions)];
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
        state.set_layout(LauncherLayout::Minimal, 20);
        assert_eq!(state.visible_rows, MINIMAL_MAX_VISIBLE_ROWS);
        state.refresh(&ctx);

        assert_eq!(state.handle_key(XKB_KEY_TAB, "\t", true, NO_MODS, &ctx), LauncherCommand::None);
        assert_eq!(
            state.handle_key(XKB_KEY_ISO_LEFT_TAB, "", true, NO_MODS, &ctx),
            LauncherCommand::None
        );
        assert!(!state.actions_popover_open);
        assert!(!state.split_actions_focused);
    }
}
