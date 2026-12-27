use std::path::Path;

use crate::ctl::LauncherMode;

use super::{
    actions::{builtin_actions, BuiltinAction, ShellActionKind},
    calc::{self, CalcResult},
    desktop::{parse_exec_argv, DesktopAction, DesktopEntry},
    frecency::{fuzzy_match, FrecencyStore},
};

const EMPTY_ALL_MAX_WINDOWS: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LauncherSection {
    Calculator,
    Windows,
    Applications,
    Actions,
    ShellRun,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LauncherItemKind {
    Calc(CalcResult),
    Window { window_id: u64, app_id: String, workspace_badge: Option<String> },
    App { desktop_id: String, exec: String, actions: Vec<DesktopAction> },
    Action(ShellActionKind),
    ShellRun { command: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct LauncherItem {
    /// Stable ID for selection tracking and frecency (e.g. `"app:firefox"`, `"win:42"`, `"act:lock"`, `"calc"`, `"run"`).
    pub id: String,
    pub section: LauncherSection,
    pub title: String,
    pub subtitle: String,
    pub icon_name: Option<String>,
    pub badge: String,
    pub kind: LauncherItemKind,
    pub score: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EffectiveMode {
    All,
    Apps,
    Windows,
    Calc,
    Actions,
    ShellRun,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QueryOutput {
    pub effective_mode: EffectiveMode,
    pub items: Vec<LauncherItem>,
}

#[derive(Clone, Copy, Debug)]
pub struct QueryContext<'a> {
    pub entries: &'a [DesktopEntry],
    pub windows: &'a [tema_ipc::Window],
    pub workspaces: &'a [tema_ipc::Workspace],
    pub frecency: &'a FrecencyStore,
    pub show_actions: bool,
    pub now_unix_secs: u64,
}

pub fn resolve_window_workspace_badge(
    window: &tema_ipc::Window,
    workspaces: &[tema_ipc::Workspace],
) -> Option<String> {
    if let Some(ws_id) = window.workspace.as_deref() {
        if let Some(ws) = workspaces.iter().find(|ws| ws.id == ws_id) {
            if !ws.name.is_empty() {
                if ws.name.starts_with("WS ") || !ws.name.chars().all(|c| c.is_ascii_digit()) {
                    return Some(ws.name.clone());
                }
                return Some(format!("WS {}", ws.name));
            }
        }
    }

    window.workspace_index.map(|i| format!("WS {i}"))
}

pub fn resolve_window_icon_name(
    window: &tema_ipc::Window,
    entries: &[DesktopEntry],
) -> Option<String> {
    if let Some(name) = window
        .icon
        .as_ref()
        .and_then(|i| i.name.as_deref())
        .filter(|s| !s.is_empty())
    {
        return Some(name.to_string());
    }

    if !window.app_id.is_empty() {
        if let Some(icon) = find_desktop_icon(entries, &window.app_id) {
            return Some(icon);
        }
        return Some(window.app_id.clone());
    }

    None
}

fn find_desktop_icon(entries: &[DesktopEntry], app_id: &str) -> Option<String> {
    let icon_of = |entry: &DesktopEntry| -> Option<String> {
        entry
            .icon
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    if let Some(icon) = entries
        .iter()
        .filter(|entry| entry.id.eq_ignore_ascii_case(app_id))
        .find_map(icon_of)
    {
        return Some(icon);
    }

    if let Some(icon) = entries
        .iter()
        .filter(|entry| {
            entry
                .startup_wm_class
                .as_deref()
                .is_some_and(|wm_class| wm_class.eq_ignore_ascii_case(app_id))
        })
        .find_map(icon_of)
    {
        return Some(icon);
    }

    entries
        .iter()
        .filter(|entry| {
            entry
                .id
                .rsplit('.')
                .next()
                .is_some_and(|tail| tail.eq_ignore_ascii_case(app_id))
        })
        .find_map(icon_of)
}

pub fn run_query(raw_query: &str, base_mode: LauncherMode, ctx: &QueryContext<'_>) -> QueryOutput {
    let (effective_mode, stripped_query) = if let Some(rest) = raw_query.strip_prefix('>') {
        (EffectiveMode::ShellRun, rest)
    } else if let Some(rest) = raw_query.strip_prefix('=') {
        (EffectiveMode::Calc, rest)
    } else if let Some(rest) = raw_query.strip_prefix("w ") {
        (EffectiveMode::Windows, rest)
    } else {
        let mode = match base_mode {
            LauncherMode::All => EffectiveMode::All,
            LauncherMode::Apps => EffectiveMode::Apps,
            LauncherMode::Windows => EffectiveMode::Windows,
            LauncherMode::Calc => EffectiveMode::Calc,
        };
        (mode, raw_query)
    };

    run_query_for_mode(stripped_query, effective_mode, ctx)
}

pub fn run_query_for_mode(query: &str, mode: EffectiveMode, ctx: &QueryContext<'_>) -> QueryOutput {
    let trimmed = query.trim();
    let mut items = Vec::new();

    match mode {
        EffectiveMode::ShellRun => {
            let (title, subtitle, command) = if trimmed.is_empty() {
                (
                    "Run shell command".to_string(),
                    "Type a command to execute via /bin/sh -c".to_string(),
                    String::new(),
                )
            } else {
                (trimmed.to_string(), "Run via /bin/sh -c".to_string(), trimmed.to_string())
            };
            items.push(LauncherItem {
                id: "run".to_string(),
                section: LauncherSection::ShellRun,
                title,
                subtitle,
                icon_name: Some("utilities-terminal".to_string()),
                badge: "Shell".to_string(),
                kind: LauncherItemKind::ShellRun { command },
                score: 1000,
            });
        }
        EffectiveMode::Calc => {
            if let Some(res) = calc::evaluate(query, true) {
                items.push(calc_item(res));
            }
        }
        EffectiveMode::Windows => {
            collect_window_items(trimmed, ctx, &mut items);
            sort_items(&mut items);
        }
        EffectiveMode::Apps => {
            collect_app_items(trimmed, ctx, &mut items);
            sort_items(&mut items);
        }
        EffectiveMode::Actions => {
            collect_action_items(trimmed, &mut items);
            if !trimmed.is_empty() {
                sort_items(&mut items);
            }
        }
        EffectiveMode::All => {
            if trimmed.is_empty() {
                let mut windows = Vec::new();
                collect_window_items("", ctx, &mut windows);
                sort_items(&mut windows);
                windows.truncate(EMPTY_ALL_MAX_WINDOWS);
                items.extend(windows);

                let mut apps = Vec::new();
                collect_app_items("", ctx, &mut apps);
                sort_items(&mut apps);
                items.extend(apps);
            } else {
                if let Some(res) = calc::evaluate(trimmed, false) {
                    items.push(calc_item(res));
                }

                let mut windows = Vec::new();
                collect_window_items(trimmed, ctx, &mut windows);
                sort_items(&mut windows);
                items.extend(windows);

                let mut apps = Vec::new();
                collect_app_items(trimmed, ctx, &mut apps);
                sort_items(&mut apps);
                items.extend(apps);

                if ctx.show_actions {
                    let mut actions = Vec::new();
                    collect_action_items(trimmed, &mut actions);
                    sort_items(&mut actions);
                    items.extend(actions);
                }
            }
        }
    }

    QueryOutput { effective_mode: mode, items }
}

fn calc_item(res: CalcResult) -> LauncherItem {
    let subtitle = res.expression.clone();
    LauncherItem {
        id: "calc".to_string(),
        section: LauncherSection::Calculator,
        title: res.formatted.clone(),
        subtitle,
        icon_name: Some("accessories-calculator".to_string()),
        badge: "Calc".to_string(),
        kind: LauncherItemKind::Calc(res),
        score: 1000,
    }
}

fn collect_window_items(query: &str, ctx: &QueryContext<'_>, out: &mut Vec<LauncherItem>) {
    for window in ctx.windows {
        let score = if query.is_empty() {
            0
        } else {
            let title_score = fuzzy_match(query, &window.title);
            let app_score = fuzzy_match(query, &window.app_id).map(|s| (s - 25).max(1));
            match (title_score, app_score) {
                (Some(a), Some(b)) => a.max(b),
                (Some(a), None) | (None, Some(a)) => a,
                (None, None) => continue,
            }
        };

        let workspace_badge = resolve_window_workspace_badge(window, ctx.workspaces);
        let badge = workspace_badge
            .clone()
            .unwrap_or_else(|| "Window".to_string());
        let title = if !window.title.is_empty() {
            window.title.clone()
        } else if !window.app_id.is_empty() {
            window.app_id.clone()
        } else {
            format!("Window {}", window.id)
        };

        out.push(LauncherItem {
            id: format!("win:{}", window.id),
            section: LauncherSection::Windows,
            title,
            subtitle: window.app_id.clone(),
            icon_name: resolve_window_icon_name(window, ctx.entries),
            badge,
            kind: LauncherItemKind::Window {
                window_id: window.id,
                app_id: window.app_id.clone(),
                workspace_badge,
            },
            score,
        });
    }
}

fn collect_app_items(query: &str, ctx: &QueryContext<'_>, out: &mut Vec<LauncherItem>) {
    for entry in ctx.entries {
        let item_id = format!("app:{}", entry.id);
        let frecency_boost = ctx.frecency.score(&item_id, ctx.now_unix_secs) as i32;

        let match_score = if query.is_empty() {
            0
        } else {
            let Some(score) = match_desktop_entry(query, entry) else {
                continue;
            };
            score
        };

        let subtitle = entry
            .comment
            .clone()
            .or_else(|| entry.generic_name.clone())
            .unwrap_or_default();

        out.push(LauncherItem {
            id: item_id,
            section: LauncherSection::Applications,
            title: entry.name.clone(),
            subtitle,
            icon_name: entry.icon.clone(),
            badge: "App".to_string(),
            kind: LauncherItemKind::App {
                desktop_id: entry.id.clone(),
                exec: entry.exec.clone(),
                actions: entry.actions.clone(),
            },
            score: match_score + frecency_boost,
        });
    }
}

fn match_desktop_entry(query: &str, entry: &DesktopEntry) -> Option<i32> {
    let mut best: Option<i32> = None;
    let mut consider = |candidate: Option<i32>| {
        if let Some(score) = candidate {
            best = Some(best.map_or(score, |prev| prev.max(score)));
        }
    };

    consider(fuzzy_match(query, &entry.name));

    if let Some(exec_base) = exec_basename(entry) {
        consider(fuzzy_match(query, &exec_base).map(|s| (s - 50).max(1)));
    }

    if let Some(generic_name) = entry.generic_name.as_deref() {
        consider(fuzzy_match(query, generic_name).map(|s| (s - 120).max(1)));
    }

    for kw in &entry.keywords {
        consider(fuzzy_match(query, kw).map(|s| (s - 150).max(1)));
    }

    if let Some(comment) = entry.comment.as_deref() {
        consider(fuzzy_match(query, comment).map(|s| (s - 200).max(1)));
    }

    best
}

fn exec_basename(entry: &DesktopEntry) -> Option<String> {
    let argv = parse_exec_argv(&entry.exec, &entry.name, entry.icon.as_deref());
    let first = argv.first()?;
    Path::new(first)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

fn collect_action_items(query: &str, out: &mut Vec<LauncherItem>) {
    for action in builtin_actions() {
        let score = if query.is_empty() {
            0
        } else {
            let Some(score) = match_builtin_action(query, action) else {
                continue;
            };
            score
        };

        out.push(LauncherItem {
            id: format!("act:{}", action.id),
            section: LauncherSection::Actions,
            title: action.title.to_string(),
            subtitle: action.subtitle.to_string(),
            icon_name: Some(action.icon_name.to_string()),
            badge: action.badge.to_string(),
            kind: LauncherItemKind::Action(action.kind),
            score,
        });
    }
}

fn match_builtin_action(query: &str, action: &BuiltinAction) -> Option<i32> {
    let mut best: Option<i32> = None;
    let mut consider = |candidate: Option<i32>| {
        if let Some(score) = candidate {
            best = Some(best.map_or(score, |prev| prev.max(score)));
        }
    };

    consider(fuzzy_match(query, action.title));
    for kw in action.keywords {
        consider(fuzzy_match(query, kw).map(|s| (s - 100).max(1)));
    }
    consider(fuzzy_match(query, action.subtitle).map(|s| (s - 150).max(1)));

    best
}

fn sort_items(items: &mut [LauncherItem]) {
    items.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| {
                a.title
                    .to_ascii_lowercase()
                    .cmp(&b.title.to_ascii_lowercase())
            })
            .then_with(|| a.id.cmp(&b.id))
    });
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::{screenshot::ScreenshotMode, system::PowerAction};

    use super::*;

    fn sample_entry(id: &str, name: &str, exec: &str, icon: Option<&str>) -> DesktopEntry {
        DesktopEntry {
            id: id.to_string(),
            name: name.to_string(),
            generic_name: None,
            comment: None,
            icon: icon.map(str::to_string),
            exec: exec.to_string(),
            working_dir: None,
            terminal: false,
            keywords: Vec::new(),
            categories: Vec::new(),
            startup_wm_class: None,
            actions: Vec::new(),
        }
    }

    fn sample_window(id: u64, title: &str, app_id: &str) -> tema_ipc::Window {
        tema_ipc::Window {
            id,
            title: title.to_string(),
            app_id: app_id.to_string(),
            workspace: None,
            output: Some("DP-1".to_string()),
            floating: false,
            fullscreen: false,
            maximized: false,
            tag: None,
            description: None,
            icon: None,
            modal: false,
            sandbox: None,
            content_type: "none".to_string(),
            workspace_index: None,
            foreign_toplevel_id: None,
            rect: None,
            xwayland: false,
        }
    }

    fn sample_workspace(id: &str, name: &str, index: u32) -> tema_ipc::Workspace {
        tema_ipc::Workspace {
            id: id.to_string(),
            name: name.to_string(),
            index,
            coordinates: vec![index],
            outputs: vec!["DP-1".to_string()],
            active: false,
            focused: false,
            windows: 1,
            monocle: false,
            monocle_index: 0,
            monocle_count: 0,
        }
    }

    fn empty_frecency() -> FrecencyStore {
        FrecencyStore::load(PathBuf::from("/nonexistent/tema-shell-test-frecency.json"))
    }

    #[test]
    fn prefix_routing_shell_calc_and_windows() {
        let entries = vec![sample_entry("firefox", "Firefox", "firefox %u", Some("firefox"))];
        let windows = vec![
            sample_window(1, "Alacritty — zsh", "Alacritty"),
            sample_window(2, "Firefox Docs", "firefox"),
        ];
        let frecency = empty_frecency();
        let ctx = QueryContext {
            entries: &entries,
            windows: &windows,
            workspaces: &[],
            frecency: &frecency,
            show_actions: true,
            now_unix_secs: 1_700_000_000,
        };

        // `>` routes to ShellRun and strips prefix only once (`>> foo` preserves `> foo`).
        let shell_out = run_query(">echo hi", LauncherMode::All, &ctx);
        assert_eq!(shell_out.effective_mode, EffectiveMode::ShellRun);
        assert_eq!(shell_out.items.len(), 1);
        assert_eq!(shell_out.items[0].id, "run");
        assert_eq!(
            shell_out.items[0].kind,
            LauncherItemKind::ShellRun { command: "echo hi".to_string() }
        );

        let double_gt = run_query(">> foo", LauncherMode::All, &ctx);
        assert_eq!(double_gt.effective_mode, EffectiveMode::ShellRun);
        assert_eq!(
            double_gt.items[0].kind,
            LauncherItemKind::ShellRun { command: "> foo".to_string() }
        );

        let empty_shell = run_query(">", LauncherMode::All, &ctx);
        assert_eq!(empty_shell.effective_mode, EffectiveMode::ShellRun);
        assert_eq!(empty_shell.items.len(), 1);
        assert!(!empty_shell.items[0].subtitle.is_empty());

        // `=` routes to Calc (forced) and strips prefix only once (`= 2+2`, `== 2` does not re-strip).
        let calc_out = run_query("= 2048", LauncherMode::Apps, &ctx);
        assert_eq!(calc_out.effective_mode, EffectiveMode::Calc);
        assert_eq!(calc_out.items.len(), 1);
        assert_eq!(calc_out.items[0].id, "calc");
        assert_eq!(calc_out.items[0].title, "2048");

        let double_eq = run_query("== 2", LauncherMode::All, &ctx);
        assert_eq!(double_eq.effective_mode, EffectiveMode::Calc);
        assert!(double_eq.items.is_empty());

        // `w ` routes to Windows even when base mode is Apps.
        let win_out = run_query("w alac", LauncherMode::Apps, &ctx);
        assert_eq!(win_out.effective_mode, EffectiveMode::Windows);
        assert_eq!(win_out.items.len(), 1);
        assert_eq!(win_out.items[0].id, "win:1");

        // `run_query_for_mode` does not re-parse prefixes.
        let direct = run_query_for_mode(">echo hi", EffectiveMode::Apps, &ctx);
        assert_eq!(direct.effective_mode, EffectiveMode::Apps);
        assert!(direct.items.is_empty());
    }

    #[test]
    fn unified_query_pins_auto_calc_and_groups_sections() {
        let mut firefox = sample_entry("firefox", "Firefox", "firefox %u", Some("firefox"));
        firefox.comment = Some("2+2 web browser".to_string());
        let mut terminal = sample_entry("ghostty", "Ghostty", "ghostty", Some("ghostty"));
        terminal.keywords = vec!["shell".to_string(), "2+2".to_string()];

        let entries = vec![firefox, terminal];
        let windows = vec![
            sample_window(10, "Notes 2+2", "obsidian"),
            sample_window(11, "Lock Screen Docs", "firefox"),
        ];
        let frecency = empty_frecency();
        let ctx = QueryContext {
            entries: &entries,
            windows: &windows,
            workspaces: &[],
            frecency: &frecency,
            show_actions: true,
            now_unix_secs: 1_700_000_000,
        };

        // Math expression `2+2` auto-triggers Calculator pinned at top, followed by Windows, then Applications.
        let calc_and_matches = run_query("2+2", LauncherMode::All, &ctx);
        assert_eq!(calc_and_matches.effective_mode, EffectiveMode::All);
        assert_eq!(calc_and_matches.items[0].section, LauncherSection::Calculator);
        assert_eq!(calc_and_matches.items[0].title, "4");
        let sections: Vec<LauncherSection> =
            calc_and_matches.items.iter().map(|i| i.section).collect();
        assert_eq!(
            sections,
            vec![
                LauncherSection::Calculator,
                LauncherSection::Windows,
                LauncherSection::Applications,
                LauncherSection::Applications,
            ]
        );

        // Plain word `"lock"` matches Windows -> Applications (if any) -> Actions in section order.
        let mut lock_app = sample_entry("lock-helper", "Lock Helper", "lock-helper", None);
        lock_app.comment = Some("Session utility".to_string());
        let entries_with_lock = vec![lock_app];
        let ctx2 = QueryContext { entries: &entries_with_lock, ..ctx };

        let out = run_query("lock", LauncherMode::All, &ctx2);
        assert!(out.items.len() >= 3);
        assert_eq!(out.items[0].section, LauncherSection::Windows);
        assert_eq!(out.items[0].id, "win:11");
        assert_eq!(out.items[1].section, LauncherSection::Applications);
        assert_eq!(out.items[1].id, "app:lock-helper");
        assert_eq!(out.items[2].section, LauncherSection::Actions);
        assert_eq!(out.items[2].id, "act:lock");
        assert_eq!(
            out.items[2].kind,
            LauncherItemKind::Action(ShellActionKind::Power(PowerAction::Lock))
        );
        assert!(out.items[2..]
            .iter()
            .all(|i| i.section == LauncherSection::Actions));

        // Deterministic tie-breaking within a section: score desc -> title.to_ascii_lowercase() asc -> id asc.
        let tie_entries = vec![
            sample_entry("z-dup", "Alpha", "alpha-z", None),
            sample_entry("a-dup", "alpha", "alpha-a", None),
            sample_entry("b-beta", "Beta", "beta", None),
        ];
        let tie_ctx = QueryContext { entries: &tie_entries, ..ctx };
        let tie_out = run_query_for_mode("", EffectiveMode::Apps, &tie_ctx);
        let tie_ids: Vec<&str> = tie_out.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(tie_ids, vec!["app:a-dup", "app:z-dup", "app:b-beta"]);
    }

    #[test]
    fn empty_query_ranks_apps_by_frecency() {
        let dir = std::env::temp_dir().join(format!(
            "tema-shell-query-frecency-{}-{}",
            std::process::id(),
            12345
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let frecency_path = dir.join("frecency.json");

        let mut frecency = FrecencyStore::load(frecency_path);
        // Key is strictly `app:{id}` matching `LauncherItem.id`.
        frecency.record_use("app:zed", 1_700_000_000);
        frecency.record_use("app:zed", 1_700_000_010);
        frecency.record_use("app:alacritty", 1_700_000_000);

        let entries = vec![
            sample_entry("alacritty", "Alacritty", "alacritty", None),
            sample_entry("blender", "Blender", "blender", None),
            sample_entry("zed", "Zed", "zed", None),
        ];
        // 5 windows: empty All mode should cap windows at 4.
        let windows = vec![
            sample_window(1, "E", "e"),
            sample_window(2, "D", "d"),
            sample_window(3, "C", "c"),
            sample_window(4, "B", "b"),
            sample_window(5, "A", "a"),
        ];

        let ctx = QueryContext {
            entries: &entries,
            windows: &windows,
            workspaces: &[],
            frecency: &frecency,
            show_actions: true,
            now_unix_secs: 1_700_000_100,
        };

        let apps_only = run_query("", LauncherMode::Apps, &ctx);
        let app_ids: Vec<&str> = apps_only.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(app_ids, vec!["app:zed", "app:alacritty", "app:blender"]);

        let all_empty = run_query("", LauncherMode::All, &ctx);
        let win_count = all_empty
            .items
            .iter()
            .filter(|i| i.section == LauncherSection::Windows)
            .count();
        assert_eq!(win_count, 4);
        let all_app_ids: Vec<&str> = all_empty
            .items
            .iter()
            .filter(|i| i.section == LauncherSection::Applications)
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(all_app_ids, vec!["app:zed", "app:alacritty", "app:blender"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn window_workspace_badge_uses_workspace_name_with_index_fallback() {
        let workspaces = vec![
            sample_workspace("ws-num", "2", 2),
            sample_workspace("ws-prefixed", "WS 5", 5),
            sample_workspace("ws-named", "web", 3),
            sample_workspace("ws-empty", "", 4),
        ];

        let mut w_num = sample_window(1, "Term", "Alacritty");
        w_num.workspace = Some("ws-num".to_string());
        w_num.workspace_index = Some(9);
        assert_eq!(resolve_window_workspace_badge(&w_num, &workspaces).as_deref(), Some("WS 2"));

        let mut w_prefixed = sample_window(2, "Term", "Alacritty");
        w_prefixed.workspace = Some("ws-prefixed".to_string());
        assert_eq!(
            resolve_window_workspace_badge(&w_prefixed, &workspaces).as_deref(),
            Some("WS 5")
        );

        let mut w_named = sample_window(3, "Browser", "firefox");
        w_named.workspace = Some("ws-named".to_string());
        assert_eq!(resolve_window_workspace_badge(&w_named, &workspaces).as_deref(), Some("web"));

        let mut w_empty_name = sample_window(4, "Editor", "zed");
        w_empty_name.workspace = Some("ws-empty".to_string());
        w_empty_name.workspace_index = Some(4);
        assert_eq!(
            resolve_window_workspace_badge(&w_empty_name, &workspaces).as_deref(),
            Some("WS 4")
        );

        let mut w_fallback = sample_window(5, "Missing WS", "foot");
        w_fallback.workspace = Some("ws-unknown".to_string());
        w_fallback.workspace_index = Some(7);
        assert_eq!(
            resolve_window_workspace_badge(&w_fallback, &workspaces).as_deref(),
            Some("WS 7")
        );

        let w_none = sample_window(6, "Orphan", "foot");
        assert_eq!(resolve_window_workspace_badge(&w_none, &workspaces), None);
    }

    #[test]
    fn window_icon_resolution_precedence() {
        let mut chrome =
            sample_entry("google-chrome", "Chrome", "google-chrome", Some("chrome-icon"));
        chrome.startup_wm_class = Some("Google-chrome".to_string());

        let flatpak_firefox =
            sample_entry("org.mozilla.firefox", "Firefox", "firefox", Some("org.mozilla.firefox"));
        let no_icon_app = sample_entry("bare-app", "Bare App", "bare-app", None);

        let entries = vec![chrome, flatpak_firefox, no_icon_app];

        // 1. Window.icon.name wins when present and non-empty.
        let mut w1 = sample_window(1, "Custom", "google-chrome");
        w1.icon = Some(tema_ipc::WindowIconInfo {
            name: Some("explicit-win-icon".to_string()),
            sizes: Vec::new(),
        });
        assert_eq!(resolve_window_icon_name(&w1, &entries).as_deref(), Some("explicit-win-icon"));

        // Empty Window.icon.name falls through to desktop entry matching.
        w1.icon = Some(tema_ipc::WindowIconInfo { name: Some(String::new()), sizes: Vec::new() });
        assert_eq!(resolve_window_icon_name(&w1, &entries).as_deref(), Some("chrome-icon"));

        // 2a. StartupWMClass case-insensitive match.
        let w2 = sample_window(2, "Chrome", "google-chrome");
        assert_eq!(resolve_window_icon_name(&w2, &entries).as_deref(), Some("chrome-icon"));

        // 2b. rsplit('.') tail match (`org.mozilla.firefox` matches `firefox`).
        let w3 = sample_window(3, "Mozilla Firefox", "Firefox");
        assert_eq!(resolve_window_icon_name(&w3, &entries).as_deref(), Some("org.mozilla.firefox"));

        // 3. Fallback to non-empty window.app_id when entry has no icon or is absent.
        let w4 = sample_window(4, "Bare", "bare-app");
        assert_eq!(resolve_window_icon_name(&w4, &entries).as_deref(), Some("bare-app"));

        // 4. Empty window.app_id with no window icon must return None (even if an entry had empty id).
        let empty_id_entry = sample_entry("", "Weird", "weird", Some("weird-icon"));
        let w5 = sample_window(5, "Untitled", "");
        assert_eq!(resolve_window_icon_name(&w5, &[empty_id_entry]), None);
    }

    #[test]
    fn show_actions_false_hides_builtin_actions_in_unified_mode() {
        let entries = vec![sample_entry("firefox", "Firefox", "firefox", Some("firefox"))];
        let frecency = empty_frecency();

        let ctx_hidden = QueryContext {
            entries: &entries,
            windows: &[],
            workspaces: &[],
            frecency: &frecency,
            show_actions: false,
            now_unix_secs: 1_700_000_000,
        };

        let unified = run_query("screenshot", LauncherMode::All, &ctx_hidden);
        assert!(
            unified
                .items
                .iter()
                .all(|i| i.section != LauncherSection::Actions),
            "unified mode must hide built-in actions when show_actions=false"
        );

        // Explicit Actions mode ignores `show_actions == false`.
        let explicit_actions =
            run_query_for_mode("screenshot", EffectiveMode::Actions, &ctx_hidden);
        assert_eq!(explicit_actions.items.len(), 3);
        assert_eq!(
            explicit_actions.items[0].kind,
            LauncherItemKind::Action(ShellActionKind::Screenshot(ScreenshotMode::Full))
        );

        // Empty query in Actions mode returns all built-in actions in catalog order.
        let all_actions = run_query_for_mode("", EffectiveMode::Actions, &ctx_hidden);
        assert_eq!(all_actions.items.len(), builtin_actions().len());
        let expected_ids: Vec<String> = builtin_actions()
            .iter()
            .map(|a| format!("act:{}", a.id))
            .collect();
        let actual_ids: Vec<String> = all_actions.items.into_iter().map(|i| i.id).collect();
        assert_eq!(actual_ids, expected_ids);
    }
}
