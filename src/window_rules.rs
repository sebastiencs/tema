use crate::state::{State, WorkspaceId};

/// Window placement/layout mode configured by a `window-rule`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowRuleMode {
    Tiled,
    Floating,
    Maximized,
    Fullscreen,
}

/// Workspace assignment configured by a `window-rule`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowRuleWorkspace {
    pub index: u32,
    pub follow: bool,
}

/// Raw parsed `window-rule` block from `config.kdl`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowRuleFile {
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub mode: Option<WindowRuleMode>,
    pub center: Option<bool>,
    pub size: Option<(i32, i32)>,
    pub workspace: Option<WindowRuleWorkspace>,
}

/// Validated `window-rule` stored in `RuntimeConfig`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowRule {
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub mode: Option<WindowRuleMode>,
    pub center: Option<bool>,
    pub size: Option<(i32, i32)>,
    pub workspace: Option<WindowRuleWorkspace>,
}

/// Merged result of all `WindowRule`s matching a window's `(app_id, title)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResolvedWindowRule {
    pub mode: Option<WindowRuleMode>,
    pub center: Option<bool>,
    pub size: Option<(i32, i32)>,
    pub workspace: Option<WindowRuleWorkspace>,
}

/// Iterative glob matcher supporting `*` (0+ chars) and `?` (any 1 char).
/// Matches the entire `text` (exact match when `pattern` has no wildcards).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let (mut pat_idx, mut txt_idx) = (0usize, 0usize);
    let mut star_pat: Option<usize> = None;
    let mut star_txt: usize = 0;

    while txt_idx < txt.len() {
        if pat_idx < pat.len() && (pat[pat_idx] == '?' || pat[pat_idx] == txt[txt_idx]) {
            pat_idx += 1;
            txt_idx += 1;
        } else if pat_idx < pat.len() && pat[pat_idx] == '*' {
            star_pat = Some(pat_idx);
            star_txt = txt_idx;
            pat_idx += 1;
        } else if let Some(sp) = star_pat {
            pat_idx = sp + 1;
            star_txt += 1;
            txt_idx = star_txt;
        } else {
            return false;
        }
    }

    while pat_idx < pat.len() && pat[pat_idx] == '*' {
        pat_idx += 1;
    }

    pat_idx == pat.len()
}

impl WindowRule {
    pub fn matches(&self, app_id: &str, title: &str) -> bool {
        self.app_id
            .as_deref()
            .is_none_or(|pat| glob_match(pat, app_id))
            && self
                .title
                .as_deref()
                .is_none_or(|pat| glob_match(pat, title))
    }
}

/// Apply all matching rules in config order; later rules override earlier fields.
pub fn resolve_window_rules(rules: &[WindowRule], app_id: &str, title: &str) -> ResolvedWindowRule {
    let mut resolved = ResolvedWindowRule::default();
    for rule in rules {
        if !rule.matches(app_id, title) {
            continue;
        }
        if rule.mode.is_some() {
            resolved.mode = rule.mode;
        }
        if rule.center.is_some() {
            resolved.center = rule.center;
        }
        if rule.size.is_some() {
            resolved.size = rule.size;
        }
        if rule.workspace.is_some() {
            resolved.workspace = rule.workspace;
        }
    }
    resolved
}

/// Resolve a 1-based workspace index within the workspace group containing `current_workspace`.
pub(crate) fn workspace_id_for_rule_index(
    state: &State,
    current_workspace: WorkspaceId,
    index: u32,
) -> Option<WorkspaceId> {
    let zero_based = usize::try_from(index.checked_sub(1)?).ok()?;
    let group_id = state.workspaces.try_get(current_workspace)?.group?;
    state
        .workspace_groups
        .try_get(group_id)?
        .workspaces
        .get(zero_based)
        .copied()
}

pub(crate) fn follow_workspace_for_rule(
    state: &mut State,
    dispatcher: &mut crate::runner::Dispatcher,
    workspace_id: WorkspaceId,
) -> bool {
    if !state.activate_workspace(workspace_id) {
        return false;
    }
    for seat in state.seats.ids() {
        crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    }
    let outputs = state
        .workspaces
        .try_get(workspace_id)
        .and_then(|workspace| workspace.group)
        .map(|group_id| state.workspace_group_output_ids(group_id))
        .unwrap_or_else(|| state.workspace_output_ids(workspace_id));
    state.schedule_workspace_publish(dispatcher, outputs);
    crate::drm::kick_visual_animation_pump(dispatcher);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_match_handles_exact_star_question_and_unicode() {
        assert!(glob_match("tema-settings", "tema-settings"));
        assert!(!glob_match("tema-settings", "tema-settings-2"));
        assert!(!glob_match("tema-settings", "tema"));

        assert!(glob_match("*", ""));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("org.gnome.*", "org.gnome.Nautilus"));
        assert!(!glob_match("org.gnome.*", "com.gnome.Nautilus"));
        assert!(glob_match("*Dialog*", "Open File Dialog Box"));
        assert!(glob_match("**a**", "bab"));
        assert!(!glob_match("a*b", "axxxbc"));

        assert!(glob_match("term-?", "term-1"));
        assert!(!glob_match("term-?", "term-12"));
        assert!(!glob_match("term-?", "term-"));

        assert!(glob_match("café-?", "café-☕"));
        assert!(glob_match("日本語*", "日本語タイトル"));
        assert!(!glob_match("café-?", "café-☕☕"));
    }

    #[test]
    fn resolve_window_rules_merges_in_order_and_requires_all_matchers() {
        let rules = vec![
            WindowRule {
                app_id: Some("org.example.*".to_string()),
                title: None,
                mode: Some(WindowRuleMode::Floating),
                center: Some(true),
                size: Some((800, 600)),
                workspace: Some(WindowRuleWorkspace { index: 2, follow: true }),
            },
            WindowRule {
                app_id: Some("org.example.App".to_string()),
                title: Some("Preferences*".to_string()),
                mode: Some(WindowRuleMode::Maximized),
                center: Some(false),
                size: Some((500, 400)),
                workspace: Some(WindowRuleWorkspace { index: 2, follow: false }),
            },
            WindowRule {
                app_id: None,
                title: Some("*Unmatched*".to_string()),
                mode: Some(WindowRuleMode::Tiled),
                center: None,
                size: None,
                workspace: Some(WindowRuleWorkspace { index: 5, follow: false }),
            },
        ];

        // Matches only the first rule because title does not match rule 2.
        let main_win = resolve_window_rules(&rules, "org.example.App", "Main Window");
        assert_eq!(
            main_win,
            ResolvedWindowRule {
                mode: Some(WindowRuleMode::Floating),
                center: Some(true),
                size: Some((800, 600)),
                workspace: Some(WindowRuleWorkspace { index: 2, follow: true }),
            }
        );

        // Matches rule 1 and rule 2; rule 2 overrides mode, center, size, and workspace.follow.
        let prefs_win = resolve_window_rules(&rules, "org.example.App", "Preferences - General");
        assert_eq!(
            prefs_win,
            ResolvedWindowRule {
                mode: Some(WindowRuleMode::Maximized),
                center: Some(false),
                size: Some((500, 400)),
                workspace: Some(WindowRuleWorkspace { index: 2, follow: false }),
            }
        );

        // Matches nothing.
        let other = resolve_window_rules(&rules, "other.App", "Preferences");
        assert_eq!(other, ResolvedWindowRule::default());
    }
}
