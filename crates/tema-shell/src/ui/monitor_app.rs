use std::collections::HashMap;

use {
    taffy::{
        prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, FlexWrap,
        JustifyContent, LengthPercentage, LengthPercentageAuto, Size, Style,
    },
    xkbcommon::xkb::keysyms,
};

use crate::{
    config::{Rgba, ThemeConfig},
    monitor_dbus::{filter_service_units, ServiceActionKind, ServiceScope, SystemdUnitEntry},
    process_ctl::{ProcessSignal, ProcessTarget},
    render::{scene::rect_intersects, GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    telemetry::{
        build_process_tree, format_bytes_mb_gb, format_rate_bps, format_uptime, CpuPctMode,
        DiskDeviceMetrics, MonitorProcessEntry, MonitorSnapshot, NetIfaceMetrics, ProcessDetails,
    },
    ui::{
        layout::{
            compute_layout, fade_rgba, DrawOp, HitId, LayoutOutput, TextSpec, UiBackground,
            UiContent, UiNode,
        },
        monitor_filesystems::{build_filesystems_header, build_filesystems_rows},
        monitor_services::{
            build_services_header, build_services_selection_bar, build_services_toolbar,
            build_services_virtual_rows, ServiceScopeFilter, ServiceStateFilter, ServicesTabState,
            SERVICES_ROW_HEIGHT_LOGICAL,
        },
        text_input::{TextInput, TextInputEvent},
    },
    wayland::xkb::KeyModifiers,
};

const UI_FONT_FAMILY: &str = "sans-serif";

const HIT_TABLE_SLOT: HitId = HitId(1);
const HIT_RESOURCES_SLOT: HitId = HitId(2);
const HIT_RESOURCES_CONTENT: HitId = HitId(3);
const HIT_MODAL_BACKDROP: HitId = HitId(90);
const HIT_MODAL_CARD: HitId = HitId(91);
const FIRST_CHROME_HIT_ID: u64 = 100;
const FIRST_TABLE_HIT_ID: u64 = 10_000;
const FIRST_MODAL_HIT_ID: u64 = 20_000;
const FIRST_RESOURCE_GRAPH_HIT_ID: u64 = 30_000;
const SERIES_AMBER: Rgba = Rgba::rgb(0xF5, 0xA6, 0x23);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResourceGraphKind {
    CpuOverall,
    CpuCore(usize),
    MemoryMulti,
    GpuUtil,
    DiskDevice(usize),
    NetIface(usize),
}

const ROW_HEIGHT_LOGICAL: f32 = 30.0;
const HEADER_HEIGHT_LOGICAL: f32 = 48.0;
pub(crate) const COL_HEADER_HEIGHT_LOGICAL: f32 = 28.0;

const COL_PID_W: f32 = 72.0;
const COL_USER_W: f32 = 96.0;
const COL_CPU_W: f32 = 72.0;
const COL_MEM_W: f32 = 92.0;
const COL_DISK_W: f32 = 108.0;
const COL_STATE_W: f32 = 56.0;
pub(crate) const TABLE_ROW_PAD_X: f32 = 10.0;
pub(crate) const TABLE_COL_GAP: f32 = 8.0;

/// Active top-level tab in [`MonitorAppView`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MonitorTab {
    #[default]
    Processes,
    Resources,
    FileSystems,
    Services,
}

impl MonitorTab {
    /// Parse a case-insensitive CLI tab name (`processes`, `resources`, `filesystems`, `services`).
    pub fn from_cli_name(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase().replace(['-', '_'], "");
        match normalized.as_str() {
            "processes" => Some(Self::Processes),
            "resources" => Some(Self::Resources),
            "filesystems" => Some(Self::FileSystems),
            "services" => Some(Self::Services),
            _ => None,
        }
    }

    /// Display label for this tab.
    pub fn label(self) -> &'static str {
        match self {
            Self::Processes => "Processes",
            Self::Resources => "Resources",
            Self::FileSystems => "File Systems",
            Self::Services => "Services",
        }
    }

    const ALL: [Self; 4] = [Self::Processes, Self::Resources, Self::FileSystems, Self::Services];
}

/// Sortable columns in the Processes table.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ProcessColumn {
    Name,
    Pid,
    User,
    #[default]
    Cpu,
    Memory,
    DiskIo,
    State,
}

/// Telemetry refresh interval preset.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RefreshRate {
    Fast500Ms,
    #[default]
    Normal1S,
    Slow2S,
    Slow5S,
    Paused,
}

impl RefreshRate {
    /// Polling interval in milliseconds, or `None` when paused.
    pub fn interval_ms(self) -> Option<u64> {
        match self {
            Self::Fast500Ms => Some(500),
            Self::Normal1S => Some(1000),
            Self::Slow2S => Some(2000),
            Self::Slow5S => Some(5000),
            Self::Paused => None,
        }
    }

    /// Short display label for the titlebar pill.
    pub fn label(self) -> &'static str {
        match self {
            Self::Fast500Ms => "500ms",
            Self::Normal1S => "1s",
            Self::Slow2S => "2s",
            Self::Slow5S => "5s",
            Self::Paused => "Paused",
        }
    }

    /// Cycles through active rates (`500ms -> 1s -> 2s -> 5s -> 500ms`); if `Paused`, resumes `Normal1S`.
    pub fn next(self) -> Self {
        match self {
            Self::Fast500Ms => Self::Normal1S,
            Self::Normal1S => Self::Slow2S,
            Self::Slow2S => Self::Slow5S,
            Self::Slow5S => Self::Fast500Ms,
            Self::Paused => Self::Normal1S,
        }
    }
}

/// Active modal dialog in [`MonitorAppView`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MonitorModal {
    ConfirmSignal { target: ProcessTarget, signal: ProcessSignal, child_count: usize },
}

/// Interactive actions emitted by [`MonitorAppView`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MonitorAppAction {
    SwitchTab(MonitorTab),
    SelectProcess(u32),
    ToggleTreeView,
    ToggleCpuPctMode,
    ToggleDiskIoColumn,
    CycleRefreshRate,
    TogglePause,
    SortBy(ProcessColumn),
    RequestSignal(ProcessSignal),
    /// Absolute POSIX nice preset (`-5` High, `0` Normal, `+5` Low, `+10` Very Low).
    SetNice(i32),
    ConfirmModal,
    CancelModal,
    CloseDetails,
    OpenMount(String),
    UnmountMount(String),
    SetServiceScopeFilter(ServiceScopeFilter),
    SetServiceStateFilter(ServiceStateFilter),
    SelectService {
        scope: ServiceScope,
        unit: String,
    },
    TriggerServiceAction {
        scope: ServiceScope,
        unit: String,
        action: ServiceActionKind,
    },
    RefreshServices,
    FocusSearch,
    ClearStatusBanner,
    StartWindowDrag,
    CloseWindow,
}

/// Outcome of routing a key press through [`MonitorAppView::handle_key`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MonitorKeyOutcome {
    Redraw,
    Action(MonitorAppAction),
    Unhandled,
}

/// UI state and two-pass viewport-virtualized renderer for `tema-monitor`.
pub struct MonitorAppView {
    tab: MonitorTab,
    sort_column: ProcessColumn,
    sort_ascending: bool,
    tree_view: bool,
    cpu_mode: CpuPctMode,
    show_disk_io: bool,
    refresh_rate: RefreshRate,
    last_active_rate: RefreshRate,
    search: TextInput,
    search_focused: bool,
    selected_pid: Option<u32>,
    visible_pids: Vec<u32>,
    details: Option<ProcessDetails>,
    modal: Option<MonitorModal>,
    status_banner: Option<(String, bool)>,
    scroll_y: f32,
    max_scroll_y: f32,
    last_scale: f32,
    table_rect: RectF,
    resources_rect: RectF,
    hovered_action: Option<MonitorAppAction>,
    chrome_layout: LayoutOutput,
    table_layout: LayoutOutput,
    resources_layout: LayoutOutput,
    modal_layout: LayoutOutput,
    chrome_hits: HashMap<HitId, MonitorAppAction>,
    table_hits: HashMap<HitId, MonitorAppAction>,
    modal_hits: HashMap<HitId, MonitorAppAction>,
    resource_graphs: Vec<(RectF, ResourceGraphKind)>,
    resources_content_height: f32,
    virtualized_row_count: usize,
    pub services: ServicesTabState,
}

impl Default for MonitorAppView {
    fn default() -> Self {
        Self::new()
    }
}

impl MonitorAppView {
    /// Create a new [`MonitorAppView`] on [`MonitorTab::Processes`].
    pub fn new() -> Self {
        Self {
            tab: MonitorTab::Processes,
            sort_column: ProcessColumn::Cpu,
            sort_ascending: false,
            tree_view: false,
            cpu_mode: CpuPctMode::Solaris,
            show_disk_io: false,
            refresh_rate: RefreshRate::Normal1S,
            last_active_rate: RefreshRate::Normal1S,
            search: TextInput::new(128),
            search_focused: false,
            selected_pid: None,
            visible_pids: Vec::new(),
            details: None,
            modal: None,
            status_banner: None,
            scroll_y: 0.0,
            max_scroll_y: 0.0,
            last_scale: 1.0,
            table_rect: RectF { x: 0.0, y: 0.0, width: 0.0, height: 0.0 },
            resources_rect: RectF { x: 0.0, y: 0.0, width: 0.0, height: 0.0 },
            hovered_action: None,
            chrome_layout: LayoutOutput::default(),
            table_layout: LayoutOutput::default(),
            resources_layout: LayoutOutput::default(),
            modal_layout: LayoutOutput::default(),
            chrome_hits: HashMap::new(),
            table_hits: HashMap::new(),
            modal_hits: HashMap::new(),
            resource_graphs: Vec::new(),
            resources_content_height: 0.0,
            virtualized_row_count: 0,
            services: ServicesTabState::default(),
        }
    }

    pub fn set_tab(&mut self, tab: MonitorTab) {
        if self.tab != tab {
            if matches!(
                (self.tab, tab),
                (MonitorTab::Processes, MonitorTab::Services)
                    | (MonitorTab::Services, MonitorTab::Processes)
            ) {
                self.search.clear();
            }
            self.tab = tab;
            self.scroll_y = 0.0;
            self.max_scroll_y = 0.0;
            self.search_focused = false;
            self.hovered_action = None;
        }
    }

    pub fn set_services_loading(&mut self, loading: bool) {
        self.services.loading = loading;
    }

    pub fn set_services_loaded(&mut self, systemd_available: bool, units: Vec<SystemdUnitEntry>) {
        self.services.loaded = true;
        self.services.loading = false;
        self.services.systemd_available = systemd_available;
        self.services.units = units;
        if !systemd_available {
            self.services.selected = None;
        } else if let Some((scope, ref name)) = self.services.selected {
            if !self
                .services
                .units
                .iter()
                .any(|u| u.scope == scope && u.name == *name)
            {
                self.services.selected = None;
            }
        }
    }

    pub fn tab(&self) -> MonitorTab {
        self.tab
    }

    pub fn refresh_rate(&self) -> RefreshRate {
        self.refresh_rate
    }

    pub fn cpu_pct_mode(&self) -> CpuPctMode {
        self.cpu_mode
    }

    pub fn show_disk_io(&self) -> bool {
        self.show_disk_io
    }

    pub fn selected_pid(&self) -> Option<u32> {
        self.selected_pid
    }

    pub fn visible_pids(&self) -> &[u32] {
        &self.visible_pids
    }

    pub fn tree_view(&self) -> bool {
        self.tree_view
    }

    pub fn sort_column(&self) -> ProcessColumn {
        self.sort_column
    }

    pub fn sort_ascending(&self) -> bool {
        self.sort_ascending
    }

    pub fn set_sort_column(&mut self, col: ProcessColumn) {
        self.sort_column = col;
        self.sort_ascending = false;
        self.scroll_y = 0.0;
    }

    pub fn search_focused(&self) -> bool {
        self.search_focused
    }

    pub fn search_text(&self) -> &str {
        self.search.text()
    }

    pub fn modal(&self) -> Option<&MonitorModal> {
        self.modal.as_ref()
    }

    pub fn set_details(&mut self, details: Option<ProcessDetails>) {
        self.details = details;
    }

    pub fn open_confirm_modal(
        &mut self,
        target: ProcessTarget,
        signal: ProcessSignal,
        child_count: usize,
    ) {
        self.modal = Some(MonitorModal::ConfirmSignal { target, signal, child_count });
        self.hovered_action = None;
    }

    pub fn take_modal(&mut self) -> Option<MonitorModal> {
        self.hovered_action = None;
        self.modal.take()
    }

    pub fn cancel_modal(&mut self) {
        self.modal = None;
        self.hovered_action = None;
    }

    pub fn set_status_banner(&mut self, message: impl Into<String>, is_error: bool) {
        self.status_banner = Some((message.into(), is_error));
    }

    pub fn clear_status_banner(&mut self) {
        self.status_banner = None;
    }

    pub fn status_banner(&self) -> Option<(&str, bool)> {
        self.status_banner.as_ref().map(|(m, e)| (m.as_str(), *e))
    }

    #[cfg(test)]
    pub(crate) fn table_hits_for_test(&self) -> &HashMap<HitId, MonitorAppAction> {
        &self.table_hits
    }

    #[cfg(test)]
    pub(crate) fn table_hit_rect_for_test(&self, id: HitId) -> Option<RectF> {
        self.table_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == id)
            .map(|hr| hr.rect)
    }

    #[cfg(test)]
    pub(crate) fn table_rect_for_test(&self) -> RectF {
        self.table_rect
    }

    #[cfg(test)]
    pub(crate) fn max_scroll_y_for_test(&self) -> f32 {
        self.max_scroll_y
    }

    #[cfg(test)]
    pub(crate) fn table_draw_op_count_for_test(&self) -> usize {
        self.table_layout.draw_ops.len()
    }

    #[cfg(test)]
    pub(crate) fn chrome_hit_center_for_test(
        &self,
        target: &MonitorAppAction,
    ) -> Option<(f32, f32)> {
        let id = self
            .chrome_hits
            .iter()
            .find_map(|(id, act)| (act == target).then_some(*id))?;
        let hr = self.chrome_layout.hit_rects.iter().find(|hr| hr.id == id)?;
        Some((hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5))
    }

    /// Update hover state from physical coordinates, returning `true` if hover target changed.
    pub fn set_hovered(&mut self, x: f32, y: f32) -> bool {
        let next = self
            .hit_test(x, y)
            .filter(|act| !matches!(act, MonitorAppAction::StartWindowDrag));
        if next != self.hovered_action {
            self.hovered_action = next;
            true
        } else {
            false
        }
    }

    /// Clear any active hover highlight, returning `true` if hover state changed.
    pub fn clear_hover(&mut self) -> bool {
        self.hovered_action.take().is_some()
    }

    fn toggle_pause(&mut self) {
        if self.refresh_rate == RefreshRate::Paused {
            self.refresh_rate = if self.last_active_rate == RefreshRate::Paused {
                RefreshRate::Normal1S
            } else {
                self.last_active_rate
            };
        } else {
            self.last_active_rate = self.refresh_rate;
            self.refresh_rate = RefreshRate::Paused;
        }
    }

    /// Apply a UI-mutating [`MonitorAppAction`] to internal view state.
    pub fn apply_action(&mut self, action: &MonitorAppAction) {
        match action {
            MonitorAppAction::SwitchTab(tab) => self.set_tab(*tab),
            MonitorAppAction::SelectProcess(pid) => {
                self.selected_pid = Some(*pid);
                if self.details.as_ref().is_some_and(|d| d.pid != *pid) {
                    self.details = None;
                }
            }
            MonitorAppAction::ToggleTreeView => {
                self.tree_view = !self.tree_view;
                self.scroll_y = 0.0;
            }
            MonitorAppAction::ToggleCpuPctMode => {
                self.cpu_mode = match self.cpu_mode {
                    CpuPctMode::Solaris => CpuPctMode::Irix,
                    CpuPctMode::Irix => CpuPctMode::Solaris,
                };
            }
            MonitorAppAction::ToggleDiskIoColumn => {
                self.show_disk_io = !self.show_disk_io;
                if !self.show_disk_io && self.sort_column == ProcessColumn::DiskIo {
                    self.sort_column = ProcessColumn::Cpu;
                    self.sort_ascending = false;
                }
            }
            MonitorAppAction::CycleRefreshRate => {
                self.refresh_rate = self.refresh_rate.next();
                if self.refresh_rate != RefreshRate::Paused {
                    self.last_active_rate = self.refresh_rate;
                }
            }
            MonitorAppAction::TogglePause => self.toggle_pause(),
            MonitorAppAction::SortBy(col) => {
                if self.sort_column == *col {
                    self.sort_ascending = !self.sort_ascending;
                } else {
                    self.sort_column = *col;
                    self.sort_ascending = matches!(
                        col,
                        ProcessColumn::Name
                            | ProcessColumn::Pid
                            | ProcessColumn::User
                            | ProcessColumn::State
                    );
                }
                self.scroll_y = 0.0;
            }
            MonitorAppAction::CancelModal => self.cancel_modal(),
            MonitorAppAction::CloseDetails => {
                self.details = None;
            }
            MonitorAppAction::FocusSearch => {
                if !matches!(self.tab, MonitorTab::Processes | MonitorTab::Services) {
                    self.set_tab(MonitorTab::Processes);
                }
                self.search_focused = true;
            }
            MonitorAppAction::SetServiceScopeFilter(filter) => {
                self.services.scope_filter = *filter;
                self.scroll_y = 0.0;
            }
            MonitorAppAction::SetServiceStateFilter(filter) => {
                self.services.state_filter = *filter;
                self.scroll_y = 0.0;
            }
            MonitorAppAction::SelectService { scope, unit } => {
                self.services.selected = Some((*scope, unit.clone()));
            }
            MonitorAppAction::ClearStatusBanner => self.clear_status_banner(),
            MonitorAppAction::RequestSignal(_)
            | MonitorAppAction::SetNice(_)
            | MonitorAppAction::ConfirmModal
            | MonitorAppAction::OpenMount(_)
            | MonitorAppAction::UnmountMount(_)
            | MonitorAppAction::TriggerServiceAction { .. }
            | MonitorAppAction::RefreshServices
            | MonitorAppAction::StartWindowDrag
            | MonitorAppAction::CloseWindow => {}
        }
    }

    fn build_display_rows(&self, snapshot: &MonitorSnapshot) -> Vec<MonitorProcessEntry> {
        let query = self.search.text().trim().to_ascii_lowercase();
        let mut filtered: Vec<MonitorProcessEntry> = if query.is_empty() {
            snapshot.processes.clone()
        } else {
            snapshot
                .processes
                .iter()
                .filter(|entry| {
                    entry.name.to_ascii_lowercase().contains(&query)
                        || entry.user.to_ascii_lowercase().contains(&query)
                        || entry.pid.to_string().contains(&query)
                })
                .cloned()
                .collect()
        };

        if self.tree_view && query.is_empty() {
            return build_process_tree(&filtered);
        }

        let col = self.sort_column;
        let asc = self.sort_ascending;
        filtered.sort_by(|a, b| {
            let primary = match col {
                ProcessColumn::Name => a
                    .name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
                    .then_with(|| a.name.cmp(&b.name)),
                ProcessColumn::Pid => a.pid.cmp(&b.pid),
                ProcessColumn::User => a
                    .user
                    .to_ascii_lowercase()
                    .cmp(&b.user.to_ascii_lowercase())
                    .then_with(|| a.user.cmp(&b.user)),
                ProcessColumn::Cpu => a.cpu_pct.total_cmp(&b.cpu_pct),
                ProcessColumn::Memory => a
                    .rss_bytes
                    .cmp(&b.rss_bytes)
                    .then_with(|| a.mem_pct.total_cmp(&b.mem_pct)),
                ProcessColumn::DiskIo => {
                    let ta = a
                        .disk_read_bps
                        .unwrap_or(0)
                        .saturating_add(a.disk_write_bps.unwrap_or(0));
                    let tb = b
                        .disk_read_bps
                        .unwrap_or(0)
                        .saturating_add(b.disk_write_bps.unwrap_or(0));
                    ta.cmp(&tb)
                }
                ProcessColumn::State => a.state.cmp(&b.state),
            };
            let directed = if asc { primary } else { primary.reverse() };
            directed.then_with(|| a.pid.cmp(&b.pid))
        });
        for entry in &mut filtered {
            entry.depth = 0;
        }
        filtered
    }

    /// Recompute the filtered/sorted/tree-ordered `visible_pids` cache from `snapshot`.
    pub fn sync_visible_pids(&mut self, snapshot: &MonitorSnapshot) {
        let rows = self.build_display_rows(snapshot);
        self.visible_pids = rows.iter().map(|e| e.pid).collect();
    }

    /// Scroll the Processes table vertically by `delta_px` physical pixels.
    pub fn scroll_by(&mut self, delta_px: f32) {
        if !delta_px.is_finite() {
            return;
        }
        self.scroll_y = (self.scroll_y + delta_px).clamp(0.0, self.max_scroll_y);
    }

    fn ensure_selection_visible(&mut self, idx: usize, row_h_logical: f32) {
        if self.table_rect.height <= 0.0 {
            return;
        }
        let s = if self.last_scale.is_finite() { self.last_scale.max(0.5) } else { 1.0 };
        let row_h = row_h_logical * s;
        let row_top = idx as f32 * row_h;
        let row_bottom = row_top + row_h;
        if row_top < self.scroll_y {
            self.scroll_y = row_top.max(0.0);
        } else if row_bottom > self.scroll_y + self.table_rect.height {
            self.scroll_y = (row_bottom - self.table_rect.height).clamp(0.0, self.max_scroll_y);
        }
    }

    /// Compute layout for chrome, virtualized table slice, and modal overlay without painting.
    pub fn layout(
        &mut self,
        text: &mut TextEngine,
        snapshot: &MonitorSnapshot,
        theme: &ThemeConfig,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) {
        let s = if scale.is_finite() { scale.max(0.5) } else { 1.0 };
        self.last_scale = s;
        let w = (phys_w as f32).max(1.0);
        let h = (phys_h as f32).max(1.0);
        let border_w = (1.0 * s).max(1.0);

        for _attempt in 0..4 {
            let gen_before = text.atlas().generation();
            self.chrome_hits.clear();
            self.table_hits.clear();
            self.modal_hits.clear();
            self.table_layout = LayoutOutput::default();
            self.resources_layout = LayoutOutput::default();
            self.modal_layout = LayoutOutput::default();
            self.table_rect = RectF { x: 0.0, y: 0.0, width: 0.0, height: 0.0 };
            self.resources_rect = RectF { x: 0.0, y: 0.0, width: 0.0, height: 0.0 };
            self.resource_graphs.clear();
            self.resources_content_height = 0.0;
            self.virtualized_row_count = 0;

            let rows = if self.tab == MonitorTab::Processes {
                let rows = self.build_display_rows(snapshot);
                self.visible_pids = rows.iter().map(|e| e.pid).collect();
                rows
            } else {
                Vec::new()
            };

            let total_rows = snapshot.processes.len();
            let visible_count_total = rows.len();

            // Pass 1: Chrome + Headers + Toolbar + Status Banner + Details Drawer + Table Slot.
            let chrome_root = self.build_chrome_root(
                theme,
                snapshot,
                visible_count_total,
                total_rows,
                w,
                h,
                s,
                border_w,
            );
            self.chrome_layout = compute_layout(&chrome_root, w, h, text);

            if let Some(pos) = self
                .chrome_layout
                .hit_rects
                .iter()
                .position(|hr| hr.id == HIT_TABLE_SLOT)
            {
                self.table_rect = self.chrome_layout.hit_rects.remove(pos).rect;
            }
            if let Some(pos) = self
                .chrome_layout
                .hit_rects
                .iter()
                .position(|hr| hr.id == HIT_RESOURCES_SLOT)
            {
                self.resources_rect = self.chrome_layout.hit_rects.remove(pos).rect;
            }

            // Pass 2: Viewport-virtualized Processes rows.
            if self.tab == MonitorTab::Processes
                && self.table_rect.width > 1.0
                && self.table_rect.height > 1.0
            {
                let row_h = ROW_HEIGHT_LOGICAL * s;
                self.max_scroll_y = ((rows.len() as f32 * row_h) - self.table_rect.height).max(0.0);
                self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll_y);

                if rows.is_empty() {
                    let empty_node = UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            align_items: AlignItems::CENTER,
                            justify_content: JustifyContent::CENTER,
                            size: Size {
                                width: Dimension::length(self.table_rect.width),
                                height: Dimension::length(64.0 * s),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(vec![text_node(
                            "No processes match the current filter",
                            12.5 * s,
                            false,
                            theme.muted,
                        )]),
                    };
                    let mut empty_layout =
                        compute_layout(&empty_node, self.table_rect.width, 64.0 * s, text);
                    offset_layout(&mut empty_layout, self.table_rect.x, self.table_rect.y);
                    self.table_layout = empty_layout;
                } else {
                    let first_row =
                        ((self.scroll_y / row_h).floor().max(0.0) as usize).min(rows.len());
                    let visible_count =
                        (self.table_rect.height / row_h).ceil().max(0.0) as usize + 2;
                    let end_row = (first_row + visible_count).min(rows.len());
                    let slice = &rows[first_row..end_row];
                    self.virtualized_row_count = slice.len();

                    let mut next_hit_id = FIRST_TABLE_HIT_ID;
                    let show_tree_indent = self.tree_view && self.search.text().trim().is_empty();
                    let fixed_w = self.fixed_columns_width(s);
                    let slice_h = slice.len() as f32 * row_h;

                    let row_nodes: Vec<UiNode> = slice
                        .iter()
                        .enumerate()
                        .map(|(offset, entry)| {
                            self.build_process_row_node(
                                entry,
                                first_row + offset,
                                row_h,
                                self.table_rect.width,
                                fixed_w,
                                show_tree_indent,
                                theme,
                                s,
                                border_w,
                                &mut next_hit_id,
                            )
                        })
                        .collect();

                    let table_root = UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Column,
                            size: Size {
                                width: Dimension::length(self.table_rect.width),
                                height: Dimension::length(slice_h),
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(row_nodes),
                    };

                    let mut table_layout =
                        compute_layout(&table_root, self.table_rect.width, slice_h, text);
                    let sub_row_offset = self.scroll_y - first_row as f32 * row_h;
                    offset_layout(
                        &mut table_layout,
                        self.table_rect.x,
                        self.table_rect.y - sub_row_offset,
                    );
                    self.table_layout = table_layout;
                }
            } else if self.tab == MonitorTab::Resources
                && self.resources_rect.width > 1.0
                && self.resources_rect.height > 1.0
            {
                let mut graph_kinds = HashMap::new();
                let body_root =
                    build_resources_body(snapshot, theme, s, border_w, &mut graph_kinds);
                let content_w = (self.resources_rect.width - 10.0 * s).max(200.0 * s);
                let mut resources_layout =
                    compute_layout(&body_root, content_w, 16_384.0 * s, text);

                if let Some(pos) = resources_layout
                    .hit_rects
                    .iter()
                    .position(|hr| hr.id == HIT_RESOURCES_CONTENT)
                {
                    self.resources_content_height =
                        resources_layout.hit_rects.remove(pos).rect.height;
                }

                self.max_scroll_y =
                    (self.resources_content_height - self.resources_rect.height).max(0.0);
                self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll_y);

                offset_layout(
                    &mut resources_layout,
                    self.resources_rect.x,
                    self.resources_rect.y - self.scroll_y,
                );

                resources_layout.hit_rects.retain(|hr| {
                    if let Some(&kind) = graph_kinds.get(&hr.id) {
                        self.resource_graphs.push((hr.rect, kind));
                        false
                    } else {
                        true
                    }
                });
                self.resources_layout = resources_layout;
            } else if self.tab == MonitorTab::FileSystems
                && self.table_rect.width > 1.0
                && self.table_rect.height > 1.0
            {
                let mut next_hit_id = FIRST_TABLE_HIT_ID;
                let (root, content_h) = build_filesystems_rows(
                    &snapshot.mounts,
                    self.table_rect.width,
                    self.hovered_action.as_ref(),
                    theme,
                    s,
                    border_w,
                    &mut next_hit_id,
                    &mut self.table_hits,
                );
                self.max_scroll_y = (content_h - self.table_rect.height).max(0.0);
                self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll_y);
                let mut table_layout =
                    compute_layout(&root, self.table_rect.width, content_h, text);
                offset_layout(
                    &mut table_layout,
                    self.table_rect.x,
                    self.table_rect.y - self.scroll_y,
                );
                self.table_layout = table_layout;
            } else if self.tab == MonitorTab::Services
                && self.table_rect.width > 1.0
                && self.table_rect.height > 1.0
            {
                let filtered_indices = filter_service_units(
                    &self.services.units,
                    self.services.scope_filter.as_scope(),
                    self.services.state_filter.as_str(),
                    self.search.text(),
                );
                let mut next_hit_id = FIRST_TABLE_HIT_ID;
                let (root, content_h) = build_services_virtual_rows(
                    &self.services,
                    &filtered_indices,
                    self.table_rect.width,
                    self.table_rect.height,
                    self.scroll_y,
                    self.hovered_action.as_ref(),
                    theme,
                    s,
                    border_w,
                    &mut next_hit_id,
                    &mut self.table_hits,
                );
                self.virtualized_row_count = self.table_hits.len();
                self.max_scroll_y = (content_h - self.table_rect.height).max(0.0);
                self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll_y);
                let mut table_layout =
                    compute_layout(&root, self.table_rect.width, content_h, text);
                offset_layout(
                    &mut table_layout,
                    self.table_rect.x,
                    self.table_rect.y - self.scroll_y,
                );
                self.table_layout = table_layout;
            } else {
                self.max_scroll_y = 0.0;
                self.scroll_y = 0.0;
            }

            // Pass 3: Modal overlay if open.
            if let Some(modal) = self.modal.clone() {
                let modal_root = self.build_modal_node(&modal, theme, w, h, s, border_w);
                self.modal_layout = compute_layout(&modal_root, w, h, text);
            }
            if text.atlas().generation() == gen_before {
                break;
            }
        }
    }

    /// Lay out and paint chrome, clipped virtualized table rows, and modal overlay.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        snapshot: &MonitorSnapshot,
        theme: &ThemeConfig,
        phys_w: u32,
        phys_h: u32,
        scale: f32,
    ) {
        self.layout(text, snapshot, theme, phys_w, phys_h, scale);
        self.paint_laid_out(renderer, text, snapshot, theme);
    }

    fn paint_laid_out(
        &self,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
        snapshot: &MonitorSnapshot,
        theme: &ThemeConfig,
    ) {
        self.chrome_layout.paint(renderer, text);

        if matches!(
            self.tab,
            MonitorTab::Processes | MonitorTab::FileSystems | MonitorTab::Services
        ) && self.table_rect.width > 1.0
            && self.table_rect.height > 1.0
        {
            renderer.set_clip(Some(self.table_rect));
            self.table_layout.paint(renderer, text);
            draw_scrollbar_thumb(
                renderer,
                self.table_rect,
                self.scroll_y,
                self.max_scroll_y,
                self.last_scale,
                theme,
            );
            renderer.set_clip(None);
        } else if self.tab == MonitorTab::Resources
            && self.resources_rect.width > 1.0
            && self.resources_rect.height > 1.0
        {
            renderer.set_clip(Some(self.resources_rect));
            self.resources_layout.paint(renderer, text);
            self.paint_resource_graphs(renderer, snapshot, theme);
            draw_scrollbar_thumb(
                renderer,
                self.resources_rect,
                self.scroll_y,
                self.max_scroll_y,
                self.last_scale,
                theme,
            );
            renderer.set_clip(None);
        }

        if self.modal.is_some() {
            self.modal_layout.paint(renderer, text);
        }
    }

    fn paint_resource_graphs(
        &self,
        renderer: &mut GlesRenderer,
        snapshot: &MonitorSnapshot,
        theme: &ThemeConfig,
    ) {
        let grid_style = rounded_style(fade_rgba(theme.accent, 0.35), 0.0, 0.0, zero_rgba());
        for &(rect, kind) in &self.resource_graphs {
            if !rect_intersects(rect, self.resources_rect) {
                continue;
            }
            if rect.width > 0.0 && rect.height > 4.0 {
                for frac in [0.25_f32, 0.50, 0.75] {
                    let y = rect.y + rect.height * frac;
                    renderer.draw_rounded_rect(
                        RectF { x: rect.x, y, width: rect.width, height: 1.0 },
                        grid_style,
                    );
                }
            }
            match kind {
                ResourceGraphKind::CpuOverall => {
                    renderer.draw_sparkline(
                        rect,
                        &snapshot.base.cpu_history,
                        100.0,
                        theme.highlight,
                        fade_rgba(theme.highlight, 0.25),
                        fade_rgba(theme.highlight, 0.02),
                    );
                }
                ResourceGraphKind::CpuCore(i) => {
                    if let Some(hist) = snapshot.per_core_history.get(i) {
                        renderer.draw_sparkline(
                            rect,
                            hist,
                            100.0,
                            theme.highlight,
                            fade_rgba(theme.highlight, 0.20),
                            fade_rgba(theme.highlight, 0.02),
                        );
                    }
                }
                ResourceGraphKind::MemoryMulti => {
                    renderer.draw_sparkline(
                        rect,
                        &snapshot.base.ram_history,
                        100.0,
                        theme.highlight,
                        fade_rgba(theme.highlight, 0.25),
                        fade_rgba(theme.highlight, 0.02),
                    );
                    renderer.draw_polyline(
                        rect,
                        &snapshot.ram_cache_history,
                        100.0,
                        theme.secondary_text,
                    );
                    renderer.draw_polyline(rect, &snapshot.swap_history, 100.0, SERIES_AMBER);
                }
                ResourceGraphKind::GpuUtil => {
                    renderer.draw_sparkline(
                        rect,
                        &snapshot.base.gpu_history,
                        100.0,
                        theme.success,
                        fade_rgba(theme.success, 0.25),
                        fade_rgba(theme.success, 0.02),
                    );
                }
                ResourceGraphKind::DiskDevice(i) => {
                    if let Some(d) = snapshot.disk_devices.get(i) {
                        let max_v = series_auto_max(&d.read_history, &d.write_history, 1.0);
                        renderer.draw_polyline(rect, &d.read_history, max_v, theme.highlight);
                        renderer.draw_polyline(rect, &d.write_history, max_v, SERIES_AMBER);
                    }
                }
                ResourceGraphKind::NetIface(i) => {
                    if let Some(n) = snapshot.net_ifaces.get(i) {
                        let max_v = series_auto_max(&n.rx_history, &n.tx_history, 1024.0);
                        renderer.draw_polyline(rect, &n.rx_history, max_v, theme.success);
                        renderer.draw_polyline(rect, &n.tx_history, max_v, theme.highlight);
                    }
                }
            }
        }
    }

    /// Hit-test physical coordinates `(x, y)` with strict modal -> clipped table -> chrome precedence.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<MonitorAppAction> {
        if self.modal.is_some() {
            let id = self.modal_layout.hit_test(x, y)?;
            if id == HIT_MODAL_CARD {
                return None;
            }
            return self.modal_hits.get(&id).cloned();
        }

        if matches!(
            self.tab,
            MonitorTab::Processes | MonitorTab::FileSystems | MonitorTab::Services
        ) && self.table_rect.width > 0.0
            && self.table_rect.height > 0.0
            && rect_contains(self.table_rect, x, y)
        {
            if let Some(id) = self.table_layout.hit_test(x, y) {
                return self.table_hits.get(&id).cloned();
            }
        }

        let id = self.chrome_layout.hit_test(x, y)?;
        self.chrome_hits.get(&id).cloned()
    }

    /// Return `true` when physical coordinates `(phys_x, phys_y)` lie over the search box.
    pub fn is_over_search_box(&self, phys_x: f32, phys_y: f32) -> bool {
        matches!(self.hit_test(phys_x, phys_y), Some(MonitorAppAction::FocusSearch))
    }

    /// Return `true` when `(phys_x, phys_y)` lies over an interactive control (excluding the search box and modal backdrop/card).
    pub fn is_over_interactive(&self, phys_x: f32, phys_y: f32) -> bool {
        if self.modal.is_some() {
            let Some(id) = self.modal_layout.hit_test(phys_x, phys_y) else {
                return false;
            };
            if id == HIT_MODAL_BACKDROP || id == HIT_MODAL_CARD {
                return false;
            }
            return self.modal_hits.contains_key(&id);
        }

        self.hit_test(phys_x, phys_y)
            .is_some_and(|a| !matches!(a, MonitorAppAction::FocusSearch))
    }

    /// Route keyboard input through modal, global shortcuts, search input, and table navigation.
    pub fn handle_key(
        &mut self,
        keysym: u32,
        utf8: &str,
        modifiers: KeyModifiers,
    ) -> MonitorKeyOutcome {
        let is_escape = keysym == keysyms::KEY_Escape;
        let is_enter = keysym == keysyms::KEY_Return || keysym == keysyms::KEY_KP_Enter;

        // 1. Confirmation modal intercepts everything first.
        if self.modal.is_some() {
            if is_escape {
                self.cancel_modal();
                return MonitorKeyOutcome::Action(MonitorAppAction::CancelModal);
            }
            if is_enter && !modifiers.ctrl && !modifiers.alt && !modifiers.logo {
                return MonitorKeyOutcome::Action(MonitorAppAction::ConfirmModal);
            }
            return MonitorKeyOutcome::Redraw;
        }

        // 2. Ctrl+F focuses search (available from any tab; preserves Services tab).
        if modifiers.ctrl
            && !modifiers.alt
            && !modifiers.logo
            && (keysym == keysyms::KEY_f || keysym == keysyms::KEY_F)
        {
            if !matches!(self.tab, MonitorTab::Processes | MonitorTab::Services) {
                self.set_tab(MonitorTab::Processes);
            }
            self.search_focused = true;
            return MonitorKeyOutcome::Action(MonitorAppAction::FocusSearch);
        }

        // 3. Escape blurs/clears search, or closes details drawer, or leaves window close to caller.
        if is_escape {
            if self.search_focused || !self.search.is_empty() {
                self.search_focused = false;
                if !self.search.is_empty() {
                    self.search.clear();
                    self.scroll_y = 0.0;
                }
                return MonitorKeyOutcome::Redraw;
            }
            if self.details.is_some() {
                self.details = None;
                return MonitorKeyOutcome::Action(MonitorAppAction::CloseDetails);
            }
            return MonitorKeyOutcome::Unhandled;
        }

        // 4. Up/Down navigates cached visible_pids in Processes tab.
        if self.tab == MonitorTab::Processes
            && !modifiers.ctrl
            && !modifiers.alt
            && !modifiers.logo
            && (keysym == keysyms::KEY_Up || keysym == keysyms::KEY_Down)
        {
            if self.visible_pids.is_empty() {
                return MonitorKeyOutcome::Unhandled;
            }
            let next_idx = match self
                .selected_pid
                .and_then(|pid| self.visible_pids.iter().position(|&p| p == pid))
            {
                None => 0,
                Some(idx) if keysym == keysyms::KEY_Down => {
                    (idx + 1).min(self.visible_pids.len() - 1)
                }
                Some(idx) => idx.saturating_sub(1),
            };
            let next_pid = self.visible_pids[next_idx];
            self.selected_pid = Some(next_pid);
            if self.details.as_ref().is_some_and(|d| d.pid != next_pid) {
                self.details = None;
            }
            self.ensure_selection_visible(next_idx, ROW_HEIGHT_LOGICAL);
            return MonitorKeyOutcome::Action(MonitorAppAction::SelectProcess(next_pid));
        }
        if self.tab == MonitorTab::Services
            && !modifiers.ctrl
            && !modifiers.alt
            && !modifiers.logo
            && (keysym == keysyms::KEY_Up || keysym == keysyms::KEY_Down)
        {
            let filtered_indices = filter_service_units(
                &self.services.units,
                self.services.scope_filter.as_scope(),
                self.services.state_filter.as_str(),
                self.search.text(),
            );
            if filtered_indices.is_empty() {
                return MonitorKeyOutcome::Unhandled;
            }
            let current_pos = self.services.selected.as_ref().and_then(|(scope, name)| {
                filtered_indices.iter().position(|&idx| {
                    let unit = &self.services.units[idx];
                    unit.scope == *scope && unit.name == *name
                })
            });
            let next_pos = match current_pos {
                None => 0,
                Some(idx) if keysym == keysyms::KEY_Down => {
                    (idx + 1).min(filtered_indices.len() - 1)
                }
                Some(idx) => idx.saturating_sub(1),
            };
            let unit = &self.services.units[filtered_indices[next_pos]];
            let scope = unit.scope;
            let name = unit.name.clone();
            self.services.selected = Some((scope, name.clone()));
            self.ensure_selection_visible(next_pos, SERVICES_ROW_HEIGHT_LOGICAL);
            return MonitorKeyOutcome::Action(MonitorAppAction::SelectService {
                scope,
                unit: name,
            });
        }

        // 5. Focused search TextInput consumes typing, Enter blurs search.
        if self.search_focused {
            if is_enter {
                self.search_focused = false;
                return MonitorKeyOutcome::Redraw;
            }
            return match self.search.handle_key(keysym, utf8, modifiers) {
                TextInputEvent::Changed => {
                    self.scroll_y = 0.0;
                    MonitorKeyOutcome::Redraw
                }
                TextInputEvent::CursorMoved => MonitorKeyOutcome::Redraw,
                TextInputEvent::None => MonitorKeyOutcome::Unhandled,
            };
        }

        // 6. Unfocused shortcuts (no ctrl/alt/logo modifiers).
        if !modifiers.ctrl && !modifiers.alt && !modifiers.logo {
            if keysym == keysyms::KEY_space {
                self.toggle_pause();
                return MonitorKeyOutcome::Redraw;
            }
            if keysym == keysyms::KEY_Delete
                && self.tab == MonitorTab::Processes
                && self.selected_pid.is_some()
            {
                return MonitorKeyOutcome::Action(MonitorAppAction::RequestSignal(
                    ProcessSignal::Terminate,
                ));
            }
            let tab = match keysym {
                keysyms::KEY_1 => Some(MonitorTab::Processes),
                keysyms::KEY_2 => Some(MonitorTab::Resources),
                keysyms::KEY_3 => Some(MonitorTab::FileSystems),
                keysyms::KEY_4 => Some(MonitorTab::Services),
                _ => None,
            };
            if let Some(tab) = tab {
                self.set_tab(tab);
                return MonitorKeyOutcome::Action(MonitorAppAction::SwitchTab(tab));
            }
        }

        MonitorKeyOutcome::Unhandled
    }

    fn fixed_columns_width(&self, s: f32) -> f32 {
        let mut w = (COL_PID_W + COL_USER_W + COL_CPU_W + COL_MEM_W + COL_STATE_W) * s;
        let mut col_count = 5usize;
        if self.show_disk_io {
            w += COL_DISK_W * s;
            col_count += 1;
        }
        w + (col_count as f32) * (TABLE_COL_GAP * s) + (TABLE_ROW_PAD_X * 2.0 * s)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_chrome_root(
        &mut self,
        theme: &ThemeConfig,
        snapshot: &MonitorSnapshot,
        visible_count: usize,
        total_count: usize,
        w: f32,
        h: f32,
        s: f32,
        border_w: f32,
    ) -> UiNode {
        let mut next_hit_id = FIRST_CHROME_HIT_ID;

        let header = self.build_header_bar(theme, s, border_w, &mut next_hit_id);

        let mut body_children = Vec::new();
        if let Some((msg, is_error)) = self.status_banner.clone() {
            body_children.push(self.build_status_banner(
                &msg,
                is_error,
                theme,
                s,
                border_w,
                &mut next_hit_id,
            ));
        }

        match self.tab {
            MonitorTab::Processes => {
                body_children.push(self.build_processes_toolbar(
                    theme,
                    snapshot,
                    visible_count,
                    total_count,
                    s,
                    border_w,
                    &mut next_hit_id,
                ));
                if self.selected_pid.is_some() {
                    body_children.push(self.build_selection_actions_bar(
                        theme,
                        snapshot,
                        s,
                        border_w,
                        &mut next_hit_id,
                    ));
                }
                body_children.push(self.build_column_headers(
                    theme,
                    w,
                    s,
                    border_w,
                    &mut next_hit_id,
                ));
                // Virtualized table viewport slot.
                body_children.push(UiNode {
                    style: Style {
                        flex_grow: 1.0,
                        flex_basis: Dimension::length(0.0),
                        min_size: Size {
                            width: LengthPercentageAuto::length(0.0),
                            height: LengthPercentageAuto::length(60.0 * s),
                        },
                        size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: Some(HIT_TABLE_SLOT),
                    content: UiContent::Container(Vec::new()),
                });
                if let Some(details) = self.details.clone() {
                    body_children.push(self.build_details_drawer(
                        &details,
                        theme,
                        s,
                        border_w,
                        &mut next_hit_id,
                    ));
                }
            }
            MonitorTab::Resources => {
                body_children.push(UiNode {
                    style: Style {
                        flex_grow: 1.0,
                        flex_basis: Dimension::length(0.0),
                        min_size: Size {
                            width: LengthPercentageAuto::length(0.0),
                            height: LengthPercentageAuto::length(60.0 * s),
                        },
                        size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: Some(HIT_RESOURCES_SLOT),
                    content: UiContent::Container(Vec::new()),
                });
            }
            MonitorTab::FileSystems => {
                body_children.push(build_filesystems_header(theme, s, border_w));
                body_children.push(UiNode {
                    style: Style {
                        flex_grow: 1.0,
                        flex_basis: Dimension::length(0.0),
                        min_size: Size {
                            width: LengthPercentageAuto::length(0.0),
                            height: LengthPercentageAuto::length(60.0 * s),
                        },
                        size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: Some(HIT_TABLE_SLOT),
                    content: UiContent::Container(Vec::new()),
                });
            }
            MonitorTab::Services => {
                body_children.push(build_services_toolbar(
                    &self.services,
                    &self.search,
                    self.search_focused,
                    self.hovered_action.as_ref(),
                    theme,
                    s,
                    border_w,
                    &mut next_hit_id,
                    &mut self.chrome_hits,
                ));
                if let Some(bar) = build_services_selection_bar(
                    &self.services,
                    self.hovered_action.as_ref(),
                    theme,
                    s,
                    border_w,
                    &mut next_hit_id,
                    &mut self.chrome_hits,
                ) {
                    body_children.push(bar);
                }
                body_children.push(build_services_header(theme, s, border_w));
                body_children.push(UiNode {
                    style: Style {
                        flex_grow: 1.0,
                        flex_basis: Dimension::length(0.0),
                        min_size: Size {
                            width: LengthPercentageAuto::length(0.0),
                            height: LengthPercentageAuto::length(60.0 * s),
                        },
                        size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: Some(HIT_TABLE_SLOT),
                    content: UiContent::Container(Vec::new()),
                });
            }
        }

        let body = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_grow: 1.0,
                flex_basis: Dimension::length(0.0),
                min_size: Size {
                    width: LengthPercentageAuto::length(0.0),
                    height: LengthPercentageAuto::length(0.0),
                },
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                padding: uniform_padding(12.0 * s),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(8.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(body_children),
        };

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.background,
                0.0,
                0.0,
                zero_rgba(),
            )),
            hit_id: None,
            content: UiContent::Container(vec![header, body]),
        }
    }

    fn build_header_bar(
        &mut self,
        theme: &ThemeConfig,
        s: f32,
        border_w: f32,
        next_hit_id: &mut u64,
    ) -> UiNode {
        let drag_hit =
            alloc_hit(next_hit_id, &mut self.chrome_hits, MonitorAppAction::StartWindowDrag);
        let brand_badge = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::length(22.0 * s),
                    height: Dimension::length(22.0 * s),
                },
                border: uniform_padding(border_w),
                flex_shrink: 0.0,
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fade_rgba(theme.highlight, 0.22),
                6.0 * s,
                border_w,
                theme.highlight,
            )),
            hit_id: None,
            content: UiContent::Container(vec![icon_node(
                "\u{f012a}",
                theme,
                12.0 * s,
                theme.highlight,
            )]),
        };

        let title_area = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::ZERO,
                },
                padding: taffy::Rect {
                    left: LengthPercentage::ZERO,
                    right: LengthPercentage::length(8.0 * s),
                    top: LengthPercentage::length(6.0 * s),
                    bottom: LengthPercentage::length(6.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: Some(drag_hit),
            content: UiContent::Container(vec![
                brand_badge,
                text_node("System Monitor", 13.5 * s, true, theme.text),
            ]),
        };

        let tab_pills: Vec<UiNode> = MonitorTab::ALL
            .iter()
            .map(|&tab| {
                self.pill_button(
                    theme,
                    tab.label(),
                    self.tab == tab,
                    false,
                    MonitorAppAction::SwitchTab(tab),
                    s,
                    border_w,
                    next_hit_id,
                    false,
                )
            })
            .collect();

        let tabs_row = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                gap: Size {
                    width: LengthPercentage::length(6.0 * s),
                    height: LengthPercentage::ZERO,
                },
                flex_shrink: 0.0,
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(tab_pills),
        };

        let drag_spacer_hit =
            alloc_hit(next_hit_id, &mut self.chrome_hits, MonitorAppAction::StartWindowDrag);
        let drag_spacer = UiNode {
            style: Style {
                flex_grow: 1.0,
                flex_basis: Dimension::length(0.0),
                size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: Some(drag_spacer_hit),
            content: UiContent::Container(Vec::new()),
        };

        let rate_label = format!("Rate: {}", self.refresh_rate.label());
        let rate_pill = self.pill_button(
            theme,
            &rate_label,
            false,
            false,
            MonitorAppAction::CycleRefreshRate,
            s,
            border_w,
            next_hit_id,
            false,
        );

        let is_paused = self.refresh_rate == RefreshRate::Paused;
        let pause_pill = self.pill_button(
            theme,
            if is_paused { "Resume" } else { "Pause" },
            is_paused,
            false,
            MonitorAppAction::TogglePause,
            s,
            border_w,
            next_hit_id,
            false,
        );

        let close_hovered = matches!(self.hovered_action, Some(MonitorAppAction::CloseWindow));
        let close_hit =
            alloc_hit(next_hit_id, &mut self.chrome_hits, MonitorAppAction::CloseWindow);
        let (close_fill, close_border, close_fg) = if close_hovered {
            (fade_rgba(theme.danger, 0.22), theme.danger, theme.danger)
        } else {
            (fade_rgba(theme.background, 0.7), theme.accent, theme.secondary_text)
        };
        let close_btn = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_shrink: 0.0,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::length(28.0 * s),
                    height: Dimension::length(28.0 * s),
                },
                border: uniform_padding(border_w),
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                close_fill,
                8.0 * s,
                border_w,
                close_border,
            )),
            hit_id: Some(close_hit),
            content: UiContent::Container(vec![text_node("×", 14.0 * s, true, close_fg)]),
        };

        let header_row = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(HEADER_HEIGHT_LOGICAL * s),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(12.0 * s),
                    right: LengthPercentage::length(12.0 * s),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.surface,
                0.0,
                0.0,
                zero_rgba(),
            )),
            hit_id: None,
            content: UiContent::Container(vec![
                title_area,
                tabs_row,
                drag_spacer,
                rate_pill,
                pause_pill,
                close_btn,
            ]),
        };

        let divider = UiNode {
            style: Style {
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(border_w),
                },
                flex_shrink: 0.0,
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.accent,
                0.0,
                0.0,
                zero_rgba(),
            )),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        };

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_shrink: 0.0,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![header_row, divider]),
        }
    }

    fn build_status_banner(
        &mut self,
        msg: &str,
        is_error: bool,
        theme: &ThemeConfig,
        s: f32,
        border_w: f32,
        next_hit_id: &mut u64,
    ) -> UiNode {
        let color = if is_error { theme.danger } else { theme.success };
        let dismiss_btn = self.pill_button(
            theme,
            "Dismiss",
            false,
            is_error,
            MonitorAppAction::ClearStatusBanner,
            s,
            border_w,
            next_hit_id,
            false,
        );
        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::SPACE_BETWEEN,
                flex_shrink: 0.0,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                padding: taffy::Rect {
                    left: LengthPercentage::length(12.0 * s),
                    right: LengthPercentage::length(8.0 * s),
                    top: LengthPercentage::length(6.0 * s),
                    bottom: LengthPercentage::length(6.0 * s),
                },
                border: uniform_padding(border_w),
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fade_rgba(color, 0.14),
                8.0 * s,
                border_w,
                fade_rgba(color, 0.55),
            )),
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(msg, 12.0 * s, false, color),
                dismiss_btn,
            ]),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_processes_toolbar(
        &mut self,
        theme: &ThemeConfig,
        _snapshot: &MonitorSnapshot,
        visible_count: usize,
        total_count: usize,
        s: f32,
        border_w: f32,
        next_hit_id: &mut u64,
    ) -> UiNode {
        let search_box = build_search_box(
            &self.search,
            self.search_focused,
            self.hovered_action.as_ref(),
            "Search name, user, PID... (Ctrl+F)",
            theme,
            s,
            border_w,
            next_hit_id,
            &mut self.chrome_hits,
        );

        let tree_pill = self.pill_button(
            theme,
            if self.tree_view { "Tree" } else { "Flat" },
            self.tree_view,
            false,
            MonitorAppAction::ToggleTreeView,
            s,
            border_w,
            next_hit_id,
            false,
        );

        let cpu_label = match self.cpu_mode {
            CpuPctMode::Solaris => "CPU: Solaris",
            CpuPctMode::Irix => "CPU: Irix",
        };
        let cpu_pill = self.pill_button(
            theme,
            cpu_label,
            self.cpu_mode == CpuPctMode::Irix,
            false,
            MonitorAppAction::ToggleCpuPctMode,
            s,
            border_w,
            next_hit_id,
            false,
        );

        let disk_pill = self.pill_button(
            theme,
            "Disk I/O",
            self.show_disk_io,
            false,
            MonitorAppAction::ToggleDiskIoColumn,
            s,
            border_w,
            next_hit_id,
            false,
        );

        let count_text = if visible_count == total_count {
            format!("{total_count} procs")
        } else {
            format!("{visible_count}/{total_count} procs")
        };
        let count_badge = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                padding: taffy::Rect {
                    left: LengthPercentage::length(4.0 * s),
                    right: LengthPercentage::length(2.0 * s),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                count_text,
                11.5 * s,
                false,
                theme.muted,
            )]),
        };

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                flex_wrap: FlexWrap::Wrap,
                align_items: AlignItems::CENTER,
                flex_shrink: 0.0,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::length(6.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                search_box,
                tree_pill,
                cpu_pill,
                disk_pill,
                count_badge,
            ]),
        }
    }

    fn build_selection_actions_bar(
        &mut self,
        theme: &ThemeConfig,
        snapshot: &MonitorSnapshot,
        s: f32,
        border_w: f32,
        next_hit_id: &mut u64,
    ) -> UiNode {
        let pid = self.selected_pid.unwrap_or(0);
        let name = snapshot
            .processes
            .iter()
            .find(|p| p.pid == pid)
            .map(|p| p.name.as_str())
            .unwrap_or("process");

        let selected_label = UiNode {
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
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![text_node(
                format!("Selected: {name} (PID {pid})"),
                11.5 * s,
                true,
                theme.secondary_text,
            )]),
        };

        let term_btn = self.pill_button(
            theme,
            "Terminate",
            false,
            false,
            MonitorAppAction::RequestSignal(ProcessSignal::Terminate),
            s,
            border_w,
            next_hit_id,
            false,
        );
        let kill_btn = self.pill_button(
            theme,
            "Kill",
            false,
            true,
            MonitorAppAction::RequestSignal(ProcessSignal::Kill),
            s,
            border_w,
            next_hit_id,
            false,
        );
        let stop_btn = self.pill_button(
            theme,
            "Stop",
            false,
            false,
            MonitorAppAction::RequestSignal(ProcessSignal::Stop),
            s,
            border_w,
            next_hit_id,
            false,
        );
        let cont_btn = self.pill_button(
            theme,
            "Continue",
            false,
            false,
            MonitorAppAction::RequestSignal(ProcessSignal::Continue),
            s,
            border_w,
            next_hit_id,
            false,
        );

        let nice_label = text_node("Nice:", 11.0 * s, false, theme.muted);
        let nice_neg5 = self.pill_button(
            theme,
            "-5",
            false,
            false,
            MonitorAppAction::SetNice(-5),
            s,
            border_w,
            next_hit_id,
            false,
        );
        let nice_0 = self.pill_button(
            theme,
            "0",
            false,
            false,
            MonitorAppAction::SetNice(0),
            s,
            border_w,
            next_hit_id,
            false,
        );
        let nice_pos5 = self.pill_button(
            theme,
            "+5",
            false,
            false,
            MonitorAppAction::SetNice(5),
            s,
            border_w,
            next_hit_id,
            false,
        );
        let nice_pos10 = self.pill_button(
            theme,
            "+10",
            false,
            false,
            MonitorAppAction::SetNice(10),
            s,
            border_w,
            next_hit_id,
            false,
        );

        UiNode {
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
            content: UiContent::Container(vec![
                selected_label,
                term_btn,
                kill_btn,
                stop_btn,
                cont_btn,
                nice_label,
                nice_neg5,
                nice_0,
                nice_pos5,
                nice_pos10,
            ]),
        }
    }

    fn build_column_headers(
        &mut self,
        theme: &ThemeConfig,
        _w: f32,
        s: f32,
        border_w: f32,
        next_hit_id: &mut u64,
    ) -> UiNode {
        let tree_active = self.tree_view && self.search.text().trim().is_empty();
        let header_cell = |view: &mut Self,
                           col: ProcessColumn,
                           label: &str,
                           width: Dimension,
                           flex_grow: f32,
                           justify: JustifyContent,
                           next_hit_id: &mut u64| {
            let active = !tree_active && view.sort_column == col;
            let arrow = if active {
                if view.sort_ascending {
                    " ▲"
                } else {
                    " ▼"
                }
            } else {
                ""
            };
            let action = MonitorAppAction::SortBy(col);
            let hovered = view.hovered_action.as_ref() == Some(&action);
            let hit_id = alloc_hit(next_hit_id, &mut view.chrome_hits, action);
            let fg = if active || hovered { theme.highlight } else { theme.secondary_text };
            UiNode {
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
                            LengthPercentageAuto::length(80.0 * s)
                        } else {
                            LengthPercentageAuto::auto()
                        },
                        height: LengthPercentageAuto::auto(),
                    },
                    size: Size { width, height: Dimension::percent(1.0) },
                    ..Default::default()
                },
                background: UiBackground::None,
                hit_id: Some(hit_id),
                content: UiContent::Container(vec![text_node(
                    format!("{label}{arrow}"),
                    11.0 * s,
                    true,
                    fg,
                )]),
            }
        };

        let mut cols = vec![
            header_cell(
                self,
                ProcessColumn::Name,
                "Name",
                Dimension::auto(),
                1.0,
                JustifyContent::FLEX_START,
                next_hit_id,
            ),
            header_cell(
                self,
                ProcessColumn::Pid,
                "PID",
                Dimension::length(COL_PID_W * s),
                0.0,
                JustifyContent::FLEX_END,
                next_hit_id,
            ),
            header_cell(
                self,
                ProcessColumn::User,
                "User",
                Dimension::length(COL_USER_W * s),
                0.0,
                JustifyContent::FLEX_START,
                next_hit_id,
            ),
            header_cell(
                self,
                ProcessColumn::Cpu,
                "CPU %",
                Dimension::length(COL_CPU_W * s),
                0.0,
                JustifyContent::FLEX_END,
                next_hit_id,
            ),
            header_cell(
                self,
                ProcessColumn::Memory,
                "Memory",
                Dimension::length(COL_MEM_W * s),
                0.0,
                JustifyContent::FLEX_END,
                next_hit_id,
            ),
        ];
        if self.show_disk_io {
            cols.push(header_cell(
                self,
                ProcessColumn::DiskIo,
                "Disk I/O",
                Dimension::length(COL_DISK_W * s),
                0.0,
                JustifyContent::FLEX_END,
                next_hit_id,
            ));
        }
        cols.push(header_cell(
            self,
            ProcessColumn::State,
            "State",
            Dimension::length(COL_STATE_W * s),
            0.0,
            JustifyContent::CENTER,
            next_hit_id,
        ));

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

    #[allow(clippy::too_many_arguments)]
    fn build_process_row_node(
        &mut self,
        entry: &MonitorProcessEntry,
        row_idx: usize,
        row_h: f32,
        table_w: f32,
        fixed_w: f32,
        show_tree_indent: bool,
        theme: &ThemeConfig,
        s: f32,
        border_w: f32,
        next_hit_id: &mut u64,
    ) -> UiNode {
        let action = MonitorAppAction::SelectProcess(entry.pid);
        let selected = self.selected_pid == Some(entry.pid);
        let hovered = self.hovered_action.as_ref() == Some(&action);
        let hit_id = alloc_hit(next_hit_id, &mut self.table_hits, action);

        let (fill, row_border_w, row_border_color) = if selected {
            (fade_rgba(theme.highlight, 0.22), border_w, theme.highlight)
        } else if hovered {
            (fade_rgba(theme.accent, 0.42), 0.0, zero_rgba())
        } else if row_idx % 2 == 1 {
            (fade_rgba(theme.surface, 0.45), 0.0, zero_rgba())
        } else {
            (zero_rgba(), 0.0, zero_rgba())
        };

        let indent = if show_tree_indent { entry.depth.min(8) as f32 * 14.0 * s } else { 0.0 };
        let display_name = if show_tree_indent && entry.depth > 0 {
            format!("└ {}", entry.name)
        } else {
            entry.name.clone()
        };
        let name_max_w = (table_w - fixed_w - indent).max(40.0 * s);

        let name_cell = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                flex_grow: 1.0,
                flex_basis: Dimension::length(0.0),
                min_size: Size {
                    width: LengthPercentageAuto::length(80.0 * s),
                    height: LengthPercentageAuto::auto(),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(indent),
                    right: LengthPercentage::ZERO,
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                size: Size { width: Dimension::auto(), height: Dimension::percent(1.0) },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![bounded_text_node(
                display_name,
                12.0 * s,
                selected,
                theme.text,
                name_max_w,
            )]),
        };

        let pid_cell = fixed_cell(
            mono_text_node(entry.pid.to_string(), theme, 11.5 * s, false, theme.secondary_text),
            COL_PID_W * s,
            JustifyContent::FLEX_END,
        );
        let user_cell = fixed_cell(
            bounded_text_node(
                entry.user.clone(),
                11.5 * s,
                false,
                theme.secondary_text,
                (COL_USER_W - 4.0) * s,
            ),
            COL_USER_W * s,
            JustifyContent::FLEX_START,
        );
        let cpu_color = if entry.cpu_pct >= 50.0 {
            theme.danger
        } else if entry.cpu_pct >= 15.0 {
            theme.highlight
        } else {
            theme.text
        };
        let cpu_cell = fixed_cell(
            mono_text_node(
                format!("{:.1}%", entry.cpu_pct),
                theme,
                11.5 * s,
                entry.cpu_pct >= 15.0,
                cpu_color,
            ),
            COL_CPU_W * s,
            JustifyContent::FLEX_END,
        );
        let mem_cell = fixed_cell(
            mono_text_node(format_bytes_mb_gb(entry.rss_bytes), theme, 11.5 * s, false, theme.text),
            COL_MEM_W * s,
            JustifyContent::FLEX_END,
        );

        let mut cells = vec![name_cell, pid_cell, user_cell, cpu_cell, mem_cell];

        if self.show_disk_io {
            let io_text = match (entry.disk_read_bps, entry.disk_write_bps) {
                (Some(r), Some(w)) => format_rate_bps(r.saturating_add(w)),
                (Some(r), None) => format_rate_bps(r),
                (None, Some(w)) => format_rate_bps(w),
                (None, None) => "—".to_string(),
            };
            cells.push(fixed_cell(
                mono_text_node(io_text, theme, 11.0 * s, false, theme.secondary_text),
                COL_DISK_W * s,
                JustifyContent::FLEX_END,
            ));
        }

        let state_color = match entry.state {
            'R' => theme.success,
            'Z' => theme.danger,
            'D' | 'T' | 't' => theme.highlight,
            _ => theme.muted,
        };
        cells.push(fixed_cell(
            mono_text_node(entry.state.to_string(), theme, 11.5 * s, true, state_color),
            COL_STATE_W * s,
            JustifyContent::CENTER,
        ));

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
            content: UiContent::Container(cells),
        }
    }

    fn build_details_drawer(
        &mut self,
        details: &ProcessDetails,
        theme: &ThemeConfig,
        s: f32,
        border_w: f32,
        next_hit_id: &mut u64,
    ) -> UiNode {
        let close_btn = self.pill_button(
            theme,
            "Close",
            false,
            false,
            MonitorAppAction::CloseDetails,
            s,
            border_w,
            next_hit_id,
            false,
        );

        let header = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::SPACE_BETWEEN,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(
                    format!("Process Details — PID {}", details.pid),
                    12.5 * s,
                    true,
                    theme.text,
                ),
                close_btn,
            ]),
        };

        let cmdline =
            if details.cmdline.is_empty() { "<kernel / unavailable>" } else { &details.cmdline };
        let cgroup = if details.cgroup.is_empty() { "—" } else { &details.cgroup };
        let open_fds = details
            .open_fds
            .map_or_else(|| "—".to_string(), |n| n.to_string());
        let rss = format_bytes_mb_gb(details.rss_bytes);
        let pss = details
            .pss_bytes
            .map_or_else(|| "—".to_string(), format_bytes_mb_gb);
        let shared = details
            .shared_bytes
            .map_or_else(|| "—".to_string(), format_bytes_mb_gb);

        let detail_line = |label: &str, val: &str| UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![
                text_node(label, 11.5 * s, true, theme.secondary_text),
                bounded_text_node(val.to_string(), 11.5 * s, false, theme.text, 560.0 * s),
            ]),
        };

        let mem_summary =
            format!("RSS {rss}  |  PSS {pss}  |  Shared {shared}  |  Open FDs: {open_fds}");

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_shrink: 0.0,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                padding: uniform_padding(10.0 * s),
                border: uniform_padding(border_w),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(4.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.surface,
                8.0 * s,
                border_w,
                theme.accent,
            )),
            hit_id: None,
            content: UiContent::Container(vec![
                header,
                detail_line("Command:", cmdline),
                detail_line("Cgroup:", cgroup),
                detail_line("Memory:", &mem_summary),
            ]),
        }
    }

    fn build_modal_node(
        &mut self,
        modal: &MonitorModal,
        theme: &ThemeConfig,
        w: f32,
        h: f32,
        s: f32,
        border_w: f32,
    ) -> UiNode {
        self.modal_hits
            .insert(HIT_MODAL_BACKDROP, MonitorAppAction::CancelModal);
        let mut next_hit_id = FIRST_MODAL_HIT_ID;

        let MonitorModal::ConfirmSignal { target, signal, child_count } = modal;
        let (title, action_verb, is_destructive) = match signal {
            ProcessSignal::Terminate => ("Terminate Process?", "Terminate", true),
            ProcessSignal::Kill => ("Force Kill Process?", "Force Kill", true),
            ProcessSignal::Stop => ("Stop Process?", "Stop", false),
            ProcessSignal::Continue => ("Continue Process?", "Continue", false),
        };

        let mut body_nodes = vec![
            text_node(title, 15.0 * s, true, theme.text),
            text_node(
                format!("Send {action_verb} to \"{}\" (PID {})?", target.name, target.pid),
                12.5 * s,
                false,
                theme.secondary_text,
            ),
        ];
        if *child_count > 0 {
            let suffix = if *child_count == 1 { "" } else { "es" };
            body_nodes.push(text_node(
                format!("This process has {child_count} direct child process{suffix}."),
                12.0 * s,
                false,
                theme.danger,
            ));
        }

        let cancel_btn = self.pill_button(
            theme,
            "Cancel",
            false,
            false,
            MonitorAppAction::CancelModal,
            s,
            border_w,
            &mut next_hit_id,
            true,
        );
        let confirm_btn = self.pill_button(
            theme,
            action_verb,
            !is_destructive,
            is_destructive,
            MonitorAppAction::ConfirmModal,
            s,
            border_w,
            &mut next_hit_id,
            true,
        );

        let footer = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::FLEX_END,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![cancel_btn, confirm_btn]),
        };
        body_nodes.push(footer);

        let card = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                box_sizing: BoxSizing::BorderBox,
                size: Size {
                    width: Dimension::length(420.0 * s),
                    height: Dimension::auto(),
                },
                padding: uniform_padding(20.0 * s),
                border: uniform_padding(border_w),
                gap: Size {
                    width: LengthPercentage::ZERO,
                    height: LengthPercentage::length(12.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                theme.surface,
                14.0 * s,
                border_w,
                theme.accent,
            )),
            hit_id: Some(HIT_MODAL_CARD),
            content: UiContent::Container(body_nodes),
        };

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                size: Size { width: Dimension::length(w), height: Dimension::length(h) },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(rounded_style(
                fade_rgba(Rgba::rgb(0, 0, 0), 0.55),
                0.0,
                0.0,
                zero_rgba(),
            )),
            hit_id: Some(HIT_MODAL_BACKDROP),
            content: UiContent::Container(vec![card]),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pill_button(
        &mut self,
        theme: &ThemeConfig,
        label: &str,
        active: bool,
        danger: bool,
        action: MonitorAppAction,
        s: f32,
        border_w: f32,
        next_hit_id: &mut u64,
        in_modal: bool,
    ) -> UiNode {
        let hit_map = if in_modal { &mut self.modal_hits } else { &mut self.chrome_hits };
        build_pill_button(
            theme,
            label,
            active,
            danger,
            action,
            self.hovered_action.as_ref(),
            s,
            border_w,
            next_hit_id,
            hit_map,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_pill_button(
    theme: &ThemeConfig,
    label: &str,
    active: bool,
    danger: bool,
    action: MonitorAppAction,
    hovered_action: Option<&MonitorAppAction>,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hit_map: &mut HashMap<HitId, MonitorAppAction>,
) -> UiNode {
    let hovered = hovered_action == Some(&action);
    let hit_id = alloc_hit(next_hit_id, hit_map, action);

    let (fill, border_color, fg) = if danger {
        let alpha = if hovered { 0.30 } else { 0.18 };
        (fade_rgba(theme.danger, alpha), theme.danger, theme.danger)
    } else if active {
        (fade_rgba(theme.highlight, 0.22), theme.highlight, theme.highlight)
    } else if hovered {
        (fade_rgba(theme.accent, 0.5), theme.highlight, theme.text)
    } else {
        (fade_rgba(theme.surface, 0.9), theme.accent, theme.secondary_text)
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::length(5.0 * s),
                bottom: LengthPercentage::length(5.0 * s),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(fill, 8.0 * s, border_w, border_color)),
        hit_id: Some(hit_id),
        content: UiContent::Container(vec![text_node(label, 11.5 * s, active || danger, fg)]),
    }
}

pub(super) fn recessed_input_fill(bg: Rgba) -> Rgba {
    Rgba::new(
        (f32::from(bg.r) * 0.72).round().clamp(0.0, 255.0) as u8,
        (f32::from(bg.g) * 0.72).round().clamp(0.0, 255.0) as u8,
        (f32::from(bg.b) * 0.72).round().clamp(0.0, 255.0) as u8,
        245,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_search_box(
    search: &TextInput,
    search_focused: bool,
    hovered_action: Option<&MonitorAppAction>,
    placeholder: &str,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_hit_id: &mut u64,
    hits: &mut HashMap<HitId, MonitorAppAction>,
) -> UiNode {
    let search_hit = alloc_hit(next_hit_id, hits, MonitorAppAction::FocusSearch);
    let search_hovered = matches!(hovered_action, Some(MonitorAppAction::FocusSearch));
    let search_border =
        if search_focused || search_hovered { theme.highlight } else { theme.accent };
    let search_border_w = if search_focused { (1.5 * s).max(1.5) } else { border_w };
    let search_fill = recessed_input_fill(theme.background);

    let caret_bar = |margin_right: f32| UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(1.5 * s),
                height: Dimension::length(14.5 * s),
            },
            margin: taffy::Rect {
                left: LengthPercentageAuto::ZERO,
                right: LengthPercentageAuto::length(margin_right),
                top: LengthPercentageAuto::ZERO,
                bottom: LengthPercentageAuto::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.highlight,
            0.75 * s,
            0.0,
            zero_rgba(),
        )),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };

    let children = if search_focused {
        if search.is_empty() {
            vec![caret_bar(2.0 * s), text_node(placeholder, 12.0 * s, false, theme.muted)]
        } else {
            let (before, after) = search.split_at_cursor();
            let mut nodes = Vec::with_capacity(3);
            if !before.is_empty() {
                nodes.push(text_node(before, 12.0 * s, false, theme.text));
            }
            nodes.push(caret_bar(0.0));
            if !after.is_empty() {
                nodes.push(text_node(after, 12.0 * s, false, theme.text));
            }
            nodes
        }
    } else if !search.is_empty() {
        vec![text_node(search.text(), 12.0 * s, false, theme.text)]
    } else {
        vec![text_node(placeholder, 12.0 * s, false, theme.muted)]
    };

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_grow: 1.0,
            flex_basis: Dimension::length(0.0),
            min_size: Size {
                width: LengthPercentageAuto::length(160.0 * s),
                height: LengthPercentageAuto::auto(),
            },
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::auto(),
                height: Dimension::length(30.0 * s),
            },
            padding: taffy::Rect {
                left: LengthPercentage::length(10.0 * s),
                right: LengthPercentage::length(10.0 * s),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: uniform_padding(search_border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            search_fill,
            8.0 * s,
            search_border_w,
            search_border,
        )),
        hit_id: Some(search_hit),
        content: UiContent::Container(children),
    }
}

pub(crate) fn alloc_hit(
    next_id: &mut u64,
    hits: &mut HashMap<HitId, MonitorAppAction>,
    action: MonitorAppAction,
) -> HitId {
    let id = HitId(*next_id);
    *next_id += 1;
    hits.insert(id, action);
    id
}

pub(crate) fn uniform_padding(v: f32) -> taffy::Rect<LengthPercentage> {
    taffy::Rect {
        left: LengthPercentage::length(v),
        right: LengthPercentage::length(v),
        top: LengthPercentage::length(v),
        bottom: LengthPercentage::length(v),
    }
}

pub(crate) fn zero_rgba() -> Rgba {
    Rgba::new(0, 0, 0, 0)
}

pub(crate) fn rounded_style(
    fill: Rgba,
    radius: f32,
    border_width: f32,
    border_color: Rgba,
) -> RoundedRectStyle {
    RoundedRectStyle {
        fill,
        radius,
        border_width,
        border_color,
        shadow_radius: 0.0,
        shadow_offset_y: 0.0,
        shadow_color: zero_rgba(),
    }
}

pub(crate) fn text_node(label: impl Into<String>, size_px: f32, bold: bool, color: Rgba) -> UiNode {
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label.into(),
            font_family: UI_FONT_FAMILY.to_string(),
            font_size_px: size_px,
            bold,
            color,
        }),
    }
}

pub(crate) fn bounded_text_node(
    label: impl Into<String>,
    size_px: f32,
    bold: bool,
    color: Rgba,
    max_width: f32,
) -> UiNode {
    UiNode {
        style: Style {
            max_size: Size {
                width: LengthPercentageAuto::length(max_width),
                height: LengthPercentageAuto::auto(),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label.into(),
            font_family: UI_FONT_FAMILY.to_string(),
            font_size_px: size_px,
            bold,
            color,
        }),
    }
}

pub(crate) fn mono_text_node(
    label: impl Into<String>,
    theme: &ThemeConfig,
    size_px: f32,
    bold: bool,
    color: Rgba,
) -> UiNode {
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Text(TextSpec {
            text: label.into(),
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold,
            color,
        }),
    }
}

fn icon_node(glyph: &str, theme: &ThemeConfig, size_px: f32, color: Rgba) -> UiNode {
    UiNode {
        style: Style::default(),
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Icon(TextSpec {
            text: glyph.to_string(),
            font_family: theme.font.clone(),
            font_size_px: size_px,
            bold: false,
            color,
        }),
    }
}

pub(crate) fn fixed_cell(child: UiNode, width: f32, justify_content: JustifyContent) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content,
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(width),
                height: Dimension::percent(1.0),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![child]),
    }
}

fn rect_contains(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn offset_layout(layout: &mut LayoutOutput, dx: f32, dy: f32) {
    for op in &mut layout.draw_ops {
        match op {
            DrawOp::RoundedRect { rect, .. }
            | DrawOp::Gradient { rect, .. }
            | DrawOp::SvgIcon { rect, .. } => {
                rect.x += dx;
                rect.y += dy;
            }
            DrawOp::Text { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
        }
    }
    for hr in &mut layout.hit_rects {
        hr.rect.x += dx;
        hr.rect.y += dy;
    }
}

fn series_auto_max(series_a: &[f32], series_b: &[f32], floor: f32) -> f32 {
    let base_floor = if floor.is_finite() && floor > 0.0 { floor } else { 1.0 };
    let peak = series_a
        .iter()
        .chain(series_b.iter())
        .copied()
        .filter(|v| v.is_finite())
        .fold(base_floor, f32::max);
    peak * 1.1
}

fn draw_scrollbar_thumb(
    renderer: &mut GlesRenderer,
    viewport: RectF,
    scroll_y: f32,
    max_scroll_y: f32,
    scale: f32,
    theme: &ThemeConfig,
) {
    if max_scroll_y <= 0.0 {
        return;
    }
    let s = if scale.is_finite() { scale.max(0.5) } else { 1.0 };
    let pad = 4.0 * s;
    let track_h = (viewport.height - 2.0 * pad).max(16.0 * s);
    let total_h = (viewport.height + max_scroll_y).max(1.0);
    let visible_frac = (viewport.height / total_h).clamp(0.0, 1.0);
    let thumb_h = (track_h * visible_frac).clamp((24.0 * s).min(track_h), track_h);
    let frac = (scroll_y / max_scroll_y).clamp(0.0, 1.0);
    let thumb_y = viewport.y + pad + (track_h - thumb_h) * frac;
    let thumb_w = 4.0 * s;
    let thumb_x = viewport.x + viewport.width - thumb_w - 3.0 * s;
    renderer.draw_rounded_rect(
        RectF { x: thumb_x, y: thumb_y, width: thumb_w, height: thumb_h },
        rounded_style(fade_rgba(theme.muted, 0.55), thumb_w * 0.5, 0.0, zero_rgba()),
    );
}

fn alloc_graph_hit(
    next_id: &mut u64,
    graph_kinds: &mut HashMap<HitId, ResourceGraphKind>,
    kind: ResourceGraphKind,
) -> HitId {
    let id = HitId(*next_id);
    *next_id += 1;
    graph_kinds.insert(id, kind);
    id
}

fn resource_card(
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    gap_y: f32,
    children: Vec<UiNode>,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: uniform_padding(12.0 * s),
            border: uniform_padding(border_w),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(gap_y),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            theme.surface,
            10.0 * s,
            border_w,
            theme.accent,
        )),
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn resource_plot_slot(
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    height_px: f32,
    hit_id: HitId,
) -> UiNode {
    UiNode {
        style: Style {
            flex_shrink: 0.0,
            box_sizing: BoxSizing::BorderBox,
            size: Size {
                width: Dimension::percent(1.0),
                height: Dimension::length(height_px),
            },
            border: uniform_padding(border_w),
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(
            fade_rgba(theme.background, 0.55),
            6.0 * s,
            border_w,
            fade_rgba(theme.accent, 0.5),
        )),
        hit_id: Some(hit_id),
        content: UiContent::Container(Vec::new()),
    }
}

fn legend_pill(theme: &ThemeConfig, s: f32, dot_color: Rgba, label: String) -> UiNode {
    let swatch = UiNode {
        style: Style {
            flex_shrink: 0.0,
            size: Size {
                width: Dimension::length(8.0 * s),
                height: Dimension::length(8.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(rounded_style(dot_color, 4.0 * s, 0.0, zero_rgba())),
        hit_id: None,
        content: UiContent::Container(Vec::new()),
    };
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            flex_shrink: 0.0,
            gap: Size {
                width: LengthPercentage::length(5.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            swatch,
            text_node(label, 11.5 * s, false, theme.secondary_text),
        ]),
    }
}

fn space_between_wrap_row(s: f32, children: Vec<UiNode>) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::SPACE_BETWEEN,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn empty_resource_card(theme: &ThemeConfig, s: f32, border_w: f32, message: &str) -> UiNode {
    resource_card(
        theme,
        s,
        border_w,
        4.0 * s,
        vec![text_node(message, 12.0 * s, false, theme.muted)],
    )
}

fn build_cpu_resource_card(
    snapshot: &MonitorSnapshot,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_graph_id: &mut u64,
    graph_kinds: &mut HashMap<HitId, ResourceGraphKind>,
) -> UiNode {
    let mut title_items = vec![text_node("CPU", 14.0 * s, true, theme.text)];
    if !snapshot.base.cpu_model.is_empty() {
        title_items.push(bounded_text_node(
            snapshot.base.cpu_model.clone(),
            12.0 * s,
            false,
            theme.secondary_text,
            420.0 * s,
        ));
    }
    let title_group = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(title_items),
    };
    let header = space_between_wrap_row(
        s,
        vec![
            title_group,
            mono_text_node(
                format!("{:.1}%", snapshot.base.cpu_pct),
                theme,
                15.0 * s,
                true,
                theme.highlight,
            ),
        ],
    );

    let mut meta_items = Vec::new();
    if let Some(freq) = snapshot.base.cpu_freq_ghz {
        meta_items.push(mono_text_node(
            format!("{freq:.2} GHz"),
            theme,
            11.5 * s,
            false,
            theme.secondary_text,
        ));
    }
    if let Some(temp) = snapshot.base.temp_c {
        meta_items.push(mono_text_node(
            format!("{temp:.0}°C"),
            theme,
            11.5 * s,
            false,
            theme.secondary_text,
        ));
    }
    meta_items.push(mono_text_node(
        format!(
            "Load {:.2} {:.2} {:.2}",
            snapshot.base.load_avg[0], snapshot.base.load_avg[1], snapshot.base.load_avg[2]
        ),
        theme,
        11.5 * s,
        false,
        theme.muted,
    ));
    meta_items.push(mono_text_node(
        format!("Up {}", format_uptime(snapshot.base.uptime_secs)),
        theme,
        11.5 * s,
        false,
        theme.muted,
    ));
    let meta_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(meta_items),
    };

    let hero_hit = alloc_graph_hit(next_graph_id, graph_kinds, ResourceGraphKind::CpuOverall);
    let hero_chart = resource_plot_slot(theme, s, border_w, 110.0 * s, hero_hit);

    let mut card_children = vec![header, meta_row, hero_chart];

    if !snapshot.per_core_history.is_empty() {
        let core_cards: Vec<UiNode> = snapshot
            .per_core_history
            .iter()
            .enumerate()
            .map(|(i, hist)| {
                let pct = snapshot
                    .base
                    .per_core_pct
                    .get(i)
                    .copied()
                    .unwrap_or_else(|| hist.last().copied().unwrap_or(0.0));
                let core_header = space_between_wrap_row(
                    s,
                    vec![
                        text_node(format!("Core {i}"), 11.0 * s, false, theme.secondary_text),
                        mono_text_node(format!("{pct:.0}%"), theme, 11.0 * s, true, theme.text),
                    ],
                );
                let core_hit =
                    alloc_graph_hit(next_graph_id, graph_kinds, ResourceGraphKind::CpuCore(i));
                let core_plot = resource_plot_slot(theme, s, border_w, 44.0 * s, core_hit);
                UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Column,
                        flex_grow: 1.0,
                        flex_basis: Dimension::length(130.0 * s),
                        min_size: Size {
                            width: LengthPercentageAuto::length(120.0 * s),
                            height: LengthPercentageAuto::auto(),
                        },
                        box_sizing: BoxSizing::BorderBox,
                        padding: uniform_padding(8.0 * s),
                        border: uniform_padding(border_w),
                        gap: Size {
                            width: LengthPercentage::ZERO,
                            height: LengthPercentage::length(4.0 * s),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(rounded_style(
                        fade_rgba(theme.background, 0.45),
                        8.0 * s,
                        border_w,
                        fade_rgba(theme.accent, 0.6),
                    )),
                    hit_id: None,
                    content: UiContent::Container(vec![core_header, core_plot]),
                }
            })
            .collect();

        card_children.push(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                flex_wrap: FlexWrap::Wrap,
                size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
                gap: Size {
                    width: LengthPercentage::length(8.0 * s),
                    height: LengthPercentage::length(8.0 * s),
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(core_cards),
        });
    }

    resource_card(theme, s, border_w, 8.0 * s, card_children)
}

fn build_memory_resource_card(
    snapshot: &MonitorSnapshot,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_graph_id: &mut u64,
    graph_kinds: &mut HashMap<HitId, ResourceGraphKind>,
) -> UiNode {
    let header = space_between_wrap_row(
        s,
        vec![
            text_node("Memory & Swap", 14.0 * s, true, theme.text),
            mono_text_node(
                format!(
                    "{:.1} / {:.1} GiB ({:.0}%)",
                    snapshot.base.ram_used_gb, snapshot.base.ram_total_gb, snapshot.base.ram_pct
                ),
                theme,
                13.0 * s,
                true,
                theme.highlight,
            ),
        ],
    );

    let mut legend_items = vec![
        legend_pill(theme, s, theme.highlight, "Used".to_string()),
        legend_pill(
            theme,
            s,
            theme.secondary_text,
            format!("Cache {:.1} GiB", snapshot.base.ram_cache_gb),
        ),
        legend_pill(theme, s, SERIES_AMBER, format!("Swap {:.0}%", snapshot.base.swap_pct)),
    ];
    if snapshot.base.zram_total_gb > 0.0 {
        legend_items.push(text_node(
            format!(
                "zram {:.1}/{:.1} GiB",
                snapshot.base.zram_used_gb, snapshot.base.zram_total_gb
            ),
            11.5 * s,
            false,
            theme.muted,
        ));
    }
    let legend_row = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::CENTER,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::length(4.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(legend_items),
    };

    let chart_hit = alloc_graph_hit(next_graph_id, graph_kinds, ResourceGraphKind::MemoryMulti);
    let chart = resource_plot_slot(theme, s, border_w, 110.0 * s, chart_hit);

    resource_card(theme, s, border_w, 8.0 * s, vec![header, legend_row, chart])
}

fn build_gpu_resource_card(
    snapshot: &MonitorSnapshot,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_graph_id: &mut u64,
    graph_kinds: &mut HashMap<HitId, ResourceGraphKind>,
) -> UiNode {
    let Some(gpu) = &snapshot.base.gpu else {
        return resource_card(
            theme,
            s,
            border_w,
            6.0 * s,
            vec![
                text_node("GPU", 14.0 * s, true, theme.text),
                text_node("No GPU telemetry detected", 12.0 * s, false, theme.muted),
            ],
        );
    };

    let title_group = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(8.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            text_node("GPU", 14.0 * s, true, theme.text),
            bounded_text_node(gpu.name.clone(), 12.0 * s, false, theme.secondary_text, 420.0 * s),
        ]),
    };

    let busy_text = gpu
        .busy_pct
        .map_or_else(|| "—".to_string(), |v| format!("{v:.0}%"));
    let mut stats_items = vec![mono_text_node(busy_text, theme, 14.0 * s, true, theme.success)];
    if let Some(temp) = gpu.temp_c {
        stats_items.push(mono_text_node(
            format!("{temp:.0}°C"),
            theme,
            12.0 * s,
            false,
            theme.secondary_text,
        ));
    }
    let stats_group = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(10.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(stats_items),
    };

    let header = space_between_wrap_row(s, vec![title_group, stats_group]);
    let mut children = vec![header];

    if let (Some(used), Some(total)) = (gpu.vram_used_mb, gpu.vram_total_mb) {
        if total > 0 {
            let ratio = (used as f32 / total as f32).clamp(0.0, 1.0);
            children.push(space_between_wrap_row(
                s,
                vec![
                    text_node("VRAM", 11.5 * s, false, theme.secondary_text),
                    mono_text_node(
                        format!("{used} / {total} MiB"),
                        theme,
                        11.5 * s,
                        false,
                        theme.text,
                    ),
                ],
            ));
            let fill_bar = UiNode {
                style: Style {
                    size: Size {
                        width: Dimension::percent(ratio),
                        height: Dimension::percent(1.0),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    theme.success,
                    3.0 * s,
                    0.0,
                    zero_rgba(),
                )),
                hit_id: None,
                content: UiContent::Container(Vec::new()),
            };
            children.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    flex_shrink: 0.0,
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(6.0 * s),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(rounded_style(
                    fade_rgba(theme.background, 0.7),
                    3.0 * s,
                    0.0,
                    zero_rgba(),
                )),
                hit_id: None,
                content: UiContent::Container(vec![fill_bar]),
            });
        }
    }

    let chart_hit = alloc_graph_hit(next_graph_id, graph_kinds, ResourceGraphKind::GpuUtil);
    children.push(resource_plot_slot(theme, s, border_w, 96.0 * s, chart_hit));

    resource_card(theme, s, border_w, 8.0 * s, children)
}

fn build_disk_device_card(
    idx: usize,
    dev: &DiskDeviceMetrics,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_graph_id: &mut u64,
    graph_kinds: &mut HashMap<HitId, ResourceGraphKind>,
) -> UiNode {
    let legend = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            legend_pill(
                theme,
                s,
                theme.highlight,
                format!("Read {}", format_rate_bps(dev.read_bps)),
            ),
            legend_pill(
                theme,
                s,
                SERIES_AMBER,
                format!("Write {}", format_rate_bps(dev.write_bps)),
            ),
        ]),
    };
    let header = space_between_wrap_row(
        s,
        vec![mono_text_node(dev.name.clone(), theme, 12.5 * s, true, theme.text), legend],
    );
    let chart_hit = alloc_graph_hit(next_graph_id, graph_kinds, ResourceGraphKind::DiskDevice(idx));
    let chart = resource_plot_slot(theme, s, border_w, 80.0 * s, chart_hit);
    resource_card(theme, s, border_w, 8.0 * s, vec![header, chart])
}

fn build_net_iface_card(
    orig_idx: usize,
    iface: &NetIfaceMetrics,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    next_graph_id: &mut u64,
    graph_kinds: &mut HashMap<HitId, ResourceGraphKind>,
) -> UiNode {
    let legend = UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::CENTER,
            gap: Size {
                width: LengthPercentage::length(12.0 * s),
                height: LengthPercentage::ZERO,
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: None,
        content: UiContent::Container(vec![
            legend_pill(theme, s, theme.success, format!("RX {}", format_rate_bps(iface.rx_bps))),
            legend_pill(theme, s, theme.highlight, format!("TX {}", format_rate_bps(iface.tx_bps))),
        ]),
    };
    let header = space_between_wrap_row(
        s,
        vec![mono_text_node(iface.name.clone(), theme, 12.5 * s, true, theme.text), legend],
    );
    let chart_hit =
        alloc_graph_hit(next_graph_id, graph_kinds, ResourceGraphKind::NetIface(orig_idx));
    let chart = resource_plot_slot(theme, s, border_w, 80.0 * s, chart_hit);
    resource_card(theme, s, border_w, 8.0 * s, vec![header, chart])
}

fn build_resources_body(
    snapshot: &MonitorSnapshot,
    theme: &ThemeConfig,
    s: f32,
    border_w: f32,
    graph_kinds: &mut HashMap<HitId, ResourceGraphKind>,
) -> UiNode {
    let mut next_graph_id = FIRST_RESOURCE_GRAPH_HIT_ID;
    let mut children = vec![
        build_cpu_resource_card(snapshot, theme, s, border_w, &mut next_graph_id, graph_kinds),
        build_memory_resource_card(snapshot, theme, s, border_w, &mut next_graph_id, graph_kinds),
        build_gpu_resource_card(snapshot, theme, s, border_w, &mut next_graph_id, graph_kinds),
        text_node("Disk I/O", 13.0 * s, true, theme.text),
    ];

    if snapshot.disk_devices.is_empty() {
        children.push(empty_resource_card(theme, s, border_w, "No disk I/O devices detected"));
    } else {
        for (i, dev) in snapshot.disk_devices.iter().enumerate() {
            children.push(build_disk_device_card(
                i,
                dev,
                theme,
                s,
                border_w,
                &mut next_graph_id,
                graph_kinds,
            ));
        }
    }

    children.push(text_node("Network", 13.0 * s, true, theme.text));
    let has_non_loopback = snapshot.net_ifaces.iter().any(|n| !n.is_loopback);
    let net_indices: Vec<usize> = snapshot
        .net_ifaces
        .iter()
        .enumerate()
        .filter(|(_, n)| !has_non_loopback || !n.is_loopback)
        .map(|(idx, _)| idx)
        .collect();
    if net_indices.is_empty() {
        children.push(empty_resource_card(theme, s, border_w, "No network interfaces detected"));
    } else {
        for orig_idx in net_indices {
            children.push(build_net_iface_card(
                orig_idx,
                &snapshot.net_ifaces[orig_idx],
                theme,
                s,
                border_w,
                &mut next_graph_id,
                graph_kinds,
            ));
        }
    }

    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            box_sizing: BoxSizing::BorderBox,
            size: Size { width: Dimension::percent(1.0), height: Dimension::auto() },
            padding: uniform_padding(12.0 * s),
            gap: Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::length(12.0 * s),
            },
            ..Default::default()
        },
        background: UiBackground::None,
        hit_id: Some(HIT_RESOURCES_CONTENT),
        content: UiContent::Container(children),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::config::ThemePreset};

    const NO_MODS: KeyModifiers =
        KeyModifiers { ctrl: false, alt: false, shift: false, logo: false };
    const CTRL: KeyModifiers = KeyModifiers { ctrl: true, alt: false, shift: false, logo: false };

    fn sample_proc(
        pid: u32,
        ppid: u32,
        user: &str,
        name: &str,
        cpu_pct: f32,
        rss_bytes: u64,
    ) -> MonitorProcessEntry {
        MonitorProcessEntry {
            pid,
            ppid,
            uid: 1000,
            user: user.to_string(),
            state: 'S',
            starttime: 100 + u64::from(pid),
            name: name.to_string(),
            cpu_pct,
            mem_pct: 1.0,
            rss_bytes,
            disk_read_bps: None,
            disk_write_bps: None,
            depth: 0,
        }
    }

    fn large_snapshot(count: u32) -> MonitorSnapshot {
        let mut snap = MonitorSnapshot::default();
        snap.processes = (0..count)
            .map(|i| {
                sample_proc(
                    1000 + i,
                    1,
                    "alice",
                    &format!("worker-{i:03}"),
                    (count - i) as f32 * 0.1,
                    u64::from(i + 1) * 1024 * 1024,
                )
            })
            .collect();
        snap
    }

    fn hit_center_in_chrome(
        view: &MonitorAppView,
        target: &MonitorAppAction,
    ) -> Option<(f32, f32)> {
        let id = view
            .chrome_hits
            .iter()
            .find_map(|(id, act)| (act == target).then_some(*id))?;
        let hr = view.chrome_layout.hit_rects.iter().find(|hr| hr.id == id)?;
        Some((hr.rect.x + hr.rect.width * 0.5, hr.rect.y + hr.rect.height * 0.5))
    }

    #[test]
    fn monitor_app_virtualizes_large_process_list_to_viewport_slice() {
        let mut view = MonitorAppView::new();
        let mut text = TextEngine::new();
        let theme = ThemeConfig::from_preset(ThemePreset::ClearNavy);
        let snap = large_snapshot(500);

        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);

        assert_eq!(view.visible_pids().len(), 500);
        assert!(view.virtualized_row_count > 0);
        assert!(
            view.virtualized_row_count < 45,
            "expected < 45 virtualized rows, got {}",
            view.virtualized_row_count
        );
        assert_eq!(view.table_hits.len(), view.virtualized_row_count);
        assert_eq!(view.table_layout.hit_rects.len(), view.virtualized_row_count);
        assert!(view.max_scroll_y > 0.0);

        // Topmost hit inside table_rect should select the first sorted process (pid 1000).
        let first_hr = &view.table_layout.hit_rects[0];
        let hit = view.hit_test(first_hr.rect.x + 10.0, first_hr.rect.y + 10.0);
        assert_eq!(hit, Some(MonitorAppAction::SelectProcess(1000)));

        // Scroll partway down and verify virtualized slice shifts and stays < 45 rows.
        view.scroll_by(3000.0);
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        assert!(view.virtualized_row_count < 45);
        assert_eq!(view.table_hits.len(), view.virtualized_row_count);

        let scrolled_first_action = view.table_hits.get(&view.table_layout.hit_rects[0].id);
        assert_ne!(scrolled_first_action, Some(&MonitorAppAction::SelectProcess(1000)));

        // Points above table_rect.y must hit chrome/column headers, never a scrolled-off row.
        let header_y = view.table_rect.y - 6.0;
        let above_hit = view.hit_test(view.table_rect.x + 16.0, header_y);
        assert!(!matches!(above_hit, Some(MonitorAppAction::SelectProcess(_))));
    }

    #[test]
    fn monitor_app_filters_sorts_and_toggles_tree_view() {
        let mut view = MonitorAppView::new();
        let mut text = TextEngine::new();
        let theme = ThemeConfig::from_preset(ThemePreset::TokyoNight);

        let mut snap = MonitorSnapshot::default();
        snap.processes = vec![
            sample_proc(10, 1, "root", "systemd", 1.0, 20_000),
            sample_proc(20, 10, "alice", "waybar", 12.0, 40_000),
            sample_proc(30, 20, "alice", "child-widget", 5.0, 10_000),
            sample_proc(40, 1, "bob", "cargo", 35.0, 80_000),
        ];

        // Default sort: CPU descending -> 40, 20, 30, 10.
        view.sync_visible_pids(&snap);
        assert_eq!(view.visible_pids(), &[40, 20, 30, 10]);

        // Sort by Name ascending -> cargo, child-widget, systemd, waybar.
        view.apply_action(&MonitorAppAction::SortBy(ProcessColumn::Name));
        view.sync_visible_pids(&snap);
        assert_eq!(view.visible_pids(), &[40, 30, 10, 20]);

        // Clicking Name again flips to descending.
        view.apply_action(&MonitorAppAction::SortBy(ProcessColumn::Name));
        view.sync_visible_pids(&snap);
        assert_eq!(view.visible_pids(), &[20, 10, 30, 40]);

        // Toggle tree view -> parent->children DFS order: 10 -> 20 -> 30, then 40.
        view.apply_action(&MonitorAppAction::ToggleTreeView);
        assert!(view.tree_view());
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        assert_eq!(view.visible_pids(), &[10, 20, 30, 40]);

        // Verify tree indentation increased child text X relative to root text X.
        let row_texts: Vec<f32> = view
            .table_layout
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { x, .. } if *x < view.table_rect.x + 120.0 => Some(*x),
                _ => None,
            })
            .collect();
        // First 3 rows have depths 0, 1, 2 -> strictly increasing X offsets.
        assert!(row_texts.len() >= 3);
        assert!(row_texts[1] > row_texts[0]);
        assert!(row_texts[2] > row_texts[1]);

        // Search filter works case-insensitively on user/name/pid even when tree_view is on.
        assert_eq!(
            view.handle_key(keysyms::KEY_f, "f", CTRL),
            MonitorKeyOutcome::Action(MonitorAppAction::FocusSearch)
        );
        assert_eq!(view.handle_key(keysyms::KEY_A, "A", NO_MODS), MonitorKeyOutcome::Redraw);
        assert_eq!(view.handle_key(keysyms::KEY_l, "l", NO_MODS), MonitorKeyOutcome::Redraw);
        assert_eq!(view.handle_key(keysyms::KEY_i, "i", NO_MODS), MonitorKeyOutcome::Redraw);
        view.sync_visible_pids(&snap);
        assert_eq!(view.visible_pids(), &[20, 30]);

        // PID filter matches "40".
        view.search.set_text("40");
        view.sync_visible_pids(&snap);
        assert_eq!(view.visible_pids(), &[40]);
    }

    #[test]
    fn monitor_app_modal_intercepts_escape_and_enter_before_search_or_window() {
        let mut view = MonitorAppView::new();
        let mut text = TextEngine::new();
        let theme = ThemeConfig::from_preset(ThemePreset::ClearNavy);
        let snap = large_snapshot(20);

        // Focus search first, then open confirm modal.
        assert_eq!(
            view.handle_key(keysyms::KEY_f, "f", CTRL),
            MonitorKeyOutcome::Action(MonitorAppAction::FocusSearch)
        );
        assert!(view.search_focused());

        view.open_confirm_modal(
            ProcessTarget { pid: 1005, starttime: 55, name: "worker-005".to_string() },
            ProcessSignal::Terminate,
            2,
        );
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);

        // Printable typing must NOT leak into search while modal is open.
        assert_eq!(view.handle_key(keysyms::KEY_a, "a", NO_MODS), MonitorKeyOutcome::Redraw);
        assert_eq!(view.search_text(), "");

        // Hit-testing behind the modal backdrop returns CancelModal instead of SelectProcess.
        let table_x = view.table_rect.x + 20.0;
        let table_y = view.table_rect.y + 15.0;
        assert_eq!(view.hit_test(table_x, table_y), Some(MonitorAppAction::CancelModal));

        // Return emits ConfirmModal and keeps modal for take_modal().
        assert_eq!(
            view.handle_key(keysyms::KEY_Return, "\r", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::ConfirmModal)
        );
        assert!(view.modal().is_some());

        // Escape emits CancelModal and clears modal (without closing window or clearing search).
        assert_eq!(
            view.handle_key(keysyms::KEY_Escape, "\x1b", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::CancelModal)
        );
        assert!(view.modal().is_none());
        assert!(view.search_focused());
    }

    #[test]
    fn monitor_app_keyboard_shortcuts_switch_tabs_pause_and_request_terminate() {
        let mut view = MonitorAppView::new();
        let mut text = TextEngine::new();
        let theme = ThemeConfig::from_preset(ThemePreset::GraphiteIce);
        let snap = large_snapshot(5);

        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        assert_eq!(view.selected_pid(), None);

        // Down selects first PID (1000), Down again selects second (1001), Up returns to 1000.
        assert_eq!(
            view.handle_key(keysyms::KEY_Down, "", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::SelectProcess(1000))
        );
        assert_eq!(view.selected_pid(), Some(1000));
        assert_eq!(
            view.handle_key(keysyms::KEY_Down, "", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::SelectProcess(1001))
        );
        assert_eq!(
            view.handle_key(keysyms::KEY_Up, "", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::SelectProcess(1000))
        );

        // Space toggles pause and preserves last active refresh rate.
        view.apply_action(&MonitorAppAction::CycleRefreshRate); // Normal1S -> Slow2S
        assert_eq!(view.refresh_rate(), RefreshRate::Slow2S);
        assert_eq!(view.handle_key(keysyms::KEY_space, " ", NO_MODS), MonitorKeyOutcome::Redraw);
        assert_eq!(view.refresh_rate(), RefreshRate::Paused);
        assert_eq!(view.handle_key(keysyms::KEY_space, " ", NO_MODS), MonitorKeyOutcome::Redraw);
        assert_eq!(view.refresh_rate(), RefreshRate::Slow2S);

        // Delete requests Terminate for selected PID.
        assert_eq!(
            view.handle_key(keysyms::KEY_Delete, "", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::RequestSignal(ProcessSignal::Terminate))
        );

        // 1..=4 switch tabs.
        assert_eq!(
            view.handle_key(keysyms::KEY_2, "2", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::SwitchTab(MonitorTab::Resources))
        );
        assert_eq!(view.tab(), MonitorTab::Resources);
        assert_eq!(
            view.handle_key(keysyms::KEY_3, "3", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::SwitchTab(MonitorTab::FileSystems))
        );
        assert_eq!(
            view.handle_key(keysyms::KEY_4, "4", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::SwitchTab(MonitorTab::Services))
        );
        assert_eq!(
            view.handle_key(keysyms::KEY_1, "1", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::SwitchTab(MonitorTab::Processes))
        );

        // When search is focused, Space and '2' insert text instead of triggering shortcuts.
        view.apply_action(&MonitorAppAction::FocusSearch);
        assert_eq!(view.handle_key(keysyms::KEY_2, "2", NO_MODS), MonitorKeyOutcome::Redraw);
        assert_eq!(view.handle_key(keysyms::KEY_space, " ", NO_MODS), MonitorKeyOutcome::Redraw);
        assert_eq!(view.search_text(), "2 ");
        assert_eq!(view.tab(), MonitorTab::Processes);
        assert_eq!(view.refresh_rate(), RefreshRate::Slow2S);

        // Escape clears/blurs search -> next Escape closes details -> next Escape is Unhandled.
        view.set_details(Some(ProcessDetails {
            pid: 1000,
            cmdline: "/usr/bin/worker".to_string(),
            cgroup: "/user.slice".to_string(),
            open_fds: Some(12),
            rss_bytes: 4096,
            pss_bytes: Some(3072),
            shared_bytes: Some(1024),
        }));
        assert_eq!(
            view.handle_key(keysyms::KEY_Escape, "\x1b", NO_MODS),
            MonitorKeyOutcome::Redraw
        );
        assert!(!view.search_focused());
        assert_eq!(view.search_text(), "");
        assert_eq!(
            view.handle_key(keysyms::KEY_Escape, "\x1b", NO_MODS),
            MonitorKeyOutcome::Action(MonitorAppAction::CloseDetails)
        );
        assert_eq!(
            view.handle_key(keysyms::KEY_Escape, "\x1b", NO_MODS),
            MonitorKeyOutcome::Unhandled
        );

        // Hit test chrome tab pill works cleanly.
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        let (rx, ry) =
            hit_center_in_chrome(&view, &MonitorAppAction::SwitchTab(MonitorTab::Resources))
                .expect("Resources tab hit rect");
        assert_eq!(view.hit_test(rx, ry), Some(MonitorAppAction::SwitchTab(MonitorTab::Resources)));
    }

    #[test]
    fn monitor_tab_and_refresh_rate_helpers_cover_all_variants() {
        assert_eq!(MonitorTab::from_cli_name("processes"), Some(MonitorTab::Processes));
        assert_eq!(MonitorTab::from_cli_name("Resources"), Some(MonitorTab::Resources));
        assert_eq!(MonitorTab::from_cli_name("filesystems"), Some(MonitorTab::FileSystems));
        assert_eq!(MonitorTab::from_cli_name("file-systems"), Some(MonitorTab::FileSystems));
        assert_eq!(MonitorTab::from_cli_name("services"), Some(MonitorTab::Services));
        assert_eq!(MonitorTab::from_cli_name("unknown"), None);

        assert_eq!(RefreshRate::Fast500Ms.interval_ms(), Some(500));
        assert_eq!(RefreshRate::Normal1S.interval_ms(), Some(1000));
        assert_eq!(RefreshRate::Slow2S.interval_ms(), Some(2000));
        assert_eq!(RefreshRate::Slow5S.interval_ms(), Some(5000));
        assert_eq!(RefreshRate::Paused.interval_ms(), None);

        assert_eq!(RefreshRate::Fast500Ms.next(), RefreshRate::Normal1S);
        assert_eq!(RefreshRate::Normal1S.next(), RefreshRate::Slow2S);
        assert_eq!(RefreshRate::Slow2S.next(), RefreshRate::Slow5S);
        assert_eq!(RefreshRate::Slow5S.next(), RefreshRate::Fast500Ms);
        assert_eq!(RefreshRate::Paused.next(), RefreshRate::Normal1S);
    }

    fn rich_resources_snapshot(cores: usize, disks: usize, non_lo_nets: usize) -> MonitorSnapshot {
        use crate::telemetry::GpuMetrics;

        let mut snap = MonitorSnapshot::default();
        snap.base.cpu_model = "AMD Ryzen 9 7950X".to_string();
        snap.base.cpu_pct = 37.5;
        snap.base.cpu_freq_ghz = Some(4.65);
        snap.base.temp_c = Some(61.0);
        snap.base.load_avg = [1.42, 1.15, 0.98];
        snap.base.uptime_secs = 7384;
        snap.base.cpu_history = vec![10.0, 25.0, 37.5];
        snap.base.per_core_pct = (0..cores).map(|i| 10.0 + (i as f32 * 5.0) % 80.0).collect();
        snap.per_core_history = (0..cores).map(|i| vec![5.0, 10.0 + i as f32]).collect();

        snap.base.ram_used_gb = 12.4;
        snap.base.ram_total_gb = 32.0;
        snap.base.ram_pct = 38.75;
        snap.base.ram_cache_gb = 6.2;
        snap.base.swap_pct = 4.0;
        snap.base.zram_used_gb = 0.5;
        snap.base.zram_total_gb = 4.0;
        snap.base.ram_history = vec![35.0, 38.75];
        snap.ram_cache_history = vec![18.0, 19.4];
        snap.swap_history = vec![3.5, 4.0];

        snap.base.gpu = Some(GpuMetrics {
            name: "Radeon RX 7900".to_string(),
            busy_pct: Some(48.0),
            temp_c: Some(54.0),
            vram_used_mb: Some(2048),
            vram_total_mb: Some(8192),
        });
        snap.base.gpu_history = vec![20.0, 48.0];

        snap.disk_devices = (0..disks)
            .map(|i| DiskDeviceMetrics {
                name: format!("nvme{i}n1"),
                read_bps: 12_000_000,
                write_bps: 4_500_000,
                read_history: vec![1.0, 11.4],
                write_history: vec![0.5, 4.3],
            })
            .collect();

        snap.net_ifaces.push(NetIfaceMetrics {
            name: "lo".to_string(),
            is_loopback: true,
            rx_bps: 512,
            tx_bps: 512,
            rx_history: vec![128.0, 512.0],
            tx_history: vec![128.0, 512.0],
        });
        for i in 0..non_lo_nets {
            snap.net_ifaces.push(NetIfaceMetrics {
                name: format!("eth{i}"),
                is_loopback: false,
                rx_bps: 1_250_000,
                tx_bps: 320_000,
                rx_history: vec![100_000.0, 1_250_000.0],
                tx_history: vec![50_000.0, 320_000.0],
            });
        }

        snap
    }

    #[test]
    fn resources_tab_lays_out_all_sections_and_collects_graph_rects() {
        let mut view = MonitorAppView::new();
        let mut text = TextEngine::new();
        let theme = ThemeConfig::from_preset(ThemePreset::ClearNavy);
        let snap = rich_resources_snapshot(4, 1, 1);

        view.set_tab(MonitorTab::Resources);
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);

        assert!(view.resources_rect.width > 100.0);
        assert!(view.resources_rect.height > 100.0);
        assert!(view.resources_content_height > 0.0);
        assert!(
            view.resources_layout.hit_rects.is_empty(),
            "graph and content sentinel hit rects must be stripped"
        );

        let kinds: Vec<ResourceGraphKind> = view.resource_graphs.iter().map(|(_, k)| *k).collect();
        assert!(kinds.contains(&ResourceGraphKind::CpuOverall));
        for i in 0..4 {
            assert!(kinds.contains(&ResourceGraphKind::CpuCore(i)));
        }
        assert!(kinds.contains(&ResourceGraphKind::MemoryMulti));
        assert!(kinds.contains(&ResourceGraphKind::GpuUtil));
        assert!(kinds.contains(&ResourceGraphKind::DiskDevice(0)));
        // Loopback at index 0 is filtered out when eth0 (index 1) is present.
        assert!(!kinds.contains(&ResourceGraphKind::NetIface(0)));
        assert!(kinds.contains(&ResourceGraphKind::NetIface(1)));

        for (rect, _) in &view.resource_graphs {
            assert!(rect.width > 0.0 && rect.height > 0.0);
        }

        // Loopback-only snapshot falls back to displaying loopback interface.
        let mut lo_only = rich_resources_snapshot(0, 0, 0);
        lo_only.net_ifaces = vec![NetIfaceMetrics {
            name: "lo".to_string(),
            is_loopback: true,
            rx_bps: 1024,
            tx_bps: 1024,
            rx_history: vec![512.0, 1024.0],
            tx_history: vec![512.0, 1024.0],
        }];
        view.layout(&mut text, &lo_only, &theme, 980, 680, 1.0);
        assert!(view
            .resource_graphs
            .iter()
            .any(|(_, k)| *k == ResourceGraphKind::NetIface(0)));
    }

    #[test]
    fn resources_tab_scroll_bounds_and_offscreen_culling() {
        let mut view = MonitorAppView::new();
        let mut text = TextEngine::new();
        let theme = ThemeConfig::from_preset(ThemePreset::TokyoNight);
        let snap = rich_resources_snapshot(16, 4, 3);

        view.set_tab(MonitorTab::Resources);
        view.layout(&mut text, &snap, &theme, 980, 500, 1.0);

        assert!(view.max_scroll_y > 0.0);
        assert!(view.resources_content_height > view.resources_rect.height);

        // Negative scroll clamps to 0.0.
        view.scroll_by(-200.0);
        assert_eq!(view.scroll_y, 0.0);

        // At scroll_y = 0, CpuOverall is visible while the last NetIface is off-screen below.
        let cpu_rect_top = view
            .resource_graphs
            .iter()
            .find_map(|(r, k)| (*k == ResourceGraphKind::CpuOverall).then_some(*r))
            .expect("CpuOverall rect");
        let last_net_top = view
            .resource_graphs
            .iter()
            .find_map(|(r, k)| (*k == ResourceGraphKind::NetIface(3)).then_some(*r))
            .expect("NetIface(3) rect");
        assert!(rect_intersects(cpu_rect_top, view.resources_rect));
        assert!(!rect_intersects(last_net_top, view.resources_rect));

        // Overscrolling clamps to max_scroll_y and shifts visibility to the bottom section.
        view.scroll_by(1_000_000.0);
        assert_eq!(view.scroll_y, view.max_scroll_y);
        view.layout(&mut text, &snap, &theme, 980, 500, 1.0);

        let cpu_rect_bottom = view
            .resource_graphs
            .iter()
            .find_map(|(r, k)| (*k == ResourceGraphKind::CpuOverall).then_some(*r))
            .expect("CpuOverall rect after scroll");
        let last_net_bottom = view
            .resource_graphs
            .iter()
            .find_map(|(r, k)| (*k == ResourceGraphKind::NetIface(3)).then_some(*r))
            .expect("NetIface(3) rect after scroll");
        assert!(!rect_intersects(cpu_rect_bottom, view.resources_rect));
        assert!(rect_intersects(last_net_bottom, view.resources_rect));

        // Switching tabs resets scroll_y.
        view.apply_action(&MonitorAppAction::SwitchTab(MonitorTab::Processes));
        assert_eq!(view.scroll_y, 0.0);
    }

    #[test]
    fn resources_tab_handles_missing_gpu_disk_and_net_gracefully() {
        let mut view = MonitorAppView::new();
        let mut text = TextEngine::new();
        let theme = ThemeConfig::from_preset(ThemePreset::GraphiteIce);
        let snap = MonitorSnapshot::default();

        view.set_tab(MonitorTab::Resources);
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);

        assert!(view.resources_layout.hit_rects.is_empty());
        let kinds: Vec<ResourceGraphKind> = view.resource_graphs.iter().map(|(_, k)| *k).collect();
        assert_eq!(kinds, vec![ResourceGraphKind::CpuOverall, ResourceGraphKind::MemoryMulti]);
    }

    #[test]
    fn series_auto_max_enforces_floor_and_headroom() {
        assert!((series_auto_max(&[], &[], 1024.0) - 1024.0 * 1.1).abs() < 1e-3);
        assert!((series_auto_max(&[0.0, 0.0], &[0.0], 1.0) - 1.1).abs() < 1e-4);
        assert!(
            (series_auto_max(&[f32::NAN, 10.0], &[f32::INFINITY, 100.0], 1.0) - 110.0).abs() < 1e-3
        );
        assert!((series_auto_max(&[5.0], &[2.0], 50.0) - 55.0).abs() < 1e-3);
    }

    #[test]
    fn search_box_renders_recessed_fill_caret_bar_and_cursor_queries() {
        let theme = ThemeConfig::from_preset(ThemePreset::ClearNavy);
        let mut text = TextEngine::new();
        let snap = large_snapshot(5);
        let mut view = MonitorAppView::new();

        // Recessed fill formula: 0.72 RGB, alpha 245.
        let expected_fill = recessed_input_fill(theme.background);
        assert_eq!(expected_fill.a, 245);

        // Unfocused & empty: recessed fill, no caret bar.
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        assert!(view.chrome_layout.draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::RoundedRect { style, .. }
                if style.fill == expected_fill && (style.radius - 8.0).abs() < 1e-3
        )));
        assert!(!view.chrome_layout.draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::RoundedRect { style, .. }
                if (style.radius - 0.75).abs() < 1e-3
                    && style.border_width == 0.0
                    && style.fill == theme.highlight
        )));

        // Focused & empty: caret bar rendered, highlight border 1.5 px, placeholder without '|'.
        view.apply_action(&MonitorAppAction::FocusSearch);
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        assert!(view.chrome_layout.draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::RoundedRect { rect, style }
                if rect.width > 0.0
                    && rect.width <= 3.0
                    && rect.height >= 12.0
                    && style.fill == theme.highlight
                    && style.border_width == 0.0
                    && (style.radius - 0.75).abs() < 1e-3
        )));
        assert!(view.chrome_layout.draw_ops.iter().any(|op| matches!(
            op,
            DrawOp::RoundedRect { style, .. }
                if style.fill == expected_fill
                    && style.border_color == theme.highlight
                    && (style.border_width - 1.5).abs() < 1e-3
        )));

        // Focused & non-empty with cursor in middle: split_at_cursor() places caret between "ab" and "c".
        assert_eq!(view.handle_key(keysyms::KEY_a, "a", NO_MODS), MonitorKeyOutcome::Redraw);
        assert_eq!(view.handle_key(keysyms::KEY_b, "b", NO_MODS), MonitorKeyOutcome::Redraw);
        assert_eq!(view.handle_key(keysyms::KEY_c, "c", NO_MODS), MonitorKeyOutcome::Redraw);
        assert_eq!(view.handle_key(keysyms::KEY_Left, "", NO_MODS), MonitorKeyOutcome::Redraw);

        let mut search_hits = HashMap::new();
        let mut next_hit = 1;
        let search_node = build_search_box(
            &view.search,
            view.search_focused,
            None,
            "Search name, user, PID... (Ctrl+F)",
            &theme,
            1.0,
            1.0,
            &mut next_hit,
            &mut search_hits,
        );
        let UiContent::Container(children) = &search_node.content else {
            panic!("expected search box container");
        };
        assert_eq!(children.len(), 3);
        assert!(matches!(
            &children[0].content,
            UiContent::Text(spec) if spec.text == "ab"
        ));
        assert!(matches!(
            children[1].background,
            UiBackground::RoundedRect(style) if style.fill == theme.highlight
        ));
        assert!(matches!(
            &children[2].content,
            UiContent::Text(spec) if spec.text == "c"
        ));

        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        let search_rect = view
            .chrome_layout
            .draw_ops
            .iter()
            .find_map(|op| match op {
                DrawOp::RoundedRect { rect, style } if style.fill == expected_fill => Some(*rect),
                _ => None,
            })
            .expect("search box rect");
        let caret_x = view
            .chrome_layout
            .draw_ops
            .iter()
            .find_map(|op| match op {
                DrawOp::RoundedRect { rect, style }
                    if rect.width > 0.0
                        && rect.width <= 3.0
                        && rect.height >= 12.0
                        && style.fill == theme.highlight
                        && style.border_width == 0.0
                        && (style.radius - 0.75).abs() < 1e-3 =>
                {
                    Some(rect.x)
                }
                _ => None,
            })
            .expect("caret bar rect");
        let text_xs: Vec<f32> = view
            .chrome_layout
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { x, y, .. }
                    if *x >= search_rect.x
                        && *x <= search_rect.x + search_rect.width
                        && *y >= search_rect.y
                        && *y <= search_rect.y + search_rect.height =>
                {
                    Some(*x)
                }
                _ => None,
            })
            .collect();
        assert_eq!(text_xs.len(), 2);
        assert!(text_xs[0] < caret_x && caret_x < text_xs[1]);

        // Cursor hit queries: search box vs interactive controls vs empty space.
        let (sx, sy) =
            hit_center_in_chrome(&view, &MonitorAppAction::FocusSearch).expect("search box hit");
        assert!(view.is_over_search_box(sx, sy));
        assert!(!view.is_over_interactive(sx, sy));

        let (tx, ty) =
            hit_center_in_chrome(&view, &MonitorAppAction::SwitchTab(MonitorTab::Services))
                .expect("services tab hit");
        assert!(!view.is_over_search_box(tx, ty));
        assert!(view.is_over_interactive(tx, ty));

        // Modal open: search box is blocked, backdrop & card are non-interactive, Cancel button is interactive.
        view.open_confirm_modal(
            ProcessTarget { pid: 1000, starttime: 1, name: "worker-000".to_string() },
            ProcessSignal::Terminate,
            0,
        );
        view.layout(&mut text, &snap, &theme, 980, 680, 1.0);
        assert!(!view.is_over_search_box(sx, sy));
        assert!(!view.is_over_interactive(sx, sy));
        assert!(!view.is_over_interactive(5.0, 5.0));

        let card_hr = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == HIT_MODAL_CARD)
            .expect("modal card hit rect");
        assert!(!view.is_over_interactive(card_hr.rect.x + 8.0, card_hr.rect.y + 8.0));

        let cancel_id = view
            .modal_hits
            .iter()
            .find_map(|(id, act)| {
                (*id != HIT_MODAL_BACKDROP && *act == MonitorAppAction::CancelModal).then_some(*id)
            })
            .expect("modal cancel button hit id");
        let cancel_hr = view
            .modal_layout
            .hit_rects
            .iter()
            .find(|hr| hr.id == cancel_id)
            .expect("modal cancel button rect");
        assert!(view.is_over_interactive(
            cancel_hr.rect.x + cancel_hr.rect.width * 0.5,
            cancel_hr.rect.y + cancel_hr.rect.height * 0.5,
        ));
    }
}
