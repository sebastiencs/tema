use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use taffy::{
    prelude::TaffyZero, AlignItems, BoxSizing, Dimension, Display, FlexDirection, JustifyContent,
    LengthPercentage, LengthPercentageAuto, Size, Style,
};

use crate::{
    audio::AudioState,
    battery::BatteryStatus,
    config::{AnimationStyle, BarConfig, BarModule, BarPosition, Rgba, ShellConfig},
    dbus::DbusSnapshot,
    ipc::TemaState,
    mpris::{format_media_label, player_icon_glyph, PlaybackStatus},
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    resource_health::{ResourceHealthSnapshot, ResourceSeverity},
    systemd_health::SystemdSeverity,
    telemetry::{format_rate_bps_fixed, TelemetrySnapshot},
    tray::TrayItem,
    ui::{
        anim::{lerp_rgba, MotionFloat},
        layout::{
            compute_layout_with_scratch, fade_rgba, sandbox_badge_label, sandbox_badge_node,
            x11_badge_node, HitId, LayoutOutput, LayoutScratch, TextSpec, UiBackground, UiContent,
            UiNode,
        },
    },
    weather::{format_temp, wmo_icon_and_label, WeatherSnapshot},
};

const HOVER_DURATION: Duration = Duration::from_millis(120);
const MAX_TITLE_CHARS: usize = 42;
const MAX_MEDIA_CHARS: usize = 36;
const MAX_WORKSPACE_BADGES: u32 = 32;
const TRAY_ICON_SENTINEL_BASE: u64 = u64::MAX - 1_000_000;
const MEDIA_ART_SENTINEL: HitId = HitId(u64::MAX - 2_000_000);
const WARN_AMBER: Rgba = Rgba::rgb(0xF0, 0xB4, 0x4C);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CpuQuantState {
    Under5,
    Step5(u32), // 5, 10, 15, 20
    Exact(u32), // > 20
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NetQuantState {
    Under10K,
    Under50K,
    Under500K,
    Under1M,
    Exact(u64), // >= 1_000_000 B/s
}

/// Pre-layout cache key representing the visible text and alert severities of [`BarModule::Stats`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BarStatsDisplayKey {
    pub cpu_text: Option<String>,
    pub ram_text: Option<String>,
    pub temp_text: Option<String>,
    pub net_text: Option<String>,
    pub cpu_severity: ResourceSeverity,
    pub ram_severity: ResourceSeverity,
    pub thermal_severity: ResourceSeverity,
}

#[derive(Clone, Debug, Default)]
struct BarStatsQuantizer {
    cpu: Option<CpuQuantState>,
    temp_c: Option<i32>,
    net_rx: Option<NetQuantState>,
    net_tx: Option<NetQuantState>,
}

fn net_nominal_bucket(bps: u64) -> NetQuantState {
    if bps < 10_000 {
        NetQuantState::Under10K
    } else if bps < 50_000 {
        NetQuantState::Under50K
    } else if bps < 500_000 {
        NetQuantState::Under500K
    } else if bps < 1_000_000 {
        NetQuantState::Under1M
    } else {
        NetQuantState::Exact(bps)
    }
}

fn net_downward_bucket(bps: u64) -> NetQuantState {
    if bps < 8_000 {
        NetQuantState::Under10K
    } else if bps < 40_000 {
        NetQuantState::Under50K
    } else if bps < 400_000 {
        NetQuantState::Under500K
    } else {
        NetQuantState::Under1M
    }
}

impl BarStatsQuantizer {
    fn update_cpu(&mut self, pct: f32, severity: ResourceSeverity) -> String {
        let pct = if pct.is_finite() { pct.clamp(0.0, 100.0) } else { 0.0 };
        if severity != ResourceSeverity::Normal {
            let exact = pct.round() as u32;
            self.cpu = Some(CpuQuantState::Exact(exact));
            return format!("\u{f4bc}  {:>2}%", exact);
        }

        let snap_step5 = |v: f32| -> u32 { ((v / 5.0).round() as u32 * 5).clamp(5, 20) };

        let next = match self.cpu {
            None => {
                if pct < 5.0 {
                    CpuQuantState::Under5
                } else if pct <= 20.0 {
                    CpuQuantState::Step5(snap_step5(pct))
                } else {
                    CpuQuantState::Exact(pct.round() as u32)
                }
            }
            Some(CpuQuantState::Under5) => {
                if pct < 6.0 {
                    CpuQuantState::Under5
                } else if pct <= 20.0 {
                    CpuQuantState::Step5(snap_step5(pct))
                } else {
                    CpuQuantState::Exact(pct.round() as u32)
                }
            }
            Some(CpuQuantState::Step5(cur)) => {
                if pct < 4.0 {
                    CpuQuantState::Under5
                } else if pct >= 22.0 {
                    CpuQuantState::Exact(pct.round() as u32)
                } else if (pct - cur as f32).abs() >= 3.5 {
                    CpuQuantState::Step5(snap_step5(pct))
                } else {
                    CpuQuantState::Step5(cur)
                }
            }
            Some(CpuQuantState::Exact(shown)) => {
                if pct < 4.0 {
                    CpuQuantState::Under5
                } else if pct <= 18.5 {
                    CpuQuantState::Step5(snap_step5(pct))
                } else if (pct - shown as f32).abs() >= 2.0 {
                    CpuQuantState::Exact(pct.round() as u32)
                } else {
                    CpuQuantState::Exact(shown)
                }
            }
        };
        self.cpu = Some(next);
        match next {
            CpuQuantState::Under5 => "\u{f4bc}  <5%".to_string(),
            CpuQuantState::Step5(step) | CpuQuantState::Exact(step) => {
                format!("\u{f4bc}  {:>2}%", step)
            }
        }
    }

    fn update_temp(&mut self, temp_c: Option<f32>, severity: ResourceSeverity) -> Option<String> {
        let Some(t) = temp_c.filter(|t| t.is_finite()) else {
            self.temp_c = None;
            return None;
        };
        let should_update = severity != ResourceSeverity::Normal
            || self
                .temp_c
                .is_none_or(|prev| (t - prev as f32).abs() >= 2.0);
        let shown = if should_update {
            let rounded = t.round() as i32;
            self.temp_c = Some(rounded);
            rounded
        } else {
            self.temp_c.unwrap_or_else(|| t.round() as i32)
        };
        Some(format!("\u{f2c9}  {:>2}°C", shown))
    }

    fn update_net_rate(slot: &mut Option<NetQuantState>, bps: u64) -> String {
        let next = match *slot {
            None => net_nominal_bucket(bps),
            Some(NetQuantState::Under10K) => {
                if bps < 12_000 {
                    NetQuantState::Under10K
                } else {
                    net_nominal_bucket(bps)
                }
            }
            Some(NetQuantState::Under50K) => {
                if bps < 8_000 {
                    net_downward_bucket(bps)
                } else if bps < 60_000 {
                    NetQuantState::Under50K
                } else {
                    net_nominal_bucket(bps)
                }
            }
            Some(NetQuantState::Under500K) => {
                if bps < 40_000 {
                    net_downward_bucket(bps)
                } else if bps < 600_000 {
                    NetQuantState::Under500K
                } else {
                    net_nominal_bucket(bps)
                }
            }
            Some(NetQuantState::Under1M) => {
                if bps < 400_000 {
                    net_downward_bucket(bps)
                } else if bps < 1_200_000 {
                    NetQuantState::Under1M
                } else {
                    NetQuantState::Exact(bps)
                }
            }
            Some(NetQuantState::Exact(shown)) => {
                if bps < 800_000 {
                    net_downward_bucket(bps)
                } else if (bps.abs_diff(shown) as u128) * 10 >= (shown as u128) {
                    NetQuantState::Exact(bps)
                } else {
                    NetQuantState::Exact(shown)
                }
            }
        };
        *slot = Some(next);
        match next {
            NetQuantState::Under10K => " <10K".to_string(),
            NetQuantState::Under50K => " <50K".to_string(),
            NetQuantState::Under500K => "<500K".to_string(),
            NetQuantState::Under1M => "  <1M".to_string(),
            NetQuantState::Exact(shown) => format_rate_bps_fixed(shown),
        }
    }

    fn update_net(&mut self, rx_bps: u64, tx_bps: u64) -> String {
        let rx_str = Self::update_net_rate(&mut self.net_rx, rx_bps);
        let tx_str = Self::update_net_rate(&mut self.net_tx, tx_bps);
        format!("↓{} ↑{}", rx_str, tx_str)
    }
}

fn find_stats_module(modules: &[BarModule]) -> Option<(bool, bool, bool, bool, bool)> {
    for module in modules {
        match module {
            BarModule::Stats { quantize, show_cpu, show_memory, show_temp, show_net, .. } => {
                return Some((*quantize, *show_cpu, *show_memory, *show_temp, *show_net));
            }
            BarModule::Pill { children, .. } => {
                if let Some(found) = find_stats_module(children) {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

fn bar_config_stats_flags(bar_cfg: &BarConfig) -> Option<(bool, bool, bool, bool, bool)> {
    [&bar_cfg.left, &bar_cfg.center, &bar_cfg.right]
        .into_iter()
        .find_map(|section| find_stats_module(section))
}

/// Semantic action associated with an interactive [`BarView`] hit target.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BarAction {
    SwitchWorkspace(u32),
    MonocleIndicator,
    ToggleStats,
    ToggleDrives,
    ToggleControlCenter,
    StopRecording,
    ToggleCalendar,
    ToggleSystemdHealth,
}

struct CachedFocusedWindow {
    id: u64,
    title: String,
    xwayland: bool,
    sandbox_badge: Option<String>,
}

/// Stateful styled bar view owning per-pill hover animations and the latest `taffy` layout.
pub struct BarView {
    hovered: Option<HitId>,
    anim_style: AnimationStyle,
    hover_anims: HashMap<HitId, MotionFloat>,
    hit_actions: HashMap<HitId, BarAction>,
    last_focused_window: Option<CachedFocusedWindow>,
    stats: TelemetrySnapshot,
    resource_health: ResourceHealthSnapshot,
    stats_quantizer: BarStatsQuantizer,
    last_stats_key: Option<BarStatsDisplayKey>,
    layout_scratch: LayoutScratch,
    last_layout: LayoutOutput,
    audio: AudioState,
    audio_hit_steps: HashMap<HitId, u8>,
    dbus: Arc<DbusSnapshot>,
    media_hit_ids: HashSet<HitId>,
    has_media_art: bool,
    media_art_rect: Option<RectF>,
    tray_hit_items: HashMap<HitId, usize>,
    tray_icon_rects: Vec<(RectF, String)>,
    recording_elapsed: Option<Duration>,
    weather: Option<Arc<WeatherSnapshot>>,
}

impl Default for BarView {
    fn default() -> Self {
        Self::new()
    }
}

impl BarView {
    /// Create an unhovered [`BarView`] with an empty layout.
    pub fn new() -> Self {
        Self {
            hovered: None,
            anim_style: AnimationStyle::default(),
            hover_anims: HashMap::new(),
            hit_actions: HashMap::new(),
            last_focused_window: None,
            stats: TelemetrySnapshot::default(),
            resource_health: ResourceHealthSnapshot::default(),
            stats_quantizer: BarStatsQuantizer::default(),
            last_stats_key: None,
            layout_scratch: LayoutScratch::new(),
            last_layout: LayoutOutput::default(),
            audio: AudioState::default(),
            audio_hit_steps: HashMap::new(),
            dbus: Arc::new(DbusSnapshot::default()),
            media_hit_ids: HashSet::new(),
            has_media_art: false,
            media_art_rect: None,
            tray_hit_items: HashMap::new(),
            tray_icon_rects: Vec::new(),
            recording_elapsed: None,
            weather: None,
        }
    }

    /// Update the active screen recording elapsed duration, or `None` when idle.
    pub fn set_recording_elapsed(&mut self, elapsed: Option<Duration>) {
        self.recording_elapsed = elapsed;
    }

    /// Update the live PipeWire [`AudioState`] snapshot rendered by [`BarModule::Audio`].
    pub fn set_audio_state(&mut self, state: AudioState) {
        self.audio = state;
    }

    /// Update the live D-Bus [`DbusSnapshot`] rendered by [`BarModule::Battery`] and [`BarModule::Media`].
    pub fn set_dbus_snapshot(&mut self, snapshot: Arc<DbusSnapshot>) {
        self.dbus = snapshot;
    }

    /// Update the live [`TelemetrySnapshot`] rendered by [`BarModule::Stats`].
    pub fn set_telemetry(&mut self, snapshot: TelemetrySnapshot) {
        self.stats = snapshot;
        self.last_stats_key = None;
    }

    /// Update the live [`ResourceHealthSnapshot`] rendered by [`BarModule::Stats`].
    pub fn set_resource_health(&mut self, health: ResourceHealthSnapshot) {
        self.resource_health = health;
        self.last_stats_key = None;
    }

    /// Update telemetry and resource health together, returning `true` when the displayed
    /// [`BarStatsDisplayKey`] (formatted text or visible alert severities) changed.
    pub fn set_telemetry_and_health(
        &mut self,
        snapshot: TelemetrySnapshot,
        health: ResourceHealthSnapshot,
        bar_cfg: &BarConfig,
    ) -> bool {
        self.stats = snapshot;
        self.resource_health = health;

        let Some((quantize, show_cpu, show_memory, show_temp, show_net)) =
            bar_config_stats_flags(bar_cfg)
        else {
            self.last_stats_key = None;
            return false;
        };

        let key = if quantize {
            let cpu_text = show_cpu.then(|| {
                self.stats_quantizer
                    .update_cpu(self.stats.cpu_pct, self.resource_health.cpu)
            });
            let ram_text = show_memory.then(|| format!("\u{efc5}  {:>2.0}%", self.stats.ram_pct));
            let temp_text = if show_temp {
                self.stats_quantizer
                    .update_temp(self.stats.temp_c, self.resource_health.thermal)
            } else {
                None
            };
            let net_text = show_net.then(|| {
                self.stats_quantizer
                    .update_net(self.stats.net_rx_bps, self.stats.net_tx_bps)
            });
            BarStatsDisplayKey {
                cpu_text,
                ram_text,
                temp_text,
                net_text,
                cpu_severity: if show_cpu {
                    self.resource_health.cpu
                } else {
                    ResourceSeverity::Normal
                },
                ram_severity: if show_memory {
                    self.resource_health.memory
                } else {
                    ResourceSeverity::Normal
                },
                thermal_severity: if show_temp {
                    self.resource_health.thermal
                } else {
                    ResourceSeverity::Normal
                },
            }
        } else {
            self.stats_quantizer = BarStatsQuantizer::default();
            BarStatsDisplayKey {
                cpu_text: show_cpu.then(|| format!("\u{f4bc}  {:>2.0}%", self.stats.cpu_pct)),
                ram_text: show_memory.then(|| format!("\u{efc5}  {:>2.0}%", self.stats.ram_pct)),
                temp_text: if show_temp {
                    self.stats.temp_c.map(|t| format!("\u{f2c9}  {:>2.0}°C", t))
                } else {
                    None
                },
                net_text: show_net.then(|| {
                    format!(
                        "↓{} ↑{}",
                        format_rate_bps_fixed(self.stats.net_rx_bps),
                        format_rate_bps_fixed(self.stats.net_tx_bps),
                    )
                }),
                cpu_severity: if show_cpu {
                    self.resource_health.cpu
                } else {
                    ResourceSeverity::Normal
                },
                ram_severity: if show_memory {
                    self.resource_health.memory
                } else {
                    ResourceSeverity::Normal
                },
                thermal_severity: if show_temp {
                    self.resource_health.thermal
                } else {
                    ResourceSeverity::Normal
                },
            }
        };

        let changed = self.last_stats_key.as_ref() != Some(&key);
        self.last_stats_key = Some(key);
        changed
    }

    /// Update the live [`WeatherSnapshot`] rendered alongside [`BarModule::Clock`].
    pub fn set_weather(&mut self, weather: Option<Arc<WeatherSnapshot>>) {
        self.weather = weather;
    }

    /// Return the currently hovered pill [`HitId`], if any.
    pub fn hovered(&self) -> Option<HitId> {
        self.hovered
    }

    /// Return `true` if `id` corresponds to a media pill from the most recent layout pass.
    pub fn is_media_hit(&self, id: HitId) -> bool {
        self.media_hit_ids.contains(&id)
    }

    /// Inform `BarView` whether a GPU texture is ready for the active media track's `art_url`.
    pub fn set_has_media_art(&mut self, has_art: bool) {
        self.has_media_art = has_art;
    }

    /// Physical rect of the `18×18` logical px media art slot inside the media pill, when visible
    /// and `has_media_art` is `true`.
    pub fn media_art_rect(&self) -> Option<RectF> {
        self.media_art_rect
    }

    /// Physical horizontal center of the media pill (used to anchor `MediaPopupView`).
    pub fn media_pill_center_x(&self) -> Option<f32> {
        self.last_layout.hit_rects.iter().find_map(|hr| {
            self.media_hit_ids
                .contains(&hr.id)
                .then_some(hr.rect.x + hr.rect.width * 0.5)
        })
    }

    /// Return `true` if `id` corresponds to the stats pill from the most recent layout pass.
    pub fn is_stats_hit(&self, id: HitId) -> bool {
        matches!(self.hit_actions.get(&id), Some(BarAction::ToggleStats))
    }

    /// Return the physical center X coordinate of the `Stats` pill from the most recent layout pass.
    pub fn stats_pill_center_x(&self) -> Option<f32> {
        self.last_layout.hit_rects.iter().find_map(|hr| {
            matches!(self.hit_actions.get(&hr.id), Some(BarAction::ToggleStats))
                .then_some(hr.rect.x + hr.rect.width * 0.5)
        })
    }

    /// Return the physical center X coordinate of the `Clock` pill from the most recent layout pass.
    pub fn clock_pill_center_x(&self) -> Option<f32> {
        self.last_layout.hit_rects.iter().find_map(|hr| {
            matches!(self.hit_actions.get(&hr.id), Some(BarAction::ToggleCalendar))
                .then_some(hr.rect.x + hr.rect.width * 0.5)
        })
    }

    /// Return the physical center X coordinate of the systemd health pill from the most recent layout pass.
    pub fn systemd_pill_center_x(&self) -> Option<f32> {
        self.last_layout.hit_rects.iter().find_map(|hr| {
            matches!(self.hit_actions.get(&hr.id), Some(BarAction::ToggleSystemdHealth))
                .then_some(hr.rect.x + hr.rect.width * 0.5)
        })
    }

    /// Return the clamped scroll step (`1..=100`) if `id` corresponds to an audio pill.
    pub fn audio_step_for_hit(&self, id: HitId) -> Option<u8> {
        self.audio_hit_steps.get(&id).copied()
    }

    /// Physical horizontal center of the audio pill (used to anchor `AudioPopupView`).
    pub fn audio_pill_center_x(&self) -> Option<f32> {
        self.last_layout.hit_rects.iter().find_map(|hr| {
            self.audio_hit_steps
                .contains_key(&hr.id)
                .then_some(hr.rect.x + hr.rect.width * 0.5)
        })
    }

    /// Look up the [`BarAction`] bound to `hit` during the most recent layout pass.
    pub fn action_for_hit(&self, hit: HitId) -> Option<BarAction> {
        self.hit_actions.get(&hit).copied()
    }

    /// Look up the [`TrayItem`] bound to `id` during the most recent layout pass.
    pub fn tray_item_for_hit(&self, id: HitId) -> Option<&TrayItem> {
        let idx = *self.tray_hit_items.get(&id)?;
        self.dbus.tray.items.get(idx)
    }

    /// Access the physical rectangles and `TrayItem::service` keys for icon-backed tray items.
    pub fn tray_icon_rects(&self) -> &[(RectF, String)] {
        &self.tray_icon_rects
    }

    /// Update the hovered pill [`HitId`], starting 120 ms border transitions.
    ///
    /// Returns `true` if the hovered state changed and a redraw is needed.
    pub fn set_hovered(&mut self, hit: Option<HitId>, now: Instant) -> bool {
        if self.hovered == hit {
            return false;
        }
        if let Some(prev) = self.hovered {
            if let Some(anim) = self.hover_anims.get_mut(&prev) {
                anim.set_style(self.anim_style);
                anim.set_target(0.0, now);
            }
        }
        if let Some(next) = hit {
            let anim = self.hover_anims.entry(next).or_insert_with(|| {
                MotionFloat::new(0.0, self.anim_style, HOVER_DURATION, HOVER_DURATION)
            });
            anim.set_style(self.anim_style);
            anim.set_target(1.0, now);
        }
        self.hovered = hit;
        true
    }

    /// Advance all active hover interpolators to `now`, returning `true` if any value changed.
    pub fn step_animations(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for anim in self.hover_anims.values_mut() {
            if anim.step(now) {
                changed = true;
            }
        }
        self.hover_anims
            .retain(|_, anim| anim.is_active() || anim.value() > 0.0);
        changed
    }

    /// Whether any pill hover transition is currently animating.
    pub fn has_active_animations(&self) -> bool {
        self.hover_anims.values().any(MotionFloat::is_active)
    }

    /// Compute the bar's `taffy` layout for `(phys_w, phys_h)` at `scale` and store it.
    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &mut self,
        config: &ShellConfig,
        bar_cfg: &BarConfig,
        output_name: &str,
        tema: &TemaState,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        text: &mut TextEngine,
    ) {
        self.anim_style = config.animations.style;
        for anim in self.hover_anims.values_mut() {
            anim.set_style(self.anim_style);
        }
        if let Some(w) = &tema.focused_window {
            let raw = if !w.title.is_empty() { w.title.as_str() } else { w.app_id.as_str() };
            if !raw.is_empty() {
                self.last_focused_window = Some(CachedFocusedWindow {
                    id: w.id,
                    title: truncate_title(raw),
                    xwayland: w.xwayland,
                    sandbox_badge: w.sandbox.as_ref().map(sandbox_badge_label),
                });
            } else if let Some(cached) = &self.last_focused_window {
                if tema.windows.iter().all(|win| win.id != cached.id) {
                    self.last_focused_window = None;
                }
            }
        } else if let Some(cached) = &self.last_focused_window {
            if tema.windows.iter().all(|win| win.id != cached.id) {
                self.last_focused_window = None;
            }
        }

        self.audio_hit_steps.clear();
        self.media_hit_ids.clear();
        self.media_art_rect = None;
        self.hit_actions.clear();
        self.tray_hit_items.clear();
        self.tray_icon_rects.clear();
        let mut next_hit_id = 1_u64;
        let mut active_ids = HashSet::new();
        let mut audio_hit_steps = std::mem::take(&mut self.audio_hit_steps);
        let mut tray_icon_sentinels = HashMap::new();

        let mut left = self.build_section(
            &bar_cfg.left,
            config,
            bar_cfg,
            output_name,
            tema,
            phys_h,
            scale,
            Vec::new(),
            &mut next_hit_id,
            &mut active_ids,
            &mut audio_hit_steps,
            &mut tray_icon_sentinels,
        );
        let mut center = self.build_section(
            &bar_cfg.center,
            config,
            bar_cfg,
            output_name,
            tema,
            phys_h,
            scale,
            Vec::new(),
            &mut next_hit_id,
            &mut active_ids,
            &mut audio_hit_steps,
            &mut tray_icon_sentinels,
        );
        let recording_pill = self.recording_elapsed.map(|elapsed| {
            self.build_recording_pill(
                elapsed,
                config,
                bar_cfg,
                phys_h,
                scale,
                &mut next_hit_id,
                &mut active_ids,
            )
        });
        let systemd_pill = self.dbus.systemd_health.is_unhealthy().then(|| {
            self.build_systemd_pill(
                config,
                bar_cfg,
                phys_h,
                scale,
                &mut next_hit_id,
                &mut active_ids,
            )
        });
        let mut right_leading = Vec::with_capacity(2);
        if let Some(pill) = recording_pill {
            right_leading.push(pill);
        }
        if let Some(pill) = systemd_pill {
            right_leading.push(pill);
        }
        let mut right = self.build_section(
            &bar_cfg.right,
            config,
            bar_cfg,
            output_name,
            tema,
            phys_h,
            scale,
            right_leading,
            &mut next_hit_id,
            &mut active_ids,
            &mut audio_hit_steps,
            &mut tray_icon_sentinels,
        );
        self.audio_hit_steps = audio_hit_steps;

        let center_has_children =
            matches!(&center.content, UiContent::Container(children) if !children.is_empty());
        if center_has_children {
            left.style.flex_grow = 1.0;
            left.style.flex_basis = Dimension::length(0.0);
            left.style.min_size.width = LengthPercentageAuto::length(0.0);
            left.style.justify_content = JustifyContent::FLEX_START;

            center.style.flex_shrink = 0.0;
            center.style.justify_content = JustifyContent::CENTER;

            right.style.flex_grow = 1.0;
            right.style.flex_basis = Dimension::length(0.0);
            right.style.min_size.width = LengthPercentageAuto::length(0.0);
            right.style.justify_content = JustifyContent::FLEX_END;
        }

        let pad_x = 12.0 * scale;
        let (pad_top, pad_bottom) = match bar_cfg.position {
            BarPosition::Bottom => (LengthPercentage::ZERO, LengthPercentage::length(8.0 * scale)),
            BarPosition::Top => (LengthPercentage::length(8.0 * scale), LengthPercentage::ZERO),
        };
        let root_gap = if center_has_children {
            Size {
                width: LengthPercentage::length(8.0 * scale),
                height: LengthPercentage::ZERO,
            }
        } else {
            Size {
                width: LengthPercentage::ZERO,
                height: LengthPercentage::ZERO,
            }
        };
        let root = UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                justify_content: JustifyContent::SPACE_BETWEEN,
                align_items: AlignItems::CENTER,
                box_sizing: BoxSizing::BorderBox,
                gap: root_gap,
                size: Size {
                    width: Dimension::length(phys_w.max(1.0)),
                    height: Dimension::length(phys_h.max(1.0)),
                },
                padding: taffy::Rect {
                    left: LengthPercentage::length(pad_x),
                    right: LengthPercentage::length(pad_x),
                    top: pad_top,
                    bottom: pad_bottom,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(vec![left, center, right]),
        };

        self.last_layout = compute_layout_with_scratch(
            &mut self.layout_scratch,
            &root,
            phys_w.max(1.0),
            phys_h.max(1.0),
            text,
        );

        if !tray_icon_sentinels.is_empty() || self.has_media_art {
            self.last_layout.hit_rects.retain(|hr| {
                if hr.id == MEDIA_ART_SENTINEL {
                    self.media_art_rect = Some(hr.rect);
                    false
                } else if let Some(service) = tray_icon_sentinels.remove(&hr.id) {
                    self.tray_icon_rects.push((hr.rect, service));
                    false
                } else {
                    true
                }
            });
        }

        if let Some(h) = self.hovered {
            if !active_ids.contains(&h) {
                self.hovered = None;
            }
        }
        self.hover_anims.retain(|id, _| active_ids.contains(id));
    }

    /// Recompute layout and paint all bar primitives with `renderer`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_and_render(
        &mut self,
        config: &ShellConfig,
        bar_cfg: &BarConfig,
        output_name: &str,
        tema: &TemaState,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        self.layout(config, bar_cfg, output_name, tema, phys_w, phys_h, scale, text);
        self.last_layout.paint(renderer, text);
    }

    /// Return the topmost interactive pill [`HitId`] at physical coordinates `(phys_x, phys_y)`.
    pub fn hit_test(&self, phys_x: f32, phys_y: f32) -> Option<HitId> {
        self.last_layout.hit_test(phys_x, phys_y)
    }

    /// Access the most recently computed [`LayoutOutput`].
    pub fn last_layout(&self) -> &LayoutOutput {
        &self.last_layout
    }

    #[allow(clippy::too_many_arguments)]
    fn build_section(
        &mut self,
        modules: &[BarModule],
        config: &ShellConfig,
        bar_cfg: &BarConfig,
        output_name: &str,
        tema: &TemaState,
        phys_h: f32,
        scale: f32,
        prepend: Vec<UiNode>,
        next_hit_id: &mut u64,
        active_ids: &mut HashSet<HitId>,
        audio_hit_steps: &mut HashMap<HitId, u8>,
        tray_icon_sentinels: &mut HashMap<HitId, String>,
    ) -> UiNode {
        let mut children = Vec::with_capacity(modules.len() + prepend.len());
        children.extend(prepend);
        children.extend(modules.iter().filter_map(|module| {
            self.build_pill_node(
                module,
                config,
                bar_cfg,
                output_name,
                tema,
                phys_h,
                scale,
                next_hit_id,
                active_ids,
                audio_hit_steps,
                tray_icon_sentinels,
            )
        }));

        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                gap: Size {
                    width: LengthPercentage::length(8.0 * scale),
                    height: LengthPercentage::ZERO,
                },
                ..Default::default()
            },
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Container(children),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_recording_pill(
        &mut self,
        elapsed: Duration,
        config: &ShellConfig,
        bar_cfg: &BarConfig,
        phys_h: f32,
        scale: f32,
        next_hit_id: &mut u64,
        active_ids: &mut HashSet<HitId>,
    ) -> UiNode {
        let pill_h = (phys_h - 8.0 * scale).max(1.0);
        let pill_radius = (bar_cfg.radius as f32 * scale).min(pill_h * 0.5);
        let border_width = (1.0 * scale).max(1.0);

        let hit_id = HitId(*next_hit_id);
        *next_hit_id += 1;
        active_ids.insert(hit_id);
        self.hit_actions.insert(hit_id, BarAction::StopRecording);

        let hover_t = self
            .hover_anims
            .get(&hit_id)
            .map(MotionFloat::value)
            .unwrap_or(0.0);
        let border_color = lerp_rgba(config.theme.danger, config.theme.highlight, hover_t);

        let dot_bright = (elapsed.as_millis() / 500) % 2 == 0;
        let dot_color =
            if dot_bright { config.theme.danger } else { fade_rgba(config.theme.danger, 0.35) };
        let dot_size = (8.0 * scale).max(4.0);
        let dot_node = UiNode {
            style: Style {
                size: Size {
                    width: Dimension::length(dot_size),
                    height: Dimension::length(dot_size),
                },
                flex_shrink: 0.0,
                ..Default::default()
            },
            background: UiBackground::RoundedRect(RoundedRectStyle {
                fill: dot_color,
                radius: dot_size * 0.5,
                border_width: 0.0,
                border_color: Rgba::new(0, 0, 0, 0),
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            }),
            hit_id: None,
            content: UiContent::Container(Vec::new()),
        };

        let total_secs = elapsed.as_secs();
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        let label = format!("{mins:02}:{secs:02}");
        let text_node = UiNode {
            style: Style::default(),
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: label,
                font_family: config.theme.font.clone(),
                font_size_px: 12.0 * scale,
                bold: true,
                color: config.theme.text,
            }),
        };

        let pad_x = 10.0 * scale;
        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                box_sizing: BoxSizing::BorderBox,
                gap: Size {
                    width: LengthPercentage::length(6.0 * scale),
                    height: LengthPercentage::ZERO,
                },
                size: Size { width: Dimension::auto(), height: Dimension::length(pill_h) },
                padding: taffy::Rect {
                    left: LengthPercentage::length(pad_x),
                    right: LengthPercentage::length(pad_x),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                border: taffy::Rect {
                    left: LengthPercentage::length(border_width),
                    right: LengthPercentage::length(border_width),
                    top: LengthPercentage::length(border_width),
                    bottom: LengthPercentage::length(border_width),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(RoundedRectStyle {
                fill: config.theme.surface,
                radius: pill_radius,
                border_width,
                border_color,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            }),
            hit_id: Some(hit_id),
            content: UiContent::Container(vec![dot_node, text_node]),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_systemd_pill(
        &mut self,
        config: &ShellConfig,
        bar_cfg: &BarConfig,
        phys_h: f32,
        scale: f32,
        next_hit_id: &mut u64,
        active_ids: &mut HashSet<HitId>,
    ) -> UiNode {
        const AMBER: Rgba = Rgba::rgb(245, 169, 58);

        let pill_h = (phys_h - 8.0 * scale).max(1.0);
        let pill_radius = (bar_cfg.radius as f32 * scale).min(pill_h * 0.5);
        let border_width = (1.0 * scale).max(1.0);

        let hit_id = HitId(*next_hit_id);
        *next_hit_id += 1;
        active_ids.insert(hit_id);
        self.hit_actions
            .insert(hit_id, BarAction::ToggleSystemdHealth);

        let count = self.dbus.systemd_health.failed_count();
        let severity = self.dbus.systemd_health.severity();
        let (accent_color, label) = match severity {
            SystemdSeverity::Critical => (
                config.theme.danger,
                if count == 0 {
                    "\u{f0026} maint".to_string()
                } else {
                    format!("\u{f0026} {count}")
                },
            ),
            SystemdSeverity::Degraded => (
                AMBER,
                if count == 0 { "\u{f0026} deg".to_string() } else { format!("\u{f0026} {count}") },
            ),
            SystemdSeverity::Starting => (config.theme.highlight, "\u{f04e6} starting".to_string()),
            SystemdSeverity::Healthy => (config.theme.success, "\u{f0026} 0".to_string()),
        };

        let hover_t = self
            .hover_anims
            .get(&hit_id)
            .map(MotionFloat::value)
            .unwrap_or(0.0);
        let hover_target = if severity == SystemdSeverity::Starting {
            config.theme.text
        } else {
            config.theme.highlight
        };
        let border_color = lerp_rgba(accent_color, hover_target, hover_t);
        let fill_color = lerp_rgba(config.theme.surface, accent_color, 0.16);

        let text_node = UiNode {
            style: Style::default(),
            background: UiBackground::None,
            hit_id: None,
            content: UiContent::Text(TextSpec {
                text: label,
                font_family: config.theme.font.clone(),
                font_size_px: 12.0 * scale,
                bold: true,
                color: accent_color,
            }),
        };

        let pad_x = 10.0 * scale;
        UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                box_sizing: BoxSizing::BorderBox,
                size: Size { width: Dimension::auto(), height: Dimension::length(pill_h) },
                padding: taffy::Rect {
                    left: LengthPercentage::length(pad_x),
                    right: LengthPercentage::length(pad_x),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                border: taffy::Rect {
                    left: LengthPercentage::length(border_width),
                    right: LengthPercentage::length(border_width),
                    top: LengthPercentage::length(border_width),
                    bottom: LengthPercentage::length(border_width),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(RoundedRectStyle {
                fill: fill_color,
                radius: pill_radius,
                border_width,
                border_color,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            }),
            hit_id: Some(hit_id),
            content: UiContent::Container(vec![text_node]),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_pill_node(
        &mut self,
        module: &BarModule,
        config: &ShellConfig,
        bar_cfg: &BarConfig,
        output_name: &str,
        tema: &TemaState,
        phys_h: f32,
        scale: f32,
        next_hit_id: &mut u64,
        active_ids: &mut HashSet<HitId>,
        audio_hit_steps: &mut HashMap<HitId, u8>,
        tray_icon_sentinels: &mut HashMap<HitId, String>,
    ) -> Option<UiNode> {
        let pill_h = (phys_h - 8.0 * scale).max(1.0);
        let pill_radius = (bar_cfg.radius as f32 * scale).min(pill_h * 0.5);
        let border_width = (1.0 * scale).max(1.0);

        if matches!(module, BarModule::Tray) {
            let slots = self.build_tray_slots(
                config,
                pill_h,
                scale,
                next_hit_id,
                active_ids,
                tray_icon_sentinels,
            );
            if slots.is_empty() {
                return None;
            }
            return Some(pill_container_node(
                config,
                pill_h,
                pill_radius,
                border_width,
                scale,
                slots,
            ));
        }

        if let BarModule::Workspaces { count, .. } = module {
            let badges = self.build_workspace_badges(
                *count,
                config,
                output_name,
                tema,
                pill_h,
                scale,
                next_hit_id,
                active_ids,
            );
            if badges.is_empty() {
                return None;
            }
            return Some(pill_container_node(
                config,
                pill_h,
                pill_radius,
                border_width,
                scale,
                badges,
            ));
        }

        let (gap, inner_nodes) = match module {
            BarModule::Pill { spacing, children } => (
                (*spacing as f32) * scale,
                children
                    .iter()
                    .filter_map(|child| {
                        self.build_inner_module_node(
                            child,
                            config,
                            output_name,
                            tema,
                            pill_h,
                            scale,
                            next_hit_id,
                            active_ids,
                            tray_icon_sentinels,
                        )
                    })
                    .collect::<Vec<_>>(),
            ),
            other => (
                0.0,
                self.build_inner_module_node(
                    other,
                    config,
                    output_name,
                    tema,
                    pill_h,
                    scale,
                    next_hit_id,
                    active_ids,
                    tray_icon_sentinels,
                )
                .into_iter()
                .collect::<Vec<_>>(),
            ),
        };

        if inner_nodes.is_empty() {
            return None;
        }

        let hit_id = HitId(*next_hit_id);
        *next_hit_id += 1;
        active_ids.insert(hit_id);
        if let Some(step) = find_audio_step(module) {
            audio_hit_steps.insert(hit_id, step);
        }
        if contains_media(module) {
            self.media_hit_ids.insert(hit_id);
        }

        if contains_stats(module) {
            self.hit_actions.insert(hit_id, BarAction::ToggleStats);
        } else if contains_drives(module) {
            self.hit_actions.insert(hit_id, BarAction::ToggleDrives);
        } else if contains_clock(module) {
            self.hit_actions.insert(hit_id, BarAction::ToggleCalendar);
        } else if matches!(module, BarModule::ControlCenter) {
            self.hit_actions
                .insert(hit_id, BarAction::ToggleControlCenter);
        }

        let hover_t = self
            .hover_anims
            .get(&hit_id)
            .map(MotionFloat::value)
            .unwrap_or(0.0);
        let border_color = lerp_rgba(config.theme.accent, config.theme.highlight, hover_t);
        let pad_x = 12.0 * scale;

        Some(UiNode {
            style: Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                box_sizing: BoxSizing::BorderBox,
                gap: Size {
                    width: LengthPercentage::length(gap),
                    height: LengthPercentage::ZERO,
                },
                size: Size { width: Dimension::auto(), height: Dimension::length(pill_h) },
                padding: taffy::Rect {
                    left: LengthPercentage::length(pad_x),
                    right: LengthPercentage::length(pad_x),
                    top: LengthPercentage::ZERO,
                    bottom: LengthPercentage::ZERO,
                },
                border: taffy::Rect {
                    left: LengthPercentage::length(border_width),
                    right: LengthPercentage::length(border_width),
                    top: LengthPercentage::length(border_width),
                    bottom: LengthPercentage::length(border_width),
                },
                ..Default::default()
            },
            background: UiBackground::RoundedRect(RoundedRectStyle {
                fill: config.theme.surface,
                radius: pill_radius,
                border_width,
                border_color,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            }),
            hit_id: Some(hit_id),
            content: UiContent::Container(inner_nodes),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn build_workspace_badges(
        &mut self,
        count: Option<u32>,
        config: &ShellConfig,
        output_name: &str,
        tema: &TemaState,
        pill_h: f32,
        scale: f32,
        next_hit_id: &mut u64,
        active_ids: &mut HashSet<HitId>,
    ) -> Vec<UiNode> {
        let output_workspaces: Vec<_> = tema
            .workspaces
            .iter()
            .filter(|ws| ws.outputs.is_empty() || ws.outputs.iter().any(|o| o == output_name))
            .collect();
        let max_ws_index = output_workspaces
            .iter()
            .map(|ws| ws.index)
            .max()
            .unwrap_or(0);
        let badge_count = match count {
            Some(min_count) => min_count.max(max_ws_index).clamp(1, MAX_WORKSPACE_BADGES),
            None => max_ws_index.min(MAX_WORKSPACE_BADGES),
        };
        if badge_count == 0 {
            return Vec::new();
        }

        let badge_h = (pill_h - 8.0 * scale).max(1.0);
        let badge_radius = badge_h * 0.28;
        let badge_pad_x = 6.0 * scale;
        let border_width = (1.0 * scale).max(1.0);

        let mut nodes: Vec<UiNode> = (1..=badge_count)
            .map(|idx| {
                let hit_id = HitId(*next_hit_id);
                *next_hit_id += 1;
                active_ids.insert(hit_id);
                self.hit_actions
                    .insert(hit_id, BarAction::SwitchWorkspace(idx));

                let mut is_active = false;
                let mut windows = 0_u32;
                for ws in output_workspaces.iter().filter(|ws| ws.index == idx) {
                    is_active |= ws.active || ws.focused;
                    windows = windows.saturating_add(ws.windows);
                }

                let hover_t = self
                    .hover_anims
                    .get(&hit_id)
                    .map(MotionFloat::value)
                    .unwrap_or(0.0);

                let (fill, rect_border_width, border_color, text_color, bold) = if is_active {
                    (
                        config.theme.highlight,
                        0.0,
                        Rgba::new(0, 0, 0, 0),
                        config.theme.background,
                        true,
                    )
                } else {
                    let fg = if windows > 0 { config.theme.text } else { config.theme.muted };
                    (
                        Rgba::new(0, 0, 0, 0),
                        border_width,
                        lerp_rgba(Rgba::new(0, 0, 0, 0), config.theme.highlight, hover_t),
                        fg,
                        false,
                    )
                };

                UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Row,
                        align_items: AlignItems::CENTER,
                        justify_content: JustifyContent::CENTER,
                        box_sizing: BoxSizing::BorderBox,
                        size: Size { width: Dimension::auto(), height: Dimension::length(badge_h) },
                        min_size: Size {
                            width: LengthPercentageAuto::length(badge_h),
                            height: LengthPercentageAuto::auto(),
                        },
                        padding: taffy::Rect {
                            left: LengthPercentage::length(badge_pad_x),
                            right: LengthPercentage::length(badge_pad_x),
                            top: LengthPercentage::ZERO,
                            bottom: LengthPercentage::ZERO,
                        },
                        border: taffy::Rect {
                            left: LengthPercentage::length(border_width),
                            right: LengthPercentage::length(border_width),
                            top: LengthPercentage::length(border_width),
                            bottom: LengthPercentage::length(border_width),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::RoundedRect(RoundedRectStyle {
                        fill,
                        radius: badge_radius,
                        border_width: rect_border_width,
                        border_color,
                        shadow_radius: 0.0,
                        shadow_offset_y: 0.0,
                        shadow_color: Rgba::new(0, 0, 0, 0),
                    }),
                    hit_id: Some(hit_id),
                    content: UiContent::Container(vec![UiNode {
                        style: Style::default(),
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Text(TextSpec {
                            text: idx.to_string(),
                            font_family: config.theme.font.clone(),
                            font_size_px: 12.0 * scale,
                            bold,
                            color: text_color,
                        }),
                    }]),
                }
            })
            .collect();

        let active_monocle = output_workspaces
            .iter()
            .find(|ws| (ws.active || ws.focused) && ws.monocle);
        if let Some(ws) = active_monocle {
            let hit_id = HitId(*next_hit_id);
            *next_hit_id += 1;
            active_ids.insert(hit_id);
            self.hit_actions.insert(hit_id, BarAction::MonocleIndicator);

            let hover_t = self
                .hover_anims
                .get(&hit_id)
                .map(MotionFloat::value)
                .unwrap_or(0.0);
            let fill = lerp_rgba(Rgba::new(0, 0, 0, 0), config.theme.highlight, hover_t * 0.25);

            nodes.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size { width: Dimension::auto(), height: Dimension::length(badge_h) },
                    padding: taffy::Rect {
                        left: LengthPercentage::length(badge_pad_x),
                        right: LengthPercentage::length(badge_pad_x),
                        top: LengthPercentage::ZERO,
                        bottom: LengthPercentage::ZERO,
                    },
                    border: taffy::Rect {
                        left: LengthPercentage::length(border_width),
                        right: LengthPercentage::length(border_width),
                        top: LengthPercentage::length(border_width),
                        bottom: LengthPercentage::length(border_width),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(RoundedRectStyle {
                    fill,
                    radius: badge_radius,
                    border_width,
                    border_color: config.theme.highlight,
                    shadow_radius: 0.0,
                    shadow_offset_y: 0.0,
                    shadow_color: Rgba::new(0, 0, 0, 0),
                }),
                hit_id: Some(hit_id),
                content: UiContent::Container(vec![UiNode {
                    style: Style::default(),
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Text(TextSpec {
                        text: monocle_badge_label(ws.monocle_index, ws.monocle_count),
                        font_family: config.theme.font.clone(),
                        font_size_px: 12.0 * scale,
                        bold: true,
                        color: config.theme.highlight,
                    }),
                }]),
            });
        }

        nodes
    }

    #[allow(clippy::too_many_arguments)]
    fn build_tray_slots(
        &mut self,
        config: &ShellConfig,
        pill_h: f32,
        scale: f32,
        next_hit_id: &mut u64,
        active_ids: &mut HashSet<HitId>,
        tray_icon_sentinels: &mut HashMap<HitId, String>,
    ) -> Vec<UiNode> {
        let visible_indices: Vec<usize> = self
            .dbus
            .tray
            .items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| (!item.passive).then_some(idx))
            .collect();
        if visible_indices.is_empty() {
            return Vec::new();
        }

        let slot_h = (pill_h - 8.0 * scale).max(1.0);
        let slot_radius = 6.0 * scale;
        let border_width = (1.0 * scale).max(1.0);
        let icon_px = (slot_h - 4.0 * scale).max(12.0);
        let mut nodes = Vec::with_capacity(visible_indices.len());

        for item_idx in visible_indices {
            let hit_id = HitId(*next_hit_id);
            *next_hit_id += 1;
            active_ids.insert(hit_id);
            self.tray_hit_items.insert(hit_id, item_idx);

            let hover_t = self
                .hover_anims
                .get(&hit_id)
                .map(MotionFloat::value)
                .unwrap_or(0.0);
            let border_color = lerp_rgba(Rgba::new(0, 0, 0, 0), config.theme.highlight, hover_t);

            let item = &self.dbus.tray.items[item_idx];
            let (width, pad_x, content) = if item.icon_pixmap.is_some() {
                let sentinel_id = HitId(TRAY_ICON_SENTINEL_BASE - tray_icon_sentinels.len() as u64);
                tray_icon_sentinels.insert(sentinel_id, item.service.clone());
                let icon_node = UiNode {
                    style: Style {
                        size: Size {
                            width: Dimension::length(icon_px),
                            height: Dimension::length(icon_px),
                        },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: Some(sentinel_id),
                    content: UiContent::Container(Vec::new()),
                };
                (Dimension::length(slot_h), 0.0, vec![icon_node])
            } else {
                let monogram = tray_monogram(item);
                let text_node = UiNode {
                    style: Style::default(),
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Text(TextSpec {
                        text: monogram,
                        font_family: config.theme.font.clone(),
                        font_size_px: 11.0 * scale,
                        bold: true,
                        color: config.theme.text,
                    }),
                };
                (Dimension::auto(), 4.0 * scale, vec![text_node])
            };

            nodes.push(UiNode {
                style: Style {
                    display: Display::Flex,
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::CENTER,
                    justify_content: JustifyContent::CENTER,
                    box_sizing: BoxSizing::BorderBox,
                    size: Size { width, height: Dimension::length(slot_h) },
                    min_size: Size {
                        width: LengthPercentageAuto::length(slot_h),
                        height: LengthPercentageAuto::auto(),
                    },
                    padding: taffy::Rect {
                        left: LengthPercentage::length(pad_x),
                        right: LengthPercentage::length(pad_x),
                        top: LengthPercentage::ZERO,
                        bottom: LengthPercentage::ZERO,
                    },
                    border: taffy::Rect {
                        left: LengthPercentage::length(border_width),
                        right: LengthPercentage::length(border_width),
                        top: LengthPercentage::length(border_width),
                        bottom: LengthPercentage::length(border_width),
                    },
                    ..Default::default()
                },
                background: UiBackground::RoundedRect(RoundedRectStyle {
                    fill: Rgba::new(0, 0, 0, 0),
                    radius: slot_radius,
                    border_width,
                    border_color,
                    shadow_radius: 0.0,
                    shadow_offset_y: 0.0,
                    shadow_color: Rgba::new(0, 0, 0, 0),
                }),
                hit_id: Some(hit_id),
                content: UiContent::Container(content),
            });
        }

        nodes
    }

    #[allow(clippy::too_many_arguments)]
    fn build_inner_module_node(
        &mut self,
        module: &BarModule,
        config: &ShellConfig,
        output_name: &str,
        tema: &TemaState,
        pill_h: f32,
        scale: f32,
        next_hit_id: &mut u64,
        active_ids: &mut HashSet<HitId>,
        tray_icon_sentinels: &mut HashMap<HitId, String>,
    ) -> Option<UiNode> {
        match module {
            BarModule::Pill { spacing, children } => {
                let inner: Vec<UiNode> = children
                    .iter()
                    .filter_map(|child| {
                        self.build_inner_module_node(
                            child,
                            config,
                            output_name,
                            tema,
                            pill_h,
                            scale,
                            next_hit_id,
                            active_ids,
                            tray_icon_sentinels,
                        )
                    })
                    .collect();
                if inner.is_empty() {
                    return None;
                }
                Some(UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Row,
                        align_items: AlignItems::CENTER,
                        gap: Size {
                            width: LengthPercentage::length((*spacing as f32) * scale),
                            height: LengthPercentage::ZERO,
                        },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Container(inner),
                })
            }
            BarModule::Tray => {
                let slots = self.build_tray_slots(
                    config,
                    pill_h,
                    scale,
                    next_hit_id,
                    active_ids,
                    tray_icon_sentinels,
                );
                if slots.is_empty() {
                    return None;
                }
                Some(UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Row,
                        align_items: AlignItems::CENTER,
                        gap: Size {
                            width: LengthPercentage::length(4.0 * scale),
                            height: LengthPercentage::ZERO,
                        },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Container(slots),
                })
            }
            BarModule::Workspaces { count, .. } => {
                let badges = self.build_workspace_badges(
                    *count,
                    config,
                    output_name,
                    tema,
                    pill_h,
                    scale,
                    next_hit_id,
                    active_ids,
                );
                if badges.is_empty() {
                    return None;
                }
                Some(UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Row,
                        align_items: AlignItems::CENTER,
                        gap: Size {
                            width: LengthPercentage::length(4.0 * scale),
                            height: LengthPercentage::ZERO,
                        },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Container(badges),
                })
            }
            BarModule::Title => {
                let (label, color, xwayland, sandbox_badge) =
                    title_spec(config, tema, self.last_focused_window.as_ref());
                let text_node = UiNode {
                    style: Style::default(),
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Text(TextSpec {
                        text: label,
                        font_family: config.theme.font.clone(),
                        font_size_px: 12.0 * scale,
                        bold: false,
                        color,
                    }),
                };
                if xwayland || sandbox_badge.is_some() {
                    let mut children = Vec::with_capacity(3);
                    if let Some(badge) = sandbox_badge {
                        children.push(sandbox_badge_node(&config.theme, &badge, scale));
                    }
                    if xwayland {
                        children.push(x11_badge_node(&config.theme, scale));
                    }
                    children.push(text_node);
                    Some(UiNode {
                        style: Style {
                            display: Display::Flex,
                            flex_direction: FlexDirection::Row,
                            align_items: AlignItems::CENTER,
                            gap: Size {
                                width: LengthPercentage::length(6.0 * scale),
                                height: LengthPercentage::ZERO,
                            },
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Container(children),
                    })
                } else {
                    Some(text_node)
                }
            }
            BarModule::Media => {
                if self.dbus.media.player_name.is_none()
                    || self.dbus.media.title.is_empty()
                    || matches!(self.dbus.media.status, PlaybackStatus::Stopped)
                {
                    return None;
                }
                let is_playing = self.dbus.media.status == PlaybackStatus::Playing;
                let left_node = if self.has_media_art {
                    let art_px = 18.0 * scale;
                    UiNode {
                        style: Style {
                            size: Size {
                                width: Dimension::length(art_px),
                                height: Dimension::length(art_px),
                            },
                            flex_shrink: 0.0,
                            ..Default::default()
                        },
                        background: UiBackground::None,
                        hit_id: Some(MEDIA_ART_SENTINEL),
                        content: UiContent::Container(Vec::new()),
                    }
                } else {
                    let icon_color =
                        if is_playing { config.theme.highlight } else { config.theme.muted };
                    UiNode {
                        style: Style { flex_shrink: 0.0, ..Default::default() },
                        background: UiBackground::None,
                        hit_id: None,
                        content: UiContent::Text(TextSpec {
                            text: player_icon_glyph(self.dbus.media.player_name.as_deref())
                                .to_string(),
                            font_family: config.theme.font.clone(),
                            font_size_px: 12.0 * scale,
                            bold: false,
                            color: icon_color,
                        }),
                    }
                };
                let text_color = if is_playing { config.theme.text } else { config.theme.muted };
                let label_node = UiNode {
                    style: Style::default(),
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Text(TextSpec {
                        text: format_media_label(&self.dbus.media, MAX_MEDIA_CHARS),
                        font_family: config.theme.font.clone(),
                        font_size_px: 12.0 * scale,
                        bold: false,
                        color: text_color,
                    }),
                };
                Some(UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Row,
                        align_items: AlignItems::CENTER,
                        gap: Size {
                            width: LengthPercentage::length(6.0 * scale),
                            height: LengthPercentage::ZERO,
                        },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Container(vec![left_node, label_node]),
                })
            }
            BarModule::Stats { quantize, show_cpu, show_memory, show_temp, show_net, .. } => {
                let severity_style = |sev: ResourceSeverity| match sev {
                    ResourceSeverity::Normal => (config.theme.text, false),
                    ResourceSeverity::Warning => (WARN_AMBER, false),
                    ResourceSeverity::Critical => (config.theme.danger, true),
                };
                let make_text_node = |label: String, color: Rgba, bold: bool| UiNode {
                    style: Style::default(),
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Text(TextSpec {
                        text: label,
                        font_family: config.theme.font.clone(),
                        font_size_px: 12.0 * scale,
                        bold,
                        color,
                    }),
                };
                let mut fallback_quantizer =
                    if *quantize { Some(BarStatsQuantizer::default()) } else { None };
                let mut segments = Vec::with_capacity(4);
                if *show_cpu {
                    let (color, bold) = severity_style(self.resource_health.cpu);
                    let label = if *quantize {
                        self.last_stats_key
                            .as_ref()
                            .and_then(|k| k.cpu_text.clone())
                            .unwrap_or_else(|| {
                                fallback_quantizer
                                    .as_mut()
                                    .expect("quantizer")
                                    .update_cpu(self.stats.cpu_pct, self.resource_health.cpu)
                            })
                    } else {
                        format!("\u{f4bc}  {:>2.0}%", self.stats.cpu_pct)
                    };
                    segments.push(make_text_node(label, color, bold));
                }
                if *show_memory {
                    let (color, bold) = severity_style(self.resource_health.memory);
                    let label = if *quantize {
                        self.last_stats_key
                            .as_ref()
                            .and_then(|k| k.ram_text.clone())
                            .unwrap_or_else(|| format!("\u{efc5}  {:>2.0}%", self.stats.ram_pct))
                    } else {
                        format!("\u{efc5}  {:>2.0}%", self.stats.ram_pct)
                    };
                    segments.push(make_text_node(label, color, bold));
                }
                if *show_temp {
                    let label = if *quantize {
                        self.last_stats_key
                            .as_ref()
                            .and_then(|k| k.temp_text.clone())
                            .or_else(|| {
                                fallback_quantizer
                                    .as_mut()
                                    .expect("quantizer")
                                    .update_temp(self.stats.temp_c, self.resource_health.thermal)
                            })
                    } else {
                        self.stats.temp_c.map(|t| format!("\u{f2c9}  {:>2.0}°C", t))
                    };
                    if let Some(label) = label {
                        let (color, bold) = severity_style(self.resource_health.thermal);
                        segments.push(make_text_node(label, color, bold));
                    }
                }
                if *show_net {
                    let label = if *quantize {
                        self.last_stats_key
                            .as_ref()
                            .and_then(|k| k.net_text.clone())
                            .unwrap_or_else(|| {
                                fallback_quantizer
                                    .as_mut()
                                    .expect("quantizer")
                                    .update_net(self.stats.net_rx_bps, self.stats.net_tx_bps)
                            })
                    } else {
                        format!(
                            "↓{} ↑{}",
                            format_rate_bps_fixed(self.stats.net_rx_bps),
                            format_rate_bps_fixed(self.stats.net_tx_bps),
                        )
                    };
                    segments.push(make_text_node(label, config.theme.text, false));
                }
                if segments.is_empty() {
                    segments.push(make_text_node("Stats".to_string(), config.theme.text, false));
                }
                Some(UiNode {
                    style: Style {
                        display: Display::Flex,
                        flex_direction: FlexDirection::Row,
                        align_items: AlignItems::CENTER,
                        gap: Size {
                            width: LengthPercentage::length(10.0 * scale),
                            height: LengthPercentage::ZERO,
                        },
                        ..Default::default()
                    },
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Container(segments),
                })
            }
            other => {
                let (label, color, bold) = module_text_spec(
                    other,
                    config,
                    tema,
                    self.last_focused_window.as_ref(),
                    &self.stats,
                    &self.audio,
                    &self.dbus,
                    self.weather.as_deref(),
                )?;
                Some(UiNode {
                    style: Style::default(),
                    background: UiBackground::None,
                    hit_id: None,
                    content: UiContent::Text(TextSpec {
                        text: label,
                        font_family: config.theme.font.clone(),
                        font_size_px: 12.0 * scale,
                        bold,
                        color,
                    }),
                })
            }
        }
    }
}

fn monocle_badge_label(monocle_index: u32, monocle_count: u32) -> String {
    if monocle_count > 0 {
        format!("M {monocle_index}/{monocle_count}")
    } else {
        "M".to_string()
    }
}

fn pill_container_node(
    config: &ShellConfig,
    pill_h: f32,
    pill_radius: f32,
    border_width: f32,
    scale: f32,
    children: Vec<UiNode>,
) -> UiNode {
    UiNode {
        style: Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: AlignItems::CENTER,
            justify_content: JustifyContent::CENTER,
            box_sizing: BoxSizing::BorderBox,
            gap: Size {
                width: LengthPercentage::length(4.0 * scale),
                height: LengthPercentage::ZERO,
            },
            size: Size { width: Dimension::auto(), height: Dimension::length(pill_h) },
            padding: taffy::Rect {
                left: LengthPercentage::length(6.0 * scale),
                right: LengthPercentage::length(6.0 * scale),
                top: LengthPercentage::ZERO,
                bottom: LengthPercentage::ZERO,
            },
            border: taffy::Rect {
                left: LengthPercentage::length(border_width),
                right: LengthPercentage::length(border_width),
                top: LengthPercentage::length(border_width),
                bottom: LengthPercentage::length(border_width),
            },
            ..Default::default()
        },
        background: UiBackground::RoundedRect(RoundedRectStyle {
            fill: config.theme.surface,
            radius: pill_radius,
            border_width,
            border_color: config.theme.accent,
            shadow_radius: 0.0,
            shadow_offset_y: 0.0,
            shadow_color: Rgba::new(0, 0, 0, 0),
        }),
        hit_id: None,
        content: UiContent::Container(children),
    }
}

fn tray_monogram(item: &TrayItem) -> String {
    let source = if !item.title.trim().is_empty() {
        item.title.trim()
    } else if !item.id.trim().is_empty() {
        item.id.trim()
    } else if !item.icon_name.trim().is_empty() {
        item.icon_name.trim()
    } else {
        item.bus_name.trim()
    };
    let chars: String = source
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(2)
        .collect();
    if chars.is_empty() {
        "?".to_string()
    } else {
        chars.to_uppercase()
    }
}

fn find_audio_step(module: &BarModule) -> Option<u8> {
    match module {
        BarModule::Audio { step } => Some((*step).clamp(1, 100) as u8),
        BarModule::Pill { children, .. } => children.iter().find_map(find_audio_step),
        _ => None,
    }
}

fn truncate_title(raw: &str) -> String {
    let mut chars = raw.chars();
    let mut out = String::new();
    for _ in 0..(MAX_TITLE_CHARS - 1) {
        let Some(c) = chars.next() else {
            return raw.to_string();
        };
        out.push(c);
    }
    if chars.next().is_some() && chars.next().is_some() {
        out.push('…');
        out
    } else {
        raw.to_string()
    }
}

fn title_spec(
    config: &ShellConfig,
    tema: &TemaState,
    last_focused_window: Option<&CachedFocusedWindow>,
) -> (String, Rgba, bool, Option<String>) {
    if let Some(w) = &tema.focused_window {
        let raw = if !w.title.is_empty() { w.title.as_str() } else { w.app_id.as_str() };
        if !raw.is_empty() {
            return (
                truncate_title(raw),
                config.theme.text,
                w.xwayland,
                w.sandbox.as_ref().map(sandbox_badge_label),
            );
        }
    }
    if let Some(cached) = last_focused_window {
        return (
            cached.title.clone(),
            config.theme.text,
            cached.xwayland,
            cached.sandbox_badge.clone(),
        );
    }
    ("Desktop".to_string(), config.theme.muted, false, None)
}

#[cfg(test)]
fn title_text_and_color(
    config: &ShellConfig,
    tema: &TemaState,
    last_focused_window: Option<&CachedFocusedWindow>,
) -> (String, Rgba) {
    let (title, color, _, _) = title_spec(config, tema, last_focused_window);
    (title, color)
}

fn contains_stats(module: &BarModule) -> bool {
    match module {
        BarModule::Stats { .. } => true,
        BarModule::Pill { children, .. } => children.iter().any(contains_stats),
        _ => false,
    }
}

fn contains_drives(module: &BarModule) -> bool {
    match module {
        BarModule::Drives => true,
        BarModule::Pill { children, .. } => children.iter().any(contains_drives),
        _ => false,
    }
}

fn contains_clock(module: &BarModule) -> bool {
    match module {
        BarModule::Clock { .. } => true,
        BarModule::Pill { children, .. } => children.iter().any(contains_clock),
        _ => false,
    }
}

fn contains_media(module: &BarModule) -> bool {
    match module {
        BarModule::Media => true,
        BarModule::Pill { children, .. } => children.iter().any(contains_media),
        _ => false,
    }
}

fn format_stats_text(
    stats: &TelemetrySnapshot,
    show_cpu: bool,
    show_memory: bool,
    show_temp: bool,
    show_net: bool,
) -> String {
    let mut parts = Vec::with_capacity(4);
    if show_cpu {
        parts.push(format!("\u{f4bc}  {:>2.0}%", stats.cpu_pct));
    }
    if show_memory {
        parts.push(format!("\u{efc5}  {:>2.0}%", stats.ram_pct));
    }
    if show_temp {
        if let Some(t) = stats.temp_c {
            parts.push(format!("\u{f2c9}  {:>2.0}°C", t));
        }
    }
    if show_net {
        parts.push(format!(
            "↓{} ↑{}",
            format_rate_bps_fixed(stats.net_rx_bps),
            format_rate_bps_fixed(stats.net_tx_bps),
        ));
    }
    if parts.is_empty() {
        "Stats".to_string()
    } else {
        parts.join("  ")
    }
}

#[allow(clippy::too_many_arguments)]
fn module_text_spec(
    module: &BarModule,
    config: &ShellConfig,
    tema: &TemaState,
    last_focused_window: Option<&CachedFocusedWindow>,
    stats: &TelemetrySnapshot,
    audio: &AudioState,
    dbus: &DbusSnapshot,
    weather: Option<&WeatherSnapshot>,
) -> Option<(String, Rgba, bool)> {
    match module {
        BarModule::Title => {
            let (title, color, _, _) = title_spec(config, tema, last_focused_window);
            Some((title, color, false))
        }
        BarModule::Media => {
            if dbus.media.player_name.is_none()
                || dbus.media.title.is_empty()
                || matches!(dbus.media.status, PlaybackStatus::Stopped)
            {
                return None;
            }
            let label = format_media_label(&dbus.media, MAX_MEDIA_CHARS);
            let color = if dbus.media.status == PlaybackStatus::Playing {
                config.theme.text
            } else {
                config.theme.muted
            };
            Some((label, color, false))
        }
        BarModule::Stats { show_cpu, show_memory, show_temp, show_net, .. } => Some((
            format_stats_text(stats, *show_cpu, *show_memory, *show_temp, *show_net),
            config.theme.text,
            false,
        )),
        BarModule::Audio { .. } => Some(match audio.default_sink() {
            Some(sink) if sink.muted => ("\u{f0581}  Muted".to_string(), config.theme.muted, false),
            Some(sink) => (format!("\u{f028}  {}%", sink.volume_pct), config.theme.text, false),
            None => ("\u{f0581}  --%".to_string(), config.theme.muted, false),
        }),
        BarModule::Battery { warn_below } => {
            if !dbus.battery.is_present {
                return None;
            }
            let pct = dbus.battery.percentage.round().clamp(0.0, 100.0) as u32;
            let icon = if matches!(
                dbus.battery.status,
                BatteryStatus::Charging | BatteryStatus::Full | BatteryStatus::PendingCharge
            ) {
                "\u{f0e7}"
            } else {
                "\u{f240}"
            };
            let label = format!("{icon} {pct}%");
            let color = if dbus.battery.percentage <= *warn_below as f64
                && matches!(
                    dbus.battery.status,
                    BatteryStatus::Discharging
                        | BatteryStatus::PendingDischarge
                        | BatteryStatus::Empty
                ) {
                config.theme.danger
            } else {
                config.theme.text
            };
            Some((label, color, false))
        }
        BarModule::Clock { format } => {
            let clock_text = crate::clock::format_local_time(format);
            let label = if config.weather.enabled && config.weather.show_in_bar {
                if let Some(data) = weather.and_then(|w| w.data.as_ref()) {
                    let (glyph, _) = wmo_icon_and_label(data.weather_code, data.is_day);
                    let temp = format_temp(data.temp_c, config.weather.temperature_unit);
                    format!("{glyph} {temp}  \u{f0954} {clock_text}")
                } else {
                    format!("\u{f0954} {clock_text}")
                }
            } else {
                format!("\u{f0954} {clock_text}")
            };
            Some((label, config.theme.text, true))
        }
        BarModule::ControlCenter => Some(("\u{f035c}".to_string(), config.theme.text, false)),
        BarModule::Drives => {
            let count = if !dbus.storage.drives.is_empty() {
                dbus.storage.drives.len()
            } else {
                dbus.storage.volumes.len()
            };
            if count == 0 {
                return None;
            }
            let label =
                if count == 1 { "\u{f287}".to_string() } else { format!("\u{f287} {count}") };
            Some((label, config.theme.highlight, false))
        }
        BarModule::Tray | BarModule::Workspaces { .. } | BarModule::Pill { .. } => {
            Some((String::new(), config.theme.text, false))
        }
    }
}

#[cfg(test)]
mod tests {
    use tema_ipc::{Window, Workspace};

    use {super::*, crate::ui::layout::DrawOp};

    fn make_workspace(
        index: u32,
        outputs: &[&str],
        active: bool,
        focused: bool,
        windows: u32,
    ) -> Workspace {
        Workspace {
            id: format!("ws-{index}"),
            name: index.to_string(),
            index,
            coordinates: vec![index, 1],
            outputs: outputs.iter().map(|s| (*s).to_string()).collect(),
            active,
            focused,
            windows,
            monocle: false,
            monocle_index: 0,
            monocle_count: 0,
        }
    }

    fn make_window(title: &str, app_id: &str) -> Window {
        Window {
            id: 1,
            title: title.to_string(),
            app_id: app_id.to_string(),
            workspace: Some("ws-1".to_string()),
            output: Some("eDP-1".to_string()),
            floating: false,
            fullscreen: false,
            maximized: false,
            tag: None,
            description: None,
            icon: None,
            modal: false,
            sandbox: None,
            content_type: "none".to_string(),
            workspace_index: Some(1),
            foreign_toplevel_id: None,
            rect: None,
            xwayland: false,
        }
    }

    #[test]
    fn bar_view_builds_left_center_right_pills_and_hit_tests_hover() {
        let config = ShellConfig::default();
        let bar_cfg = config.bar_for_output(Some("eDP-1"));
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        let out = bar.last_layout();

        // Default config hides Tray, idle Media, and empty Workspaces when TemaState has no
        // workspaces yet: 1 (Title) + 4 (right) = 5 hit_rects.
        assert_eq!(out.hit_rects.len(), 5);

        // 5 top-level pill RoundedRects.
        let rect_count = out
            .draw_ops
            .iter()
            .filter(|op| matches!(op, DrawOp::RoundedRect { .. }))
            .count();
        assert_eq!(rect_count, 5);

        // Hit-test inside first and last pills, and outside in the padding gutter.
        let first_id = out.hit_rects[0].id;
        let first_rect = out.hit_rects[0].rect;
        let last_id = out.hit_rects[4].id;
        let last_rect = out.hit_rects[4].rect;
        assert!(first_rect.x >= 12.0);
        assert!(last_rect.x > first_rect.x);
        assert_eq!(
            bar.hit_test(first_rect.x + first_rect.width * 0.5, first_rect.y + 5.0),
            Some(first_id)
        );
        assert_eq!(
            bar.hit_test(last_rect.x + last_rect.width * 0.5, last_rect.y + 5.0),
            Some(last_id)
        );
        assert_eq!(bar.hit_test(2.0, 19.0), None);
        assert_eq!(bar.hovered(), None);

        // Hovering Title pill (hit_rects[0]) starts a 120 ms animation and transitions border accent -> highlight.
        let title_id = out.hit_rects[0].id;
        let t0 = Instant::now();
        assert!(bar.set_hovered(Some(title_id), t0));
        assert_eq!(bar.hovered(), Some(title_id));
        assert!(!bar.set_hovered(Some(title_id), t0));
        assert!(bar.has_active_animations());

        assert!(bar.step_animations(t0 + Duration::from_millis(60)));
        assert!(bar.has_active_animations());

        assert!(bar.step_animations(t0 + Duration::from_millis(120)));
        assert!(!bar.has_active_animations());

        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        let title_rect_op = bar
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { style, .. } => Some(style),
                _ => None,
            })
            .nth(0)
            .expect("Title pill RoundedRect");
        assert_eq!(title_rect_op.border_color, config.theme.highlight);

        // Unhover animates back to accent and settles inactive.
        let t1 = t0 + Duration::from_millis(200);
        assert!(bar.set_hovered(None, t1));
        assert_eq!(bar.hovered(), None);
        assert!(bar.has_active_animations());
        assert!(bar.step_animations(t1 + Duration::from_millis(120)));
        assert!(!bar.has_active_animations());

        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        let title_rect_op = bar
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { style, .. } => Some(style),
                _ => None,
            })
            .nth(0)
            .expect("Title pill RoundedRect");
        assert_eq!(title_rect_op.border_color, config.theme.accent);
    }

    #[test]
    fn bar_view_formats_audio_volume_and_muted_state() {
        use crate::audio::AudioDevice;

        let config = ShellConfig::default();
        let bar_cfg = config.bar_for_output(Some("eDP-1"));
        let tema = TemaState::default();
        let stats = TelemetrySnapshot::default();
        let dbus = DbusSnapshot::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        // Unavailable state formats as "󰖁 --%" in muted color.
        assert_eq!(
            module_text_spec(
                &BarModule::Audio { step: 3 },
                &config,
                &tema,
                None,
                &stats,
                &AudioState::default(),
                &dbus,
                None,
            ),
            Some(("\u{f0581}  --%".to_string(), config.theme.muted, false))
        );
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        // Default config (Tray, idle Media, and empty Workspaces hidden): 1 (Title)
        // + [Stats, Pill(Audio, Battery), Clock, ControlCenter] -> Pill(Audio, Battery) is index 2.
        assert_eq!(bar.last_layout().hit_rects.len(), 5);
        let audio_pill_id = bar.last_layout().hit_rects[2].id;
        let audio_pill_rect = bar.last_layout().hit_rects[2].rect;
        assert_eq!(bar.audio_step_for_hit(audio_pill_id), Some(3));
        assert_eq!(bar.audio_step_for_hit(bar.last_layout().hit_rects[0].id), None);
        assert_eq!(
            bar.audio_pill_center_x(),
            Some(audio_pill_rect.x + audio_pill_rect.width * 0.5)
        );

        // Standalone audio-only bar verifies exact rendered DrawOp::Text color for all 3 states.
        let mut audio_only_cfg = bar_cfg.clone();
        audio_only_cfg.left.clear();
        audio_only_cfg.center.clear();
        audio_only_cfg.right = vec![BarModule::Audio { step: 3 }];

        bar.layout(&config, &audio_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { color, .. } => assert_eq!(*color, config.theme.muted),
            other => panic!("expected Text op, got {other:?}"),
        }

        // Unmuted sink formats as " <pct>%" in primary text color.
        let unmuted_state = AudioState {
            available: true,
            default_sink_name: Some("sink-1".to_string()),
            sinks: vec![AudioDevice {
                id: 42,
                name: "sink-1".to_string(),
                description: "Speakers".to_string(),
                is_sink: true,
                volume_pct: 68,
                muted: false,
                channels: 2,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            module_text_spec(
                &BarModule::Audio { step: 3 },
                &config,
                &tema,
                None,
                &stats,
                &unmuted_state,
                &dbus,
                None,
            ),
            Some(("\u{f028}  68%".to_string(), config.theme.text, false))
        );
        bar.set_audio_state(unmuted_state.clone());
        bar.layout(&config, &audio_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { color, shaped, .. } => {
                assert_eq!(*color, config.theme.text);
                let expected =
                    text.shape_line("\u{f028}  68%", &config.theme.font, 12.0, false, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }

        // Muted sink formats as "󰖁  Muted" in muted color.
        let mut muted_state = unmuted_state;
        muted_state.sinks[0].muted = true;
        assert_eq!(
            module_text_spec(
                &BarModule::Audio { step: 3 },
                &config,
                &tema,
                None,
                &stats,
                &muted_state,
                &dbus,
                None,
            ),
            Some(("\u{f0581}  Muted".to_string(), config.theme.muted, false))
        );
        bar.set_audio_state(muted_state);
        bar.layout(&config, &audio_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { color, shaped, .. } => {
                assert_eq!(*color, config.theme.muted);
                let expected =
                    text.shape_line("\u{f0581}  Muted", &config.theme.font, 12.0, false, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }

        // hovered() accessor and standalone Audio step clamping (0 -> 1, 250 -> 100).
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        let now = Instant::now();
        assert_eq!(bar.hovered(), None);
        assert!(bar.set_hovered(Some(audio_pill_id), now));
        assert_eq!(bar.hovered(), Some(audio_pill_id));

        let mut custom_cfg = bar_cfg;
        custom_cfg.right = vec![BarModule::Audio { step: 0 }, BarModule::Audio { step: 250 }];
        bar.layout(&config, &custom_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        let rects = &bar.last_layout().hit_rects;
        assert_eq!(bar.audio_step_for_hit(rects[rects.len() - 2].id), Some(1));
        assert_eq!(bar.audio_step_for_hit(rects[rects.len() - 1].id), Some(100));

        // Rebuilding without audio clears previous audio_hit_steps entries.
        custom_cfg.right = vec![BarModule::Clock { format: "%H:%M".to_string() }];
        bar.layout(&config, &custom_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.audio_step_for_hit(audio_pill_id), None);
        assert_eq!(bar.audio_pill_center_x(), None);
    }

    #[test]
    fn bar_view_workspaces_badges_map_to_switch_workspace_actions() {
        let config = ShellConfig::default();
        let bar_cfg = config.bar_for_output(Some("eDP-1"));
        let tema = TemaState {
            workspaces: vec![
                make_workspace(1, &["eDP-1"], true, false, 2),
                make_workspace(2, &[], false, false, 1),
                make_workspace(3, &["eDP-1"], false, false, 0),
                make_workspace(7, &["eDP-1"], false, true, 1),
                // Must be ignored on eDP-1 so badge_count stays 7, not 9.
                make_workspace(9, &["HDMI-A-1"], true, true, 3),
            ],
            ..Default::default()
        };
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        let out = bar.last_layout();

        // 7 (Workspaces) + 1 (Title) + 4 (right) = 12 hit_rects (Tray & idle Media hidden).
        assert_eq!(out.hit_rects.len(), 12);
        for idx in 1..=7_u32 {
            let hit = out.hit_rects[(idx - 1) as usize].id;
            assert_eq!(bar.action_for_hit(hit), Some(BarAction::SwitchWorkspace(idx)));
            // Single-digit badge width should be at least badge_h (22 px) for pill/circle shape.
            assert!(out.hit_rects[(idx - 1) as usize].rect.width >= 22.0);
            assert_eq!(out.hit_rects[(idx - 1) as usize].rect.height, 22.0);
        }
        assert_eq!(bar.action_for_hit(out.hit_rects[7].id), None); // Title
        assert_eq!(bar.action_for_hit(out.hit_rects[8].id), Some(BarAction::ToggleStats));
        assert!(bar.is_stats_hit(out.hit_rects[8].id));
        assert!(!bar.is_stats_hit(out.hit_rects[7].id));
        assert_eq!(bar.action_for_hit(out.hit_rects[9].id), None); // Pill(Audio, Battery)
        assert_eq!(bar.action_for_hit(out.hit_rects[10].id), Some(BarAction::ToggleCalendar)); // Clock
        assert_eq!(bar.action_for_hit(out.hit_rects[11].id), Some(BarAction::ToggleControlCenter));

        // Verify active (1, 7), occupied (2), and empty (3) badge fills and text colors.
        let rects: Vec<&RoundedRectStyle> = out
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { style, .. } => Some(style),
                _ => None,
            })
            .collect();
        let text_colors: Vec<Rgba> = out
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::Text { color, .. } => Some(*color),
                _ => None,
            })
            .collect();

        // RoundedRects: [0]=Workspaces outer pill, [1..=7]=badges 1..=7.
        assert_eq!(rects[1].fill, config.theme.highlight);
        assert!((rects[1].radius - 22.0 * 0.28).abs() < 1e-4);
        assert_eq!(rects[2].fill, Rgba::new(0, 0, 0, 0));
        assert_eq!(rects[3].fill, Rgba::new(0, 0, 0, 0));
        assert_eq!(rects[7].fill, config.theme.highlight);

        // Texts: [0..=6]=badges 1..=7.
        assert_eq!(text_colors[0], config.theme.background); // ws 1 active
        assert_eq!(text_colors[1], config.theme.text); // ws 2 occupied
        assert_eq!(text_colors[2], config.theme.muted); // ws 3 empty
        assert_eq!(text_colors[6], config.theme.background); // ws 7 focused

        // Hovering badge 2 animates its border to highlight.
        let ws2_hit = out.hit_rects[1].id;
        let t0 = Instant::now();
        assert!(bar.set_hovered(Some(ws2_hit), t0));
        assert!(bar.step_animations(t0 + Duration::from_millis(120)));
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        let badge2_rect = bar
            .last_layout()
            .draw_ops
            .iter()
            .filter_map(|op| match op {
                DrawOp::RoundedRect { style, .. } => Some(style),
                _ => None,
            })
            .nth(2)
            .expect("badge 2 rect");
        assert_eq!(badge2_rect.border_color, config.theme.highlight);
    }

    #[test]
    fn bar_view_truncates_long_window_title() {
        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left = vec![BarModule::Title];
        bar_cfg.center.clear();
        bar_cfg.right.clear();

        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        // None -> muted "Desktop"
        let empty_tema = TemaState::default();
        assert_eq!(
            title_text_and_color(&config, &empty_tema, None),
            ("Desktop".to_string(), config.theme.muted)
        );
        bar.layout(&config, &bar_cfg, "eDP-1", &empty_tema, 1280.0, 38.0, 1.0, &mut text);
        let desktop_width = match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { shaped, color, .. } => {
                assert_eq!(*color, config.theme.muted);
                shaped.width
            }
            other => panic!("expected Text op, got {other:?}"),
        };

        // Some(empty title + empty app_id) -> muted "Desktop"
        let blank_win_tema = TemaState {
            focused_window: Some(make_window("", "")),
            ..Default::default()
        };
        assert_eq!(
            title_text_and_color(&config, &blank_win_tema, None),
            ("Desktop".to_string(), config.theme.muted)
        );
        bar.layout(&config, &bar_cfg, "eDP-1", &blank_win_tema, 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { shaped, color, .. } => {
                assert_eq!(*color, config.theme.muted);
                assert_eq!(shaped.width, desktop_width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }

        // Empty title falls back to app_id.
        let app_id_tema = TemaState {
            focused_window: Some(make_window("", "foot")),
            ..Default::default()
        };
        assert_eq!(
            title_text_and_color(&config, &app_id_tema, None),
            ("foot".to_string(), config.theme.text)
        );

        // Exactly 42 Unicode scalar values: kept intact without ellipsis.
        let exact_42 = "é".repeat(42);
        let exact_tema = TemaState {
            focused_window: Some(make_window(&exact_42, "app")),
            ..Default::default()
        };
        assert_eq!(title_text_and_color(&config, &exact_tema, None), (exact_42, config.theme.text));

        // Longer than 42 Unicode scalar values: truncated to 41 chars + '…' (42 total).
        let long_title = format!("{}Z", "中".repeat(42));
        let long_tema = TemaState {
            focused_window: Some(make_window(&long_title, "app")),
            ..Default::default()
        };
        let (rendered, color) = title_text_and_color(&config, &long_tema, None);
        assert_eq!(color, config.theme.text);
        assert_eq!(rendered.chars().count(), 42);
        assert_eq!(rendered, format!("{}…", "中".repeat(41)));

        bar.layout(&config, &bar_cfg, "eDP-1", &long_tema, 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { shaped, color, .. } => {
                assert_eq!(*color, config.theme.text);
                let expected = text.shape_line(&rendered, &config.theme.font, 12.0, false, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }

        // Cached last_focused_window keeps rendering when focus drops (e.g. popup open) while
        // window remains in `windows`, and clears once removed from `windows`.
        let win = make_window("Alacritty", "Alacritty");
        let focused_tema = TemaState {
            focused_window: Some(win.clone()),
            windows: vec![win.clone()],
            ..Default::default()
        };
        bar.layout(&config, &bar_cfg, "eDP-1", &focused_tema, 1280.0, 38.0, 1.0, &mut text);
        let win_width = text
            .shape_line("Alacritty", &config.theme.font, 12.0, false, None)
            .width;

        let popup_focus_tema = TemaState {
            focused_window: None,
            windows: vec![win],
            ..Default::default()
        };
        bar.layout(&config, &bar_cfg, "eDP-1", &popup_focus_tema, 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { shaped, color, .. } => {
                assert_eq!(*color, config.theme.text);
                assert_eq!(shaped.width, win_width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }

        bar.layout(&config, &bar_cfg, "eDP-1", &empty_tema, 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { shaped, color, .. } => {
                assert_eq!(*color, config.theme.muted);
                assert_eq!(shaped.width, desktop_width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }
    }

    #[test]
    fn bar_view_formats_live_stats_pill_according_to_flags() {
        let snap = TelemetrySnapshot {
            cpu_pct: 14.2,
            ram_pct: 32.4,
            temp_c: Some(47.4),
            net_rx_bps: 1536,
            net_tx_bps: 512,
            ..Default::default()
        };

        assert_eq!(
            format_stats_text(&snap, true, true, true, true),
            "\u{f4bc}  14%  \u{efc5}  32%  \u{f2c9}  47°C  ↓1.5K/s ↑512B/s"
        );
        assert_eq!(format_stats_text(&snap, true, false, false, false), "\u{f4bc}  14%");
        assert_eq!(format_stats_text(&snap, false, false, false, false), "Stats");

        let no_temp = TelemetrySnapshot { temp_c: None, ..snap.clone() };
        assert_eq!(
            format_stats_text(&no_temp, true, true, true, true),
            "\u{f4bc}  14%  \u{efc5}  32%  ↓1.5K/s ↑512B/s"
        );
        assert_eq!(format_stats_text(&no_temp, false, false, true, false), "Stats");

        let single_digit = TelemetrySnapshot {
            cpu_pct: 4.1,
            ram_pct: 7.2,
            temp_c: Some(9.3),
            net_rx_bps: 0,
            net_tx_bps: 9_950_000,
            ..Default::default()
        };
        assert_eq!(
            format_stats_text(&single_digit, true, true, true, true),
            "\u{f4bc}   4%  \u{efc5}   7%  \u{f2c9}   9°C  ↓  0B/s ↑ 10M/s"
        );

        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left.clear();
        bar_cfg.center.clear();
        bar_cfg.right = vec![BarModule::Pill {
            spacing: 8,
            children: vec![BarModule::Stats {
                interval_ms: None,
                quantize: false,
                show_cpu: true,
                show_memory: true,
                show_temp: true,
                show_net: false,
            }],
        }];

        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();
        bar.set_telemetry(snap);
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);

        let out = bar.last_layout();
        assert_eq!(out.hit_rects.len(), 1);
        assert_eq!(bar.action_for_hit(out.hit_rects[0].id), Some(BarAction::ToggleStats));
        assert!(bar.is_stats_hit(out.hit_rects[0].id));
        let stats_rect = out.hit_rects[0].rect;
        assert_eq!(bar.stats_pill_center_x(), Some(stats_rect.x + stats_rect.width * 0.5));

        assert_eq!(out.draw_ops.len(), 4);
        for (idx, seg) in ["\u{f4bc}  14%", "\u{efc5}  32%", "\u{f2c9}  47°C"]
            .iter()
            .enumerate()
        {
            let expected = text.shape_line(seg, &config.theme.font, 12.0, false, None);
            match &out.draw_ops[idx + 1] {
                DrawOp::Text { shaped, color, .. } => {
                    assert_eq!(shaped.width, expected.width);
                    assert_eq!(*color, config.theme.text);
                }
                other => panic!("expected Text op at {}, got {other:?}", idx + 1),
            }
        }
    }

    #[test]
    fn stats_module_tints_only_offending_metric_in_style_a() {
        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left.clear();
        bar_cfg.center.clear();
        bar_cfg.right = vec![BarModule::Stats {
            interval_ms: None,
            quantize: true,
            show_cpu: true,
            show_memory: true,
            show_temp: true,
            show_net: true,
        }];

        let snap = TelemetrySnapshot {
            cpu_pct: 88.0,
            ram_pct: 42.0,
            temp_c: Some(95.0),
            net_rx_bps: 1024,
            net_tx_bps: 512,
            ..Default::default()
        };
        let health = ResourceHealthSnapshot {
            cpu: ResourceSeverity::Warning,
            memory: ResourceSeverity::Normal,
            thermal: ResourceSeverity::Critical,
            thermal_throttling: true,
            active_alert: None,
        };

        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();
        bar.set_telemetry(snap);
        bar.set_resource_health(health);
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);

        let out = bar.last_layout();
        assert_eq!(out.draw_ops.len(), 5);
        match &out.draw_ops[0] {
            DrawOp::RoundedRect { style, .. } => {
                assert_eq!(style.fill, config.theme.surface);
                assert_eq!(style.border_color, config.theme.accent);
            }
            other => panic!("expected pill RoundedRect, got {other:?}"),
        }
        let expected_colors =
            [WARN_AMBER, config.theme.text, config.theme.danger, config.theme.text];
        for (idx, expected_color) in expected_colors.iter().enumerate() {
            match &out.draw_ops[idx + 1] {
                DrawOp::Text { color, .. } => assert_eq!(*color, *expected_color),
                other => panic!("expected Text op at {}, got {other:?}", idx + 1),
            }
        }
    }

    #[test]
    fn bar_view_hides_absent_battery_and_highlights_low_battery() {
        use crate::battery::BatteryState;

        let config = ShellConfig::default();
        let default_bar_cfg = config.bar_for_output(Some("eDP-1"));
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        // Default config keeps Pill(Audio, Battery) intact when no battery is present (Tray, idle Media, empty Workspaces hidden).
        bar.layout(&config, &default_bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 5);

        // Standalone Battery and Pill([Battery]) are omitted completely when !is_present.
        let mut battery_only_cfg = default_bar_cfg.clone();
        battery_only_cfg.left.clear();
        battery_only_cfg.center.clear();
        battery_only_cfg.right = vec![
            BarModule::Battery { warn_below: 20 },
            BarModule::Pill {
                spacing: 8,
                children: vec![BarModule::Battery { warn_below: 20 }],
            },
        ];
        bar.layout(&config, &battery_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert!(bar.last_layout().hit_rects.is_empty());
        assert!(bar.last_layout().draw_ops.is_empty());
        assert_eq!(bar.stats_pill_center_x(), None);

        // Present and charging -> " <pct>%" in primary text color, even below warn_below.
        bar.set_dbus_snapshot(Arc::new(DbusSnapshot {
            battery: BatteryState {
                is_present: true,
                percentage: 15.0,
                status: BatteryStatus::Charging,
                ..Default::default()
            },
            ..Default::default()
        }));
        battery_only_cfg.right = vec![BarModule::Battery { warn_below: 20 }];
        bar.layout(&config, &battery_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 1);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { color, shaped, .. } => {
                assert_eq!(*color, config.theme.text);
                let expected =
                    text.shape_line("\u{f0e7} 15%", &config.theme.font, 12.0, false, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }

        // Discharging above warn_below -> " <pct>%" in primary text color.
        bar.set_dbus_snapshot(Arc::new(DbusSnapshot {
            battery: BatteryState {
                is_present: true,
                percentage: 21.0,
                status: BatteryStatus::Discharging,
                ..Default::default()
            },
            ..Default::default()
        }));
        bar.layout(&config, &battery_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { color, shaped, .. } => {
                assert_eq!(*color, config.theme.text);
                let expected =
                    text.shape_line("\u{f240} 21%", &config.theme.font, 12.0, false, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }

        // Discharging at or below warn_below -> " <pct>%" in theme.danger.
        bar.set_dbus_snapshot(Arc::new(DbusSnapshot {
            battery: BatteryState {
                is_present: true,
                percentage: 20.0,
                status: BatteryStatus::Discharging,
                ..Default::default()
            },
            ..Default::default()
        }));
        bar.layout(&config, &battery_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { color, shaped, .. } => {
                assert_eq!(*color, config.theme.danger);
                let expected =
                    text.shape_line("\u{f240} 20%", &config.theme.font, 12.0, false, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }

        // Verify Nerd Font icons for Clock and ControlCenter as well.
        let (clock_label, _, _) = module_text_spec(
            &BarModule::Clock { format: "%H:%M".to_string() },
            &config,
            &tema,
            None,
            &TelemetrySnapshot::default(),
            &AudioState::default(),
            &DbusSnapshot::default(),
            None,
        )
        .expect("Clock label");
        assert!(clock_label.starts_with("\u{f0954} "));
        assert_eq!(
            module_text_spec(
                &BarModule::ControlCenter,
                &config,
                &tema,
                None,
                &TelemetrySnapshot::default(),
                &AudioState::default(),
                &DbusSnapshot::default(),
                None,
            ),
            Some(("\u{f035c}".to_string(), config.theme.text, false))
        );
    }

    #[test]
    fn bar_view_renders_mpris_media_title() {
        use crate::mpris::MediaState;

        let config = ShellConfig::default();
        let default_bar_cfg = config.bar_for_output(Some("eDP-1"));
        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        // Idle Media is auto-hidden in default config and standalone Media bar.
        bar.layout(&config, &default_bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 5);

        let mut media_only_cfg = default_bar_cfg.clone();
        media_only_cfg.left.clear();
        media_only_cfg.center = vec![BarModule::Media];
        media_only_cfg.right.clear();

        bar.layout(&config, &media_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert!(bar.last_layout().hit_rects.is_empty());
        assert!(bar.last_layout().draw_ops.is_empty());

        // Playing track renders fallback glyph + "artist — title" in theme.text and registers media hit id.
        bar.set_dbus_snapshot(Arc::new(DbusSnapshot {
            media: MediaState {
                player_name: Some("org.mpris.MediaPlayer2.mpv".into()),
                title: "Nightcall".into(),
                artist: "Kavinsky".into(),
                art_url: None,
                status: PlaybackStatus::Playing,
                ..MediaState::default()
            },
            ..Default::default()
        }));
        bar.layout(&config, &default_bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 6);
        let default_media_id = bar.last_layout().hit_rects[1].id;
        assert!(bar.is_media_hit(default_media_id));
        assert!(!bar.is_media_hit(bar.last_layout().hit_rects[0].id));

        bar.layout(&config, &media_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 1);
        let media_hit = bar.last_layout().hit_rects[0].id;
        let media_rect = bar.last_layout().hit_rects[0].rect;
        assert!(bar.is_media_hit(media_hit));
        assert_eq!(bar.media_pill_center_x(), Some(media_rect.x + media_rect.width * 0.5));
        assert!(bar.media_art_rect().is_none());
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { color, shaped, .. } => {
                assert_eq!(*color, config.theme.highlight);
                let expected = text.shape_line(
                    player_icon_glyph(Some("org.mpris.MediaPlayer2.mpv")),
                    &config.theme.font,
                    12.0,
                    false,
                    None,
                );
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected player glyph Text op, got {other:?}"),
        }
        match &bar.last_layout().draw_ops[2] {
            DrawOp::Text { color, shaped, .. } => {
                assert_eq!(*color, config.theme.text);
                let expected =
                    text.shape_line("Kavinsky — Nightcall", &config.theme.font, 12.0, false, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected title Text op, got {other:?}"),
        }

        // When album art texture is available, reserves an 18x18 art rect (stripped from hit_rects).
        bar.set_has_media_art(true);
        bar.layout(&config, &media_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 1);
        let art_rect = bar.media_art_rect().expect("media art rect");
        assert!((art_rect.width - 18.0).abs() < 0.5);
        assert!((art_rect.height - 18.0).abs() < 0.5);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { color, shaped, .. } => {
                assert_eq!(*color, config.theme.text);
                let expected =
                    text.shape_line("Kavinsky — Nightcall", &config.theme.font, 12.0, false, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected title Text op, got {other:?}"),
        }
        bar.set_has_media_art(false);

        // Paused long track truncates to 36 chars in theme.muted and dims glyph to theme.muted.
        let long_media = MediaState {
            player_name: Some("org.mpris.MediaPlayer2.spotify".into()),
            title: "A Very Long Song Title That Exceeds Thirty Six Characters".into(),
            artist: "The Band".into(),
            art_url: None,
            status: PlaybackStatus::Paused,
            ..MediaState::default()
        };
        let expected_label = format_media_label(&long_media, 36);
        assert_eq!(expected_label.chars().count(), 36);
        bar.set_dbus_snapshot(Arc::new(DbusSnapshot { media: long_media, ..Default::default() }));
        bar.layout(&config, &media_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { color, .. } => assert_eq!(*color, config.theme.muted),
            other => panic!("expected muted player glyph Text op, got {other:?}"),
        }
        match &bar.last_layout().draw_ops[2] {
            DrawOp::Text { color, shaped, .. } => {
                assert_eq!(*color, config.theme.muted);
                let expected =
                    text.shape_line(&expected_label, &config.theme.font, 12.0, false, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected muted title Text op, got {other:?}"),
        }

        // Stopped track auto-hides completely even if has_media_art is true.
        bar.set_has_media_art(true);
        bar.set_dbus_snapshot(Arc::new(DbusSnapshot {
            media: MediaState {
                player_name: Some("org.mpris.MediaPlayer2.mpv".into()),
                title: "Nightcall".into(),
                artist: String::new(),
                art_url: None,
                status: PlaybackStatus::Stopped,
                ..MediaState::default()
            },
            ..Default::default()
        }));
        bar.layout(&config, &media_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert!(bar.last_layout().hit_rects.is_empty());
        assert!(bar.last_layout().draw_ops.is_empty());
        assert!(!bar.is_media_hit(media_hit));
        assert!(bar.media_art_rect().is_none());
        assert_eq!(bar.media_pill_center_x(), None);

        // Rebuilding without Media clears media_hit_ids.
        media_only_cfg.center.clear();
        media_only_cfg.right = vec![BarModule::Clock { format: "%H:%M".to_string() }];
        bar.layout(&config, &media_only_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert!(!bar.is_media_hit(media_hit));
    }

    #[test]
    fn bar_view_hides_empty_tray_and_renders_visible_tray_items() {
        use crate::tray::TrayState;

        let config = ShellConfig::default();
        let mut tray_cfg = config.bar_for_output(Some("eDP-1"));
        tray_cfg.left =
            vec![BarModule::Tray, BarModule::Pill { spacing: 6, children: vec![BarModule::Tray] }];
        tray_cfg.center.clear();
        tray_cfg.right.clear();

        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        // Empty tray -> omitted completely (no hit_rects, no draw_ops, no tray_icon_rects).
        bar.layout(&config, &tray_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert!(bar.last_layout().hit_rects.is_empty());
        assert!(bar.last_layout().draw_ops.is_empty());
        assert!(bar.tray_icon_rects().is_empty());

        // Passive-only tray items -> still omitted completely.
        bar.set_dbus_snapshot(Arc::new(DbusSnapshot {
            tray: Arc::new(TrayState {
                items: vec![TrayItem {
                    service: ":1.10/StatusNotifierItem".into(),
                    bus_name: ":1.10".into(),
                    object_path: "/StatusNotifierItem".into(),
                    id: "hidden".into(),
                    title: "Hidden".into(),
                    icon_name: String::new(),
                    icon_theme_path: None,
                    icon_pixmap: Some((2, 2, vec![255; 16])),
                    menu_path: None,
                    passive: true,
                }],
                open_menu: None,
            }),
            ..Default::default()
        }));
        bar.layout(&config, &tray_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert!(bar.last_layout().hit_rects.is_empty());
        assert!(bar.last_layout().draw_ops.is_empty());
        assert!(bar.tray_icon_rects().is_empty());

        // Mix of icon-backed, monogram-fallback, and passive items on standalone Tray bar.
        tray_cfg.left = vec![BarModule::Tray];
        bar.set_dbus_snapshot(Arc::new(DbusSnapshot {
            tray: Arc::new(TrayState {
                items: vec![
                    TrayItem {
                        service: ":1.10/StatusNotifierItem".into(),
                        bus_name: ":1.10".into(),
                        object_path: "/StatusNotifierItem".into(),
                        id: "hidden".into(),
                        title: "Hidden".into(),
                        icon_name: String::new(),
                        icon_theme_path: None,
                        icon_pixmap: Some((2, 2, vec![255; 16])),
                        menu_path: None,
                        passive: true,
                    },
                    TrayItem {
                        service: ":1.20/org/ayatana/NotificationItem/nm".into(),
                        bus_name: ":1.20".into(),
                        object_path: "/org/ayatana/NotificationItem/nm".into(),
                        id: "nm-applet".into(),
                        title: "NetworkManager".into(),
                        icon_name: "network-wireless".into(),
                        icon_theme_path: None,
                        icon_pixmap: Some((2, 2, vec![255; 16])),
                        menu_path: Some("/org/ayatana/NotificationItem/nm/Menu".into()),
                        passive: false,
                    },
                    TrayItem {
                        service: ":1.30/StatusNotifierItem".into(),
                        bus_name: ":1.30".into(),
                        object_path: "/StatusNotifierItem".into(),
                        id: "blueman".into(),
                        title: "Bluetooth".into(),
                        icon_name: String::new(),
                        icon_theme_path: None,
                        icon_pixmap: None,
                        menu_path: None,
                        passive: false,
                    },
                ],
                open_menu: None,
            }),
            ..Default::default()
        }));
        bar.layout(&config, &tray_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        let out = bar.last_layout();

        // Only the 2 non-passive items produce hit_rects (sentinel HitIds are stripped).
        assert_eq!(out.hit_rects.len(), 2);
        let hit0 = out.hit_rects[0].id;
        let hit1 = out.hit_rects[1].id;
        assert_eq!(bar.tray_item_for_hit(hit0).map(|i| i.id.as_str()), Some("nm-applet"));
        assert_eq!(bar.tray_item_for_hit(hit1).map(|i| i.id.as_str()), Some("blueman"));
        assert_eq!(bar.tray_item_for_hit(HitId(999_999)), None);

        // One icon rect extracted for nm-applet; blueman falls back to a DrawOp::Text monogram.
        assert_eq!(bar.tray_icon_rects().len(), 1);
        assert_eq!(bar.tray_icon_rects()[0].1, ":1.20/org/ayatana/NotificationItem/nm");
        assert!(bar.tray_icon_rects()[0].0.width > 0.0);
        assert!(bar.tray_icon_rects()[0].0.height > 0.0);
        assert_eq!(
            out.draw_ops
                .iter()
                .filter(|op| matches!(op, DrawOp::Text { .. }))
                .count(),
            1
        );

        // Clearing tray items removes hits and icon rects.
        bar.set_dbus_snapshot(Arc::new(DbusSnapshot::default()));
        bar.layout(&config, &tray_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert!(bar.last_layout().hit_rects.is_empty());
        assert!(bar.tray_icon_rects().is_empty());
        assert_eq!(bar.tray_item_for_hit(hit0), None);
    }

    #[test]
    fn bar_view_positions_pills_with_asymmetric_edge_padding() {
        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left = vec![BarModule::Title];
        bar_cfg.center.clear();
        bar_cfg.right.clear();

        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        bar_cfg.position = BarPosition::Bottom;
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        let bottom_pill = bar.last_layout().hit_rects[0].rect;
        assert_eq!(bottom_pill.y, 0.0);
        assert_eq!(bottom_pill.height, 30.0);

        bar_cfg.position = BarPosition::Top;
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        let top_pill = bar.last_layout().hit_rects[0].rect;
        assert_eq!(top_pill.y, 8.0);
        assert_eq!(top_pill.height, 30.0);

        bar_cfg.position = BarPosition::Bottom;
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 2560.0, 76.0, 2.0, &mut text);
        let scaled_bottom = bar.last_layout().hit_rects[0].rect;
        assert_eq!(scaled_bottom.y, 0.0);
        assert_eq!(scaled_bottom.height, 60.0);

        bar_cfg.position = BarPosition::Top;
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 2560.0, 76.0, 2.0, &mut text);
        let scaled_top = bar.last_layout().hit_rects[0].rect;
        assert_eq!(scaled_top.y, 16.0);
        assert_eq!(scaled_top.height, 60.0);
    }

    #[test]
    fn bar_view_title_shows_x11_badge_only_when_xwayland_is_true() {
        use crate::ui::layout::fade_rgba;

        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left = vec![BarModule::Title];
        bar_cfg.center.clear();
        bar_cfg.right.clear();

        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        let wayland_win = make_window("Alacritty", "Alacritty");
        let wayland_tema = TemaState {
            focused_window: Some(wayland_win.clone()),
            windows: vec![wayland_win],
            ..Default::default()
        };
        bar.layout(&config, &bar_cfg, "eDP-1", &wayland_tema, 1280.0, 38.0, 1.0, &mut text);
        // Outer pill RoundedRect + title Text only (no X11 badge).
        assert_eq!(bar.last_layout().draw_ops.len(), 2);

        let mut xw_win = make_window("XTerm", "XTerm");
        xw_win.id = 2;
        xw_win.xwayland = true;
        let xw_tema = TemaState {
            focused_window: Some(xw_win.clone()),
            windows: vec![xw_win.clone()],
            ..Default::default()
        };
        bar.layout(&config, &bar_cfg, "eDP-1", &xw_tema, 1280.0, 38.0, 1.0, &mut text);
        // Outer pill + X11 badge RoundedRect + X11 Text + title Text.
        assert_eq!(bar.last_layout().draw_ops.len(), 4);

        let expected_x11 = text.shape_line("X11", &config.theme.font, 9.5, true, None);
        assert!(matches!(
            &bar.last_layout().draw_ops[1],
            DrawOp::RoundedRect { style, .. }
                if style.fill == fade_rgba(config.theme.accent, 0.35)
                    && style.border_color == config.theme.accent
                    && (style.radius - 4.0).abs() < 1e-3
                    && (style.border_width - 1.0).abs() < 1e-3
        ));
        assert!(matches!(
            &bar.last_layout().draw_ops[2],
            DrawOp::Text { shaped, color, .. }
                if *color == config.theme.secondary_text
                    && (shaped.width - expected_x11.width).abs() < 1e-3
        ));

        // Cached last_focused_window preserves the X11 badge while popup drops focus.
        let popup_tema = TemaState {
            focused_window: None,
            windows: vec![xw_win],
            ..Default::default()
        };
        bar.layout(&config, &bar_cfg, "eDP-1", &popup_tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().draw_ops.len(), 4);

        // Once the window closes, fallback "Desktop" has no X11 badge.
        bar.layout(&config, &bar_cfg, "eDP-1", &TemaState::default(), 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().draw_ops.len(), 2);
    }

    #[test]
    fn bar_drives_module_hidden_when_empty_and_clickable_when_drive_present() {
        use crate::storage::{RemovableDrive, StorageState};

        let make_drive = |idx: usize| RemovableDrive {
            object_path: format!("/org/freedesktop/UDisks2/drives/usb{idx}"),
            vendor: "SanDisk".into(),
            model: format!("Ultra {idx}"),
            connection_bus: "usb".into(),
            removable: true,
            media_removable: true,
            ejectable: true,
            can_power_off: true,
            optical: false,
            size_bytes: 32_000_000_000,
        };

        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left.clear();
        bar_cfg.center.clear();
        bar_cfg.right = vec![BarModule::Drives];

        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        // Empty storage state hides the pill completely.
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert!(bar.last_layout().hit_rects.is_empty());
        assert!(bar.last_layout().draw_ops.is_empty());

        // One removable drive renders the USB icon pill with BarAction::ToggleDrives.
        bar.set_dbus_snapshot(Arc::new(DbusSnapshot {
            storage: Arc::new(StorageState { drives: vec![make_drive(0)], ..Default::default() }),
            ..Default::default()
        }));
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 1);
        assert_eq!(
            bar.action_for_hit(bar.last_layout().hit_rects[0].id),
            Some(BarAction::ToggleDrives)
        );
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { color, shaped, .. } => {
                assert_eq!(*color, config.theme.highlight);
                let expected = text.shape_line("\u{f287}", &config.theme.font, 12.0, false, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }

        // Two removable drives render the icon + count label.
        bar.set_dbus_snapshot(Arc::new(DbusSnapshot {
            storage: Arc::new(StorageState {
                drives: vec![make_drive(0), make_drive(1)],
                ..Default::default()
            }),
            ..Default::default()
        }));
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 1);
        assert_eq!(
            bar.action_for_hit(bar.last_layout().hit_rects[0].id),
            Some(BarAction::ToggleDrives)
        );
        match &bar.last_layout().draw_ops[1] {
            DrawOp::Text { color, shaped, .. } => {
                assert_eq!(*color, config.theme.highlight);
                let expected = text.shape_line("\u{f287} 2", &config.theme.font, 12.0, false, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }
    }

    #[test]
    fn bar_shows_recording_pill_with_timer_and_stop_action() {
        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left.clear();
        bar_cfg.center.clear();
        bar_cfg.right = vec![BarModule::ControlCenter];

        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        // Idle: only ControlCenter pill.
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 1);
        assert_eq!(
            bar.action_for_hit(bar.last_layout().hit_rects[0].id),
            Some(BarAction::ToggleControlCenter)
        );

        // Active recording at 65_000 ms -> "01:05" + bright danger dot, prepended before ControlCenter.
        bar.set_recording_elapsed(Some(Duration::from_millis(65_000)));
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 2);
        let rec_hr = &bar.last_layout().hit_rects[0];
        let cc_hr = &bar.last_layout().hit_rects[1];
        assert!(rec_hr.rect.x < cc_hr.rect.x, "recording pill should precede right modules");
        assert_eq!(bar.action_for_hit(rec_hr.id), Some(BarAction::StopRecording));
        assert_eq!(bar.action_for_hit(cc_hr.id), Some(BarAction::ToggleControlCenter));

        match &bar.last_layout().draw_ops[1] {
            DrawOp::RoundedRect { style, .. } => assert_eq!(style.fill, config.theme.danger),
            other => panic!("expected pulsing dot RoundedRect, got {other:?}"),
        }
        match &bar.last_layout().draw_ops[2] {
            DrawOp::Text { shaped, color, .. } => {
                assert_eq!(*color, config.theme.text);
                let expected = text.shape_line("01:05", &config.theme.font, 12.0, true, None);
                assert!((shaped.width - expected.width).abs() < 1e-3);
            }
            other => panic!("expected timer Text op, got {other:?}"),
        }

        // Odd 500ms half-second -> dim danger dot.
        bar.set_recording_elapsed(Some(Duration::from_millis(65_500)));
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        match &bar.last_layout().draw_ops[1] {
            DrawOp::RoundedRect { style, .. } => {
                assert_eq!(style.fill, fade_rgba(config.theme.danger, 0.35));
            }
            other => panic!("expected dimmed pulsing dot RoundedRect, got {other:?}"),
        }

        // Clearing recording elapsed removes the pill.
        bar.set_recording_elapsed(None);
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 1);
        assert_eq!(
            bar.action_for_hit(bar.last_layout().hit_rects[0].id),
            Some(BarAction::ToggleControlCenter)
        );
    }

    #[test]
    fn bar_clock_pill_emits_toggle_calendar_and_reports_center_x() {
        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left.clear();
        bar_cfg.center.clear();
        bar_cfg.right = vec![BarModule::Clock { format: "%H:%M".to_string() }];

        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);

        let out = bar.last_layout();
        assert_eq!(out.hit_rects.len(), 1);
        assert_eq!(bar.action_for_hit(out.hit_rects[0].id), Some(BarAction::ToggleCalendar));
        let clock_rect = out.hit_rects[0].rect;
        assert_eq!(bar.clock_pill_center_x(), Some(clock_rect.x + clock_rect.width * 0.5));

        // Nested inside BarModule::Pill also maps to ToggleCalendar and reports center X.
        bar_cfg.right = vec![BarModule::Pill {
            spacing: 8,
            children: vec![BarModule::Clock { format: "%H:%M".to_string() }],
        }];
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 2.0, &mut text);
        let out = bar.last_layout();
        assert_eq!(out.hit_rects.len(), 1);
        assert_eq!(bar.action_for_hit(out.hit_rects[0].id), Some(BarAction::ToggleCalendar));
        let pill_rect = out.hit_rects[0].rect;
        assert_eq!(bar.clock_pill_center_x(), Some(pill_rect.x + pill_rect.width * 0.5));

        // Removing Clock clears clock_pill_center_x().
        bar_cfg.right = vec![BarModule::Title];
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.clock_pill_center_x(), None);
    }

    #[test]
    fn bar_clock_pill_includes_weather_badge_when_enabled() {
        use crate::{
            config::TemperatureUnit,
            weather::{WeatherData, WeatherSnapshot},
        };

        let mut config = ShellConfig::default();
        config.weather.enabled = true;
        config.weather.show_in_bar = true;
        config.weather.temperature_unit = TemperatureUnit::Celsius;

        let tema = TemaState::default();
        let stats = TelemetrySnapshot::default();
        let audio = AudioState::default();
        let dbus = DbusSnapshot::default();

        let snap = WeatherSnapshot {
            data: Some(WeatherData {
                location_name: "Berlin".to_string(),
                latitude: 52.52,
                longitude: 13.405,
                temp_c: 21.4,
                feels_like_c: 20.8,
                temp_max_c: 24.0,
                temp_min_c: 14.0,
                wind_kmh: 12.0,
                humidity_pct: 50,
                weather_code: 0,
                is_day: true,
                daily: Vec::new(),
                fetched_at_unix: 1_776_643_200,
            }),
            loading: false,
            last_error: None,
        };

        let (label, color, bold) = module_text_spec(
            &BarModule::Clock { format: "%H:%M".to_string() },
            &config,
            &tema,
            None,
            &stats,
            &audio,
            &dbus,
            Some(&snap),
        )
        .expect("Clock label with weather");
        assert!(label.starts_with("\u{f0599} 21°C  \u{f0954} "), "got: {label:?}");
        assert_eq!(color, config.theme.text);
        assert!(bold);

        // Disabled `show_in_bar` omits the badge.
        config.weather.show_in_bar = false;
        let (no_badge_label, _, _) = module_text_spec(
            &BarModule::Clock { format: "%H:%M".to_string() },
            &config,
            &tema,
            None,
            &stats,
            &audio,
            &dbus,
            Some(&snap),
        )
        .expect("Clock label without badge");
        assert!(no_badge_label.starts_with("\u{f0954} "), "got: {no_badge_label:?}");

        // BarView::set_weather renders badge inside the single ToggleCalendar pill & keeps anchor intact.
        config.weather.show_in_bar = true;
        config.weather.temperature_unit = TemperatureUnit::Fahrenheit;
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left.clear();
        bar_cfg.center.clear();
        bar_cfg.right = vec![BarModule::Clock { format: "%H:%M".to_string() }];

        let mut text = TextEngine::new();
        let mut bar = BarView::new();
        bar.set_weather(Some(Arc::new(snap)));
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);

        let out = bar.last_layout();
        assert_eq!(out.hit_rects.len(), 1);
        let hit_id = out.hit_rects[0].id;
        let rect = out.hit_rects[0].rect;
        assert_eq!(bar.action_for_hit(hit_id), Some(BarAction::ToggleCalendar));
        assert_eq!(bar.clock_pill_center_x(), Some(rect.x + rect.width * 0.5));
        match &out.draw_ops[1] {
            DrawOp::Text { shaped, color, .. } => {
                assert_eq!(*color, config.theme.text);
                let expected_str = format!(
                    "\u{f0599} 71°F  \u{f0954} {}",
                    crate::clock::format_local_time("%H:%M")
                );
                let expected = text.shape_line(&expected_str, &config.theme.font, 12.0, true, None);
                assert_eq!(shaped.width, expected.width);
            }
            other => panic!("expected Text op, got {other:?}"),
        }
    }

    #[test]
    fn monocle_indicator_pill_appears_only_when_active_workspace_is_monocle() {
        assert_eq!(monocle_badge_label(1, 3), "M 1/3");
        assert_eq!(monocle_badge_label(0, 0), "M");

        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left = vec![BarModule::Workspaces {
            count: Some(3),
            preview_enabled: false,
            preview_live: false,
            card_width: 248,
        }];
        bar_cfg.center.clear();
        bar_cfg.right.clear();

        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        // Active workspace is not monocle (even if another output's active workspace is) -> no MonocleIndicator.
        let mut other_monocle = make_workspace(2, &["HDMI-A-1"], true, true, 2);
        other_monocle.monocle = true;
        other_monocle.monocle_index = 1;
        other_monocle.monocle_count = 2;
        let tema_no_monocle = TemaState {
            workspaces: vec![make_workspace(1, &["eDP-1"], true, false, 1), other_monocle],
            ..Default::default()
        };
        bar.layout(&config, &bar_cfg, "eDP-1", &tema_no_monocle, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 3);
        assert!(bar
            .last_layout()
            .hit_rects
            .iter()
            .all(|hr| bar.action_for_hit(hr.id) != Some(BarAction::MonocleIndicator)));

        // Active workspace on eDP-1 enters monocle with 3 windows -> MonocleIndicator pill appended.
        let mut active_monocle = make_workspace(1, &["eDP-1"], true, true, 3);
        active_monocle.monocle = true;
        active_monocle.monocle_index = 1;
        active_monocle.monocle_count = 3;
        let tema_monocle = TemaState {
            workspaces: vec![active_monocle.clone()],
            ..Default::default()
        };
        bar.layout(&config, &bar_cfg, "eDP-1", &tema_monocle, 1280.0, 38.0, 1.0, &mut text);
        let out = bar.last_layout();
        assert_eq!(out.hit_rects.len(), 4);
        assert_eq!(bar.action_for_hit(out.hit_rects[3].id), Some(BarAction::MonocleIndicator));

        let last_rect = out
            .draw_ops
            .iter()
            .rev()
            .find_map(|op| match op {
                DrawOp::RoundedRect { style, .. } => Some(style),
                _ => None,
            })
            .expect("monocle pill RoundedRect");
        assert_eq!(last_rect.border_color, config.theme.highlight);

        let expected_1_3 = text.shape_line("M 1/3", &config.theme.font, 12.0, true, None);
        let last_text = out
            .draw_ops
            .iter()
            .rev()
            .find_map(|op| match op {
                DrawOp::Text { shaped, color, .. } => Some((shaped, *color)),
                _ => None,
            })
            .expect("monocle pill Text");
        assert_eq!(last_text.1, config.theme.highlight);
        assert!((last_text.0.width - expected_1_3.width).abs() < 1e-3);

        // Empty monocle workspace renders "M".
        active_monocle.windows = 0;
        active_monocle.monocle_index = 0;
        active_monocle.monocle_count = 0;
        let tema_empty_monocle =
            TemaState { workspaces: vec![active_monocle], ..Default::default() };
        bar.layout(&config, &bar_cfg, "eDP-1", &tema_empty_monocle, 1280.0, 38.0, 1.0, &mut text);
        let expected_m = text.shape_line("M", &config.theme.font, 12.0, true, None);
        let last_text = bar
            .last_layout()
            .draw_ops
            .iter()
            .rev()
            .find_map(|op| match op {
                DrawOp::Text { shaped, color, .. } => Some((shaped, *color)),
                _ => None,
            })
            .expect("empty monocle pill Text");
        assert_eq!(last_text.1, config.theme.highlight);
        assert!((last_text.0.width - expected_m.width).abs() < 1e-3);
    }

    #[test]
    fn bar_center_section_is_pinned_to_geometric_screen_center_with_asymmetric_sides() {
        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left = vec![BarModule::Tray, BarModule::Title];
        bar_cfg.center = vec![BarModule::Workspaces {
            count: Some(4),
            preview_enabled: false,
            preview_live: false,
            card_width: 248,
        }];
        bar_cfg.right = vec![
            BarModule::Stats {
                interval_ms: None,
                quantize: true,
                show_cpu: true,
                show_memory: true,
                show_temp: true,
                show_net: true,
            },
            BarModule::Audio { step: 3 },
            BarModule::Clock { format: "%H:%M".to_string() },
            BarModule::ControlCenter,
        ];

        let workspaces = vec![
            make_workspace(1, &["eDP-1"], true, true, 1),
            make_workspace(2, &["eDP-1"], false, false, 1),
            make_workspace(3, &["eDP-1"], false, false, 0),
            make_workspace(4, &["eDP-1"], false, false, 0),
        ];

        let mut tema = TemaState {
            workspaces: workspaces.clone(),
            focused_window: Some(make_window("Short", "app.test")),
            ..Default::default()
        };

        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        let ws_midpoint = |bar: &BarView| -> f32 {
            let mut min_x = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            for hr in &bar.last_layout().hit_rects {
                if matches!(bar.action_for_hit(hr.id), Some(BarAction::SwitchWorkspace(_))) {
                    min_x = min_x.min(hr.rect.x);
                    max_x = max_x.max(hr.rect.x + hr.rect.width);
                }
            }
            assert!(min_x.is_finite() && max_x.is_finite(), "expected workspace hit rects");
            (min_x + max_x) * 0.5
        };

        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 2560.0, 38.0, 1.0, &mut text);
        let mid_short = ws_midpoint(&bar);
        assert!(
            (mid_short - 1280.0).abs() <= 1.0,
            "expected centered workspaces midpoint near 1280.0, got {mid_short}"
        );

        tema.focused_window = Some(make_window(
            "A much longer focused window title that widens the left section",
            "app.test",
        ));
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 2560.0, 38.0, 1.0, &mut text);
        let mid_long = ws_midpoint(&bar);
        assert!(
            (mid_long - 1280.0).abs() <= 1.0,
            "expected centered workspaces midpoint near 1280.0 after title change, got {mid_long}"
        );
    }

    #[test]
    fn bar_empty_center_preserves_left_and_right_edge_alignment() {
        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left = vec![BarModule::Workspaces {
            count: Some(3),
            preview_enabled: false,
            preview_live: false,
            card_width: 248,
        }];
        bar_cfg.center.clear();
        bar_cfg.right = vec![BarModule::Clock { format: "%H:%M".to_string() }];

        let tema = TemaState {
            workspaces: vec![make_workspace(1, &["eDP-1"], true, true, 1)],
            ..Default::default()
        };

        let mut text = TextEngine::new();
        let mut bar = BarView::new();
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        let out = bar.last_layout();

        let ws_pill_rect = out
            .draw_ops
            .iter()
            .find_map(|op| match op {
                DrawOp::RoundedRect { rect, .. } => Some(*rect),
                _ => None,
            })
            .expect("workspaces pill RoundedRect");
        assert!(
            (ws_pill_rect.x - 12.0).abs() <= 1.0,
            "expected workspaces pill near x=12.0, got {}",
            ws_pill_rect.x
        );

        let clock_rect = out
            .hit_rects
            .iter()
            .find_map(|hr| {
                (bar.action_for_hit(hr.id) == Some(BarAction::ToggleCalendar)).then_some(hr.rect)
            })
            .expect("clock pill hit rect");
        let clock_right = clock_rect.x + clock_rect.width;
        assert!(
            (clock_right - 1268.0).abs() <= 1.0,
            "expected clock pill right edge near 1268.0, got {clock_right}"
        );
    }

    #[test]
    fn systemd_health_pill_hidden_when_healthy_and_shown_when_degraded_or_critical() {
        use crate::systemd_health::{FailedSystemdUnit, SystemdManagerState, SystemdScope};

        let config = ShellConfig::default();
        let mut bar_cfg = config.bar_for_output(Some("eDP-1"));
        bar_cfg.left.clear();
        bar_cfg.center.clear();
        bar_cfg.right = vec![BarModule::ControlCenter];

        let tema = TemaState::default();
        let mut text = TextEngine::new();
        let mut bar = BarView::new();

        // Healthy: no systemd pill, only ControlCenter.
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 1);
        assert_eq!(bar.systemd_pill_center_x(), None);

        // Starting: blue highlight pill with "starting" label.
        let mut snap = DbusSnapshot::default();
        snap.systemd_health_mut().system_state = SystemdManagerState::Starting;
        bar.set_dbus_snapshot(Arc::new(snap.clone()));
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 2);
        let sys_hr = &bar.last_layout().hit_rects[0];
        assert_eq!(bar.action_for_hit(sys_hr.id), Some(BarAction::ToggleSystemdHealth));
        assert_eq!(bar.systemd_pill_center_x(), Some(sys_hr.rect.x + sys_hr.rect.width * 0.5));
        match &bar.last_layout().draw_ops[0] {
            DrawOp::RoundedRect { style, .. } => {
                assert_eq!(style.border_color, config.theme.highlight)
            }
            other => panic!("expected RoundedRect, got {other:?}"),
        }

        // Degraded with 2 failed units: amber pill preceding ControlCenter.
        snap.systemd_health_mut().system_state = SystemdManagerState::Degraded;
        snap.systemd_health_mut().failed_units = vec![
            FailedSystemdUnit {
                scope: SystemdScope::System,
                name: "foo.service".into(),
                description: "Foo".into(),
                sub_state: "failed".into(),
            },
            FailedSystemdUnit {
                scope: SystemdScope::User,
                name: "bar.service".into(),
                description: "Bar".into(),
                sub_state: "failed".into(),
            },
        ];
        bar.set_dbus_snapshot(Arc::new(snap.clone()));
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(bar.last_layout().hit_rects.len(), 2);
        assert_eq!(
            bar.action_for_hit(bar.last_layout().hit_rects[0].id),
            Some(BarAction::ToggleSystemdHealth)
        );
        match &bar.last_layout().draw_ops[0] {
            DrawOp::RoundedRect { style, .. } => {
                assert_eq!(style.border_color, Rgba::rgb(245, 169, 58));
            }
            other => panic!("expected RoundedRect, got {other:?}"),
        }

        // Critical (Maintenance): danger pill.
        snap.systemd_health_mut().system_state = SystemdManagerState::Maintenance;
        bar.set_dbus_snapshot(Arc::new(snap));
        bar.layout(&config, &bar_cfg, "eDP-1", &tema, 1280.0, 38.0, 1.0, &mut text);
        assert_eq!(
            bar.action_for_hit(bar.last_layout().hit_rects[0].id),
            Some(BarAction::ToggleSystemdHealth)
        );
        match &bar.last_layout().draw_ops[0] {
            DrawOp::RoundedRect { style, .. } => {
                assert_eq!(style.border_color, config.theme.danger)
            }
            other => panic!("expected RoundedRect, got {other:?}"),
        }
    }

    #[test]
    fn bar_stats_quantizer_stabilizes_idle_noise_and_bypasses_hysteresis_on_alerts() {
        let mut q = BarStatsQuantizer::default();

        // CPU: <5% quiet floor, 6.0% exit hysteresis, 4.0% re-entry hysteresis.
        assert_eq!(q.update_cpu(1.2, ResourceSeverity::Normal), "\u{f4bc}  <5%");
        assert_eq!(q.update_cpu(4.9, ResourceSeverity::Normal), "\u{f4bc}  <5%");
        assert_eq!(q.update_cpu(5.9, ResourceSeverity::Normal), "\u{f4bc}  <5%");
        assert_eq!(q.update_cpu(6.0, ResourceSeverity::Normal), "\u{f4bc}   5%");
        assert_eq!(q.update_cpu(4.1, ResourceSeverity::Normal), "\u{f4bc}   5%");
        assert_eq!(q.update_cpu(8.4, ResourceSeverity::Normal), "\u{f4bc}   5%");
        assert_eq!(q.update_cpu(8.5, ResourceSeverity::Normal), "\u{f4bc}  10%");
        assert_eq!(q.update_cpu(13.4, ResourceSeverity::Normal), "\u{f4bc}  10%");
        assert_eq!(q.update_cpu(13.5, ResourceSeverity::Normal), "\u{f4bc}  15%");
        assert_eq!(q.update_cpu(18.5, ResourceSeverity::Normal), "\u{f4bc}  20%");
        assert_eq!(q.update_cpu(21.9, ResourceSeverity::Normal), "\u{f4bc}  20%");
        assert_eq!(q.update_cpu(22.0, ResourceSeverity::Normal), "\u{f4bc}  22%");
        assert_eq!(q.update_cpu(23.9, ResourceSeverity::Normal), "\u{f4bc}  22%");
        assert_eq!(q.update_cpu(24.0, ResourceSeverity::Normal), "\u{f4bc}  24%");
        assert_eq!(q.update_cpu(18.5, ResourceSeverity::Normal), "\u{f4bc}  20%");
        assert_eq!(q.update_cpu(3.9, ResourceSeverity::Normal), "\u{f4bc}  <5%");

        // Alert severity bypasses hysteresis immediately with exact percentage.
        assert_eq!(q.update_cpu(22.4, ResourceSeverity::Warning), "\u{f4bc}  22%");
        assert_eq!(q.update_cpu(23.1, ResourceSeverity::Critical), "\u{f4bc}  23%");
        assert_eq!(q.update_cpu(2.0, ResourceSeverity::Normal), "\u{f4bc}  <5%");

        // Temp: ±2°C hysteresis, immediate update on Warning/Critical, None clears state.
        assert_eq!(
            q.update_temp(Some(45.2), ResourceSeverity::Normal),
            Some("\u{f2c9}  45°C".into())
        );
        assert_eq!(
            q.update_temp(Some(46.9), ResourceSeverity::Normal),
            Some("\u{f2c9}  45°C".into())
        );
        assert_eq!(
            q.update_temp(Some(47.0), ResourceSeverity::Normal),
            Some("\u{f2c9}  47°C".into())
        );
        assert_eq!(
            q.update_temp(Some(47.6), ResourceSeverity::Warning),
            Some("\u{f2c9}  48°C".into())
        );
        assert_eq!(q.update_temp(None, ResourceSeverity::Normal), None);
        assert_eq!(
            q.update_temp(Some(41.0), ResourceSeverity::Normal),
            Some("\u{f2c9}  41°C".into())
        );

        // Net: 20% upward/downward bucket hysteresis + multi-bucket downward jumps + >=10% exact.
        assert_eq!(q.update_net(500, 9_999), "↓ <10K ↑ <10K");
        assert_eq!(q.update_net(11_999, 11_999), "↓ <10K ↑ <10K");
        assert_eq!(q.update_net(11_999, 12_000), "↓ <10K ↑ <50K");
        assert_eq!(q.update_net(12_000, 8_000), "↓ <50K ↑ <50K");
        assert_eq!(q.update_net(59_999, 7_999), "↓ <50K ↑ <10K");
        assert_eq!(q.update_net(60_000, 600_000), "↓<500K ↑  <1M");
        assert_eq!(q.update_net(1_200_000, 1_500_000), "↓1.2M/s ↑1.5M/s");
        assert_eq!(q.update_net(1_280_000, 1_640_000), "↓1.2M/s ↑1.5M/s");
        assert_eq!(q.update_net(1_320_000, 1_660_000), "↓1.3M/s ↑1.7M/s");
        // Multi-bucket downward jump directly from Exact to Under10K / Under50K in one tick.
        assert_eq!(q.update_net(7_999, 39_999), "↓ <10K ↑ <50K");
    }

    #[test]
    fn set_telemetry_and_health_returns_false_when_quantized_display_key_unchanged() {
        let mut bar_cfg = BarConfig::default();
        bar_cfg.left.clear();
        bar_cfg.center.clear();
        bar_cfg.right = vec![BarModule::Pill {
            spacing: 8,
            children: vec![BarModule::Stats {
                interval_ms: None,
                quantize: true,
                show_cpu: false,
                show_memory: true,
                show_temp: true,
                show_net: true,
            }],
        }];

        let mut bar = BarView::new();
        let base_snap = TelemetrySnapshot {
            cpu_pct: 2.0,
            ram_pct: 40.2,
            temp_c: Some(45.0),
            net_rx_bps: 1_200,
            net_tx_bps: 500,
            ..Default::default()
        };
        let base_health = ResourceHealthSnapshot::default();

        // First call initializes last_stats_key -> changed.
        assert!(bar.set_telemetry_and_health(base_snap.clone(), base_health.clone(), &bar_cfg));

        // Noisy changes within quantization bounds -> unchanged (returns false).
        let noisy_snap = TelemetrySnapshot {
            cpu_pct: 3.5,
            ram_pct: 40.4,
            temp_c: Some(46.2),
            net_rx_bps: 9_500,
            net_tx_bps: 4_200,
            ..Default::default()
        };
        assert!(!bar.set_telemetry_and_health(noisy_snap.clone(), base_health.clone(), &bar_cfg));

        // Severity change on hidden metric (show_cpu == false) must NOT trigger redraw.
        let hidden_alert =
            ResourceHealthSnapshot { cpu: ResourceSeverity::Critical, ..Default::default() };
        assert!(!bar.set_telemetry_and_health(noisy_snap.clone(), hidden_alert.clone(), &bar_cfg));

        // Temp crossing >= 2°C -> changed.
        let warmer_snap = TelemetrySnapshot { temp_c: Some(47.2), ..noisy_snap.clone() };
        assert!(bar.set_telemetry_and_health(warmer_snap.clone(), hidden_alert.clone(), &bar_cfg));

        // Severity change on visible metric (show_memory == true) -> changed.
        let mem_alert =
            ResourceHealthSnapshot { memory: ResourceSeverity::Warning, ..hidden_alert };
        assert!(bar.set_telemetry_and_health(warmer_snap, mem_alert, &bar_cfg));

        // Direct set_telemetry clears last_stats_key, so next set_telemetry_and_health returns true.
        bar.set_telemetry(base_snap.clone());
        assert!(bar.set_telemetry_and_health(base_snap, base_health, &bar_cfg));
    }
}
