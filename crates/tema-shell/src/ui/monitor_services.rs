use std::collections::HashMap;

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
    JustifyContent, LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    config::{Rgba, ThemeConfig},
    monitor_dbus::{ServiceActionKind, ServiceScope, SystemdUnitEntry},
    ui::{
        layout::{fade_rgba, HitId, UiBackground, UiContent, UiNode},
        monitor_app::{
            alloc_hit, bounded_text_node, build_pill_button, build_search_box, fixed_cell,
            mono_text_node, rounded_style, text_node, uniform_padding, zero_rgba, MonitorAppAction,
            COL_HEADER_HEIGHT_LOGICAL, TABLE_COL_GAP, TABLE_ROW_PAD_X,
        },
        text_input::TextInput,
    },
};

pub(crate) const SERVICES_ROW_HEIGHT_LOGICAL: f32 = 32.0;

const COL_UNIT_W: f32 = 260.0;
const COL_SCOPE_W: f32 = 76.0;
const COL_ACTIVE_W: f32 = 96.0;
const COL_SUB_W: f32 = 104.0;

/// Filter for `systemd` unit bus scope on the Services tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ServiceScopeFilter {
    #[default]
    All,
    User,
    System,
}

impl ServiceScopeFilter {
    const ALL: [Self; 3] = [Self::All, Self::User, Self::System];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::User => "User",
            Self::System => "System",
        }
    }

    pub fn as_scope(self) -> Option<ServiceScope> {
        match self {
            Self::All => None,
            Self::User => Some(ServiceScope::User),
            Self::System => Some(ServiceScope::System),
        }
    }
}

/// Filter for `systemd` unit active state on the Services tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ServiceStateFilter {
    #[default]
    All,
    Active,
    Failed,
    Inactive,
}

impl ServiceStateFilter {
    const ALL: [Self; 4] = [Self::All, Self::Active, Self::Failed, Self::Inactive];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Active => "Active",
            Self::Failed => "Failed",
            Self::Inactive => "Inactive",
        }
    }

    pub fn as_str(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Active => Some("active"),
            Self::Failed => Some("failed"),
            Self::Inactive => Some("inactive"),
        }
    }
}

/// UI state for the `MonitorTab::Services` view.
#[derive(Clone, Debug, Default)]
pub struct ServicesTabState {
    pub loaded: bool,
    pub systemd_available: bool,
    pub loading: bool,
    pub units: Vec<SystemdUnitEntry>,
    pub scope_filter: ServiceScopeFilter,
    pub state_filter: ServiceStateFilter,
    pub selected: Option<(ServiceScope, String)>,
}

fn scope_label(scope: ServiceScope) -> &'static str {
    match scope {
        ServiceScope::User => "User",
        ServiceScope::System => "System",
    }
}

fn fixed_columns_width(s: f32) -> f32 {
    (COL_UNIT_W + COL_SCOPE_W + COL_ACTIVE_W + COL_SUB_W) * s
        + 4.0 * (TABLE_COL_GAP * s)
        + 2.0 * (TABLE_ROW_PAD_X * s)
}

fn service_state_color(active_state: &str, theme: &ThemeConfig) -> Rgba {
    if active_state.eq_ignore_ascii_case("active") {
        theme.success
    } else if active_state.eq_ignore_ascii_case("failed") {
        theme.danger
    } else {
        theme.muted
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_services_toolbar(
    services: &ServicesTabState,
    search: &TextInput,
    search_focused: bool,
    hovered_action: Option<&MonitorAppAction>,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, MonitorAppAction>,
) -> UiNode {
    let search_box = build_search_box(
        search,
        search_focused,
        hovered_action,
        "Search unit or description... (Ctrl+F)",
        theme,
        s,
        border_w,
        next_hit_id,
        hits,
    );

    let mut children = vec![search_box, text_node("Scope:", 11.0 * s, false, theme.muted)];
    for scope in ServiceScopeFilter::ALL {
        children.push(build_pill_button(
            theme,
            scope.label(),
            services.scope_filter == scope,
            false,
            MonitorAppAction::SetServiceScopeFilter(scope),
            hovered_action,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    children.push(text_node("State:", 11.0 * s, false, theme.muted));
    for state in ServiceStateFilter::ALL {
        children.push(build_pill_button(
            theme,
            state.label(),
            services.state_filter == state,
            false,
            MonitorAppAction::SetServiceStateFilter(state),
            hovered_action,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    children.push(build_pill_button(
        theme,
        "Refresh",
        false,
        false,
        MonitorAppAction::RefreshServices,
        hovered_action,
        s,
        border_w,
        next_hit_id,
        hits,
    ));

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::length(6.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_services_selection_bar(
    services: &ServicesTabState,
    hovered_action: Option<&MonitorAppAction>,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, MonitorAppAction>,
) -> Option<UiNode> {
    let (scope, unit) = services.selected.as_ref()?;
    let scope = *scope;

    let selected_label = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(140.0 * s),
                height: LengthPercentageAuto::auto(),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            format!("Selected: {unit} ({})", scope_label(scope)),
            11.5 * s,
            true,
            theme.secondary_text,
        )]),
    };

    let mut content = vec![selected_label];
    for action_kind in [
        ServiceActionKind::Start,
        ServiceActionKind::Stop,
        ServiceActionKind::Restart,
        ServiceActionKind::Reload,
    ] {
        content.push(build_pill_button(
            theme,
            action_kind.label(),
            false,
            false,
            MonitorAppAction::TriggerServiceAction {
                scope,
                unit: unit.clone(),
                action: action_kind,
            },
            hovered_action,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    Some(UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(6.0 * s),
                bottom: LengthPercentage::length(6.0 * s),
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(6.0 * s),
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.surface, 0.85),
            8.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(content),
    })
}

pub(crate) fn build_services_header(theme: &ThemeConfig, s: f32, border_w: f32) -> UiNode {
    let header_label =
        |label: &str, width: Dimension, flex_grow: f32, justify: JustifyContent| UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: justify,
                flex_grow,
                flex_basis: if flex_grow > 0.0 {
                    Dimension::length(0.0)
                } else {
                    Dimension::auto()
                },
                flex_shrink: if flex_grow > 0.0 { 1.0 } else { 0.0 },
                min_size: Size {
                    width: if flex_grow > 0.0 {
                        LengthPercentageAuto::length(120.0 * s)
                    } else {
                        LengthPercentageAuto::auto()
                    },
                    height: LengthPercentageAuto::auto(),
                },
                size: Size { width, height: Dimension::percent(1.0) },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                label,
                11.0 * s,
                true,
                theme.secondary_text,
            )]),
        };

    let cols = vec![
        header_label("Unit", Dimension::length(COL_UNIT_W * s), 0.0, JustifyContent::FLEX_START),
        header_label("Scope", Dimension::length(COL_SCOPE_W * s), 0.0, JustifyContent::CENTER),
        header_label("Active", Dimension::length(COL_ACTIVE_W * s), 0.0, JustifyContent::CENTER),
        header_label("Sub", Dimension::length(COL_SUB_W * s), 0.0, JustifyContent::FLEX_START),
        header_label("Description", Dimension::auto(), 1.0, JustifyContent::FLEX_START),
    ];

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(COL_HEADER_HEIGHT_LOGICAL * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(TABLE_ROW_PAD_X * s),
                right: LengthPercentage::length(TABLE_ROW_PAD_X * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::length(TABLE_COL_GAP * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            6.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(cols),
    }
}

fn build_empty_state_node(
    message: &str,
    table_w: f32,
    height: f32,
    theme: &ThemeConfig,
    s: f32,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            size: Size {
                width: Dimension::length(table_w),
                height: Dimension::length(height),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![text_node(message, 12.5 * s, false, theme.muted)]),
    }
}

fn spacer_node(table_w: f32, height: f32) -> UiNode {
    UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(table_w),
                height: Dimension::length(height),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    }
}

/// Returns `(rows_container, total_content_height_px)` using viewport overscan virtualization.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_services_virtual_rows(
    services: &ServicesTabState,
    filtered_indices: &[usize],
    table_w: f32,
    viewport_h: f32,
    scroll_y: f32,
    hovered_action: Option<&MonitorAppAction>,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, MonitorAppAction>,
) -> (UiNode, f32) {
    let empty_h = 64.0 * s;
    if services.loading && !services.loaded {
        return (
            build_empty_state_node("Loading systemd services...", table_w, empty_h, theme, s),
            empty_h,
        );
    }
    if services.loaded && !services.systemd_available {
        return (
            build_empty_state_node("systemd is not running as PID 1", table_w, empty_h, theme, s),
            empty_h,
        );
    }
    if filtered_indices.is_empty() {
        let msg = if services.units.is_empty() {
            "No systemd services found"
        } else {
            "No systemd services match the current filter"
        };
        return (build_empty_state_node(msg, table_w, empty_h, theme, s), empty_h);
    }

    let row_h = SERVICES_ROW_HEIGHT_LOGICAL * s;
    let total_content_h = filtered_indices.len() as f32 * row_h;
    let max_scroll = (total_content_h - viewport_h).max(0.0);
    let clamped_scroll = if scroll_y.is_finite() { scroll_y.clamp(0.0, max_scroll) } else { 0.0 };

    let first_row =
        ((clamped_scroll / row_h).floor().max(0.0) as usize).min(filtered_indices.len());
    let visible_count = (viewport_h / row_h).ceil().max(0.0) as usize + 2;
    let end_row = (first_row + visible_count).min(filtered_indices.len());

    let mut children = Vec::new();
    if first_row > 0 {
        children.push(spacer_node(table_w, first_row as f32 * row_h));
    }

    let desc_max_w = (table_w - fixed_columns_width(s)).max(80.0 * s);
    for (offset, &unit_idx) in filtered_indices[first_row..end_row].iter().enumerate() {
        let unit = &services.units[unit_idx];
        children.push(build_service_row(
            unit,
            first_row + offset,
            services,
            row_h,
            table_w,
            desc_max_w,
            hovered_action,
            theme,
            s,
            border_w,
            next_hit_id,
            hits,
        ));
    }

    if end_row < filtered_indices.len() {
        children.push(spacer_node(table_w, (filtered_indices.len() - end_row) as f32 * row_h));
    }

    let root = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size {
                width: Dimension::length(table_w),
                height: Dimension::length(total_content_h),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    };

    (root, total_content_h)
}

#[allow(clippy::too_many_arguments)]
fn build_service_row(
    unit: &SystemdUnitEntry,
    row_idx: usize,
    services: &ServicesTabState,
    row_h: f32,
    table_w: f32,
    desc_max_w: f32,
    hovered_action: Option<&MonitorAppAction>,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, MonitorAppAction>,
) -> UiNode {
    let action = MonitorAppAction::SelectService { scope: unit.scope, unit: unit.name.clone() };
    let selected = services
        .selected
        .as_ref()
        .is_some_and(|(sc, nm)| *sc == unit.scope && *nm == unit.name);
    let hovered = hovered_action == Some(&action);
    let hit_id = alloc_hit(next_hit_id, hits, action);

    let (fill, row_border_w, row_border_color) = if selected {
        (fade_rgba(theme.highlight, 0.22), border_w, theme.highlight)
    } else if hovered {
        (fade_rgba(theme.accent, 0.42), 0.0, zero_rgba())
    } else if row_idx % 2 == 1 {
        (fade_rgba(theme.surface, 0.45), 0.0, zero_rgba())
    } else {
        (zero_rgba(), 0.0, zero_rgba())
    };

    let unit_cell = fixed_cell(
        bounded_text_node(
            unit.name.clone(),
            12.0 * s,
            selected,
            theme.text,
            (COL_UNIT_W - 4.0) * s,
        ),
        COL_UNIT_W * s,
        JustifyContent::FLEX_START,
    );

    let scope_cell = fixed_cell(
        text_node(scope_label(unit.scope), 11.5 * s, false, theme.secondary_text),
        COL_SCOPE_W * s,
        JustifyContent::CENTER,
    );

    let state_color = service_state_color(&unit.active_state, theme);
    let state_badge = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(8.0 * s),
                right: LengthPercentage::length(8.0 * s),
                top: LengthPercentage::length(2.0 * s),
                bottom: LengthPercentage::length(2.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(state_color, 0.16),
            6.0 * s,
            border_w,
            fade_rgba(state_color, 0.55),
        )),
        hit_id: None,
        content: UiContent::Container(vec![text_node(
            unit.active_state.clone(),
            11.0 * s,
            true,
            state_color,
        )]),
    };
    let active_cell = fixed_cell(state_badge, COL_ACTIVE_W * s, JustifyContent::CENTER);

    let sub_cell = fixed_cell(
        mono_text_node(unit.sub_state.clone(), theme, 11.0 * s, false, theme.secondary_text),
        COL_SUB_W * s,
        JustifyContent::FLEX_START,
    );

    let desc_cell = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(120.0 * s),
                height: LengthPercentageAuto::auto(),
            },
            size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![bounded_text_node(
            unit.description.clone(),
            11.5 * s,
            false,
            theme.secondary_text,
            desc_max_w,
        )]),
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::length(table_w),
                height: Dimension::length(row_h),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(TABLE_ROW_PAD_X * s),
                right: LengthPercentage::length(TABLE_ROW_PAD_X * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(row_border_w),
            gap: Size {
                width: LengthPercentage::length(TABLE_COL_GAP * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fill,
            5.0 * s,
            row_border_w,
            row_border_color,
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![
            unit_cell,
            scope_cell,
            active_cell,
            sub_cell,
            desc_cell,
        ]),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            config::ThemePreset,
            render::TextEngine,
            telemetry::MonitorSnapshot,
            ui::{
                layout::{compute_layout, DrawOp},
                monitor_app::{MonitorAppView, MonitorKeyOutcome, MonitorTab},
            },
            wayland::xkb::KeyModifiers,
        },
        xkbcommon::xkb::keysyms,
    };

    const NO_MODS: KeyModifiers =
        KeyModifiers { ctrl: false, alt: false, shift: false, logo: false };
    const CTRL: KeyModifiers = KeyModifiers { ctrl: true, alt: false, shift: false, logo: false };

    fn sample_unit(
        name: &str,
        description: &str,
        active_state: &str,
        sub_state: &str,
        scope: ServiceScope,
    ) -> SystemdUnitEntry {
        SystemdUnitEntry {
            name: name.to_string(),
            description: description.to_string(),
            load_state: "loaded".to_string(),
            active_state: active_state.to_string(),
            sub_state: sub_state.to_string(),
            scope,
        }
    }

    fn collect_node_texts(node: &UiNode, out: &mut Vec<String>) {
        match &node.content {
            UiContent::Container(children) => {
                for child in children {
                    collect_node_texts(child, out);
                }
            }
            UiContent::Text(spec) | UiContent::Icon(spec) => out.push(spec.text.clone()),
            UiContent::SvgIcon { .. } => {}
        }
    }

    #[test]
    fn services_tab_renders_non_systemd_fallback_and_action_bar() {
        let theme = ThemeConfig::from_preset(ThemePreset::ClearNavy);
        let mut text = TextEngine::new();
        let snap = MonitorSnapshot::default();

        // 1. Loading state before initial load finishes.
        let mut view = MonitorAppView::new();
        view.set_tab(MonitorTab::Services);
        view.set_services_loading(true);
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        assert!(view.table_hits_for_test().is_empty());
        assert!(view.table_draw_op_count_for_test() > 0);

        let mut dummy_hits = HashMap::new();
        let mut dummy_id = 100;
        let (loading_node, _) = build_services_virtual_rows(
            &view.services,
            &[],
            900.0,
            400.0,
            0.0,
            None,
            &theme,
            1.0,
            1.0,
            &mut dummy_id,
            &mut dummy_hits,
        );
        let mut loading_texts = Vec::new();
        collect_node_texts(&loading_node, &mut loading_texts);
        assert!(
            loading_texts
                .iter()
                .any(|t| t == "Loading systemd services..."),
            "expected loading message, got {loading_texts:?}"
        );

        // 2. Non-systemd PID 1 fallback.
        view.set_services_loaded(false, Vec::new());
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        assert!(view.table_hits_for_test().is_empty());
        assert!(view.table_draw_op_count_for_test() > 0);

        let (fallback_node, _) = build_services_virtual_rows(
            &view.services,
            &[],
            900.0,
            400.0,
            0.0,
            None,
            &theme,
            1.0,
            1.0,
            &mut dummy_id,
            &mut dummy_hits,
        );
        let mut fallback_texts = Vec::new();
        collect_node_texts(&fallback_node, &mut fallback_texts);
        assert!(
            fallback_texts
                .iter()
                .any(|t| t == "systemd is not running as PID 1"),
            "expected non-systemd fallback, got {fallback_texts:?}"
        );

        // 3. Selection bar is absent when nothing is selected, and renders Start/Stop/Restart/Reload when selected.
        let mut hits = HashMap::new();
        let mut next_id = 100;
        let state_none = ServicesTabState {
            loaded: true,
            systemd_available: true,
            loading: false,
            units: vec![sample_unit(
                "pipewire.service",
                "PipeWire Multimedia Service",
                "active",
                "running",
                ServiceScope::User,
            )],
            ..Default::default()
        };
        assert!(build_services_selection_bar(
            &state_none,
            None,
            &theme,
            1.0,
            1.0,
            &mut next_id,
            &mut hits,
        )
        .is_none());

        view.set_services_loaded(true, state_none.units.clone());
        view.apply_action(&MonitorAppAction::SelectService {
            scope: ServiceScope::User,
            unit: "pipewire.service".to_string(),
        });
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);

        for kind in [
            ServiceActionKind::Start,
            ServiceActionKind::Stop,
            ServiceActionKind::Restart,
            ServiceActionKind::Reload,
        ] {
            let expected = MonitorAppAction::TriggerServiceAction {
                scope: ServiceScope::User,
                unit: "pipewire.service".to_string(),
                action: kind,
            };
            let (cx, cy) = view
                .chrome_hit_center_for_test(&expected)
                .unwrap_or_else(|| panic!("missing button for {kind:?}"));
            assert_eq!(view.hit_test(cx, cy), Some(expected));
        }

        // Verify badge colors in virtualized rows.
        let colored_units = vec![
            sample_unit("a.service", "Active svc", "active", "running", ServiceScope::System),
            sample_unit("b.service", "Failed svc", "failed", "failed", ServiceScope::System),
            sample_unit("c.service", "Inactive svc", "inactive", "dead", ServiceScope::User),
        ];
        let colored_state = ServicesTabState {
            loaded: true,
            systemd_available: true,
            units: colored_units,
            ..Default::default()
        };
        let mut row_hits = HashMap::new();
        let mut row_hit_id = 1000;
        let (rows_node, total_h) = build_services_virtual_rows(
            &colored_state,
            &[0, 1, 2],
            900.0,
            400.0,
            0.0,
            None,
            &theme,
            1.0,
            1.0,
            &mut row_hit_id,
            &mut row_hits,
        );
        let row_layout = compute_layout(&rows_node, 900.0, total_h, &mut text);
        let text_colors: Vec<Rgba> = row_layout
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { color, .. } => Some(*color),
                _ => None,
            })
            .collect();
        assert!(text_colors.contains(&theme.success));
        assert!(text_colors.contains(&theme.danger));
        assert!(text_colors.contains(&theme.muted));
    }

    #[test]
    fn services_tab_filters_and_selects_units() {
        let theme = ThemeConfig::from_preset(ThemePreset::TokyoNight);
        let mut text = TextEngine::new();
        let snap = MonitorSnapshot::default();

        // Build 320 units across User/System and active/failed/inactive.
        let mut units = Vec::with_capacity(320);
        for i in 0..320 {
            let scope = if i % 2 == 0 { ServiceScope::User } else { ServiceScope::System };
            let (active_state, sub_state) = match i % 3 {
                0 => ("active", "running"),
                1 => ("failed", "failed"),
                _ => ("inactive", "dead"),
            };
            units.push(sample_unit(
                &format!("unit-{i:03}.service"),
                &format!("Managed service number {i:03}"),
                active_state,
                sub_state,
                scope,
            ));
        }

        let mut view = MonitorAppView::new();
        view.set_tab(MonitorTab::Services);
        view.set_services_loaded(true, units);
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);

        // Virtualized slice stays bounded for 320 units.
        let hit_count = view.table_hits_for_test().len();
        assert!(hit_count > 0 && hit_count < 45, "expected < 45 virtualized rows, got {hit_count}");
        assert!(view.max_scroll_y_for_test() > 0.0);

        // Ctrl+F on Services keeps MonitorTab::Services and focuses search.
        assert_eq!(
            view.handle_key(keysyms::KEY_f, "f", CTRL),
            MonitorKeyOutcome::Action(MonitorAppAction::FocusSearch)
        );
        assert_eq!(view.tab(), MonitorTab::Services);
        assert!(view.search_focused());
        view.apply_action(&MonitorAppAction::FocusSearch);
        assert_eq!(view.tab(), MonitorTab::Services);

        // Type "unit-01" -> narrows list; filter by System + Failed -> only odd multiples of 3+1.
        for (sym, ch) in [
            (keysyms::KEY_u, "u"),
            (keysyms::KEY_n, "n"),
            (keysyms::KEY_i, "i"),
            (keysyms::KEY_t, "t"),
            (keysyms::KEY_minus, "-"),
            (keysyms::KEY_0, "0"),
            (keysyms::KEY_1, "1"),
        ] {
            assert_eq!(view.handle_key(sym, ch, NO_MODS), MonitorKeyOutcome::Redraw);
        }
        view.apply_action(&MonitorAppAction::SetServiceScopeFilter(ServiceScopeFilter::System));
        view.apply_action(&MonitorAppAction::SetServiceStateFilter(ServiceStateFilter::Failed));
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);

        // Out of unit-010..unit-019: System = odd, Failed = %3==1 -> 13 (13%3==1) and 19 (19%3==1).
        let visible_actions: Vec<MonitorAppAction> =
            view.table_hits_for_test().values().cloned().collect();
        assert_eq!(visible_actions.len(), 2);
        assert!(visible_actions.contains(&MonitorAppAction::SelectService {
            scope: ServiceScope::System,
            unit: "unit-013.service".to_string(),
        }));
        assert!(visible_actions.contains(&MonitorAppAction::SelectService {
            scope: ServiceScope::System,
            unit: "unit-019.service".to_string(),
        }));

        // Up/Down navigates filtered service rows.
        assert_eq!(
            view.handle_key(keysyms::KEY_Down, "", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::SelectService {
                scope: ServiceScope::System,
                unit: "unit-013.service".to_string(),
            })
        );
        assert_eq!(
            view.handle_key(keysyms::KEY_Down, "", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::SelectService {
                scope: ServiceScope::System,
                unit: "unit-019.service".to_string(),
            })
        );
        assert_eq!(
            view.handle_key(keysyms::KEY_Up, "", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::SelectService {
                scope: ServiceScope::System,
                unit: "unit-013.service".to_string(),
            })
        );

        // Oversized scroll_y after list shrink still clamps cleanly instead of slicing empty tail.
        let mut shrink_hits = HashMap::new();
        let mut shrink_hit_id = 100;
        let (_node, _h) = build_services_virtual_rows(
            &view.services,
            &[13, 19],
            900.0,
            400.0,
            9999.0,
            None,
            &theme,
            1.0,
            1.0,
            &mut shrink_hit_id,
            &mut shrink_hits,
        );
        assert_eq!(shrink_hits.len(), 2, "clamped scroll_y must still render filtered rows");

        // Switching between Services and Processes clears search text.
        assert!(!view.search_text().is_empty());
        view.set_tab(MonitorTab::Processes);
        assert_eq!(view.search_text(), "");

        // set_services_loaded prunes selected if unit disappeared.
        view.set_services_loaded(
            true,
            vec![sample_unit("other.service", "Other", "active", "running", ServiceScope::User)],
        );
        assert_eq!(view.services.selected, None);
    }

    #[test]
    fn services_search_box_renders_caret_bar_and_recessed_fill() {
        let theme = ThemeConfig::from_preset(ThemePreset::ClearNavy);
        let mut text = TextEngine::new();
        let mut search = TextInput::new(64);
        let mut hits = HashMap::new();
        let mut next_hit_id = 100;

        let toolbar_unfocused = build_services_toolbar(
            &ServicesTabState::default(),
            &search,
            false,
            None,
            &theme,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut hits,
        );
        let layout_unfocused = compute_layout(&toolbar_unfocused, 900.0, 40.0, &mut text);
        assert!(!layout_unfocused.draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::RoundedRect { style, .. }
                if (style.radius - 0.75).abs() < 1e-3
                    && style.border_width == 0.0
                    && style.fill == theme.highlight
        )));

        search.set_text("ssh");
        search.handle_key(
            keysyms::KEY_Left,
            "",
            KeyModifiers { ctrl: false, alt: false, shift: false, logo: false },
        );
        hits.clear();
        next_hit_id = 100;
        let toolbar_focused = build_services_toolbar(
            &ServicesTabState::default(),
            &search,
            true,
            None,
            &theme,
            1.0,
            1.0,
            &mut next_hit_id,
            &mut hits,
        );
        let UiContent::Container(toolbar_children) = &toolbar_focused.content else {
            panic!("expected toolbar container");
        };
        let UiContent::Container(search_children) = &toolbar_children[0].content else {
            panic!("expected search box container");
        };
        assert_eq!(search_children.len(), 3);
        assert!(matches!(
            &search_children[0].content,
            UiContent::Text(spec) if spec.text == "ss"
        ));
        assert!(matches!(
            search_children[1].background,
            UiBackground::RoundedRect(style) if style.fill == theme.highlight
        ));
        assert!(matches!(
            &search_children[2].content,
            UiContent::Text(spec) if spec.text == "h"
        ));

        let layout_focused = compute_layout(&toolbar_focused, 900.0, 40.0, &mut text);
        assert!(layout_focused.draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::RoundedRect { style, .. }
                if style.border_color == theme.highlight
                    && (style.border_width - 1.5).abs() < 1e-3
                    && style.fill.a == 245
        )));
        assert!(layout_focused.draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::RoundedRect { rect, style }
                if rect.width > 0.0
                    && rect.width <= 3.0
                    && rect.height >= 12.0
                    && style.fill == theme.highlight
                    && style.border_width == 0.0
                    && (style.radius - 0.75).abs() < 1e-3
        )));

        // MonitorAppView cursor queries work on Services tab too.
        let mut view = MonitorAppView::new();
        view.set_tab(MonitorTab::Services);
        view.layout(&mut text, &MonitorSnapshot::default(), &theme, 980, 680, 1.0);
        let (sx, sy) = view
            .chrome_hit_center_for_test(&MonitorAppAction::FocusSearch)
            .expect("services search box hit");
        assert!(view.is_over_search_box(sx, sy));
        assert!(!view.is_over_interactive(sx, sy));
    }
}
