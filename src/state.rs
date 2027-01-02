use crate::{
    clients::{ClientId, ProcessInfo, Resolved},
    color::{
        ColorManager, ImageDescription, ImageDescriptionParams, Luminances, NamedPrimaries,
        Primaries, TransferFunction,
    },
    config::{DecorationInsets, OutputScaleSetting, RoundingPower, RuntimeConfig},
    drm::Drm,
    globals::{Global, GlobalName, Globals},
    libinput::Input,
    object::Object,
    protocol_generated::{
        ExtIdleNotificationV1Id, HyprlandCtmControlManagerV1Id, WlDataOfferId, WlDataSourceId,
        WlSurfaceId, WpDrmLeaseDeviceV1Id, WpDrmLeaseV1Id, ZwlrGammaControlV1Id,
        ZwlrLayerSurfaceV1Id, ZwpIdleInhibitorV1Id,
    },
    region::{DamageRegion, RectI},
    render::{
        BlurRegion, BlurVisualStyle, BorderGradient, BorderVisualStyle, RootSurfaceVisualState,
        ShadowVisualStyle, SurfaceEffectStyle, WindowClip,
    },
    root_geometry::{self, CommittedRootGeometry, DecorationFrameLayout},
    scene::{self, OutputCompositionView, SceneModel, WorkspaceFocusOrder},
    scheduler::{
        frame_clock::VrrRange, output_scheduler::OutputSchedulerSnapshot,
        presentation::PresentationSubsystem,
    },
    seats::SeatId,
    tiling::{self, SplitDragPair, SplitPair, WorkspaceLayout},
    visual_animation::{
        lifecycle_pose, resolve_window_visual, FocusVisualAnimation, GeometryTiming,
        OpeningIntroduction, RetainedClosingSnapshot, UnitValue, WindowGeometryAnimation,
        WindowGeometryMotion, WindowLifecycleAnim, WindowLifecycleAnimation, WindowVisualBase,
        WorkspaceGroupTransition, WorkspaceMotion, WorkspaceTransitionAdvance,
        WorkspaceTransitionDirection, WORKSPACE_DIVIDER_LOGICAL_PX,
    },
    wayland_objects::{
        wl_surface::WlSurface,
        xdg_surface::{xdg_toplevel::ToplevelDecorationMode, XdgSurface},
        zwlr_layer_surface_v1::{output_usable_bounds_with_snapshot, LayerLayoutObjectSnapshot},
    },
    window::{WindowEntry, WindowId},
    wire_scale::{xwayland_wire_scale, WireScale},
    xkb::{KeyboardState, Xkb},
};

use {
    rand::{rngs::OsRng, RngCore},
    std::{
        cell::Cell,
        collections::{BTreeMap, BTreeSet},
        rc::Rc,
        time::Instant,
    },
};

pub use crate::indexmap::{DisjointObjectKeys, IndexMap, IndexMapKey};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RootSurfaceClip {
    pub outer_rect: RectI,
    pub corner_radius: i32,
    pub rounding_power: RoundingPower,
}

impl RootSurfaceClip {
    pub fn new(outer_rect: RectI, corner_radius: i32, rounding_power: RoundingPower) -> Self {
        Self {
            outer_rect,
            corner_radius: clamp_corner_radius_for_rect(outer_rect, corner_radius),
            rounding_power,
        }
    }

    pub fn contains_point(self, x: f64, y: f64) -> bool {
        let rect = self.outer_rect;
        let x1 = f64::from(rect.x);
        let y1 = f64::from(rect.y);
        let x2 = f64::from(rect.x2());
        let y2 = f64::from(rect.y2());
        if x < x1 || x >= x2 || y < y1 || y >= y2 {
            return false;
        }

        let radius = f64::from(self.corner_radius.max(0));
        if radius <= 0.0 {
            return true;
        }
        let rounding_power = f64::from(self.rounding_power.get());

        let left = x1 + radius;
        let top = y1 + radius;
        let right = x2 - radius;
        let bottom = y2 - radius;

        if x < left && y < top {
            let dx = left - x;
            let dy = top - y;
            return rounded_corner_distance(dx, dy, rounding_power) <= radius;
        }
        if x >= right && y < top {
            let dx = x - right;
            let dy = top - y;
            return rounded_corner_distance(dx, dy, rounding_power) <= radius;
        }
        if x < left && y >= bottom {
            let dx = left - x;
            let dy = y - bottom;
            return rounded_corner_distance(dx, dy, rounding_power) <= radius;
        }
        if x >= right && y >= bottom {
            let dx = x - right;
            let dy = y - bottom;
            return rounded_corner_distance(dx, dy, rounding_power) <= radius;
        }

        true
    }
}

fn union_rect(a: RectI, b: RectI) -> RectI {
    RectI::from_extents(a.x.min(b.x), a.y.min(b.y), a.x2().max(b.x2()), a.y2().max(b.y2()))
        .unwrap_or(a)
}

fn inflate_rect_with_insets(rect: RectI, insets: DecorationInsets) -> Option<RectI> {
    RectI::from_extents(
        rect.x.saturating_sub(insets.left.max(0)),
        rect.y.saturating_sub(insets.top.max(0)),
        rect.x2().saturating_add(insets.right.max(0)),
        rect.y2().saturating_add(insets.bottom.max(0)),
    )
}

fn clamp_corner_radius_for_rect(rect: RectI, corner_radius: i32) -> i32 {
    let max_radius = rect.width.min(rect.height).max(0) / 2;
    corner_radius.max(0).min(max_radius)
}

fn rounded_corner_distance(dx: f64, dy: f64, rounding_power: f64) -> f64 {
    (dx.abs().powf(rounding_power) + dy.abs().powf(rounding_power)).powf(1.0 / rounding_power)
}

index_map_id!(ObjectId);
index_map_id!(InputId);
index_map_id!(DrmId);
index_map_id!(OutputId);
index_map_id!(WorkspaceGroupId);
index_map_id!(WorkspaceId);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BackendOutputRef {
    pub drm_id: DrmId,
}

impl BackendOutputRef {
    pub fn new(drm_id: DrmId) -> Self {
        Self { drm_id }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputBackend {
    Drm { drm_id: DrmId, crtc_id: u32 },
    Virtual { id: u64 },
}

impl OutputBackend {
    pub fn drm_id(self) -> Option<DrmId> {
        match self {
            Self::Drm { drm_id, .. } => Some(drm_id),
            Self::Virtual { .. } => None,
        }
    }

    pub fn drm_crtc_id(self) -> Option<u32> {
        match self {
            Self::Drm { crtc_id, .. } => Some(crtc_id),
            Self::Virtual { .. } => None,
        }
    }

    pub fn drm_ref(self) -> Option<(DrmId, u32)> {
        match self {
            Self::Drm { drm_id, crtc_id } => Some((drm_id, crtc_id)),
            Self::Virtual { .. } => None,
        }
    }

    pub fn backend_ref(self) -> Option<BackendOutputRef> {
        self.drm_id().map(BackendOutputRef::new)
    }

    pub fn is_virtual(self) -> bool {
        matches!(self, Self::Virtual { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputMode {
    pub width: i32,
    pub height: i32,
    pub refresh_millihz: i32,
}

pub(crate) fn drm_mode_is_supported(mode: &crate::kms::Mode) -> bool {
    let flags = mode.flags();
    !flags.contains(crate::kms::ModeFlags::INTERLACE)
        && !flags.contains(crate::kms::ModeFlags::DBLSCAN)
        && mode.vscan() <= 1
}

impl OutputMode {
    pub(crate) fn has_area(&self) -> bool {
        self.width > 0 && self.height > 0
    }

    /// The mode the compositor intends to program. A zero display size or blank
    /// sync totals is not a mode.
    pub(crate) fn from_drm_mode(mode: &crate::kms::Mode) -> Option<Self> {
        if !drm_mode_is_supported(mode) {
            return None;
        }
        let (width, height) = mode.size();
        if width == 0 || height == 0 {
            return None;
        }
        let (_, _, htotal) = mode.hsync();
        let (_, _, vtotal) = mode.vsync();
        if htotal == 0 || vtotal == 0 {
            return None;
        }
        let clock_milli_hertz = mode.clock() as u64 * 1_000_000;
        let refresh_millihz =
            (((clock_milli_hertz / htotal as u64) + (vtotal as u64 / 2)) / vtotal as u64) as i32;
        Some(Self { width: width as i32, height: height as i32, refresh_millihz })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct FractionalScale(u32);

impl FractionalScale {
    pub const DENOMINATOR: u32 = 120;
    pub const ONE: Self = Self(Self::DENOMINATOR);
    pub const ONE_POINT_FIVE: Self = Self(180);
    pub const TWO: Self = Self(240);

    pub const fn from_v120(raw: u32) -> Self {
        Self(if raw == 0 { 1 } else { raw })
    }

    pub const fn from_integer(scale: u32) -> Self {
        Self::from_v120(scale.saturating_mul(Self::DENOMINATOR))
    }

    pub fn try_from_f64(scale: f64) -> Option<Self> {
        if !scale.is_finite() || scale <= 0.0 {
            return None;
        }
        let raw = (scale * f64::from(Self::DENOMINATOR)).round();
        (raw >= 1.0 && raw <= f64::from(u32::MAX)).then_some(Self(raw as u32))
    }

    pub const fn as_v120(self) -> u32 {
        self.0
    }

    pub fn as_f64(self) -> f64 {
        f64::from(self.0) / f64::from(Self::DENOMINATOR)
    }

    pub fn ceil(self) -> i32 {
        self.0.div_ceil(Self::DENOMINATOR) as i32
    }

    pub fn logical_length(self, pixels: i32) -> i32 {
        if pixels <= 0 {
            return 0;
        }
        let pixels = i64::from(pixels);
        let scale = i64::from(self.0);
        ((pixels * i64::from(Self::DENOMINATOR)) + (scale / 2)).div_euclid(scale) as i32
    }
}

impl Default for FractionalScale {
    fn default() -> Self {
        Self::ONE
    }
}

/// Nearest v120 scale for which `mode / scale` is a whole number on both axes.
///
/// Search `wanted`, then one v120 step up, then one down, out to 89 steps.
/// `None` when nothing in that window divides both axes.
pub fn snap_scale(mode_w: i32, mode_h: i32, wanted: FractionalScale) -> Option<FractionalScale> {
    let wanted_raw = wanted.as_v120();
    if scale_divides_mode(mode_w, mode_h, wanted_raw) {
        return Some(wanted);
    }
    for step in 1..=89u32 {
        let up = wanted_raw.saturating_add(step);
        if up != wanted_raw && scale_divides_mode(mode_w, mode_h, up) {
            return Some(FractionalScale::from_v120(up));
        }
        let down = wanted_raw.saturating_sub(step);
        if down >= 1 && down != wanted_raw && scale_divides_mode(mode_w, mode_h, down) {
            return Some(FractionalScale::from_v120(down));
        }
    }
    None
}

fn scale_divides_mode(mode_w: i32, mode_h: i32, raw: u32) -> bool {
    raw > 0 && axis_divides(mode_w, raw) && axis_divides(mode_h, raw)
}

fn axis_divides(mode: i32, raw: u32) -> bool {
    if mode < 0 {
        return false;
    }
    i64::from(mode).saturating_mul(i64::from(FractionalScale::DENOMINATOR)) % i64::from(raw) == 0
}

/// Nearest integer scale, half going up. Used when auto scale has no clean neighbor.
fn round_scale_to_integer(scale: FractionalScale) -> FractionalScale {
    let denominator = u64::from(FractionalScale::DENOMINATOR);
    let rounded = (u64::from(scale.as_v120()) + denominator / 2) / denominator;
    FractionalScale::from_integer(u32::try_from(rounded).unwrap_or(u32::MAX).max(1))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorTransformMatrix {
    pub values: [f32; 9],
}

impl ColorTransformMatrix {
    pub const fn identity() -> Self {
        Self { values: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0] }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActiveSupersampleMode {
    HwKms,
    GpuTwoPass,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActiveSupersample {
    pub mode: ActiveSupersampleMode,
    pub render_width: i32,
    pub render_height: i32,
}

#[derive(Clone, Debug)]
pub struct Output {
    pub backend: OutputBackend,
    pub global_name: Option<GlobalName>,
    pub gamma_lut_size: u32,
    pub ctm_supported: bool,
    pub external_ctm: Option<ColorTransformMatrix>,
    pub vrr_capable: bool,
    pub vrr_policy_enabled: bool,
    pub vrr_enabled: bool,
    /// The last successful submission used an async page flip.
    pub tearing_active: bool,
    pub vrr_range: Option<VrrRange>,
    pub gamma_control_object_id: Option<Resolved<ZwlrGammaControlV1Id>>,
    pub x: i32,
    pub y: i32,
    pub physical_width: i32,
    pub physical_height: i32,
    pub scale: FractionalScale,
    pub transform: i32,
    pub make: String,
    pub model: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    /// Wanted DPMS state. `false` keeps the output in the layout with its CRTC off.
    /// Written only by `output_power::set_output_power`. Independent of `enabled`.
    pub powered: bool,
    pub current_mode: OutputMode,
    pub preferred_mode: Option<OutputMode>,
    /// Active DRR stepped refresh rate in mHz (`None` when running at `current_mode.refresh_millihz`).
    pub drr_refresh_millihz: Option<i32>,
    /// Whether `OutputScheduler` currently considers this output DRR-stepped-down.
    pub(crate) drr_stepped_down: bool,
    /// SDR image description for this connector. Untagged surfaces stay passthrough.
    pub color_description: Rc<ImageDescription>,
    /// Output-management data (`zwlr_output_manager_v1`).
    pub management: OutputManagementState,
    /// Source output name when this output logically mirrors another output.
    pub mirror_of: Option<String>,
    /// Active Retina 2x supersampling state for this output.
    pub active_supersample: Option<ActiveSupersample>,
    /// Monotonic generation bumped on every non-cursor scene change or redraw invalidation.
    pub(crate) scene_dirty_gen: Cell<u64>,
    /// Last `(mode_w, mode_h, wanted, applied)` scale snap/fallback diagnostic logged for this
    /// output, so per-flip backend refreshes do not spam the same warning every frame.
    pub(crate) last_scale_diagnostic: Cell<Option<(i32, i32, FractionalScale, FractionalScale)>>,
}

/// Fields advertised to clients or used to place the output. Identity and
/// protocol object ids stay out of the comparison.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PublishedOutputState {
    enabled: bool,
    x: i32,
    y: i32,
    physical_width: i32,
    physical_height: i32,
    scale: FractionalScale,
    transform: i32,
    make: String,
    model: String,
    name: String,
    description: String,
    current_mode: OutputMode,
    preferred_mode: Option<OutputMode>,
    gamma_lut_size: u32,
    ctm_supported: bool,
    vrr_capable: bool,
    vrr_policy_enabled: bool,
    vrr_enabled: bool,
    vrr_range: Option<VrrRange>,
    management: OutputManagementState,
    active_supersample: Option<ActiveSupersample>,
}

/// Output-management (`zwlr_output_manager_v1`) data. Reporting fields are refreshed
/// from the connector; runtime fields are client changes that last until restart.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputManagementState {
    /// Distinct advertised modes, connector order, plus the current mode if missing.
    pub modes: Vec<OutputMode>,
    /// EDID serial: the descriptor string, else the product serial as `0x%08X`, else empty.
    pub serial_number: String,
    /// Client `set_scale`, until restart or a change of this output's config section.
    pub scale_override: Option<FractionalScale>,
    /// A client disabled this output. Kept until a client enables it or tema restarts.
    pub disabled: bool,
    /// Client `set_adaptive_sync`: `Some(true)` acts as VRR mode `on`, `Some(false)` as `off`.
    pub adaptive_sync: Option<bool>,
}

/// EDID serial number as wlroots reports it.
pub(crate) fn serial_number_from(descriptor: Option<&str>, product_serial: u32) -> String {
    if let Some(text) = descriptor.map(str::trim).filter(|text| !text.is_empty()) {
        return text.to_string();
    }
    if product_serial != 0 {
        format!("0x{product_serial:08X}")
    } else {
        String::new()
    }
}

fn edid_serial_number(edid: Option<&edid_rs::EDID>) -> String {
    let Some(edid) = edid else {
        return String::new();
    };
    let descriptor = edid
        .descriptors
        .0
        .iter()
        .find_map(|descriptor| match descriptor {
            edid_rs::MonitorDescriptor::SerialNumber(text) => Some(text.as_str()),
            _ => None,
        });
    serial_number_from(descriptor, edid.product.serial_number)
}

impl Output {
    pub fn new(
        backend: BackendOutputRef,
        drm_crtc_id: u32,
        drm: &Drm,
        color_manager: &ColorManager,
    ) -> Self {
        let mut output = Self {
            backend: OutputBackend::Drm { drm_id: backend.drm_id, crtc_id: drm_crtc_id },
            global_name: None,
            gamma_lut_size: 0,
            ctm_supported: false,
            external_ctm: None,
            vrr_capable: false,
            vrr_policy_enabled: false,
            vrr_enabled: false,
            tearing_active: false,
            vrr_range: None,
            gamma_control_object_id: None,
            x: 0,
            y: 0,
            physical_width: 0,
            physical_height: 0,
            scale: FractionalScale::ONE,
            transform: 0,
            make: String::new(),
            model: String::new(),
            name: String::new(),
            description: String::new(),
            enabled: false,
            powered: true,
            current_mode: OutputMode { width: 0, height: 0, refresh_millihz: 0 },
            preferred_mode: None,
            drr_refresh_millihz: None,
            drr_stepped_down: false,
            color_description: color_manager.srgb_gamma22(),
            management: OutputManagementState::default(),
            mirror_of: None,
            active_supersample: None,
            scene_dirty_gen: Cell::new(1),
            last_scale_diagnostic: Cell::new(None),
        };
        output.refresh_from_backend(drm);
        output
    }

    pub fn new_virtual(
        id: u64,
        name: String,
        mode: OutputMode,
        scale: Option<f64>,
        position: Option<(i32, i32)>,
        color_manager: &ColorManager,
    ) -> Self {
        let snapped_scale = scale
            .and_then(FractionalScale::try_from_f64)
            .map(|wanted| snap_scale(mode.width, mode.height, wanted).unwrap_or(wanted));
        let (x, y) = position.unwrap_or((0, 0));
        let description = format!("Virtual output {name}");
        Self {
            backend: OutputBackend::Virtual { id },
            global_name: None,
            gamma_lut_size: 0,
            ctm_supported: false,
            external_ctm: None,
            vrr_capable: false,
            vrr_policy_enabled: false,
            vrr_enabled: false,
            tearing_active: false,
            vrr_range: None,
            gamma_control_object_id: None,
            x,
            y,
            physical_width: 0,
            physical_height: 0,
            scale: snapped_scale.unwrap_or(FractionalScale::ONE),
            transform: 0,
            make: "tema".to_string(),
            model: "virtual".to_string(),
            name,
            description,
            enabled: true,
            powered: true,
            current_mode: mode.clone(),
            preferred_mode: Some(mode.clone()),
            drr_refresh_millihz: None,
            drr_stepped_down: false,
            color_description: color_manager.srgb_gamma22(),
            management: OutputManagementState {
                modes: vec![mode],
                serial_number: String::new(),
                scale_override: snapped_scale,
                disabled: false,
                adaptive_sync: None,
            },
            mirror_of: None,
            active_supersample: None,
            scene_dirty_gen: Cell::new(1),
            last_scale_diagnostic: Cell::new(None),
        }
    }

    pub fn backend_ref(&self) -> Option<BackendOutputRef> {
        self.backend.backend_ref()
    }

    pub fn drm_id(&self) -> Option<DrmId> {
        self.backend.drm_id()
    }

    pub fn drm_crtc_id(&self) -> Option<u32> {
        self.backend.drm_crtc_id()
    }

    pub fn drm_ref(&self) -> Option<(DrmId, u32)> {
        self.backend.drm_ref()
    }

    pub(crate) fn scene_dirty_gen(&self) -> u64 {
        self.scene_dirty_gen.get()
    }

    pub(crate) fn mark_scene_dirty(&self) {
        self.scene_dirty_gen
            .set(self.scene_dirty_gen.get().wrapping_add(1).max(1));
    }

    pub fn refresh_from_backend(&mut self, drm: &Drm) {
        let Some(drm_crtc_id) = self.drm_crtc_id() else {
            return;
        };
        let Some(in_use) = drm.output_connector_in_use(drm_crtc_id) else {
            self.enabled = false;
            self.gamma_lut_size = 0;
            self.ctm_supported = false;
            self.vrr_capable = false;
            self.vrr_policy_enabled = false;
            self.vrr_enabled = false;
            self.vrr_range = None;
            return;
        };
        let connector = &in_use.connector;

        let preferred_mode = connector
            .preferred_mode
            .as_ref()
            .and_then(OutputMode::from_drm_mode);
        // `current_output_mode` is the mode this compositor has chosen to program.
        // It is absent only when the DRM output itself is gone.
        let current_mode = drm
            .current_output_mode(drm_crtc_id)
            .filter(OutputMode::has_area)
            .or_else(|| preferred_mode.clone())
            .or_else(|| {
                self.current_mode
                    .has_area()
                    .then(|| self.current_mode.clone())
            })
            .unwrap_or(OutputMode { width: 0, height: 0, refresh_millihz: 0 });

        let make = connector.manufacturer_id.clone();
        let model = connector.model_name.clone().unwrap_or_default();
        let name = connector.interface_name.clone();
        let description = match (make.is_empty(), model.is_empty()) {
            (false, false) => format!("{make} {model}"),
            (false, true) => make.clone(),
            (true, false) => model.clone(),
            (true, true) => name.clone(),
        };

        self.physical_width = connector.mm_width as i32;
        self.physical_height = connector.mm_height as i32;
        self.make = make;
        self.model = model;
        self.name = name;
        self.description = description;
        self.enabled = !self.management.disabled;
        self.gamma_lut_size = drm.output_gamma_size(drm_crtc_id);
        self.ctm_supported = drm.output_supports_ctm(drm_crtc_id);
        self.vrr_capable = drm.output_vrr_capable(drm_crtc_id);
        self.vrr_policy_enabled = self.vrr_capable;
        self.vrr_enabled = drm.output_vrr_enabled(drm_crtc_id);
        self.vrr_range = drm.output_vrr_range(drm_crtc_id);
        let mut modes: Vec<OutputMode> = Vec::new();
        for mode in connector.modes.iter().filter_map(OutputMode::from_drm_mode) {
            if !modes.contains(&mode) {
                modes.push(mode);
            }
        }
        if current_mode.has_area() && !modes.contains(&current_mode) {
            modes.push(current_mode.clone());
        }
        self.management.modes = modes;
        self.management.serial_number = edid_serial_number(connector.edid.as_ref());
        self.current_mode = current_mode;
        self.preferred_mode = preferred_mode;
    }

    /// Scale from config. A missing entry is `"auto"`.
    pub fn configured_scale(&self, config: &RuntimeConfig) -> FractionalScale {
        let setting = config.output_scale(self.name.as_str());
        let automatic = setting.is_none_or(|setting| setting == OutputScaleSetting::Auto);
        let wanted = match setting {
            Some(OutputScaleSetting::Fixed(scale)) => scale,
            Some(OutputScaleSetting::Auto) | None => self.auto_scale(),
        };
        let mode_w = self.current_mode.width;
        let mode_h = self.current_mode.height;
        if let Some(applied) = snap_scale(mode_w, mode_h, wanted) {
            if applied != wanted {
                let diag = Some((mode_w, mode_h, wanted, applied));
                if self.last_scale_diagnostic.get() != diag {
                    self.last_scale_diagnostic.set(diag);
                    log::warn!(
                        "output {}: scale {:.4} does not divide {}x{}; using {:.4}",
                        self.name,
                        wanted.as_f64(),
                        mode_w,
                        mode_h,
                        applied.as_f64(),
                    );
                }
            } else {
                self.last_scale_diagnostic.set(None);
            }
            return applied;
        }
        let fallback =
            if automatic { round_scale_to_integer(wanted) } else { FractionalScale::ONE };
        let diag = Some((mode_w, mode_h, wanted, fallback));
        if self.last_scale_diagnostic.get() != diag {
            self.last_scale_diagnostic.set(diag);
            log::error!(
                "output {}: no clean scale near {:.4} for {}x{}; using {:.4}",
                self.name,
                wanted.as_f64(),
                mode_w,
                mode_h,
                fallback.as_f64(),
            );
        }
        fallback
    }

    /// The client's scale when set (snapped to the current mode), else the config's.
    pub fn effective_scale(&self, config: &RuntimeConfig) -> FractionalScale {
        match self.management.scale_override {
            Some(scale) => snap_scale(self.current_mode.width, self.current_mode.height, scale)
                .unwrap_or(scale),
            None => self.configured_scale(config),
        }
    }

    pub fn auto_scale(&self) -> FractionalScale {
        if !self.enabled || self.physical_width <= 0 || self.physical_height <= 0 {
            return FractionalScale::ONE;
        }

        let diagonal_px =
            f64::from(self.current_mode.width).hypot(f64::from(self.current_mode.height));
        if diagonal_px <= 0.0 {
            return FractionalScale::ONE;
        }

        let mm_per_inch = 25.4;
        let diagonal_in = (f64::from(self.physical_width) / mm_per_inch)
            .hypot(f64::from(self.physical_height) / mm_per_inch);
        if diagonal_in <= 0.0 {
            return FractionalScale::ONE;
        }

        let ppi = diagonal_px / diagonal_in;
        if ppi > 200.0 {
            FractionalScale::TWO
        } else if ppi > 140.0 {
            FractionalScale::ONE_POINT_FIVE
        } else {
            FractionalScale::ONE
        }
    }

    pub fn legacy_scale(&self) -> i32 {
        self.scale.ceil()
    }

    pub fn effective_refresh_millihz(&self) -> i32 {
        self.drr_refresh_millihz
            .unwrap_or(self.current_mode.refresh_millihz)
    }

    pub fn render_scale(&self) -> FractionalScale {
        if self.active_supersample.is_some() {
            FractionalScale::TWO
        } else {
            self.scale
        }
    }

    pub fn supersample_candidate_size(&self) -> Option<(i32, i32)> {
        let v120 = self.scale.as_v120();
        if v120 <= FractionalScale::ONE.as_v120() || v120 >= FractionalScale::TWO.as_v120() {
            return None;
        }
        let width = self
            .scale
            .logical_length(self.current_mode.width)
            .checked_mul(2)?;
        let height = self
            .scale
            .logical_length(self.current_mode.height)
            .checked_mul(2)?;
        (width > 0 && height > 0).then_some((width, height))
    }

    pub fn supersample_ipc_label(&self) -> Option<String> {
        let ss = self.active_supersample?;
        let tag = match ss.mode {
            ActiveSupersampleMode::HwKms => "hw-kms",
            ActiveSupersampleMode::GpuTwoPass => "gpu-2pass",
        };
        Some(format!(
            "{tag} ({}x{} -> {}x{})",
            ss.render_width, ss.render_height, self.current_mode.width, self.current_mode.height
        ))
    }

    pub fn logical_size(&self) -> (i32, i32) {
        let (width, height) = match self.transform {
            1 | 3 | 5 | 7 => (self.current_mode.height, self.current_mode.width),
            _ => (self.current_mode.width, self.current_mode.height),
        };
        (self.scale.logical_length(width), self.scale.logical_length(height))
    }

    pub fn logical_bounds(&self) -> Option<RectI> {
        let (width, height) = self.logical_size();
        RectI::new(self.x, self.y, width, height)
    }

    fn published_state(&self) -> PublishedOutputState {
        PublishedOutputState {
            enabled: self.enabled,
            x: self.x,
            y: self.y,
            physical_width: self.physical_width,
            physical_height: self.physical_height,
            scale: self.scale,
            transform: self.transform,
            make: self.make.clone(),
            model: self.model.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            current_mode: self.current_mode.clone(),
            preferred_mode: self.preferred_mode.clone(),
            gamma_lut_size: self.gamma_lut_size,
            ctm_supported: self.ctm_supported,
            vrr_capable: self.vrr_capable,
            vrr_policy_enabled: self.vrr_policy_enabled,
            vrr_enabled: self.vrr_enabled,
            vrr_range: self.vrr_range,
            management: self.management.clone(),
            active_supersample: self.active_supersample,
        }
    }
}

fn clamp_to_span(value: i32, start: i32, end: i32) -> Option<i32> {
    let max = end.saturating_sub(1);
    (max >= start).then_some(value.clamp(start, max))
}

#[derive(Clone, Debug, Default)]
pub struct WorkspaceGroup {
    pub outputs: BTreeSet<OutputId>,
    pub workspaces: Vec<WorkspaceId>,
    pub active_workspace: Option<WorkspaceId>,
    pub transition: Option<WorkspaceGroupTransition>,
}

/// Where a tracked workspace swipe slides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkspaceSwipeStart {
    pub(crate) group_id: WorkspaceGroupId,
    pub(crate) from: WorkspaceId,
    pub(crate) to: WorkspaceId,
    pub(crate) direction: WorkspaceTransitionDirection,
    pub(crate) rubberband: bool,
}

/// How a released tracking slide ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceSwipeSettle {
    /// `to` is active; the slide continues to it.
    Committed,
    /// The slide animates back to `from`.
    Returning,
    /// The transition was dropped at once (already at 0, or the session is inactive).
    Dropped,
}

#[derive(Debug)]
pub struct Workspace {
    pub stable_id: String,
    pub name: String,
    pub coordinates: Vec<u32>,
    pub group: Option<WorkspaceGroupId>,
    /// Name of the output this workspace was evacuated from when that output left the
    /// layout. It returns there when an output of that name joins the layout again.
    /// Any other reassignment clears it.
    pub home_output: Option<String>,
    /// Set while `group` is `None` after the last output left: the layout origin of
    /// the output it was on, which its floating windows are still positioned against.
    pub orphan_origin: Option<(i32, i32)>,
    pub root_surfaces: BTreeSet<Resolved<WlSurfaceId>>,
    pub layout: WorkspaceLayout,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ManagedWindowMode {
    #[default]
    Tiled,
    Floating,
    /// Temporarily removed from the tiling tree and rendered as a GPU-scaled
    /// preview while the user drags a tiled window.
    TiledDragPreview {
        frame: RectI,
    },
}

impl ManagedWindowMode {
    pub fn drag_preview_frame(self) -> Option<RectI> {
        match self {
            Self::TiledDragPreview { frame } => Some(frame),
            Self::Tiled | Self::Floating => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ManagedWindowState {
    pub workspace_id: WorkspaceId,
    pub mode: ManagedWindowMode,
    pub fullscreen: bool,
    pub maximized: bool,
    pub mapped: bool,
    pub awaiting_initial_layout: bool,
    pub remembered_floating_state: Option<RememberedFloatingState>,
    pub restore_floating_state_on_next_configure: bool,
    /// Keep the saved floating frame until the client commits that size.
    ///
    /// Layout passes also run for the active workspace, and the fullscreen buffer is still
    /// attached then. Sampling it would park the fullscreen size on the floating origin.
    pub hold_floating_layout: bool,
    /// Fixed frame edges of a floating resize, in global coordinates, kept until the
    /// client commits the final size.
    pub resize_anchor: Option<ResizeAnchor>,
    /// Global origin of the outer frame of a floating xdg window.
    ///
    /// The root surface origin is derived from it on every geometry build, so a
    /// commit that only moves the client's window geometry inside its buffer
    /// keeps the frame in place. `None` until the window has been mapped while
    /// floating, and cleared when it leaves floating or becomes fullscreen.
    /// X11 windows never set it.
    pub floating_frame_origin: Option<(i32, i32)>,
    /// Tile content rect the client's current buffer size was produced for.
    ///
    /// Updated whenever the committed window-geometry size equals the tile
    /// content size. `None` until that first happens, and cleared when the
    /// window leaves tiling or becomes fullscreen.
    pub tiled_content_basis: Option<RectI>,
    /// Set when the window was activated without receiving keyboard focus.
    pub urgent: bool,
    pub focus_animation: FocusVisualAnimation,
    pub lifecycle_animation: WindowLifecycleAnimation,
    pub geometry_animation: WindowGeometryAnimation,
}

/// Opposite frame edges of a floating left or top resize, in global coordinates, kept until the client commits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResizeAnchor {
    pub edges: u32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RememberedFloatingState {
    pub root_pos: (i32, i32),
    pub configure_size: (i32, i32),
    /// Frame saved before fullscreen or tiling. The committed buffer is still the
    /// fullscreen size when floating is restored, so the animation must aim here.
    pub layout_rect: RectI,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RootGeometryCacheEntry {
    pub geometry: Option<CommittedRootGeometry>,
    pub dirty: bool,
    pub revision: u64,
    pub built_from_revision: u64,
}

impl RootGeometryCacheEntry {
    pub(crate) fn is_fresh(self) -> bool {
        !self.dirty && self.built_from_revision == self.revision
    }

    fn mark_dirty(&mut self) {
        self.revision = self.revision.saturating_add(1);
        self.dirty = true;
    }

    fn store_geometry(&mut self, geometry: Option<CommittedRootGeometry>) {
        self.geometry = geometry;
        self.built_from_revision = self.revision;
        self.dirty = false;
    }
}

#[derive(Debug, Default)]
pub struct VisualAnimationAdvance {
    pub damaged_rects: Vec<RectI>,
    pub has_active_animations: bool,
    pub completed_transition_outputs: Vec<OutputId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutputLayoutEntry {
    pub output_id: OutputId,
    pub backend: Option<BackendOutputRef>,
    pub bounds: RectI,
}

impl OutputLayoutEntry {
    pub fn local_bounds(&self) -> RectI {
        self.bounds.translate(-self.bounds.x, -self.bounds.y)
    }

    pub fn global_to_local_point(&self, x: i32, y: i32) -> (i32, i32) {
        (x.saturating_sub(self.bounds.x), y.saturating_sub(self.bounds.y))
    }

    pub fn global_to_local_rect(&self, rect: RectI) -> RectI {
        rect.translate(-self.bounds.x, -self.bounds.y)
    }

    pub fn overlap_area(&self, rect: RectI) -> i64 {
        let Some(overlap) = self.bounds.intersection(rect) else {
            return 0;
        };
        overlap.width as i64 * overlap.height as i64
    }
}

#[derive(Clone, Debug, Default)]
pub struct OutputLayout {
    entries: Vec<OutputLayoutEntry>,
    extents: Option<RectI>,
}

impl OutputLayout {
    pub fn from_outputs(outputs: &IndexMap<OutputId, Output>) -> Self {
        let entries = outputs
            .iter()
            .filter_map(|(output_id, output)| {
                if !output.enabled || output.mirror_of.is_some() {
                    return None;
                }
                let bounds = output.logical_bounds()?;
                if bounds.is_empty() {
                    return None;
                }
                Some(OutputLayoutEntry { output_id, backend: output.backend_ref(), bounds })
            })
            .collect::<Vec<_>>();
        let extents = entries
            .iter()
            .map(|entry| entry.bounds)
            .reduce(|acc, bounds| {
                RectI::from_extents(
                    acc.x.min(bounds.x),
                    acc.y.min(bounds.y),
                    acc.x2().max(bounds.x2()),
                    acc.y2().max(bounds.y2()),
                )
                .expect("output layout extents must stay valid")
            });
        Self { entries, extents }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[OutputLayoutEntry] {
        &self.entries
    }

    pub fn extents(&self) -> Option<RectI> {
        self.extents
    }

    pub fn entry(&self, output_id: OutputId) -> Option<&OutputLayoutEntry> {
        self.entries
            .iter()
            .find(|entry| entry.output_id == output_id)
    }

    pub fn bounds(&self, output_id: OutputId) -> Option<RectI> {
        self.entry(output_id).map(|entry| entry.bounds)
    }

    pub fn output_at(&self, x: i32, y: i32) -> Option<OutputId> {
        self.entries
            .iter()
            .find(|entry| entry.bounds.contains(x, y))
            .map(|entry| entry.output_id)
    }

    pub fn nearest_point(&self, x: i32, y: i32) -> Option<(OutputId, (i32, i32))> {
        let mut best = None;
        let mut best_distance = i64::MAX;
        for entry in &self.entries {
            // A 0×0 mode makes `x2() - 1` less than `x`, and `clamp` panics.
            let (Some(clamped_x), Some(clamped_y)) = (
                clamp_to_span(x, entry.bounds.x, entry.bounds.x2()),
                clamp_to_span(y, entry.bounds.y, entry.bounds.y2()),
            ) else {
                continue;
            };
            let dx = i64::from(x.saturating_sub(clamped_x));
            let dy = i64::from(y.saturating_sub(clamped_y));
            let distance = dx * dx + dy * dy;
            if distance < best_distance {
                best_distance = distance;
                best = Some((entry.output_id, (clamped_x, clamped_y)));
            }
        }
        best
    }

    pub fn intersecting(&self, rect: RectI) -> Vec<OutputId> {
        self.entries
            .iter()
            .filter_map(|entry| entry.bounds.intersects(rect).then_some(entry.output_id))
            .collect()
    }

    pub fn primary_output_for_rect(
        &self,
        rect: RectI,
        preferred_output_id: Option<OutputId>,
    ) -> Option<OutputId> {
        let mut best = None;
        let mut best_area = -1i64;
        let mut best_is_preferred = false;
        for entry in &self.entries {
            let area = entry.overlap_area(rect);
            if area <= 0 {
                continue;
            }
            let is_preferred = Some(entry.output_id) == preferred_output_id;
            if area > best_area || (area == best_area && is_preferred && !best_is_preferred) {
                best = Some(entry.output_id);
                best_area = area;
                best_is_preferred = is_preferred;
            }
        }
        best.or(preferred_output_id.filter(|output_id| self.entry(*output_id).is_some()))
    }
}

const ACTIVATION_TOKEN_TTL_MSEC: u64 = 30_000;

#[derive(Clone, Debug)]
pub struct ActivationTokenData {
    pub client_id: ClientId,
    pub seat: Option<SeatId>,
    pub serial: Option<u32>,
    pub surface: Option<Resolved<WlSurfaceId>>,
    pub app_id: Option<String>,
    pub committed_at_msec: u64,
    pub expires_at_msec: u64,
}

#[derive(Debug, Default)]
pub struct ActivationTokenStore {
    tokens: BTreeMap<String, ActivationTokenData>,
}

impl ActivationTokenStore {
    fn monotonic_time_msec() -> u64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
            return 0;
        }
        (ts.tv_sec as u64)
            .saturating_mul(1000)
            .saturating_add((ts.tv_nsec as u64) / 1_000_000)
    }

    fn format_16_bytes_hex(bytes: &[u8; 16]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut s = String::with_capacity(32);
        for byte in bytes {
            s.push(HEX[(byte >> 4) as usize] as char);
            s.push(HEX[(byte & 0xf) as usize] as char);
        }
        s
    }

    /// 128 bits from the OS RNG, encoded as 32 lowercase hex digits (same shape as wlroots).
    pub(crate) fn random_hex_token() -> String {
        let mut buf = [0u8; 16];
        OsRng.fill_bytes(&mut buf);
        Self::format_16_bytes_hex(&buf)
    }

    fn random_activation_token(&mut self) -> String {
        loop {
            let s = Self::random_hex_token();
            if !self.tokens.contains_key(&s) {
                return s;
            }
        }
    }

    pub fn issue_tracked(
        &mut self,
        client_id: ClientId,
        seat: Option<SeatId>,
        serial: Option<u32>,
        surface: Option<Resolved<WlSurfaceId>>,
        app_id: Option<String>,
    ) -> String {
        self.purge_expired();
        let committed_at_msec = Self::monotonic_time_msec();
        let expires_at_msec = committed_at_msec.saturating_add(ACTIVATION_TOKEN_TTL_MSEC);
        let token = self.random_activation_token();
        self.tokens.insert(
            token.clone(),
            ActivationTokenData {
                client_id,
                seat,
                serial,
                surface,
                app_id,
                committed_at_msec,
                expires_at_msec,
            },
        );
        token
    }

    pub fn issue_untracked(&mut self) -> String {
        self.purge_expired();
        Self::random_hex_token()
    }

    pub fn consume(&mut self, token: &str) -> Option<ActivationTokenData> {
        self.purge_expired();
        self.tokens.remove(token)
    }

    pub fn purge_expired(&mut self) {
        let now = Self::monotonic_time_msec();
        self.tokens.retain(|_, data| data.expires_at_msec > now);
    }

    pub fn remove_client(&mut self, client_id: ClientId) {
        self.tokens.retain(|_, data| data.client_id != client_id);
    }

    #[cfg(test)]
    pub fn expire_now(&mut self, token: &str) -> bool {
        let now = Self::monotonic_time_msec();
        let Some(data) = self.tokens.get_mut(token) else {
            return false;
        };
        data.expires_at_msec = now;
        true
    }

    #[cfg(test)]
    pub fn first_token(&self) -> Option<String> {
        self.tokens.keys().next().cloned()
    }

    #[cfg(test)]
    pub fn tracked_count(&self) -> usize {
        self.tokens.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataOfferRole {
    Selection,
    Drag,
}

/// One X selection published as a Wayland source. The bytes live on the object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XSelectionSource {
    pub client: ClientId,
    pub object: ObjectId,
}

/// Clipboard selection owner. Drag-and-drop stays on [`DragSource`].
///
/// `DataControl` is the `zwlr_data_control_source_v1` and `Ext` the
/// `ext_data_control_source_v1` that own the clipboard. `Xwayland` is the
/// compositor-owned source for an X selection. Primary selection stays a
/// separate seat slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionSourceState {
    WlData(Resolved<WlDataSourceId>),
    DataControl(Resolved<crate::protocol_generated::ZwlrDataControlSourceV1Id>),
    Ext(Resolved<crate::protocol_generated::ExtDataControlSourceV1Id>),
    Xwayland(XSelectionSource),
}

impl SelectionSourceState {
    pub fn owner_client_id(self) -> ClientId {
        match self {
            Self::WlData(source) => source.client_id(),
            Self::DataControl(source) => source.client_id(),
            Self::Ext(source) => source.client_id(),
            Self::Xwayland(source) => source.client,
        }
    }

    pub fn object_id(self) -> ObjectId {
        match self {
            Self::WlData(source) => source.object_id(),
            Self::DataControl(source) => source.object_id(),
            Self::Ext(source) => source.object_id(),
            Self::Xwayland(source) => source.object,
        }
    }
}

/// Primary selection owner. This is separate from [`SelectionSourceState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimarySelectionSourceState {
    Zwp(Resolved<crate::protocol_generated::ZwpPrimarySelectionSourceV1Id>),
    DataControl(Resolved<crate::protocol_generated::ZwlrDataControlSourceV1Id>),
    Ext(Resolved<crate::protocol_generated::ExtDataControlSourceV1Id>),
    Xwayland(XSelectionSource),
}

impl PrimarySelectionSourceState {
    pub fn owner_client_id(self) -> ClientId {
        match self {
            Self::Zwp(source) => source.client_id(),
            Self::DataControl(source) => source.client_id(),
            Self::Ext(source) => source.client_id(),
            Self::Xwayland(source) => source.client,
        }
    }

    pub fn object_id(self) -> ObjectId {
        match self {
            Self::Zwp(source) => source.object_id(),
            Self::DataControl(source) => source.object_id(),
            Self::Ext(source) => source.object_id(),
            Self::Xwayland(source) => source.object,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragSource {
    None { initiator_client_id: ClientId },
    DataSource { source: Resolved<WlDataSourceId> },
}

impl DragSource {
    pub fn initiator_client_id(self) -> ClientId {
        match self {
            Self::None { initiator_client_id } => initiator_client_id,
            Self::DataSource { source, .. } => source.client_id(),
        }
    }

    pub fn resolved(self) -> Option<Resolved<WlDataSourceId>> {
        match self {
            Self::None { .. } => None,
            Self::DataSource { source } => Some(source),
        }
    }

    pub fn object_id(self) -> Option<ObjectId> {
        match self {
            Self::None { .. } => None,
            Self::DataSource { source } => Some(source.object_id()),
        }
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Self::None { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, derive_more::Deref)]
pub struct DragTargetState {
    pub surface: Resolved<WlSurfaceId>,
}

impl DragTargetState {
    pub fn surface_id(self) -> WlSurfaceId {
        self.surface.wayland_id()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragPhase {
    Dragging,
    DropSent,
    Finished,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct DragNegotiationState {
    pub offer_ids: Vec<Resolved<WlDataOfferId>>,
    pub accepted_mime: Option<String>,
    pub destination_actions: u32,
    pub preferred_action: u32,
    pub compositor_action: u32,
    pub chosen_action: u32,
    pub finished: bool,
    pub has_finish_capable_offer: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DragState {
    pub source: DragSource,
    pub origin_surface: Resolved<WlSurfaceId>,
    pub icon_surface: Option<Resolved<WlSurfaceId>>,
    pub target: Option<DragTargetState>,
    pub negotiation: DragNegotiationState,
    pub phase: DragPhase,
}

/// Coalesced layout reconciliation work accumulated during `Phase::EventHandling`
/// and drained once in `Phase::Layout` by `ClientManagerAction::ReconcileLayout`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingLayoutReconcile {
    pub workspace: bool,
    pub layer_shell: bool,
    pub refresh_focus: bool,
    pub affected_outputs: Vec<OutputId>,
}

impl PendingLayoutReconcile {
    pub(crate) fn is_empty(&self) -> bool {
        !self.workspace
            && !self.layer_shell
            && !self.refresh_focus
            && self.affected_outputs.is_empty()
    }
}

pub struct State {
    pub objects: IndexMap<ObjectId, Box<dyn Object>>,
    pub root_surfaces: Vec<Resolved<WlSurfaceId>>,
    pub(crate) root_surface_process_info: BTreeMap<Resolved<WlSurfaceId>, Option<Rc<ProcessInfo>>>,
    pub layer_surface_objects: BTreeSet<Resolved<ZwlrLayerSurfaceV1Id>>,
    pub inputs: IndexMap<InputId, Input>,
    /// Declared before `drm` so `CpuWorker` drops and joins all worker threads before any DRM
    /// device or mapped BO is torn down.
    pub(crate) cpu_worker: Option<crate::cpu_worker::CpuWorker>,
    pub(crate) async_shm: crate::async_shm::AsyncShmDriver,
    pub(crate) udmabuf: crate::udmabuf::UdmabufHolder,
    pub drm: IndexMap<DrmId, Drm>,
    pub skipped_drm_devices: Vec<tema_ipc::SkippedDrmDevice>,
    pub outputs: IndexMap<OutputId, Output>,
    pub active_output: Option<OutputId>,
    pub workspace_groups: IndexMap<WorkspaceGroupId, WorkspaceGroup>,
    pub workspaces: IndexMap<WorkspaceId, Workspace>,
    pub output_workspace_groups: BTreeMap<OutputId, WorkspaceGroupId>,
    pub root_surface_workspaces: BTreeMap<Resolved<WlSurfaceId>, WorkspaceId>,
    pub(crate) pending_layout: PendingLayoutReconcile,
    pub(crate) pending_tiled_resize_roots: BTreeSet<Resolved<WlSurfaceId>>,
    /// Per-window layout state. Only a root that hosts a window has an entry.
    managed_windows: BTreeMap<WindowId, ManagedWindowState>,
    pub(crate) closing_snapshots: Vec<RetainedClosingSnapshot>,
    pub(crate) next_closing_snapshot_id: u64,
    pub root_geometry_cache: BTreeMap<Resolved<WlSurfaceId>, Cell<RootGeometryCacheEntry>>,
    pub(crate) client_process_info: BTreeMap<ClientId, Option<Rc<ProcessInfo>>>,
    /// Security-context metadata of live sandboxed clients, for IPC.
    pub(crate) client_security_contexts:
        BTreeMap<ClientId, Rc<crate::security_context::SecurityContextMetadata>>,
    /// Live toplevels, allocated in `xdg_surface.get_toplevel` and released with that role.
    pub(crate) windows: BTreeMap<WindowId, WindowEntry>,
    pub(crate) window_by_root: BTreeMap<Resolved<WlSurfaceId>, WindowId>,
    /// Next [`WindowId`] value. The first allocated id is 1.
    pub(crate) next_window_id: u64,
    /// Unblocked `hyprland_ctm_control_manager_v1` singleton; new binds are blocked while set.
    pub ctm_control_owner: Option<Resolved<HyprlandCtmControlManagerV1Id>>,
    /// `wl_data_offer`s keyed by the source object, so source teardown can drop them
    /// without scanning every client.
    pub data_offers_by_source: BTreeMap<ObjectId, BTreeSet<Resolved<WlDataOfferId>>>,
    pub next_workspace_serial: u32,
    pub backend_syncobj_globals: BTreeMap<DrmId, GlobalName>,
    pub backend_drm_lease_globals: BTreeMap<DrmId, GlobalName>,
    pub drm_lease_devices: Vec<Resolved<WpDrmLeaseDeviceV1Id>>,
    pub drm_leases: Vec<Resolved<WpDrmLeaseV1Id>>,
    pub session_active: bool,
    pub(crate) on_battery: bool,
    /// After a failed power-on TEST_ONLY, input before this instant does not retry.
    pub output_power_retry_after: Option<Instant>,
    /// `true` while at least one live DRM device has no connected monitor and is
    /// waiting for hotplug (`!Udev::awaiting_monitor.is_empty()`).
    pub has_awaiting_drm_monitor: bool,
    /// Live `ext_idle_notification_v1` objects. Destroying the manager does not clear this.
    pub idle_notifications: Vec<Resolved<ExtIdleNotificationV1Id>>,
    /// Shared linux-dmabuf format table. `None` until the first refresh.
    pub dmabuf_feedback: Option<Rc<crate::dmabuf_feedback::DmabufFeedbackTable>>,
    /// Live feedback objects. A surface entry is removed when that surface dies.
    pub dmabuf_feedbacks:
        Vec<crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::LiveDmabufFeedback>,
    /// Surface that could be scanned out on each output. Format may still be wrong.
    pub scanout_candidates: std::collections::BTreeMap<OutputId, Resolved<WlSurfaceId>>,
    /// Replaces `drm` for linux-dmabuf import tests. `None` uses the real devices.
    #[cfg(test)]
    pub(crate) dmabuf_importers: Option<Vec<crate::render::mock::MockDmabufImporter>>,
    /// Replaces the DRM lookup of `capture_dmabuf::dmabuf_constraints` in capture tests.
    #[cfg(test)]
    pub(crate) capture_dmabuf_override: Option<crate::capture_dmabuf::CaptureDmabufConstraints>,
    /// Replaces the linux-dmabuf main device lookup in capture tests.
    #[cfg(test)]
    pub(crate) dmabuf_main_device_override: Option<libc::dev_t>,
    /// Per-device mock renderers used by async SHM state-level tests.
    #[cfg(test)]
    pub(crate) test_async_shm_renderers: BTreeMap<DrmId, crate::render::mock::MockRenderer>,
    /// Live `zwp_idle_inhibitor_v1` objects, including ones left inert after surface destruction.
    pub idle_inhibitors: Vec<Resolved<ZwpIdleInhibitorV1Id>>,
    /// Last result of the visibility policy. Inhibitor-aware notifications follow this bit.
    pub idle_inhibitors_honored: bool,
    /// Secure lock. `locked` stays unsent until a later phase presents every active output.
    pub session_lock: crate::session_lock::SessionLock,
    /// Live screenshot protocol objects. The capture globals are advertised from `Globals::initialize`.
    pub capture: crate::capture::CaptureRegistry,
    #[cfg(test)]
    pub realize_closing_snapshots_in_tests: bool,
    pub frame_scheduler: BTreeMap<OutputId, OutputSchedulerSnapshot>,
    pub(crate) commit_queues: crate::wayland_objects::wl_surface::CommitQueues,
    /// Fifo barriers and timed commit waits, see `commit_gate`.
    pub(crate) commit_gate: crate::commit_gate::CommitGate,
    pub presentation: PresentationSubsystem,
    pub pending_buffer_releases: crate::sync::BufferReleaseQueue,
    pub globals: Globals,
    pub activation_tokens: ActivationTokenStore,
    /// xdg-foreign v1/v2 exports and imports, shared by both versions.
    pub(crate) xdg_foreign: crate::wayland_objects::xdg_foreign::XdgForeignRegistry,
    pub config: RuntimeConfig,
    pub config_errors: Vec<String>,
    /// One integer scale for the Xwayland wire. `ONE` in `default` mode.
    pub(crate) xwayland_wire_scale: WireScale,
    pub seats: crate::seats::Seats,
    pub xkb: Xkb,
    /// Snapshot topics marked dirty since the last IPC `Refresh`.
    pub(crate) ipc_dirty_topics: crate::ipc::TopicMask,
    /// False when the IPC socket failed to bind. Hooks then skip `Refresh`: the runner
    /// logs and drops an action whose model was never registered.
    pub(crate) ipc_enabled: bool,
    /// Last IPC `bell` for this window. `None` is a ring with no surface.
    pub(crate) bell_last: BTreeMap<Option<WindowId>, Instant>,
    /// Loaded xdg session store. `None` when no state directory is available.
    pub(crate) session_store: Option<crate::session_store::SessionStore>,
    /// Advertised `xdg_session_manager_v1`, when the config and the store both allow it.
    pub(crate) session_manager_global: Option<GlobalName>,
    /// Sessions a client currently holds. The key is the session id.
    pub(crate) live_sessions: BTreeMap<String, crate::session::LiveSession>,
    pub color_manager: ColorManager,
    /// Image-description id changes. `request_output_color_redraws` drains this
    /// and sends `image_description_changed` plus feedback updates.
    output_description_changes: Vec<OutputId>,
    /// Same changes, waiting for a full-output frame.
    output_color_redraws: Vec<OutputId>,
    /// Connectors that already logged an EDID chromaticity fallback.
    edid_fallback_logged: BTreeSet<String>,
    hdr_rejected_logged: BTreeSet<String>,
    pub night_light: crate::night_light::NightLightState,
    pub dim_brightness: Option<crate::night_light::NightBrightness>,
    pub(crate) last_input_activity: Option<Instant>,
    pub(crate) idle_policy: crate::idle_policy::IdlePolicyState,
    pub(crate) window_switcher: Option<crate::window_switcher::WindowSwitcherSession>,
    pub eis_barriers: crate::eis::barriers::EisBarrierState,
    pub(crate) global_shortcuts: crate::global_shortcuts::GlobalShortcutRegistry,
    pub anr: crate::anr::AnrState,
    pub(crate) next_virtual_output_id: u64,
}

const INITIAL_WORKSPACES_PER_OUTPUT: usize = crate::config::DEFAULT_WORKSPACES_PER_OUTPUT;

fn non_wrapping_workspace_neighbor(
    group: &WorkspaceGroup,
    from: WorkspaceId,
    direction: WorkspaceTransitionDirection,
) -> Option<Option<WorkspaceId>> {
    let index = group
        .workspaces
        .iter()
        .position(|workspace| *workspace == from)?;
    Some(match direction {
        WorkspaceTransitionDirection::Next => group.workspaces.get(index + 1).copied(),
        WorkspaceTransitionDirection::Previous => index
            .checked_sub(1)
            .and_then(|i| group.workspaces.get(i).copied()),
    })
}

fn workspace_transition_direction(
    group: &WorkspaceGroup,
    from: WorkspaceId,
    to: WorkspaceId,
) -> WorkspaceTransitionDirection {
    let from_index = group
        .workspaces
        .iter()
        .position(|workspace_id| *workspace_id == from);
    let to_index = group
        .workspaces
        .iter()
        .position(|workspace_id| *workspace_id == to);
    match (from_index, to_index) {
        (Some(from_index), Some(to_index)) if to_index < from_index => {
            WorkspaceTransitionDirection::Previous
        }
        _ => WorkspaceTransitionDirection::Next,
    }
}

fn transition_side_animation(
    animations: &crate::animation_config::AnimationsConfig,
    transition: WorkspaceGroupTransition,
    workspace_id: WorkspaceId,
) -> crate::animation_config::ResolvedAnimation {
    let showing_incoming = transition.goal() == crate::visual_animation::UnitValue::ONE;
    if workspace_id == transition.from_workspace() {
        if showing_incoming {
            animations.workspace_out()
        } else {
            animations.workspace_in()
        }
    } else if showing_incoming {
        animations.workspace_in()
    } else {
        animations.workspace_out()
    }
}

fn transition_workspace_pose(
    animations: &crate::animation_config::AnimationsConfig,
    transition: WorkspaceGroupTransition,
    workspace_id: WorkspaceId,
    scale_for_swipe: bool,
) -> (f64, crate::visual_animation::UnitValue) {
    let (mut offset, mut alpha) = transition.normalized_offset_and_alpha(workspace_id);
    let side_anim = transition_side_animation(animations, transition, workspace_id);
    if !transition.from_swipe() {
        if !side_anim.slides() {
            offset = 0.0;
        } else if scale_for_swipe {
            offset *= side_anim.slide_fraction();
        }
    }
    if !side_anim.fades() {
        alpha = crate::visual_animation::UnitValue::ONE;
    }
    (offset, alpha)
}

/// Why [`State::output_tearing_candidate`] found no window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TearingCandidateDenial {
    Config,
    SessionLock,
    WorkspaceTransition,
    Hint,
}

/// True when a growing tile's committed surface tree already covers the new
/// tile content size, even though the root surface's `window_geometry` is still
/// at the previous smaller size (e.g. a desynchronized EGL subsurface committed
/// its resized buffer before the root committed `set_window_geometry`).
fn surface_tree_covers_grown_tiled_content(
    geometry: crate::root_geometry::CommittedRootGeometry,
) -> bool {
    let (Some(surface_bounds), Some(window_local)) =
        (geometry.surface_bounds_local, geometry.logical_window_local)
    else {
        return false;
    };
    let content = geometry.content_rect_global();
    if window_local.width >= content.width && window_local.height >= content.height {
        return false;
    }
    let covered_w = surface_bounds.x2().saturating_sub(window_local.x);
    let covered_h = surface_bounds.y2().saturating_sub(window_local.y);
    covered_w >= content.width && covered_h >= content.height
}

/// Visual content box: `visual_frame` shrunk by the same edge gaps that put
/// `content` inside `frame`. Fullscreen has no gap, so the result is the frame.
fn visual_content_rect(frame: RectI, content: RectI, visual_frame: RectI) -> RectI {
    let left = content.x.saturating_sub(frame.x);
    let top = content.y.saturating_sub(frame.y);
    let right = frame.x2().saturating_sub(content.x2());
    let bottom = frame.y2().saturating_sub(content.y2());
    RectI::new(
        visual_frame.x.saturating_add(left),
        visual_frame.y.saturating_add(top),
        visual_frame
            .width
            .saturating_sub(left.saturating_add(right))
            .max(1),
        visual_frame
            .height
            .saturating_sub(top.saturating_add(bottom))
            .max(1),
    )
    .unwrap_or(visual_frame)
}

impl State {
    // Root wrappers that still have callers. Each one resolves `window_for_root` and calls
    // the window function.
    //
    // - `managed_window`, `managed_window_mut`, `is_managed_window`, `managed_root_surface_state`,
    //   `managed_windows`, `insert_managed_window`, `remove_managed_window`
    // - `root_surface_is_mapped`, `prepare_root_surface_initial_layout`, `confirm_root_surface_mapped`
    // - `root_surface_is_fullscreen`, `is_tiled_root_surface`, `is_floating_root_surface`
    // - `set_root_surface_floating`, `set_root_surface_fullscreen`
    // - `retile_root_surface_after_drag`, `take_scheduled_floating_restore_state`
    //
    // `focused_root_surface` stays: keyboard focus is a surface. `focused_window` reads it.
    // `raise_root_surface` stays for roots that are not in the layout; the layout raise is
    // `raise_window`. `assign_root_surface_to_workspace` stays for every root.
    // `assign_window_to_workspace` looks the root up. Geometry, outputs, popups, and process
    // info stay on the root.

    pub(crate) fn new(
        globals: Globals,
        config: RuntimeConfig,
        keyboard: KeyboardState,
        xkb: Xkb,
    ) -> Self {
        let night_light = crate::night_light::NightLightState::from_config(config.night_light);
        Self {
            objects: Default::default(),
            root_surfaces: Default::default(),
            root_surface_process_info: Default::default(),
            layer_surface_objects: Default::default(),
            inputs: Default::default(),
            cpu_worker: None,
            async_shm: crate::async_shm::AsyncShmDriver::new(),
            udmabuf: crate::udmabuf::UdmabufHolder::new(),
            drm: Default::default(),
            skipped_drm_devices: Vec::new(),
            outputs: Default::default(),
            active_output: None,
            workspace_groups: Default::default(),
            workspaces: Default::default(),
            output_workspace_groups: Default::default(),
            root_surface_workspaces: Default::default(),
            pending_layout: PendingLayoutReconcile::default(),
            pending_tiled_resize_roots: BTreeSet::new(),
            managed_windows: Default::default(),
            closing_snapshots: Vec::new(),
            next_closing_snapshot_id: 1,
            root_geometry_cache: Default::default(),
            client_process_info: Default::default(),
            client_security_contexts: Default::default(),
            windows: Default::default(),
            window_by_root: Default::default(),
            next_window_id: 1,
            ctm_control_owner: None,
            data_offers_by_source: Default::default(),
            next_workspace_serial: 1,
            backend_syncobj_globals: Default::default(),
            backend_drm_lease_globals: Default::default(),
            drm_lease_devices: Vec::new(),
            drm_leases: Vec::new(),
            session_active: true,
            on_battery: false,
            output_power_retry_after: None,
            has_awaiting_drm_monitor: false,
            idle_notifications: Vec::new(),
            dmabuf_feedback: None,
            dmabuf_feedbacks: Vec::new(),
            scanout_candidates: Default::default(),
            #[cfg(test)]
            dmabuf_importers: None,
            #[cfg(test)]
            capture_dmabuf_override: None,
            #[cfg(test)]
            dmabuf_main_device_override: None,
            #[cfg(test)]
            test_async_shm_renderers: BTreeMap::new(),
            idle_inhibitors: Vec::new(),
            idle_inhibitors_honored: false,
            session_lock: Default::default(),
            capture: Default::default(),
            #[cfg(test)]
            realize_closing_snapshots_in_tests: false,
            frame_scheduler: Default::default(),
            commit_queues: Default::default(),
            commit_gate: Default::default(),
            presentation: Default::default(),
            pending_buffer_releases: Default::default(),
            globals,
            activation_tokens: Default::default(),
            xdg_foreign: Default::default(),
            config,
            config_errors: Vec::new(),
            xwayland_wire_scale: WireScale::ONE,
            seats: crate::seats::Seats::new(keyboard, xkb.create_keyboard_state()),
            xkb,
            ipc_dirty_topics: crate::ipc::TopicMask::empty(),
            ipc_enabled: false,
            bell_last: BTreeMap::new(),
            session_store: None,
            session_manager_global: None,
            live_sessions: BTreeMap::new(),
            color_manager: ColorManager::new(),
            output_description_changes: Vec::new(),
            output_color_redraws: Vec::new(),
            edid_fallback_logged: BTreeSet::new(),
            hdr_rejected_logged: BTreeSet::new(),
            night_light,
            dim_brightness: None,
            last_input_activity: None,
            idle_policy: crate::idle_policy::IdlePolicyState::default(),
            window_switcher: None,
            eis_barriers: Default::default(),
            global_shortcuts: Default::default(),
            anr: Default::default(),
            next_virtual_output_id: 1,
        }
    }

    pub fn drain_pending_buffer_releases(&self, dispatcher: &mut crate::runner::Dispatcher) {
        self.pending_buffer_releases.drain_into(dispatcher);
    }

    pub(crate) fn schedule_tiled_resize_step(
        &mut self,
        dispatcher: &mut crate::runner::Dispatcher,
        roots: impl IntoIterator<Item = Resolved<WlSurfaceId>>,
    ) {
        let mut any = false;
        for root in roots {
            self.pending_tiled_resize_roots.insert(root);
            any = true;
        }
        if any {
            dispatcher.dispatch(crate::clients::ClientManagerAction::TiledResizeStep);
        }
    }

    pub(crate) fn schedule_workspace_reconcile(
        &mut self,
        dispatcher: &mut crate::runner::Dispatcher,
    ) {
        self.pending_layout.workspace = true;
        dispatcher.dispatch(crate::clients::ClientManagerAction::ReconcileLayout);
    }

    pub(crate) fn schedule_layer_shell_reconcile(
        &mut self,
        dispatcher: &mut crate::runner::Dispatcher,
    ) {
        self.pending_layout.layer_shell = true;
        dispatcher.dispatch(crate::clients::ClientManagerAction::ReconcileLayout);
    }

    pub(crate) fn schedule_workspace_publish(
        &mut self,
        dispatcher: &mut crate::runner::Dispatcher,
        affected_outputs: impl IntoIterator<Item = OutputId>,
    ) {
        self.pending_layout.workspace = true;
        self.pending_layout.refresh_focus = true;
        self.pending_layout
            .affected_outputs
            .extend(affected_outputs);
        dispatcher.dispatch(crate::clients::ClientManagerAction::ReconcileLayout);
    }

    pub(crate) fn take_pending_layout_reconcile(&mut self) -> PendingLayoutReconcile {
        std::mem::take(&mut self.pending_layout)
    }

    pub fn drain_pending_texture_invalidations(&mut self) {
        let (dmabufs, shms) = crate::buffer_content::take_pending_texture_invalidations();
        if dmabufs.is_empty() && shms.is_empty() {
            return;
        }
        let drm_ids: Vec<_> = self.drm.iter().map(|(id, _)| id).collect();
        for drm_id in drm_ids {
            if let Some(drm) = self.drm.try_get_mut(drm_id) {
                drm.invalidate_cached_textures(&dmabufs, &shms);
            }
        }
    }

    fn next_workspace_stable_id(&mut self) -> String {
        let serial = self.next_workspace_serial;
        self.next_workspace_serial = self.next_workspace_serial.saturating_add(1);
        format!("workspace-{serial}")
    }

    fn primary_output_for_workspace_group(&self, group_id: WorkspaceGroupId) -> Option<OutputId> {
        self.workspace_groups
            .try_get(group_id)
            .and_then(|group| group.outputs.iter().copied().next())
    }

    fn default_workspace_name_for_group(&self, group_id: WorkspaceGroupId) -> String {
        self.workspace_groups
            .try_get(group_id)
            .map(|group| group.workspaces.len() + 1)
            .unwrap_or(1)
            .to_string()
    }

    fn refresh_workspace_coordinates_for_group(&mut self, group_id: WorkspaceGroupId) {
        let Some(workspace_ids) = self
            .workspace_groups
            .try_get(group_id)
            .map(|group| group.workspaces.clone())
        else {
            return;
        };
        for (index, workspace_id) in workspace_ids.into_iter().enumerate() {
            let Some(workspace) = self.workspaces.try_get_mut(workspace_id) else {
                continue;
            };
            workspace.coordinates = vec![(index + 1) as u32];
        }
    }

    fn clear_workspace_coordinates(&mut self, workspace_id: WorkspaceId) {
        let Some(workspace) = self.workspaces.try_get_mut(workspace_id) else {
            return;
        };
        workspace.coordinates.clear();
    }

    pub fn workspace_group_for_output(&self, output_id: OutputId) -> Option<WorkspaceGroupId> {
        self.output_workspace_groups.get(&output_id).copied()
    }

    pub fn active_workspace_for_group(&self, group_id: WorkspaceGroupId) -> Option<WorkspaceId> {
        self.workspace_groups
            .try_get(group_id)
            .and_then(|group| group.active_workspace)
    }

    pub fn active_workspace_for_output(&self, output_id: OutputId) -> Option<WorkspaceId> {
        self.workspace_group_for_output(output_id)
            .and_then(|group_id| self.active_workspace_for_group(group_id))
    }

    fn surface_has_non_workspace_role(&self, surface: Resolved<WlSurfaceId>) -> bool {
        surface.try_ref(self).is_some_and(|wl_surface| {
            matches!(
                wl_surface.role(),
                crate::wayland_objects::wl_surface::Role::LayerSurface
                    | crate::wayland_objects::wl_surface::Role::LockSurface
                    | crate::wayland_objects::wl_surface::Role::InputPopup
                    | crate::wayland_objects::wl_surface::Role::Cursor
                    | crate::wayland_objects::wl_surface::Role::DndIcon
            )
        })
    }

    pub fn root_surface_workspace(&self, surface: Resolved<WlSurfaceId>) -> Option<WorkspaceId> {
        if self.surface_has_non_workspace_role(surface) {
            return None;
        }
        if let Some(parent_surface) = self.popup_parent_surface(surface) {
            let parent_root = self.root_surface_for_surface(parent_surface)?;
            if self.surface_has_non_workspace_role(parent_root) {
                return None;
            }
            return self.root_surface_workspaces.get(&parent_root).copied();
        }
        self.root_surface_workspaces.get(&surface).copied()
    }

    pub fn managed_window_state(&self, window: WindowId) -> Option<&ManagedWindowState> {
        self.managed_windows.get(&window)
    }

    pub fn managed_window_state_mut(
        &mut self,
        window: WindowId,
    ) -> Option<&mut ManagedWindowState> {
        self.managed_windows.get_mut(&window)
    }

    pub fn managed_window_states(&self) -> impl Iterator<Item = (WindowId, &ManagedWindowState)> {
        self.managed_windows
            .iter()
            .map(|(window, managed)| (*window, managed))
    }

    pub fn managed_window(&self, root: Resolved<WlSurfaceId>) -> Option<&ManagedWindowState> {
        self.managed_window_state(self.window_for_root(root)?)
    }

    pub fn managed_window_mut(
        &mut self,
        root: Resolved<WlSurfaceId>,
    ) -> Option<&mut ManagedWindowState> {
        self.managed_window_state_mut(self.window_for_root(root)?)
    }

    pub fn managed_windows(
        &self,
    ) -> impl Iterator<Item = (Resolved<WlSurfaceId>, &ManagedWindowState)> {
        let states = &self.managed_windows;
        self.window_by_root
            .iter()
            .filter_map(move |(root, window)| states.get(window).map(|managed| (*root, managed)))
    }

    pub fn is_managed_window(&self, root: Resolved<WlSurfaceId>) -> bool {
        self.window_for_root(root)
            .is_some_and(|window| self.managed_window_state(window).is_some())
    }

    pub(crate) fn replace_managed_window_state(
        &mut self,
        window: WindowId,
        managed: ManagedWindowState,
    ) -> Option<ManagedWindowState> {
        self.managed_windows.insert(window, managed)
    }

    pub(crate) fn take_managed_window(&mut self, window: WindowId) -> Option<ManagedWindowState> {
        let managed = self.managed_windows.remove(&window);
        self.destroy_window(window);
        managed
    }

    #[cfg(test)]
    pub(crate) fn insert_managed_window(
        &mut self,
        root: Resolved<WlSurfaceId>,
        managed: ManagedWindowState,
    ) -> Option<ManagedWindowState> {
        let window = if let Some(window) = self.window_for_root(root) {
            window
        } else {
            let window = self.allocate_window_id();
            self.insert_window(window, root, ObjectId::from(1_000_000usize));
            window
        };
        self.replace_managed_window_state(window, managed)
    }

    pub(crate) fn remove_managed_window(
        &mut self,
        root: Resolved<WlSurfaceId>,
    ) -> Option<ManagedWindowState> {
        self.take_managed_window(self.window_for_root(root)?)
    }

    pub fn managed_root_surface_state(
        &self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<&ManagedWindowState> {
        self.managed_window(surface)
    }

    fn fresh_managed_window(
        &self,
        root: Resolved<WlSurfaceId>,
        workspace_id: WorkspaceId,
    ) -> ManagedWindowState {
        ManagedWindowState {
            workspace_id,
            mode: ManagedWindowMode::Tiled,
            fullscreen: false,
            maximized: false,
            mapped: false,
            awaiting_initial_layout: true,
            remembered_floating_state: None,
            restore_floating_state_on_next_configure: false,
            hold_floating_layout: false,
            resize_anchor: None,
            floating_frame_origin: None,
            tiled_content_basis: None,
            urgent: false,
            focus_animation: FocusVisualAnimation::settled(self.focus_visual_base(root)),
            lifecycle_animation: WindowLifecycleAnimation::idle(),
            geometry_animation: WindowGeometryAnimation::unarmed(),
        }
    }

    /// Creates tiled state for a window that was just registered.
    ///
    /// The workspace is the one the root already belongs to. When the root has none yet,
    /// this assigns the active workspace. Without a workspace the window has no state.
    pub(crate) fn attach_fresh_managed_window(
        &mut self,
        id: WindowId,
        root: Resolved<WlSurfaceId>,
    ) {
        // Read the workspace map directly. `root_surface_workspace` also resolves popup
        // parents through `try_ref`, and this runs from `xdg_surface.get_toplevel` while
        // that `xdg_surface` is grabbed.
        let workspace_id =
            if let Some(workspace_id) = self.root_surface_workspaces.get(&root).copied() {
                workspace_id
            } else {
                let Some(workspace_id) = self
                    .active_output_id()
                    .and_then(|output_id| self.active_workspace_for_output(output_id))
                    .or_else(|| {
                        self.workspace_groups
                            .iter()
                            .find_map(|(_, group)| group.active_workspace)
                    })
                else {
                    return;
                };
                if !self.assign_root_surface_to_workspace(root, workspace_id) {
                    return;
                }
                workspace_id
            };
        let managed = self.fresh_managed_window(root, workspace_id);
        self.managed_windows.insert(id, managed);
    }

    /// Drops layout state and takes the root out of its workspace layout.
    pub(crate) fn drop_managed_window(&mut self, id: WindowId, root: Resolved<WlSurfaceId>) {
        self.managed_windows.remove(&id);
        let Some(workspace_id) = self.root_surface_workspaces.get(&root).copied() else {
            return;
        };
        let Some(workspace) = self.workspaces.try_get_mut(workspace_id) else {
            return;
        };
        workspace.layout.remove_window(id);
        workspace.layout.release_rule_monocle_window(id);
    }

    pub fn take_window_floating_restore(
        &mut self,
        window: WindowId,
    ) -> Option<RememberedFloatingState> {
        let managed = self.managed_window_state_mut(window)?;
        std::mem::take(&mut managed.restore_floating_state_on_next_configure)
            .then_some(managed.remembered_floating_state)
            .flatten()
    }

    pub fn take_scheduled_floating_restore_state(
        &mut self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<RememberedFloatingState> {
        self.take_window_floating_restore(self.window_for_root(surface)?)
    }

    pub fn window_is_mapped(&self, window: WindowId) -> bool {
        self.managed_window_state(window)
            .is_some_and(|managed| managed.mapped)
    }

    pub fn root_surface_is_mapped(&self, surface: Resolved<WlSurfaceId>) -> bool {
        self.window_for_root(surface)
            .is_some_and(|window| self.window_is_mapped(window))
    }

    pub fn prepare_window_initial_layout(&mut self, window: WindowId) -> bool {
        let Some(root) = self.window_root_surface(window) else {
            return false;
        };
        let Some(workspace_id) = self
            .managed_window_state(window)
            .map(|managed| managed.workspace_id)
            .or_else(|| self.ensure_root_surface_workspace(root))
        else {
            return false;
        };
        let Some(managed) = self.managed_window_state_mut(window) else {
            return false;
        };
        if (managed.mode != ManagedWindowMode::Tiled && !managed.fullscreen && !managed.maximized)
            || managed.mapped
        {
            return false;
        }
        if managed.awaiting_initial_layout {
            return true;
        }
        managed.awaiting_initial_layout = true;
        tiling::mark_workspace_dirty(self, workspace_id);
        true
    }

    pub fn prepare_root_surface_initial_layout(&mut self, surface: Resolved<WlSurfaceId>) -> bool {
        self.window_for_root(surface)
            .is_some_and(|window| self.prepare_window_initial_layout(window))
    }

    pub fn confirm_window_mapped(&mut self, window: WindowId) {
        let Some(workspace_id) = self
            .managed_window_state(window)
            .map(|managed| managed.workspace_id)
        else {
            return;
        };
        let Some(managed) = self.managed_window_state_mut(window) else {
            return;
        };
        if !managed.awaiting_initial_layout {
            return;
        }
        managed.awaiting_initial_layout = false;
        tiling::mark_workspace_dirty(self, workspace_id);
    }

    pub fn confirm_root_surface_mapped(&mut self, surface: Resolved<WlSurfaceId>) {
        if let Some(window) = self.window_for_root(surface) {
            self.confirm_window_mapped(window);
        }
    }

    pub fn workspace_ids(&self) -> Vec<WorkspaceId> {
        self.workspaces
            .iter()
            .map(|(workspace_id, _)| workspace_id)
            .collect()
    }

    pub fn workspace_group_ids(&self) -> Vec<WorkspaceGroupId> {
        self.workspace_groups
            .iter()
            .map(|(group_id, _)| group_id)
            .collect()
    }

    pub fn create_workspace_group_for_output(&mut self, output_id: OutputId) -> WorkspaceGroupId {
        if let Some(group_id) = self.workspace_group_for_output(output_id) {
            return group_id;
        }
        let group_id = self.workspace_groups.insert(WorkspaceGroup {
            outputs: BTreeSet::from([output_id]),
            workspaces: Vec::new(),
            active_workspace: None,
            transition: None,
        });
        self.output_workspace_groups.insert(output_id, group_id);
        if self.adopt_workspaces_for_output(output_id, group_id) {
            return group_id;
        }
        let initial_count = self
            .outputs
            .try_get(output_id)
            .map(|output| self.config.output_workspaces(&output.name))
            .unwrap_or(self.config.general.workspaces)
            .clamp(
                crate::config::MIN_WORKSPACES_PER_OUTPUT,
                crate::config::MAX_WORKSPACES_PER_OUTPUT,
            );
        let mut first_workspace = None;
        for _ in 0..initial_count {
            let workspace_id = self.create_workspace(Some(group_id), None);
            first_workspace.get_or_insert(workspace_id);
        }
        if let Some(workspace_id) = first_workspace {
            if let Some(group) = self.workspace_groups.try_get_mut(group_id) {
                group.active_workspace = Some(workspace_id);
            }
        }
        group_id
    }

    /// Give an output that joins the layout the workspaces that belong on it: the ones
    /// evacuated from an output of the same name, and every workspace left without a
    /// group when the last output went away. Returns whether it took any.
    fn adopt_workspaces_for_output(
        &mut self,
        output_id: OutputId,
        group_id: WorkspaceGroupId,
    ) -> bool {
        let name = self
            .outputs
            .try_get(output_id)
            .map(|output| output.name.clone());
        let returning: Vec<WorkspaceId> = self
            .workspaces
            .iter()
            .filter(|(_, workspace)| {
                workspace.group.is_none()
                    || (name.is_some()
                        && workspace.home_output == name
                        && workspace.group != Some(group_id))
            })
            .map(|(workspace_id, _)| workspace_id)
            .collect();
        for workspace_id in &returning {
            let Some(workspace) = self.workspaces.try_get(*workspace_id) else {
                continue;
            };
            // A workspace of another output only stays here until that output is back.
            let foreign_home = workspace
                .home_output
                .clone()
                .filter(|home| Some(home) != name.as_ref());
            let orphan_origin = workspace.orphan_origin;
            self.move_workspace_to_group_output(*workspace_id, group_id);
            if let (Some((x, y)), Some(bounds)) = (orphan_origin, self.output_bounds(output_id)) {
                self.translate_workspace_floating_windows(
                    *workspace_id,
                    bounds.x - x,
                    bounds.y - y,
                );
            }
            if let Some(workspace) = self.workspaces.try_get_mut(*workspace_id) {
                workspace.home_output = foreign_home;
            }
            tiling::mark_workspace_dirty(self, *workspace_id);
        }
        !returning.is_empty()
    }

    pub fn create_workspace(
        &mut self,
        group_id: Option<WorkspaceGroupId>,
        requested_name: Option<String>,
    ) -> WorkspaceId {
        let group_id =
            group_id.filter(|group_id| self.workspace_groups.try_get(*group_id).is_some());
        let name = requested_name
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| {
                group_id
                    .map(|group_id| self.default_workspace_name_for_group(group_id))
                    .unwrap_or_else(|| "workspace".to_string())
            });
        let stable_id = self.next_workspace_stable_id();
        let workspace_id = self.workspaces.insert(Workspace {
            stable_id,
            name,
            coordinates: Vec::new(),
            group: group_id,
            home_output: None,
            orphan_origin: None,
            root_surfaces: BTreeSet::new(),
            layout: WorkspaceLayout::default(),
        });
        if let Some(group_id) = group_id {
            if let Some(group) = self.workspace_groups.try_get_mut(group_id) {
                group.workspaces.push(workspace_id);
                if group.active_workspace.is_none() {
                    group.active_workspace = Some(workspace_id);
                }
            }
            self.refresh_workspace_coordinates_for_group(group_id);
        }
        workspace_id
    }

    fn ensure_group_has_active_workspace(&mut self, group_id: WorkspaceGroupId) {
        let Some(group_snapshot) = self.workspace_groups.try_get(group_id).cloned() else {
            return;
        };
        let still_valid = group_snapshot
            .active_workspace
            .is_some_and(|workspace_id| group_snapshot.workspaces.contains(&workspace_id));
        if still_valid {
            return;
        }
        if let Some(next_active) = group_snapshot.workspaces.first().copied() {
            if let Some(group) = self.workspace_groups.try_get_mut(group_id) {
                group.active_workspace = Some(next_active);
            }
            return;
        }
        if group_snapshot.outputs.is_empty() {
            if let Some(group) = self.workspace_groups.try_get_mut(group_id) {
                group.active_workspace = None;
            }
            return;
        }
        let workspace_id = self.create_workspace(Some(group_id), None);
        if let Some(group) = self.workspace_groups.try_get_mut(group_id) {
            group.active_workspace = Some(workspace_id);
        }
    }

    pub fn set_workspace_name(
        &mut self,
        workspace_id: WorkspaceId,
        requested_name: impl Into<String>,
    ) -> bool {
        let Some(workspace) = self.workspaces.try_get_mut(workspace_id) else {
            return false;
        };
        let name = requested_name.into();
        if name.trim().is_empty() || workspace.name == name {
            return false;
        }
        workspace.name = name;
        true
    }

    pub fn assign_workspace_to_group(
        &mut self,
        workspace_id: WorkspaceId,
        new_group_id: Option<WorkspaceGroupId>,
    ) -> bool {
        let new_group_id = match new_group_id {
            Some(group_id) if self.workspace_groups.try_get(group_id).is_some() => Some(group_id),
            Some(_) => return false,
            None => None,
        };
        let Some(old_group_id) = self.workspaces.try_get(workspace_id).and_then(|w| w.group) else {
            if let Some(workspace) = self.workspaces.try_get_mut(workspace_id) {
                workspace.group = new_group_id;
                workspace.home_output = None;
                workspace.orphan_origin = None;
            }
            if let Some(group_id) = new_group_id {
                if let Some(group) = self.workspace_groups.try_get_mut(group_id) {
                    if !group.workspaces.contains(&workspace_id) {
                        group.workspaces.push(workspace_id);
                    }
                    if group.active_workspace.is_none() {
                        group.active_workspace = Some(workspace_id);
                    }
                }
                self.refresh_workspace_coordinates_for_group(group_id);
            } else {
                self.clear_workspace_coordinates(workspace_id);
            }
            return true;
        };
        if Some(old_group_id) == new_group_id {
            return false;
        }
        if let Some(old_group) = self.workspace_groups.try_get_mut(old_group_id) {
            old_group
                .workspaces
                .retain(|candidate| *candidate != workspace_id);
            if old_group.active_workspace == Some(workspace_id) {
                old_group.active_workspace = old_group.workspaces.first().copied();
            }
        }
        if let Some(workspace) = self.workspaces.try_get_mut(workspace_id) {
            workspace.group = new_group_id;
            workspace.home_output = None;
            workspace.orphan_origin = None;
        }
        if let Some(group_id) = new_group_id {
            if let Some(group) = self.workspace_groups.try_get_mut(group_id) {
                if !group.workspaces.contains(&workspace_id) {
                    group.workspaces.push(workspace_id);
                }
                if group.active_workspace.is_none() {
                    group.active_workspace = Some(workspace_id);
                }
            }
        }
        self.refresh_workspace_coordinates_for_group(old_group_id);
        self.ensure_group_has_active_workspace(old_group_id);
        self.clear_invalid_workspace_transition(old_group_id);
        if let Some(group_id) = new_group_id {
            self.refresh_workspace_coordinates_for_group(group_id);
            self.clear_invalid_workspace_transition(group_id);
        } else {
            self.clear_workspace_coordinates(workspace_id);
        }
        true
    }

    pub fn activate_workspace(&mut self, workspace_id: WorkspaceId) -> bool {
        if self.session_lock.input_gated() {
            return false;
        }
        let previous_workspace = self
            .workspaces
            .try_get(workspace_id)
            .and_then(|workspace| workspace.group)
            .and_then(|group_id| self.active_workspace_for_group(group_id));
        let Some(group_id) = self
            .workspaces
            .try_get(workspace_id)
            .and_then(|workspace| workspace.group)
        else {
            return false;
        };
        let Some(group) = self.workspace_groups.try_get_mut(group_id) else {
            return false;
        };
        if group.active_workspace == Some(workspace_id) {
            return false;
        }
        group.active_workspace = Some(workspace_id);
        self.sync_workspace_transition(group_id, previous_workspace, workspace_id);
        if let Some(previous_workspace) = previous_workspace {
            tiling::mark_workspace_dirty(self, previous_workspace);
        }
        tiling::mark_workspace_dirty(self, workspace_id);
        // Activation does not choose a focus target. The window that already owns
        // keyboard focus is cleared here; a later focus change clears the window that receives it.
        self.clear_focused_window_urgency_on(workspace_id);
        true
    }

    /// Install a tracking slide from the active workspace of the active output's
    /// group to its non-wrapping neighbor in `direction`, or an edge-rubberband
    /// tracking transition when already at the first or last workspace.
    /// A running non-tracking transition hands off its current pose to a normal slide.
    pub(crate) fn begin_workspace_swipe(
        &mut self,
        seat: crate::seats::SeatId,
        direction: WorkspaceTransitionDirection,
    ) -> Option<WorkspaceSwipeStart> {
        if self.session_lock.input_gated() {
            return None;
        }
        if self.config.animations.workspace_in().duration().is_zero()
            && self.config.animations.workspace_out().duration().is_zero()
        {
            return None;
        }
        let output_id = self
            .active_output_id_for_seat(seat)
            .or_else(|| self.fallback_output_id())?;
        let group_id = self.workspace_group_for_output(output_id)?;
        let group = self.workspace_groups.try_get_mut(group_id)?;
        let from = group.active_workspace?;
        let existing_transition = match group.transition {
            Some(transition) if transition.is_tracking() => return None,
            other => other,
        };
        let neighbor = non_wrapping_workspace_neighbor(group, from, direction)?;
        let (to, rubberband, transition) = match neighbor {
            Some(to) => {
                let transition = match existing_transition {
                    Some(existing) => {
                        let (start_offset, start_alpha) = transition_workspace_pose(
                            &self.config.animations,
                            existing,
                            from,
                            true,
                        );
                        WorkspaceGroupTransition::tracking_interrupted(
                            from,
                            to,
                            direction,
                            start_offset,
                            start_alpha,
                        )
                    }
                    None => WorkspaceGroupTransition::tracking(from, to, direction),
                };
                (to, false, transition)
            }
            None => (from, true, WorkspaceGroupTransition::tracking_rubberband(from, direction)),
        };
        group.transition = Some(transition);
        Some(WorkspaceSwipeStart { group_id, from, to, direction, rubberband })
    }

    /// Retarget an active tracked swipe to the opposite direction when crossing `0.0`.
    pub(crate) fn retarget_workspace_swipe(
        &mut self,
        swipe: &mut WorkspaceSwipeStart,
        new_direction: WorkspaceTransitionDirection,
    ) -> bool {
        if self.tracked_transition_mut(*swipe).is_none() {
            return false;
        }
        let Some(group) = self.workspace_groups.try_get_mut(swipe.group_id) else {
            return false;
        };
        let Some(neighbor) = non_wrapping_workspace_neighbor(group, swipe.from, new_direction)
        else {
            return false;
        };
        let (next_to, is_rubberband) = match neighbor {
            Some(to) => (to, false),
            None => (swipe.from, true),
        };
        let Some(transition) = group.transition.as_mut() else {
            return false;
        };
        transition.retarget_tracking(next_to, new_direction, is_rubberband);
        swipe.to = next_to;
        swipe.direction = new_direction;
        swipe.rubberband = is_rubberband;
        true
    }

    /// The group's transition, when it still matches the tracked swipe `swipe`.
    fn tracked_transition_mut(
        &mut self,
        swipe: WorkspaceSwipeStart,
    ) -> Option<&mut WorkspaceGroupTransition> {
        self.workspace_groups
            .try_get_mut(swipe.group_id)?
            .transition
            .as_mut()
            .filter(|transition| {
                transition.is_tracking()
                    && transition.from_workspace() == swipe.from
                    && transition.to_workspace() == swipe.to
                    && transition.direction() == swipe.direction
                    && transition.is_rubberband() == swipe.rubberband
            })
    }

    /// `None`: the slide is no longer ours. `Some(changed)` otherwise.
    pub(crate) fn set_workspace_swipe_progress(
        &mut self,
        swipe: WorkspaceSwipeStart,
        progress: UnitValue,
    ) -> Option<bool> {
        Some(
            self.tracked_transition_mut(swipe)?
                .set_tracked_progress(progress),
        )
    }

    /// `None`: the slide is no longer ours. `Some(needs_frames)` otherwise.
    pub(crate) fn set_workspace_swipe_target(
        &mut self,
        swipe: WorkspaceSwipeStart,
        target: f64,
        velocity_px_ms: f64,
    ) -> Option<bool> {
        Some(
            self.tracked_transition_mut(swipe)?
                .set_tracked_target(target, velocity_px_ms),
        )
    }

    /// Release a tracking slide. `commit` activates `to` (never on edge rubberband);
    /// otherwise the slide returns to `from` or rebounds to `0.0`.
    /// `None`: the slide was no longer ours and nothing was done.
    pub(crate) fn settle_workspace_swipe(
        &mut self,
        swipe: WorkspaceSwipeStart,
        commit: bool,
    ) -> Option<WorkspaceSwipeSettle> {
        self.tracked_transition_mut(swipe)?;
        if swipe.rubberband {
            let session_active = self.session_active;
            let transition = self.tracked_transition_mut(swipe)?;
            if session_active && !transition.begin_rebound(0.0) {
                return Some(WorkspaceSwipeSettle::Returning);
            }
            if let Some(group) = self.workspace_groups.try_get_mut(swipe.group_id) {
                group.transition = None;
            }
            return Some(WorkspaceSwipeSettle::Dropped);
        }
        if commit && self.activate_workspace(swipe.to) {
            return Some(WorkspaceSwipeSettle::Committed);
        }
        let session_active = self.session_active;
        let transition = self.tracked_transition_mut(swipe)?;
        if session_active && !transition.request_goal(UnitValue::ZERO) {
            return Some(WorkspaceSwipeSettle::Returning);
        }
        if let Some(group) = self.workspace_groups.try_get_mut(swipe.group_id) {
            group.transition = None;
        }
        Some(WorkspaceSwipeSettle::Dropped)
    }

    pub fn activate_adjacent_workspace(
        &mut self,
        seat: SeatId,
        direction: WorkspaceTransitionDirection,
    ) -> Option<WorkspaceGroupId> {
        if self.session_lock.input_gated() {
            return None;
        }
        let output_id = self
            .active_output_id_for_seat(seat)
            .or_else(|| self.fallback_output_id())?;
        let group_id = self.workspace_group_for_output(output_id)?;
        let (index, len) = {
            let group = self.workspace_groups.try_get(group_id)?;
            let current = group.active_workspace?;
            let index = group
                .workspaces
                .iter()
                .position(|workspace_id| *workspace_id == current)?;
            (index, group.workspaces.len())
        };
        if len <= 1 {
            return None;
        }
        let target = {
            let group = self.workspace_groups.try_get(group_id)?;
            let next_index = match direction {
                WorkspaceTransitionDirection::Next => (index + 1) % len,
                WorkspaceTransitionDirection::Previous => (index + len - 1) % len,
            };
            group.workspaces[next_index]
        };
        self.activate_workspace(target).then_some(group_id)
    }

    pub fn workspace_group_output_ids(&self, group_id: WorkspaceGroupId) -> Vec<OutputId> {
        self.workspace_groups
            .try_get(group_id)
            .map(|group| group.outputs.iter().copied().collect())
            .unwrap_or_default()
    }

    pub(crate) fn workspace_motion_for_output(
        &self,
        output_id: OutputId,
        workspace_id: Option<WorkspaceId>,
    ) -> WorkspaceMotion {
        let Some(workspace_id) = workspace_id else {
            return WorkspaceMotion::IDENTITY;
        };
        let Some(group_id) = self
            .workspaces
            .try_get(workspace_id)
            .and_then(|workspace| workspace.group)
        else {
            return WorkspaceMotion::IDENTITY;
        };
        let Some(transition) = self
            .workspace_groups
            .try_get(group_id)
            .and_then(|group| group.transition)
        else {
            return WorkspaceMotion::IDENTITY;
        };
        let width = self
            .output_bounds(output_id)
            .map(|bounds| bounds.width)
            .unwrap_or(0);
        let side_anim =
            transition_side_animation(&self.config.animations, transition, workspace_id);
        let slide_fraction = if transition.from_swipe() { 1.0 } else { side_anim.slide_fraction() };
        let divider_px = if slide_fraction >= 1.0 && !transition.is_rubberband() {
            WORKSPACE_DIVIDER_LOGICAL_PX
        } else {
            0
        };
        let mut motion = transition.motion_for_with_divider(workspace_id, width, divider_px);
        if !side_anim.fades() {
            motion.alpha = u8::MAX;
        }
        if slide_fraction <= 0.0 {
            motion.translation_x = 0;
        } else if slide_fraction < 1.0 {
            motion.translation_x =
                (f64::from(motion.translation_x) * slide_fraction).round() as i32;
        }
        motion
    }

    /// Global logical rect for the 16 px matte-black inter-workspace divider on `output_id`,
    /// clipped to `output_bounds`, or `None` when no sliding transition between two distinct
    /// workspaces is active.
    pub(crate) fn workspace_divider_rect_for_output(
        &self,
        output_id: OutputId,
        output_bounds: crate::region::RectI,
    ) -> Option<crate::region::RectI> {
        let group_id = self.workspace_group_for_output(output_id)?;
        let transition = self.workspace_groups.try_get(group_id)?.transition?;
        if transition.is_rubberband() || transition.from_workspace() == transition.to_workspace() {
            return None;
        }
        let from_slides = transition_side_animation(
            &self.config.animations,
            transition,
            transition.from_workspace(),
        )
        .slide_fraction()
            >= 1.0;
        let to_slides = transition_side_animation(
            &self.config.animations,
            transition,
            transition.to_workspace(),
        )
        .slide_fraction()
            >= 1.0;
        if !from_slides && !to_slides && !transition.from_swipe() {
            return None;
        }
        let local_x = transition.divider_x(output_bounds.width, WORKSPACE_DIVIDER_LOGICAL_PX)?;
        crate::region::RectI::new(
            output_bounds.x.saturating_add(local_x),
            output_bounds.y,
            WORKSPACE_DIVIDER_LOGICAL_PX,
            output_bounds.height,
        )?
        .intersection(output_bounds)
    }

    pub(crate) fn output_has_live_workspace_transition(&self, output_id: OutputId) -> bool {
        self.workspace_group_for_output(output_id)
            .and_then(|group_id| self.workspace_groups.try_get(group_id))
            .is_some_and(|group| group.transition.is_some())
    }

    fn sync_workspace_transition(
        &mut self,
        group_id: WorkspaceGroupId,
        previous: Option<WorkspaceId>,
        next: WorkspaceId,
    ) {
        let Some(previous) = previous.filter(|previous| *previous != next) else {
            return;
        };
        let incoming = self.config.animations.workspace_in().duration();
        let outgoing = self.config.animations.workspace_out().duration();
        let Some(group) = self.workspace_groups.try_get_mut(group_id) else {
            return;
        };
        if incoming.is_zero() && outgoing.is_zero() {
            group.transition = None;
            return;
        }
        if let Some(transition) = group.transition.as_mut() {
            if transition.involves(previous) && transition.involves(next) {
                let goal = if next == transition.to_workspace() {
                    crate::visual_animation::UnitValue::ONE
                } else {
                    crate::visual_animation::UnitValue::ZERO
                };
                if transition.request_goal(goal) {
                    group.transition = None;
                }
                return;
            }
        }
        let direction = workspace_transition_direction(group, previous, next);
        group.transition = Some(match group.transition {
            Some(existing) => {
                let (start_offset, start_alpha) =
                    transition_workspace_pose(&self.config.animations, existing, previous, false);
                WorkspaceGroupTransition::interrupted(
                    previous,
                    next,
                    direction,
                    start_offset,
                    start_alpha,
                )
            }
            None => WorkspaceGroupTransition::pending(previous, next, direction),
        });
    }

    fn clear_invalid_workspace_transition(&mut self, group_id: WorkspaceGroupId) {
        let should_clear = self
            .workspace_groups
            .try_get(group_id)
            .is_some_and(|group| {
                group.transition.is_some_and(|transition| {
                    let members_remain = group.workspaces.contains(&transition.from_workspace())
                        && group.workspaces.contains(&transition.to_workspace());
                    let active_is_endpoint = group.active_workspace.is_some_and(|active| {
                        active == transition.from_workspace() || active == transition.to_workspace()
                    });
                    !members_remain || !active_is_endpoint
                })
            });
        if should_clear {
            if let Some(group) = self.workspace_groups.try_get_mut(group_id) {
                group.transition = None;
            }
        }
    }

    pub fn assign_root_surface_to_workspace(
        &mut self,
        surface: Resolved<WlSurfaceId>,
        workspace_id: WorkspaceId,
    ) -> bool {
        if self.surface_has_non_workspace_role(surface)
            || self.popup_parent_surface(surface).is_some()
        {
            return false;
        }
        if self.root_surface_workspaces.get(&surface).copied() == Some(workspace_id) {
            return false;
        }
        if let Some(previous_workspace_id) =
            self.root_surface_workspaces.insert(surface, workspace_id)
        {
            let window = self.window_for_root(surface);
            if let Some(previous_workspace) = self.workspaces.try_get_mut(previous_workspace_id) {
                previous_workspace.root_surfaces.remove(&surface);
                if let Some(window) = window {
                    if previous_workspace
                        .layout
                        .fullscreen
                        .as_ref()
                        .is_some_and(|fullscreen| fullscreen.window == window)
                    {
                        previous_workspace.layout.set_fullscreen(None);
                    }
                    if previous_workspace
                        .layout
                        .maximized
                        .as_ref()
                        .is_some_and(|maximized| maximized.window == window)
                    {
                        previous_workspace.layout.set_maximized(None);
                    }
                    previous_workspace
                        .layout
                        .release_rule_monocle_window(window);
                }
            }
            tiling::mark_workspace_dirty(self, previous_workspace_id);
        }
        let destination_is_active = self.workspace_is_active(workspace_id);
        let Some(workspace) = self.workspaces.try_get_mut(workspace_id) else {
            self.root_surface_workspaces.remove(&surface);
            return false;
        };
        workspace.root_surfaces.insert(surface);
        workspace.layout.mark_dirty();
        if let Some(window) = self.window_for_root(surface) {
            if self.managed_windows.contains_key(&window) {
                let managed = self.managed_windows.get_mut(&window).unwrap();
                managed.workspace_id = workspace_id;
                if destination_is_active {
                    managed.urgent = false;
                }
                managed.geometry_animation.prefer_relocation();
            } else {
                let managed = self.fresh_managed_window(surface, workspace_id);
                self.managed_windows.insert(window, managed);
            }
        }
        self.mark_root_geometry_dirty(surface);
        true
    }

    pub fn assign_window_to_workspace(
        &mut self,
        window: WindowId,
        workspace_id: WorkspaceId,
    ) -> bool {
        let Some(root) = self.window_root_surface(window) else {
            return false;
        };
        self.assign_root_surface_to_workspace(root, workspace_id)
    }

    pub fn detach_root_surface_from_workspace(
        &mut self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<WorkspaceId> {
        let window = self.window_for_root(surface);
        let workspace_id = self.root_surface_workspaces.remove(&surface)?;
        if let Some(workspace) = self.workspaces.try_get_mut(workspace_id) {
            workspace.root_surfaces.remove(&surface);
            if let Some(window) = window {
                workspace.layout.remove_window(window);
            }
        }
        self.root_geometry_cache.remove(&surface);
        Some(workspace_id)
    }

    pub fn clear_root_surface_workspace_assignment(
        &mut self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<WorkspaceId> {
        let window = self.window_for_root(surface);
        let workspace_id = self.root_surface_workspaces.remove(&surface)?;
        if let Some(workspace) = self.workspaces.try_get_mut(workspace_id) {
            workspace.root_surfaces.remove(&surface);
            if let Some(window) = window {
                workspace.layout.remove_window(window);
                workspace.layout.release_rule_monocle_window(window);
            }
        }
        Some(workspace_id)
    }

    pub fn inherit_root_surface_workspace(
        &mut self,
        surface: Resolved<WlSurfaceId>,
        parent_surface: Resolved<WlSurfaceId>,
    ) -> Option<WorkspaceId> {
        let workspace_id = self.root_surface_workspace(parent_surface)?;
        self.assign_root_surface_to_workspace(surface, workspace_id);
        Some(workspace_id)
    }

    pub fn unassign_root_surface_workspace(&mut self, surface: Resolved<WlSurfaceId>) {
        if let Some(workspace_id) = self.clear_root_surface_workspace_assignment(surface) {
            tiling::mark_workspace_dirty(self, workspace_id);
        }
    }

    pub fn ensure_root_surface_workspace(
        &mut self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<WorkspaceId> {
        if self.surface_has_non_workspace_role(surface)
            || self.popup_parent_surface(surface).is_some()
        {
            return None;
        }
        if let Some(workspace_id) = self.root_surface_workspace(surface) {
            return Some(workspace_id);
        }
        let workspace_id = self
            .active_output_id()
            .and_then(|output_id| self.active_workspace_for_output(output_id))
            .or_else(|| {
                self.workspace_groups
                    .iter()
                    .find_map(|(_, group)| group.active_workspace)
            })?;
        self.assign_root_surface_to_workspace(surface, workspace_id);
        Some(workspace_id)
    }

    pub fn workspace_output_id(&self, workspace_id: WorkspaceId) -> Option<OutputId> {
        self.workspaces
            .try_get(workspace_id)
            .and_then(|workspace| workspace.group)
            .and_then(|group_id| self.primary_output_for_workspace_group(group_id))
    }

    pub fn workspace_output_ids(&self, workspace_id: WorkspaceId) -> Vec<OutputId> {
        self.workspaces
            .try_get(workspace_id)
            .and_then(|workspace| workspace.group)
            .and_then(|group_id| self.workspace_groups.try_get(group_id))
            .map(|group| group.outputs.iter().copied().collect())
            .unwrap_or_default()
    }

    pub fn workspace_is_active(&self, workspace_id: WorkspaceId) -> bool {
        self.workspaces
            .try_get(workspace_id)
            .and_then(|workspace| workspace.group)
            .and_then(|group_id| self.workspace_groups.try_get(group_id))
            .is_some_and(|group| group.active_workspace == Some(workspace_id))
    }

    /// Returns true when `window`'s urgency flag changed. A missing window returns false.
    pub fn set_window_urgent(&mut self, window: WindowId, urgent: bool) -> bool {
        let Some(managed) = self.managed_window_state_mut(window) else {
            return false;
        };
        if managed.urgent == urgent {
            return false;
        }
        managed.urgent = urgent;
        true
    }

    pub fn workspace_is_urgent(&self, workspace_id: WorkspaceId) -> bool {
        self.managed_windows
            .values()
            .any(|managed| managed.workspace_id == workspace_id && managed.urgent)
    }

    /// Clears urgency on the window that owns keyboard focus.
    ///
    /// Returns that window's workspace when the flag changed, so the caller can republish it.
    pub fn clear_urgency_for_focused_window(&mut self, seat: SeatId) -> Option<WorkspaceId> {
        let window = self.focused_window_for_seat(seat)?;
        if !self.set_window_urgent(window, false) {
            return None;
        }
        self.managed_window_state(window)
            .map(|managed| managed.workspace_id)
    }

    fn clear_focused_window_urgency_on(&mut self, workspace_id: WorkspaceId) {
        let windows: Vec<WindowId> = self
            .seats
            .ids()
            .into_iter()
            .filter_map(|seat| self.focused_window_for_seat(seat))
            .collect();
        for window in windows {
            let on_workspace = self
                .managed_window_state(window)
                .is_some_and(|managed| managed.workspace_id == workspace_id);
            if on_workspace {
                let _ = self.set_window_urgent(window, false);
            }
        }
    }

    pub fn relayout_dirty_workspaces(&mut self) -> Vec<Resolved<WlSurfaceId>> {
        tiling::relayout_dirty_workspaces(self)
    }

    pub fn build_scene_model(&self) -> SceneModel {
        scene::build_scene_model(self)
    }

    pub fn compose_output_view(
        &self,
        scene: &SceneModel,
        output_id: OutputId,
        snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
    ) -> OutputCompositionView {
        scene::compose_output(self, scene, output_id, snapshot)
    }

    pub fn build_workspace_focus_order(
        &self,
        scene: &SceneModel,
        workspace_id: WorkspaceId,
        snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
    ) -> WorkspaceFocusOrder {
        scene::build_workspace_focus_order(self, scene, workspace_id, snapshot)
    }

    pub fn mark_all_workspaces_dirty(&mut self) {
        let workspace_ids = self
            .workspaces
            .iter()
            .map(|(workspace_id, _)| workspace_id)
            .collect::<Vec<_>>();
        for workspace_id in workspace_ids {
            tiling::mark_workspace_dirty(self, workspace_id);
        }
    }

    pub fn committed_root_geometry(
        &self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<CommittedRootGeometry> {
        if !self.root_surfaces.contains(&surface) {
            debug_assert!(
                !self.root_geometry_cache.contains_key(&surface),
                "non-root surface retained root geometry cache entry"
            );
            return None;
        }
        let Some(entry_cell) = self.root_geometry_cache.get(&surface) else {
            debug_assert!(false, "registered root surface missing geometry cache entry");
            return self.resolve_committed_root_geometry(surface);
        };
        let entry = entry_cell.get();
        if entry.is_fresh() {
            return entry.geometry;
        }
        let geometry = self.resolve_committed_root_geometry(surface);
        let mut refreshed = entry;
        refreshed.store_geometry(geometry);
        entry_cell.set(refreshed);
        geometry
    }

    pub(crate) fn refresh_root_geometry_for_closing(
        &self,
        surface: Resolved<WlSurfaceId>,
        surface_ref: &WlSurface,
        decoration_mode: Option<
            crate::wayland_objects::xdg_surface::xdg_toplevel::ToplevelDecorationMode,
        >,
    ) {
        if !self.root_surfaces.contains(&surface) {
            return;
        }
        let Some(entry_cell) = self.root_geometry_cache.get(&surface) else {
            return;
        };
        let entry = entry_cell.get();
        if entry.is_fresh() {
            return;
        }
        let geometry = self.resolve_committed_root_geometry_with_surface_and_overrides(
            surface,
            surface_ref,
            root_geometry::GeometryBuildOverrides {
                decoration_mode,
                explicit_window_geometry: None,
                decoration_insets: None,
                root_pos: Some(surface_ref.root_position()),
            },
        );
        let mut refreshed = entry;
        refreshed.store_geometry(geometry);
        entry_cell.set(refreshed);
    }

    fn committed_root_geometry_with_surface_ref(
        &self,
        surface: Resolved<WlSurfaceId>,
        surface_ref: &WlSurface,
    ) -> Option<CommittedRootGeometry> {
        if !self.root_surfaces.contains(&surface) {
            debug_assert!(
                !self.root_geometry_cache.contains_key(&surface),
                "non-root surface retained root geometry cache entry"
            );
            return None;
        }
        let Some(entry_cell) = self.root_geometry_cache.get(&surface) else {
            debug_assert!(false, "registered root surface missing geometry cache entry");
            return self.resolve_committed_root_geometry_with_surface(surface, surface_ref);
        };
        let entry = entry_cell.get();
        if entry.is_fresh() {
            return entry.geometry;
        }
        let geometry = self.resolve_committed_root_geometry_with_surface(surface, surface_ref);
        let mut refreshed = entry;
        refreshed.store_geometry(geometry);
        entry_cell.set(refreshed);
        geometry
    }

    pub fn configure_bounds_for_surface(
        &self,
        surface: Resolved<WlSurfaceId>,
        snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
    ) -> Option<(i32, i32)> {
        let surface_ref = surface.try_ref(self)?;
        self.configure_bounds_for_surface_with_ref(surface, surface_ref, snapshot)
    }

    pub fn configure_bounds_for_surface_with_ref(
        &self,
        surface: Resolved<WlSurfaceId>,
        surface_ref: &WlSurface,
        snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
    ) -> Option<(i32, i32)> {
        self.output_id_for_surface_object(surface, &surface_ref)
            .and_then(|output_id| output_usable_bounds_with_snapshot(self, output_id, snapshot))
            .map(|bounds| (bounds.width, bounds.height))
    }

    pub(crate) fn sync_window_geometry_goal(
        &mut self,
        window: WindowId,
        motion: WindowGeometryMotion,
    ) {
        let Some(surface) = self.window_root_surface(window) else {
            return;
        };
        if self.managed_window_state(window).is_none() {
            return;
        }
        if let Some(preview) = self
            .managed_window_state(window)
            .and_then(|managed| managed.mode.drag_preview_frame())
        {
            let Some(managed) = self.managed_window_state_mut(window) else {
                return;
            };
            let goal_motion = if motion == WindowGeometryMotion::Warp {
                WindowGeometryMotion::Warp
            } else {
                WindowGeometryMotion::Layout
            };
            managed.geometry_animation.set_goal(preview, goal_motion);
            return;
        }
        if motion == WindowGeometryMotion::Warp {
            if let Some(managed) = self.managed_window_state_mut(window) {
                managed.hold_floating_layout = false;
            }
        } else if let Some(held) = self.held_floating_layout(window) {
            let Some(managed) = self.managed_window_state_mut(window) else {
                return;
            };
            managed
                .geometry_animation
                .set_goal(held, WindowGeometryMotion::Layout);
            return;
        }
        let Some(geometry) = self.ensure_root_geometry_fresh(surface) else {
            return;
        };
        let Some(managed) = self.managed_window_state_mut(window) else {
            return;
        };
        managed
            .geometry_animation
            .set_goal(geometry.layout_rect_global, motion);
    }

    pub(crate) fn window_has_drag_preview(&self, window: WindowId) -> bool {
        self.managed_window_state(window)
            .is_some_and(|managed| managed.mode.drag_preview_frame().is_some())
    }

    pub(crate) fn set_window_drag_preview_frame(
        &mut self,
        window: WindowId,
        frame: RectI,
        motion: WindowGeometryMotion,
    ) {
        let Some(managed) = self.managed_window_state_mut(window) else {
            return;
        };
        managed.mode = ManagedWindowMode::TiledDragPreview { frame };
        managed.geometry_animation.set_goal(frame, motion);
    }

    /// Follow a moving drag preview frame without cancelling an in-flight pickup animation.
    pub(crate) fn follow_window_drag_preview_frame(&mut self, window: WindowId, frame: RectI) {
        let Some(managed) = self.managed_window_state_mut(window) else {
            return;
        };
        managed.mode = ManagedWindowMode::TiledDragPreview { frame };
        managed.geometry_animation.follow_position(frame);
    }

    /// Snap a settled floating window to its committed geometry.
    ///
    /// A floating window's size comes from its buffer, so nothing else
    /// updates the goal when the client commits a new size: during an
    /// interactive resize, after it, or when the client resizes itself.
    /// Returns true when the goal changed.
    pub(crate) fn snap_settled_floating_geometry(&mut self, root: Resolved<WlSurfaceId>) -> bool {
        let Some(window) = self.window_for_root(root) else {
            return false;
        };
        let Some(managed) = self.managed_window_state(window) else {
            return false;
        };
        if managed.mode != ManagedWindowMode::Floating
            || managed.fullscreen
            || managed.maximized
            || managed.hold_floating_layout
        {
            return false;
        }
        let Some(committed) = self
            .ensure_root_geometry_fresh(root)
            .map(|geometry| geometry.layout_rect_global)
        else {
            return false;
        };
        let Some(managed) = self.managed_window_state_mut(window) else {
            return false;
        };
        managed
            .geometry_animation
            .retarget_floating_commit(committed)
    }

    /// Remember the frame's right and bottom edges when a floating resize drags the left or top.
    pub(crate) fn note_floating_resize_anchor(&mut self, window: WindowId, edges: u32) {
        let left_or_top = edges
            & (crate::protocol_generated::xdg_toplevel::ResizeEdge::Left as u32
                | crate::protocol_generated::xdg_toplevel::ResizeEdge::Top as u32);
        // Read the frame before borrowing the managed state mutably.
        let frame = self
            .window_root_surface(window)
            .and_then(|root| self.committed_root_geometry(root))
            .map(|geometry| geometry.layout_rect_global);
        let Some(managed) = self.managed_window_state_mut(window) else {
            return;
        };
        if left_or_top == 0 {
            managed.resize_anchor = None;
            return;
        }
        let Some(frame) = frame else {
            managed.resize_anchor = None;
            return;
        };
        managed.resize_anchor = Some(ResizeAnchor { edges, right: frame.x2(), bottom: frame.y2() });
    }

    pub(crate) fn clear_resize_anchor(&mut self, window: WindowId) {
        if let Some(managed) = self.managed_window_state_mut(window) {
            managed.resize_anchor = None;
        }
    }

    /// Move a floating window so a left or top resize keeps the opposite frame edge
    /// fixed. Returns true when the window moved.
    pub(crate) fn apply_resize_anchor(&mut self, root: Resolved<WlSurfaceId>) -> bool {
        let Some(window) = self.window_for_root(root) else {
            return false;
        };
        let Some(anchor) = self
            .managed_window_state(window)
            .and_then(|managed| managed.resize_anchor)
        else {
            return false;
        };
        let Some(geometry) = self.ensure_root_geometry_fresh(root) else {
            return false;
        };
        let frame = geometry.layout_rect_global;
        let mut dx = 0;
        let mut dy = 0;
        if anchor.edges & crate::protocol_generated::xdg_toplevel::ResizeEdge::Left as u32 != 0 {
            dx = anchor.right - frame.width - frame.x;
        }
        if anchor.edges & crate::protocol_generated::xdg_toplevel::ResizeEdge::Top as u32 != 0 {
            dy = anchor.bottom - frame.height - frame.y;
        }
        if (dx, dy) == (0, 0) {
            return false;
        }
        self.translate_root_surface(root, dx, dy)
    }

    /// Floating, non-fullscreen window with an xdg role: positioned by
    /// `floating_frame_origin`. X11 windows keep root-origin positioning.
    pub(crate) fn is_frame_positioned_root(&self, root: Resolved<WlSurfaceId>) -> bool {
        let floating = self.managed_window(root).is_some_and(|managed| {
            managed.mode == ManagedWindowMode::Floating && !managed.fullscreen && !managed.maximized
        });
        floating
            && root
                .try_ref(self)
                .is_some_and(|surface| surface.xdg_surface().is_some())
    }

    /// Store a frame origin and move the root surface to the derived origin.
    fn apply_floating_frame_origin(
        &mut self,
        root: Resolved<WlSurfaceId>,
        origin: (i32, i32),
    ) -> bool {
        let Some(managed) = self.managed_window_mut(root) else {
            return false;
        };
        managed.floating_frame_origin = Some(origin);
        self.mark_root_geometry_dirty(root);
        let Some(geometry) = self.ensure_root_geometry_fresh(root) else {
            return false;
        };
        let Some(surface) = root.try_ref_mut(self) else {
            return false;
        };
        surface.set_root_position(geometry.root_pos.0, geometry.root_pos.1);
        self.mark_root_geometry_dirty(root);
        true
    }

    /// Put `root`'s surface origin at `root_pos`. A frame-positioned window with
    /// a frame origin moves that origin by the same amount, measured against
    /// its current derived root. Returns false when the root is grabbed.
    pub(crate) fn set_root_surface_position(
        &mut self,
        root: Resolved<WlSurfaceId>,
        root_pos: (i32, i32),
    ) -> bool {
        if self.is_frame_positioned_root(root) {
            let origin = self
                .managed_window(root)
                .and_then(|managed| managed.floating_frame_origin);
            if let (Some(_), Some(geometry)) = (origin, self.ensure_root_geometry_fresh(root)) {
                let frame = geometry.layout_rect_global;
                let new_origin = (
                    root_pos.0 + frame.x - geometry.root_pos.0,
                    root_pos.1 + frame.y - geometry.root_pos.1,
                );
                return self.apply_floating_frame_origin(root, new_origin);
            }
        }
        let Some(surface) = root.try_ref_mut(self) else {
            return false;
        };
        surface.set_root_position(root_pos.0, root_pos.1);
        self.mark_root_geometry_dirty(root);
        true
    }

    /// Move `root` by `(dx, dy)`: its frame origin when it has one, its surface
    /// origin otherwise. Returns false when the root is grabbed.
    pub(crate) fn translate_root_surface(
        &mut self,
        root: Resolved<WlSurfaceId>,
        dx: i32,
        dy: i32,
    ) -> bool {
        if self.is_frame_positioned_root(root) {
            if let Some(origin) = self
                .managed_window(root)
                .and_then(|managed| managed.floating_frame_origin)
            {
                return self.apply_floating_frame_origin(root, (origin.0 + dx, origin.1 + dy));
            }
        }
        let Some(surface) = root.try_ref_mut(self) else {
            return false;
        };
        let (x, y) = surface.root_position();
        surface.set_root_position(x + dx, y + dy);
        self.mark_root_geometry_dirty(root);
        true
    }

    /// Drop the anchor once the resize grab and its configure have both finished.
    pub(crate) fn clear_resize_anchor_if_idle(&mut self, root: Resolved<WlSurfaceId>) {
        let Some(window) = self.window_for_root(root) else {
            return;
        };
        if self
            .seats
            .ids()
            .into_iter()
            .any(|seat| self.seats[seat].resize_grab_window() == Some(window))
        {
            return;
        }
        let configure_outstanding = root
            .try_ref(self)
            .and_then(|surface| surface.xdg_surface())
            .and_then(|xdg_surface| xdg_surface.try_ref(self))
            .is_some_and(XdgSurface::resize_configure_outstanding);
        if configure_outstanding {
            return;
        }
        self.clear_resize_anchor(window);
    }

    /// Record the tile content rect when the committed buffer already has that size.
    ///
    /// A later tile change anchors against this rect. Returns whether the stored
    /// rect changed; a change invalidates the root geometry cache.
    pub(crate) fn refresh_tiled_content_basis(&mut self, root: Resolved<WlSurfaceId>) -> bool {
        if !self.is_tiled_root_surface(root) || self.root_surface_is_fullscreen(root) {
            return false;
        }
        // Unmapped surfaces have no committed window geometry. The builder then
        // invents a local rect the size of the tile, which must not become a basis.
        let mapped = root
            .try_ref(self)
            .is_some_and(|surface| surface.logical_size().is_some());
        if !mapped {
            return false;
        }
        let Some(geometry) = self.committed_root_geometry(root) else {
            return false;
        };
        let Some(client) = geometry.logical_window_local else {
            return false;
        };
        let content = geometry.content_rect_global();
        if client.width != content.width || client.height != content.height {
            return false;
        }
        {
            let Some(managed) = self.managed_window_mut(root) else {
                return false;
            };
            if managed.tiled_content_basis == Some(content) {
                return false;
            }
            managed.tiled_content_basis = Some(content);
        }
        self.mark_root_geometry_dirty(root);
        true
    }

    /// Copy a tiled window's computed root position onto the surface.
    ///
    /// Floating geometry reads the position it was given, so this is a no-op
    /// there. Returns whether the surface moved.
    pub(crate) fn sync_anchored_root_position(&mut self, root: Resolved<WlSurfaceId>) -> bool {
        if !self.is_tiled_root_surface(root) || self.root_surface_is_fullscreen(root) {
            return false;
        }
        let Some(geometry) = self.ensure_root_geometry_fresh(root) else {
            return false;
        };
        let Some(surface) = root.try_ref_mut(self) else {
            return false;
        };
        if surface.root_position() == geometry.root_pos {
            return false;
        }
        surface.set_root_position(geometry.root_pos.0, geometry.root_pos.1);
        self.mark_root_geometry_dirty(root);
        true
    }

    /// Keep a frame-positioned window's root surface at its derived origin.
    ///
    /// The first call for a mapped window without a frame origin adopts the
    /// frame of the geometry built from the current root, so nothing moves.
    /// Returns true when the root surface moved.
    pub(crate) fn sync_floating_root_position(&mut self, root: Resolved<WlSurfaceId>) -> bool {
        if !self.is_frame_positioned_root(root) {
            return false;
        }
        let mapped = root
            .try_ref(self)
            .is_some_and(|surface| surface.logical_size().is_some());
        if !mapped {
            return false;
        }
        let Some(geometry) = self.ensure_root_geometry_fresh(root) else {
            return false;
        };
        if geometry.logical_window_local.is_none() {
            return false;
        }
        let Some(managed) = self.managed_window_mut(root) else {
            return false;
        };
        if managed.floating_frame_origin.is_none() {
            managed.floating_frame_origin =
                Some((geometry.layout_rect_global.x, geometry.layout_rect_global.y));
            self.mark_root_geometry_dirty(root);
            return false;
        }
        let Some(surface) = root.try_ref_mut(self) else {
            return false;
        };
        if surface.root_position() == geometry.root_pos {
            return false;
        }
        surface.set_root_position(geometry.root_pos.0, geometry.root_pos.1);
        self.mark_root_geometry_dirty(root);
        true
    }

    /// Saved floating frame while the attached buffer is still a different size.
    fn held_floating_layout(&mut self, window: WindowId) -> Option<RectI> {
        let surface = self.window_root_surface(window)?;
        let managed = self.managed_window_state(window)?;
        if !managed.hold_floating_layout
            || managed.fullscreen
            || managed.maximized
            || managed.mode != ManagedWindowMode::Floating
        {
            return None;
        }
        let remembered = managed.remembered_floating_state?;
        let geometry = self.committed_root_geometry(surface)?;
        let caught_up = geometry.layout_rect_global.width == remembered.layout_rect.width
            && geometry.layout_rect_global.height == remembered.layout_rect.height;
        if caught_up {
            if let Some(managed) = self.managed_window_state_mut(window) {
                managed.hold_floating_layout = false;
            }
            return None;
        }
        Some(remembered.layout_rect)
    }

    pub fn mark_root_geometry_dirty(&mut self, surface: Resolved<WlSurfaceId>) {
        if !self.root_surfaces.contains(&surface) {
            return;
        }
        let Some(entry) = self.root_geometry_cache.get_mut(&surface) else {
            debug_assert!(false, "registered root surface missing geometry cache entry");
            return;
        };
        entry.get_mut().mark_dirty();
    }

    pub fn mark_root_geometry_dirty_for_surface(&mut self, surface: Resolved<WlSurfaceId>) {
        let root_surface = if self.root_surfaces.contains(&surface) {
            Some(surface)
        } else {
            self.root_surface_for_surface(surface)
        };
        if let Some(root_surface) = root_surface {
            self.mark_root_geometry_dirty(root_surface);
        }
    }

    pub fn ensure_root_geometry_fresh(
        &mut self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<CommittedRootGeometry> {
        if !self.root_surfaces.contains(&surface) {
            self.root_geometry_cache.remove(&surface);
            return None;
        }
        self.committed_root_geometry(surface)
    }

    pub fn ensure_root_geometry_fresh_for_surface(
        &mut self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<CommittedRootGeometry> {
        let root_surface = if self.root_surfaces.contains(&surface) {
            Some(surface)
        } else {
            self.root_surface_for_surface(surface)
        }?;
        self.ensure_root_geometry_fresh(root_surface)
    }

    fn resolve_committed_root_geometry(
        &self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<CommittedRootGeometry> {
        let surface_ref = surface.try_ref(self)?;
        self.resolve_committed_root_geometry_with_surface(surface, &surface_ref)
    }

    fn resolve_committed_root_geometry_with_surface(
        &self,
        surface: Resolved<WlSurfaceId>,
        surface_ref: &WlSurface,
    ) -> Option<CommittedRootGeometry> {
        self.resolve_committed_root_geometry_with_surface_and_overrides(
            surface,
            surface_ref,
            root_geometry::GeometryBuildOverrides {
                decoration_mode: None,
                explicit_window_geometry: None,
                decoration_insets: None,
                root_pos: Some(surface_ref.root_position()),
            },
        )
    }

    fn resolve_committed_root_geometry_with_surface_and_overrides(
        &self,
        surface: Resolved<WlSurfaceId>,
        surface_ref: &WlSurface,
        overrides: root_geometry::GeometryBuildOverrides,
    ) -> Option<CommittedRootGeometry> {
        let layout_allocation = tiling::layout_allocation_for_surface(self, surface, surface_ref);
        root_geometry::build_committed_root_geometry(
            self,
            surface,
            surface_ref,
            layout_allocation,
            overrides,
        )
    }

    pub fn tiled_window_geometry(&self, window: WindowId) -> Option<CommittedRootGeometry> {
        let root = self.window_root_surface(window)?;
        self.committed_root_geometry(root)
            .filter(|geometry| geometry.tiled_edges != 0 || geometry.fullscreen)
    }

    /// Decoration mode sent to a toplevel.
    ///
    /// A client that creates `zxdg_toplevel_decoration_v1` is always told to use
    /// server-side decorations, whatever mode it requested and whatever layout
    /// the window is in. A client that never creates that object stays
    /// client-side, because the protocol gives us no way to say otherwise.
    pub fn xdg_decoration_mode_for_surface(
        &self,
        has_decoration_object: bool,
    ) -> ToplevelDecorationMode {
        if has_decoration_object {
            ToplevelDecorationMode::ServerSide
        } else {
            ToplevelDecorationMode::ClientSide
        }
    }

    pub fn root_surface_content_rect_global(
        &self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<RectI> {
        self.committed_root_geometry(surface)
            .map(|geometry| geometry.content_rect_global())
    }

    pub fn root_surface_binding_rect(&self, surface: Resolved<WlSurfaceId>) -> Option<RectI> {
        let geometry = self.committed_root_geometry(surface)?;
        let logical_size = surface
            .try_ref(self)
            .and_then(|surface| surface.logical_size());
        Some(geometry.binding_rect(logical_size))
    }

    pub fn root_surface_decoration_insets(
        &self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<DecorationInsets> {
        let geometry = self.committed_root_geometry(surface)?;
        (!geometry.fullscreen
            && (geometry.decoration_insets.top > 0
                || geometry.decoration_insets.right > 0
                || geometry.decoration_insets.bottom > 0
                || geometry.decoration_insets.left > 0))
            .then_some(geometry.decoration_insets)
    }

    pub fn compositor_decorations_enabled(&self, surface: Resolved<WlSurfaceId>) -> bool {
        !self.root_surface_is_fullscreen(surface)
    }

    /// `decorations.border.size` on every edge. Fullscreen snapshots zero this themselves.
    pub fn frame_insets(&self) -> DecorationInsets {
        let size = self.config.decorations.border.size.max(0);
        DecorationInsets { top: size, right: size, bottom: size, left: size }
    }

    pub fn root_surface_decoration_layout(
        &self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<DecorationFrameLayout> {
        self.committed_root_geometry(surface)?.decoration_layout()
    }

    pub fn root_surface_clip(&self, surface: Resolved<WlSurfaceId>) -> Option<RootSurfaceClip> {
        let outer_rect = self
            .root_surface_decoration_layout(surface)
            .map(|layout| layout.frame_rect)?;
        let rounding = self.config.decorations.rounding.max(0);
        let outer_radius = crate::render::visual::border_outer_radius(
            rounding,
            self.config.decorations.border.size,
            self.config.decorations.rounding_power,
        );
        (rounding > 0 && outer_radius > 0).then(|| {
            RootSurfaceClip::new(outer_rect, outer_radius, self.config.decorations.rounding_power)
        })
    }

    fn surface_uses_window_effects(&self, surface: Resolved<WlSurfaceId>) -> bool {
        let Some(wl_surface) = surface.try_ref(self) else {
            return false;
        };
        match wl_surface.role() {
            crate::wayland_objects::wl_surface::Role::LayerSurface
            | crate::wayland_objects::wl_surface::Role::LockSurface
            | crate::wayland_objects::wl_surface::Role::InputPopup
            | crate::wayland_objects::wl_surface::Role::Cursor
            | crate::wayland_objects::wl_surface::Role::DndIcon => false,
            crate::wayland_objects::wl_surface::Role::XwaylandSurface => {
                self.managed_window(surface).is_some()
            }
            crate::wayland_objects::wl_surface::Role::XdgSurface => {
                self.managed_window(surface).is_some()
                    || self
                        .committed_root_geometry(surface)
                        .is_some_and(|geometry| geometry.decoration_mode.is_some())
            }
            crate::wayland_objects::wl_surface::Role::None
            | crate::wayland_objects::wl_surface::Role::Subsurface => true,
        }
    }

    /// Rounded-rect clip applied to a window's client surfaces.
    ///
    /// The radius is `decorations.rounding` on the content rect. The kind still
    /// follows the decoration mode:
    /// - Server-side windows are hard-clipped, so nothing is drawn outside the box.
    /// - Client-side windows only lose the square corner pixels, so a client shadow
    ///   outside the box is kept.
    pub fn root_surface_window_clip(&self, surface: Resolved<WlSurfaceId>) -> Option<WindowClip> {
        if !self.surface_uses_window_effects(surface) {
            return None;
        }
        let geometry = self.committed_root_geometry(surface)?;
        if geometry.fullscreen {
            return None;
        }
        let rounding = self.config.decorations.rounding.max(0);
        if rounding == 0 {
            return None;
        }
        let server_side = geometry.decoration_mode == Some(ToplevelDecorationMode::ServerSide);
        let clip = RootSurfaceClip::new(
            geometry.content_rect_global(),
            rounding,
            self.config.decorations.rounding_power,
        );
        Some(if server_side { WindowClip::Frame(clip) } else { WindowClip::Corners(clip) })
    }

    pub fn focus_visual_base(&self, surface: Resolved<WlSurfaceId>) -> WindowVisualBase {
        let focused = self.focused_root_surface() == Some(surface);
        let opacity_config = self.config.effects.opacity;
        WindowVisualBase {
            content_alpha: if focused {
                opacity_config.active_alpha
            } else {
                opacity_config.inactive_alpha
            },
            dim_alpha: if focused { 0 } else { opacity_config.inactive_dim },
            shadow_alpha: if focused {
                opacity_config.active_alpha
            } else {
                opacity_config.inactive_alpha
            },
            border_alpha: if focused {
                opacity_config.active_alpha
            } else {
                opacity_config.inactive_alpha
            },
        }
    }

    fn geometry_sample_influence(
        &self,
        surface: Resolved<WlSurfaceId>,
        layout_rect: RectI,
    ) -> Option<RectI> {
        let mut visual = self.root_surface_visual_state(surface)?;
        let logical = self.committed_root_geometry(surface)?.layout_rect_global;
        crate::render::place_visual_frame(&mut visual, logical, layout_rect);
        Some(visual.influence_bounds())
    }

    /// Union of the logical influence and the sampled visual influence.
    ///
    /// Scheduling and render membership use this so a window stays on every output it is leaving
    /// or entering. The sample includes the shadow around the visual box and attached
    /// popups/subsurfaces.
    pub(crate) fn root_surface_motion_bounds(
        &self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<RectI> {
        let logical = self.root_surface_posed_damage_rect(surface, None);
        let animated = self
            .managed_window(surface)
            .and_then(|managed| managed.geometry_animation.visual_rect())
            .and_then(|pose| self.root_surface_posed_damage_rect(surface, Some(pose)));
        match (logical, animated) {
            (Some(logical), Some(animated)) => Some(union_rect(logical, animated)),
            (Some(rect), None) | (None, Some(rect)) => Some(rect),
            (None, None) => None,
        }
    }

    fn root_surface_tree_global_bounds(&self, root: Resolved<WlSurfaceId>) -> Option<RectI> {
        let mut bounds = self
            .root_surface_surface_bounds_global(root)
            .or_else(|| self.surface_scene_bounds(root));
        self.collect_popup_tree_bounds(root, 0, &mut bounds);
        bounds
    }

    fn collect_popup_tree_bounds(
        &self,
        surface: Resolved<WlSurfaceId>,
        depth: usize,
        bounds: &mut Option<RectI>,
    ) {
        if depth >= crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH {
            return;
        }
        for popup in self.popup_child_surfaces(surface) {
            if let Some(popup_bounds) = self.surface_scene_bounds(popup) {
                *bounds = Some(match *bounds {
                    Some(existing) => union_rect(existing, popup_bounds),
                    None => popup_bounds,
                });
            }
            self.collect_popup_tree_bounds(popup, depth + 1, bounds);
        }
    }

    fn window_content_mapping_for_visual(
        &self,
        root: Resolved<WlSurfaceId>,
        visual_frame: Option<RectI>,
    ) -> Option<crate::render::RectMapping> {
        self.window_render_mapping_for_animated_frame(root, None, visual_frame)
            .content
    }

    fn root_surface_posed_damage_rect(
        &self,
        surface: Resolved<WlSurfaceId>,
        visual_frame: Option<RectI>,
    ) -> Option<RectI> {
        let visual_influence = match visual_frame {
            Some(pose) => self.geometry_sample_influence(surface, pose),
            None => self.root_surface_visual_damage_rect(surface),
        };
        let tree_bounds = self.root_surface_tree_global_bounds(surface).map(|bounds| {
            if let Some(mapping) = self.window_content_mapping_for_visual(surface, visual_frame) {
                mapping.map_rect(bounds)
            } else {
                bounds
            }
        });
        match (visual_influence, tree_bounds) {
            (Some(a), Some(b)) => Some(union_rect(a, b)),
            (Some(rect), None) | (None, Some(rect)) => Some(rect),
            (None, None) => None,
        }
    }

    /// Frame and content rectangles for one window.
    ///
    /// The frame follows the geometry animation. The content fills the visual
    /// box inside the border. While a tiled size request is unanswered, that
    /// content is the current buffer stretched to the box; otherwise it is the
    /// tile content, unscaled apart from the animation.
    pub(crate) fn window_render_mapping(
        &self,
        root: Resolved<WlSurfaceId>,
    ) -> crate::render::WindowRenderMapping {
        self.window_render_mapping_with_logical_fallback(root, None)
    }

    /// [`window_render_mapping`](Self::window_render_mapping), using
    /// `fallback_logical` when the layout rect cannot be read.
    ///
    /// A direct floating move starts inside the toplevel request, which still
    /// holds that object. Rebuilding geometry would call [`State::toplevel`]
    /// and panic, so the mapping keeps the cached rect and, when the cache is
    /// empty, the rect the move intent already computed.
    pub(crate) fn window_render_mapping_with_logical_fallback(
        &self,
        root: Resolved<WlSurfaceId>,
        fallback_logical: Option<RectI>,
    ) -> crate::render::WindowRenderMapping {
        let animated = self
            .managed_window(root)
            .and_then(|managed| managed.geometry_animation.visual_rect());
        self.window_render_mapping_for_animated_frame(root, fallback_logical, animated)
    }

    fn window_render_mapping_for_animated_frame(
        &self,
        root: Resolved<WlSurfaceId>,
        fallback_logical: Option<RectI>,
        animated: Option<RectI>,
    ) -> crate::render::WindowRenderMapping {
        let geometry = self.committed_root_geometry(root);
        let Some(frame_logical) = geometry
            .map(|geometry| geometry.layout_rect_global)
            .or(fallback_logical)
        else {
            return crate::render::WindowRenderMapping::default();
        };
        let Some(geometry) = geometry else {
            let Some(visual) = animated else {
                return crate::render::WindowRenderMapping::default();
            };
            let pair = crate::render::RectMapping::between(frame_logical, visual);
            return crate::render::WindowRenderMapping { frame: pair, content: pair };
        };
        let visual_frame = animated.unwrap_or(frame_logical);
        let frame = crate::render::RectMapping::between(frame_logical, visual_frame);
        let visual_content =
            visual_content_rect(frame_logical, geometry.content_rect_global(), visual_frame);
        let stretch = !geometry.fullscreen
            && self.tiled_size_answer_pending(root)
            && !surface_tree_covers_grown_tiled_content(geometry);
        let content_logical = if stretch {
            geometry
                .client_content_rect_global()
                .unwrap_or_else(|| geometry.content_rect_global())
        } else {
            geometry.content_rect_global()
        };
        let content = crate::render::RectMapping::between(content_logical, visual_content);
        crate::render::WindowRenderMapping { frame, content }
    }

    /// True while tema has asked this tiled window for a size it has not answered yet.
    pub(crate) fn tiled_size_answer_pending(&self, root: Resolved<WlSurfaceId>) -> bool {
        if !self.is_managed_window(root)
            || self.is_floating_root_surface(root)
            || self.root_surface_is_fullscreen(root)
            || !self.is_tiled_root_surface(root)
        {
            return false;
        }
        let Some(surface) = root.try_ref(self) else {
            return false;
        };
        if surface.has_xwayland_role() {
            return false;
        }
        let Some(xdg_id) = surface.xdg_surface() else {
            return false;
        };
        let Some(xdg_surface) = xdg_id.try_ref(self) else {
            return false;
        };
        let geometry = self.committed_root_geometry(root);
        let committed = geometry
            .and_then(|geometry| geometry.logical_window_local)
            .map(|rect| (rect.width, rect.height))
            .unwrap_or((0, 0));
        if let (Some(geometry), Some(latest_size)) =
            (geometry, xdg_surface.latest_toplevel_configure_size())
        {
            let tile_size = crate::root_geometry::project_configure_geometry(geometry).size;
            if committed != tile_size && latest_size != tile_size {
                return true;
            }
        }
        xdg_surface.size_request_pending(committed)
    }

    pub(crate) fn workspace_translation_x_for_root(
        &self,
        root: Resolved<WlSurfaceId>,
        reference_point: Option<(f64, f64)>,
    ) -> i32 {
        let Some(workspace_id) = self.root_surface_workspace(root) else {
            return 0;
        };
        let Some(group_id) = self
            .workspaces
            .try_get(workspace_id)
            .and_then(|workspace| workspace.group)
        else {
            return 0;
        };
        let Some(output_id) = reference_point
            .and_then(|(x, y)| self.output_at_point(x.round() as i32, y.round() as i32))
            .filter(|id| self.workspace_group_for_output(*id) == Some(group_id))
            .or_else(|| self.workspace_output_id(workspace_id))
        else {
            return 0;
        };
        self.workspace_motion_for_output(output_id, Some(workspace_id))
            .translation_x
    }

    /// Pointer position in the root's logical layout space.
    ///
    /// The animated box is what the user sees. Surface-local coordinates stay in the logical
    /// rectangle, so a hit on the visual box is mapped back before hit testing and client events.
    pub(crate) fn logical_pointer_for_surface(
        &self,
        surface: Resolved<WlSurfaceId>,
        pointer: (f64, f64),
    ) -> (f64, f64) {
        let root = self.root_surface_for_surface(surface).unwrap_or(surface);
        let tx = self.workspace_translation_x_for_root(root, Some(pointer));
        let workspace_local = (pointer.0 - f64::from(tx), pointer.1);
        self.window_render_mapping(root)
            .content
            .map_or(workspace_local, |content| content.unmap_point(workspace_local))
    }

    /// Global cursor position for a point already expressed in logical layout space.
    pub(crate) fn visual_pointer_for_surface(
        &self,
        surface: Resolved<WlSurfaceId>,
        logical_pointer: (f64, f64),
    ) -> (f64, f64) {
        let root = self.root_surface_for_surface(surface).unwrap_or(surface);
        let mapped = self
            .window_render_mapping(root)
            .content
            .map_or(logical_pointer, |content| content.map_point(logical_pointer));
        let tx = self.workspace_translation_x_for_root(root, Some(mapped));
        (mapped.0 + f64::from(tx), mapped.1)
    }

    pub fn root_surface_visual_damage_rect(&self, surface: Resolved<WlSurfaceId>) -> Option<RectI> {
        self.root_surface_visual_state(surface)
            .map(|visual| visual.influence_bounds())
            .or_else(|| self.root_surface_surface_bounds_global(surface))
            .or_else(|| self.root_surface_content_rect_global(surface))
    }

    pub(crate) fn has_pending_visual_animation_work(&self) -> bool {
        !self.closing_snapshots.is_empty()
            || self
                .workspace_groups
                .iter()
                .any(|(_, group)| group.transition.is_some())
            || self
                .seats
                .iter()
                .any(|(_, seat)| !seat.tiled_resize_snap_windows.is_empty())
            || self.managed_window_states().any(|(window, managed)| {
                managed.focus_animation.is_active()
                    || managed.lifecycle_animation.is_active()
                    || managed.geometry_animation.is_active()
                    || managed.geometry_animation.has_pending()
                    || self.window_root_surface(window).is_some_and(|surface| {
                        managed.focus_animation.current() != self.focus_visual_base(surface)
                    })
            })
    }

    pub(crate) fn predicted_present_for_output(
        &self,
        output_id: OutputId,
        now: Instant,
    ) -> Instant {
        self.frame_scheduler
            .get(&output_id)
            .map(|snap| {
                crate::scheduler::frame_clock::predict_next_present_from_snapshot(&snap.clock, now)
            })
            .unwrap_or(now)
    }

    pub(crate) fn predicted_present_for_kick(&self, now: Instant) -> Instant {
        self.active_output_id()
            .map(|output_id| self.predicted_present_for_output(output_id, now))
            .unwrap_or(now)
    }

    pub fn advance_visual_animations(&mut self, now: Instant) -> VisualAnimationAdvance {
        self.advance_visual_animations_filtered(now, |_| true, |_| true, |_| true)
    }

    pub fn advance_visual_animations_for_output(
        &mut self,
        output_id: OutputId,
        now: Instant,
    ) -> VisualAnimationAdvance {
        if !self.has_pending_visual_animation_work() {
            return VisualAnimationAdvance::default();
        }
        let Some(output_bounds) = self.output_bounds(output_id) else {
            return VisualAnimationAdvance::default();
        };
        let included_surfaces = self
            .managed_windows()
            .map(|(surface, _)| surface)
            .filter(|surface| match self.root_surface_motion_bounds(*surface) {
                Some(rect) => {
                    rect.intersects(output_bounds)
                        || self.outputs_intersecting_rect(rect).is_empty()
                }
                None => true,
            })
            .collect::<BTreeSet<_>>();
        let included_snapshots = self
            .closing_snapshots
            .iter()
            .filter(|snapshot| {
                let bounds = snapshot.motion_bounds();
                bounds.intersects(output_bounds)
                    || self.outputs_intersecting_rect(bounds).is_empty()
                    || snapshot.workspace_id().is_some_and(|ws| {
                        !crate::scene::visibility::workspace_participates_in_render(self, ws)
                    })
            })
            .map(|snapshot| snapshot.id())
            .collect::<BTreeSet<_>>();
        let included_groups = self
            .workspace_group_ids()
            .into_iter()
            .filter(|group_id| {
                self.workspace_groups
                    .try_get(*group_id)
                    .is_some_and(|group| {
                        group.outputs.contains(&output_id)
                            || group
                                .outputs
                                .iter()
                                .all(|id| self.output_bounds(*id).is_none())
                    })
            })
            .collect::<BTreeSet<_>>();
        self.advance_visual_animations_filtered(
            now,
            |surface| included_surfaces.contains(&surface),
            |snapshot_id| included_snapshots.contains(&snapshot_id),
            |group_id| included_groups.contains(&group_id),
        )
    }

    fn advance_visual_animations_filtered<F, G, H>(
        &mut self,
        now: Instant,
        mut include_surface: F,
        mut include_snapshot: G,
        mut include_group: H,
    ) -> VisualAnimationAdvance
    where
        F: FnMut(Resolved<WlSurfaceId>) -> bool,
        G: FnMut(u64) -> bool,
        H: FnMut(WorkspaceGroupId) -> bool,
    {
        let focus = self.config.animations.focus();
        let opening = self.config.animations.opening();
        let fade_in = self.config.animations.fade_in();
        let focus_duration = focus.duration();
        let open_duration = opening.duration();
        let fade_in_duration = fade_in.duration();
        let windows = self
            .config
            .animations
            .node(crate::animation_config::AnimationNode::Windows);
        let layout_motion =
            GeometryTiming { duration: windows.duration(), easing: windows.easing() };
        let moving = self.config.animations.moving();
        let moving_motion = GeometryTiming { duration: moving.duration(), easing: moving.easing() };
        let windows = self
            .managed_window_states()
            .map(|(window, _)| window)
            .collect::<Vec<_>>();
        let mut damaged_rects = Vec::new();
        let mut has_active_animations = false;
        let mut advanced_surfaces = BTreeSet::new();
        for window in windows {
            let Some(surface) = self.window_root_surface(window) else {
                continue;
            };
            if !include_surface(surface) {
                continue;
            }
            advanced_surfaces.insert(surface);
            let goal = self.focus_visual_base(surface);
            let before_visual = self
                .managed_window_state(window)
                .and_then(|managed| managed.geometry_animation.visual_rect());
            let before_damage = self.root_surface_posed_damage_rect(surface, before_visual);
            let output = self
                .root_surface_workspace(surface)
                .and_then(|workspace_id| self.workspace_output_id(workspace_id))
                .and_then(|output_id| self.output_bounds(output_id));
            let (style_changed, mut after_visual, check_floating_settled) = {
                let Some(managed) = self.managed_window_state_mut(window) else {
                    continue;
                };
                let previous = composed_window_style(
                    managed.focus_animation.current(),
                    managed.lifecycle_animation.sample(),
                );
                managed.focus_animation.advance_with_easing(
                    goal,
                    focus_duration,
                    focus.easing(),
                    now,
                );
                managed.lifecycle_animation.advance_with_easing(
                    fade_in_duration,
                    fade_in.easing(),
                    now,
                );
                let opening_pose = if managed.geometry_animation.wants_opening_pose()
                    && !open_duration.is_zero()
                {
                    Some(OpeningIntroduction {
                        style: opening.style(),
                        output,
                        timing: GeometryTiming {
                            duration: open_duration,
                            easing: opening.easing(),
                        },
                    })
                } else {
                    None
                };
                let was_geometry_active = managed.geometry_animation.is_active();
                let had_pending = managed.geometry_animation.has_pending();
                managed.geometry_animation.advance_with_introduction(
                    now,
                    layout_motion,
                    moving_motion,
                    opening_pose,
                );
                let next = composed_window_style(
                    managed.focus_animation.current(),
                    managed.lifecycle_animation.sample(),
                );
                let after_visual = managed.geometry_animation.visual_rect();
                let geometry_active = managed.geometry_animation.is_active();
                let check_floating_settled = (was_geometry_active || had_pending)
                    && !geometry_active
                    && managed.mode == ManagedWindowMode::Floating
                    && !managed.fullscreen
                    && !managed.maximized
                    && !managed.hold_floating_layout;
                has_active_animations |= managed.focus_animation.is_active()
                    || managed.lifecycle_animation.is_active()
                    || geometry_active;
                (previous != next, after_visual, check_floating_settled)
            };
            if check_floating_settled {
                if let Some(committed) = self
                    .ensure_root_geometry_fresh(surface)
                    .map(|geometry| geometry.layout_rect_global)
                {
                    if let Some(managed) = self.managed_window_state_mut(window) {
                        if managed.geometry_animation.settled_away_from(committed) {
                            managed
                                .geometry_animation
                                .set_goal(committed, WindowGeometryMotion::Warp);
                            after_visual = managed.geometry_animation.visual_rect();
                        }
                    }
                }
            }
            if style_changed || before_visual != after_visual {
                if let Some(rect) = before_damage {
                    damaged_rects.push(rect);
                }
                let after_damage = if before_visual == after_visual {
                    None
                } else {
                    self.root_surface_posed_damage_rect(surface, after_visual)
                };
                if let Some(rect) = after_damage {
                    if Some(rect) != before_damage {
                        damaged_rects.push(rect);
                    }
                }
            }
        }
        let closing = self.config.animations.closing();
        let fade_out = self.config.animations.fade_out();
        let close_duration = closing.duration();
        let close_style = closing.style();
        let close_poses = self
            .closing_snapshots
            .iter()
            .map(|snapshot| {
                let output = snapshot
                    .workspace_id()
                    .and_then(|workspace_id| self.workspace_output_id(workspace_id))
                    .and_then(|output_id| self.output_bounds(output_id));
                let frame = snapshot.frame_rect();
                let target_frame = lifecycle_pose(close_style, frame, output);
                if target_frame == frame {
                    None
                } else {
                    Some(crate::render::visual::map_layout_rect(
                        frame,
                        target_frame,
                        snapshot.bounds(),
                    ))
                }
            })
            .collect::<Vec<_>>();
        let snapshot_render_eligible = self
            .closing_snapshots
            .iter()
            .map(|snapshot| {
                snapshot.workspace_id().is_none_or(|ws| {
                    crate::scene::visibility::workspace_participates_in_render(self, ws)
                })
            })
            .collect::<Vec<_>>();
        let mut finished_ids = Vec::new();
        for ((snapshot, pose), render_eligible) in self
            .closing_snapshots
            .iter_mut()
            .zip(close_poses)
            .zip(snapshot_render_eligible)
        {
            if let Some(pose) = pose {
                snapshot.arm_close_pose(pose);
            }
            if !include_snapshot(snapshot.id()) {
                continue;
            }
            if !render_eligible {
                finished_ids.push(snapshot.id());
                continue;
            }
            let before_alpha = snapshot.alpha();
            let before_visual = snapshot.visual_bounds();
            let finished = snapshot.advance_split(
                now,
                fade_out.duration(),
                fade_out.easing(),
                close_duration,
                closing.easing(),
            );
            let after_visual = snapshot.visual_bounds();
            if finished || snapshot.alpha() != before_alpha || before_visual != after_visual {
                damaged_rects.push(before_visual);
                if after_visual != before_visual {
                    damaged_rects.push(after_visual);
                }
            }
            if snapshot.is_active() {
                has_active_animations = true;
            }
            if finished {
                finished_ids.push(snapshot.id());
            }
        }
        if !finished_ids.is_empty() {
            let mut kept = Vec::new();
            for snapshot in std::mem::take(&mut self.closing_snapshots) {
                if finished_ids.contains(&snapshot.id()) {
                    release_closing_snapshot(self, snapshot);
                } else {
                    kept.push(snapshot);
                }
            }
            self.closing_snapshots = kept;
        }
        let workspace_in = self.config.animations.workspace_in();
        let workspace_out = self.config.animations.workspace_out();
        let mut completed_transition_outputs = Vec::new();
        let group_ids = self.workspace_group_ids();
        for group_id in group_ids {
            if !include_group(group_id) {
                continue;
            }
            let can_present = self.workspace_group_can_present(group_id);
            let Some(transition) = self
                .workspace_groups
                .try_get_mut(group_id)
                .and_then(|group| group.transition.as_mut())
            else {
                continue;
            };
            if !can_present {
                transition.pause();
                continue;
            }
            transition.resume();
            let showing_incoming = transition.goal() == crate::visual_animation::UnitValue::ONE;
            let (from_timing, to_timing) = if showing_incoming {
                (workspace_out, workspace_in)
            } else {
                (workspace_in, workspace_out)
            };
            let outcome = transition.advance_sides(
                now,
                from_timing.duration(),
                from_timing.easing(),
                to_timing.duration(),
                to_timing.easing(),
            );
            let active = self
                .workspace_groups
                .try_get(group_id)
                .and_then(|group| group.transition)
                .is_some_and(|transition| transition.needs_frames());
            if active {
                has_active_animations = true;
            }
            if matches!(
                outcome,
                WorkspaceTransitionAdvance::Progressed | WorkspaceTransitionAdvance::Finished
            ) {
                self.push_workspace_group_damage(group_id, &mut damaged_rects);
            }
            if outcome == WorkspaceTransitionAdvance::Finished {
                if let Some(group) = self.workspace_groups.try_get_mut(group_id) {
                    group.transition = None;
                }
                completed_transition_outputs.extend(self.workspace_group_output_ids(group_id));
            }
        }
        // Release of a tiled resize relayouts after the grab is gone. Drop a
        // tile from the snap set once this pass has applied its goal, so the
        // next layout change animates again.
        let finished_snap = self
            .seats
            .iter()
            .flat_map(|(_, seat)| seat.tiled_resize_snap_windows.iter().copied())
            .filter(|window| {
                self.window_root_surface(*window)
                    .is_none_or(|surface| advanced_surfaces.contains(&surface))
            })
            .collect::<Vec<_>>();
        for window in finished_snap {
            for (_, seat_state) in self.seats.iter_mut() {
                seat_state.tiled_resize_snap_windows.remove(&window);
            }
        }
        VisualAnimationAdvance {
            damaged_rects,
            has_active_animations,
            completed_transition_outputs,
        }
    }

    fn workspace_group_can_present(&self, group_id: WorkspaceGroupId) -> bool {
        if !self.session_active {
            return false;
        }
        self.workspace_groups
            .try_get(group_id)
            .is_some_and(|group| {
                group.outputs.iter().any(|output_id| {
                    self.outputs
                        .try_get(*output_id)
                        .is_some_and(|output| output.enabled)
                })
            })
    }

    fn push_workspace_group_damage(
        &self,
        group_id: WorkspaceGroupId,
        damaged_rects: &mut Vec<RectI>,
    ) {
        let Some(group) = self.workspace_groups.try_get(group_id) else {
            return;
        };
        for output_id in &group.outputs {
            if let Some(bounds) = self.output_bounds(*output_id) {
                damaged_rects.push(bounds);
            }
        }
    }

    pub(crate) fn prune_off_output_closing_snapshots(&mut self, detached_output: Option<OutputId>) {
        if self.closing_snapshots.is_empty() {
            return;
        }
        let mut remaining = Vec::with_capacity(self.closing_snapshots.len());
        let mut removed = Vec::new();
        for snapshot in std::mem::take(&mut self.closing_snapshots) {
            let off_output = self
                .outputs_intersecting_rect(snapshot.motion_bounds())
                .into_iter()
                .all(|id| Some(id) == detached_output);
            let hidden_workspace = snapshot.workspace_id().is_some_and(|ws| {
                !crate::scene::visibility::workspace_participates_in_render(self, ws)
            });
            if off_output || hidden_workspace {
                removed.push(snapshot);
            } else {
                remaining.push(snapshot);
            }
        }
        self.closing_snapshots = remaining;
        for snapshot in removed {
            release_closing_snapshot(self, snapshot);
        }
    }

    pub(crate) fn release_closing_snapshots_for_drm(&mut self, drm_id: DrmId) {
        let mut remaining = Vec::with_capacity(self.closing_snapshots.len());
        let mut removed = Vec::new();
        for snapshot in std::mem::take(&mut self.closing_snapshots) {
            if snapshot.drm_id() == drm_id {
                removed.push(snapshot);
            } else {
                remaining.push(snapshot);
            }
        }
        self.closing_snapshots = remaining;
        for snapshot in removed {
            release_closing_snapshot(self, snapshot);
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        // Closing snapshots hold renderer textures. Delete them while the DRM
        // context is current, before the `drm` field destroys that context.
        for snapshot in std::mem::take(&mut self.closing_snapshots) {
            if snapshot.requires_device_context_on_drop() {
                if let Some(drm) = self.drm.try_get(snapshot.drm_id()) {
                    drm.bind_context();
                }
            }
            drop(snapshot);
        }
    }
}

fn release_closing_snapshot(state: &mut State, snapshot: RetainedClosingSnapshot) {
    if snapshot.requires_device_context_on_drop() {
        if let Some(drm) = state.drm.try_get(snapshot.drm_id()) {
            drm.bind_context();
        }
    }
    drop(snapshot);
}

fn uniform_frame_inset(frame: RectI, content: RectI) -> Option<i32> {
    let left = content.x.checked_sub(frame.x)?;
    let top = content.y.checked_sub(frame.y)?;
    let right = frame.x2().checked_sub(content.x2())?;
    let bottom = frame.y2().checked_sub(content.y2())?;
    (left >= 0 && left == top && top == right && right == bottom).then_some(left)
}

fn composed_window_style(
    focus: WindowVisualBase,
    lifecycle: WindowLifecycleAnim,
) -> WindowVisualBase {
    let resolved = resolve_window_visual(focus, lifecycle);
    WindowVisualBase {
        content_alpha: resolved.content_alpha,
        dim_alpha: resolved.dim_alpha,
        shadow_alpha: resolved.shadow_alpha,
        border_alpha: resolved.border_alpha,
    }
}

impl State {
    pub fn root_surface_visual_state(
        &self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<RootSurfaceVisualState> {
        let geometry = self.committed_root_geometry(surface)?;
        let compositor_layout = geometry.decoration_layout();
        let outer_rect = compositor_layout
            .map(|layout| layout.frame_rect)
            .or_else(|| geometry.surface_bounds_global())
            .unwrap_or_else(|| geometry.content_rect_global());
        let content_rect = compositor_layout
            .map(|layout| layout.client_window_rect)
            .unwrap_or_else(|| geometry.content_rect_global());
        // Hyprland draws the border and the shadow on every non-fullscreen window,
        // in either decoration mode. `decorate` is off for fullscreen. The shadow
        // does not require a border (`CHyprDropShadowDecoration::canRender`).
        let decorate_window = geometry.decoration_mode.is_some() && !geometry.fullscreen;
        let has_visible_decoration_ring = compositor_layout.is_some() && outer_rect != content_rect;
        let frame_rect = compositor_layout
            .map(|layout| layout.frame_rect)
            .unwrap_or(content_rect);
        let rounding = self.config.decorations.rounding.max(0);
        let border_size = uniform_frame_inset(frame_rect, content_rect).unwrap_or(0);
        let frame_clip = RootSurfaceClip::new(
            frame_rect,
            if decorate_window {
                crate::render::visual::border_outer_radius(
                    rounding,
                    border_size,
                    self.config.decorations.rounding_power,
                )
            } else {
                0
            },
            self.config.decorations.rounding_power,
        );
        let clip = self.root_surface_window_clip(surface);
        let focused = self.focused_root_surface() == Some(surface);
        let border_config = self.config.decorations.border;
        let shadow_config = self.config.decorations.shadow;
        let animated_values = if self.surface_uses_window_effects(surface) {
            self.managed_window(surface)
                .map(|managed| managed.focus_animation.current())
                .unwrap_or_else(|| self.focus_visual_base(surface))
        } else {
            WindowVisualBase {
                content_alpha: u8::MAX,
                dim_alpha: 0,
                shadow_alpha: u8::MAX,
                border_alpha: u8::MAX,
            }
        };
        let lifecycle = self
            .managed_window(surface)
            .map(|managed| managed.lifecycle_animation.sample())
            .unwrap_or(WindowLifecycleAnim::Idle);
        let resolved = resolve_window_visual(
            WindowVisualBase {
                content_alpha: animated_values.content_alpha,
                dim_alpha: animated_values.dim_alpha,
                shadow_alpha: animated_values.shadow_alpha,
                border_alpha: animated_values.border_alpha,
            },
            lifecycle,
        );
        let gradient = if focused {
            BorderGradient {
                start_color: border_config.active_start_color.into(),
                end_color: border_config.active_end_color.into(),
                angle_degrees: border_config.gradient_angle_degrees,
            }
        } else {
            BorderGradient {
                start_color: border_config.inactive_start_color.into(),
                end_color: border_config.inactive_end_color.into(),
                angle_degrees: border_config.gradient_angle_degrees,
            }
        };
        let border = (decorate_window && border_config.size > 0 && has_visible_decoration_ring)
            .then_some(BorderVisualStyle { gradient });
        let shadow = (decorate_window && shadow_config.radius > 0).then_some(ShadowVisualStyle {
            radius: shadow_config.radius,
            offset_x: shadow_config.offset_x,
            offset_y: shadow_config.offset_y,
            color: shadow_config.color.into(),
            power: shadow_config.power,
        });
        let visual_state = RootSurfaceVisualState {
            outer_rect,
            content_rect,
            clip,
            frame_clip,
            border,
            border_alpha: resolved.border_alpha,
            shadow,
            shadow_alpha: resolved.shadow_alpha,
            effects: SurfaceEffectStyle {
                blur: (self.config.effects.blur.enabled && has_visible_decoration_ring).then_some(
                    BlurVisualStyle {
                        radius: self.config.effects.blur.radius,
                        passes: self.config.effects.blur.passes,
                    },
                ),
                opacity_alpha: resolved.content_alpha,
                dim_alpha: resolved.dim_alpha,
            },
        };
        Some(visual_state)
    }

    pub fn root_surface_surface_bounds_global(
        &self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<RectI> {
        self.committed_root_geometry(surface)
            .and_then(|geometry| geometry.surface_bounds_global())
    }

    pub fn root_surface_for_surface(
        &self,
        mut surface: Resolved<WlSurfaceId>,
    ) -> Option<Resolved<WlSurfaceId>> {
        loop {
            // A managed toplevel is its own root. Close snapshots run while that
            // surface is grabbed, and popup_parent_surface would try_ref it.
            if self.is_managed_window(surface) {
                return Some(surface);
            }
            if let Some(parent_surface) = self.popup_parent_surface(surface) {
                surface = parent_surface;
                continue;
            }
            if self.root_surfaces.contains(&surface) {
                return Some(surface);
            }
            let wl_surface = surface.try_ref(self)?;
            if wl_surface.is_root() {
                return Some(surface);
            }
            surface = *wl_surface.parent_surface()?;
        }
    }

    pub fn popup_parent_surface(
        &self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<Resolved<WlSurfaceId>> {
        let wl_surface = surface.try_ref(self)?;
        self.popup_parent_surface_with_ref(surface, wl_surface)
    }

    pub fn popup_parent_surface_with_ref(
        &self,
        _surface: Resolved<WlSurfaceId>,
        wl_surface: &WlSurface,
    ) -> Option<Resolved<WlSurfaceId>> {
        let xdg_surface = wl_surface.xdg_surface()?.try_ref(self)?;
        let popup = xdg_surface.popup_role()?.try_ref(self)?;
        popup
            .parent_surface()
            .and_then(|parent_xdg| parent_xdg.try_ref(self))
            .map(XdgSurface::wl_surface)
            .or_else(|| {
                popup
                    .parent_layer_surface()
                    .and_then(|parent_layer| parent_layer.try_ref(self))
                    .map(|layer| layer.surface())
            })
    }

    pub fn is_popup_root_surface(&self, surface: Resolved<WlSurfaceId>) -> bool {
        self.popup_parent_surface(surface).is_some()
    }

    /// Global blur for a layer surface, xdg toplevel, or xdg popup.
    ///
    /// `None` when blur is disabled, the role is not one of those, or the
    /// committed region does not cover any of the root texture. The origin is
    /// the one `render_state_at` uses: buffer offset for a composed root, and
    /// `surface_scene_origin` plus that offset for a popup child.
    pub fn root_surface_blur_region(&self, root: Resolved<WlSurfaceId>) -> Option<BlurRegion> {
        if !self.config.effects.blur.enabled || !self.accepts_client_blur(root) {
            return None;
        }
        let region = root.try_ref(self)?.committed_blur_region()?;
        if region.is_empty() {
            return None;
        }
        let surface_rect = self.root_texture_rect(root)?;
        let mut blur = BlurRegion::from_surface_region(
            &region,
            surface_rect,
            crate::render::visual::BLUR_REGION_RECT_CAP,
        )?;
        if let Some(clip) = self.root_surface_window_clip(root) {
            let mut damage = DamageRegion::new();
            for rect in blur.rects.iter().copied() {
                damage.add_rect(rect);
            }
            crate::render::visual::clip_damage_to_window_clip(&mut damage, clip);
            blur = BlurRegion::from_damage(&damage, crate::render::visual::BLUR_REGION_RECT_CAP)?;
        }
        Some(blur)
    }

    /// Global bounds a client blur can dirty, including the sample kernel.
    ///
    /// The padding is `radius * passes * 4`, the same expansion `blend.rs` uses
    /// for the backdrop. `None` when blur is off or this root draws no region.
    pub(crate) fn client_blur_padded_bounds(&self, root: Resolved<WlSurfaceId>) -> Option<RectI> {
        let region = self.root_surface_blur_region(root)?;
        let blur = self.config.effects.blur;
        crate::render::padded_blur_rect(
            region.bounds,
            crate::render::BlurVisualStyle { radius: blur.radius, passes: blur.passes },
        )
    }

    fn accepts_client_blur(&self, surface: Resolved<WlSurfaceId>) -> bool {
        let Some(wl_surface) = surface.try_ref(self) else {
            return false;
        };
        if !wl_surface.is_root() {
            return false;
        }
        if wl_surface.layer_surface().is_some() {
            return true;
        }
        let Some(xdg) = wl_surface.xdg_surface().and_then(|xdg| xdg.try_ref(self)) else {
            return false;
        };
        xdg.toplevel_role().is_some() || xdg.popup_role().is_some()
    }

    /// Texture rectangle of a root, in the same coordinates as `SceneItemState.bounds`
    /// before output translation. Popup children are positioned from
    /// [`Self::surface_scene_origin`]; every other root is positioned from its
    /// buffer offset, because the scene walks those with a zero base.
    fn root_texture_rect(&self, surface: Resolved<WlSurfaceId>) -> Option<RectI> {
        let wl_surface = surface.try_ref(self)?;
        let base = if self
            .popup_parent_surface_with_ref(surface, wl_surface)
            .is_some()
        {
            self.surface_scene_origin_with_ref(surface, wl_surface)?
        } else {
            (0, 0)
        };
        let rendered = wl_surface.render_state_at(base.0, base.1)?;
        RectI::new(rendered.x, rendered.y, rendered.width, rendered.height)
    }

    pub fn popup_child_surfaces(
        &self,
        parent_surface: Resolved<WlSurfaceId>,
    ) -> Vec<Resolved<WlSurfaceId>> {
        let Some(parent_surface_ref) = parent_surface.try_ref(self) else {
            return Vec::new();
        };
        let popup_ids = parent_surface_ref
            .xdg_surface()
            .and_then(|xdg_surface| xdg_surface.try_ref(self))
            .map(|xdg_surface| xdg_surface.popup_children().to_vec())
            .or_else(|| {
                parent_surface_ref
                    .layer_surface()
                    .and_then(|layer_surface| layer_surface.try_ref(self))
                    .map(|layer_surface| layer_surface.popup_children().to_vec())
            })
            .unwrap_or_default();
        popup_ids
            .into_iter()
            .filter_map(|popup_id| {
                let popup = popup_id.try_ref(self)?;
                let xdg_surface = popup.xdg_surface().try_ref(self)?;
                Some(xdg_surface.wl_surface())
            })
            .collect()
    }

    pub fn surface_scene_origin(&self, surface: Resolved<WlSurfaceId>) -> Option<(i32, i32)> {
        let wl_surface = surface.try_ref(self)?;
        self.surface_scene_origin_with_ref(surface, wl_surface)
    }

    pub fn surface_scene_origin_with_ref(
        &self,
        surface: Resolved<WlSurfaceId>,
        wl_surface: &WlSurface,
    ) -> Option<(i32, i32)> {
        if let Some(parent_surface) = self.popup_parent_surface_with_ref(surface, wl_surface) {
            let parent_origin = self.surface_scene_origin(parent_surface)?;
            let xdg_surface_id = wl_surface.xdg_surface()?;
            let xdg_surface = xdg_surface_id.try_ref(self)?;
            let popup_id = xdg_surface.popup_role()?;
            let popup = popup_id.try_ref(self)?;
            let local_window_geometry = xdg_surface.window_geometry_rect_for_surface(surface, self);
            let geometry = popup.current_geometry();
            return Some((
                parent_origin.0 + geometry.x - local_window_geometry.x,
                parent_origin.1 + geometry.y - local_window_geometry.y,
            ));
        }
        Some(wl_surface.root_position())
    }

    pub fn surface_scene_bounds(&self, surface: Resolved<WlSurfaceId>) -> Option<RectI> {
        let wl_surface = surface.try_ref(self)?;
        self.surface_scene_bounds_with_ref(surface, wl_surface)
    }

    pub fn surface_scene_bounds_with_ref(
        &self,
        surface: Resolved<WlSurfaceId>,
        wl_surface: &WlSurface,
    ) -> Option<RectI> {
        let origin = self.surface_scene_origin_with_ref(surface, wl_surface)?;
        WlSurface::local_surface_tree_bounds_from_ref(self, wl_surface)
            .map(|bounds| bounds.translate(origin.0, origin.1))
    }

    pub fn focused_root_surface_for_seat(&self, seat: SeatId) -> Option<Resolved<WlSurfaceId>> {
        let focus = self.seats.get(seat)?.keyboard_focus()?;
        focus.exists(self).then_some(())?;
        self.root_surface_for_surface(focus.surface)
    }

    /// seat0's focused root: borders, opacity and IPC default to seat0.
    pub fn focused_root_surface(&self) -> Option<Resolved<WlSurfaceId>> {
        self.focused_root_surface_for_seat(SeatId::SEAT0)
    }

    pub fn focused_window_for_seat(&self, seat: SeatId) -> Option<WindowId> {
        self.window_for_root(self.focused_root_surface_for_seat(seat)?)
    }

    pub fn focused_window(&self) -> Option<WindowId> {
        self.focused_window_for_seat(SeatId::SEAT0)
    }

    /// xdg `activated`: any live seat's keyboard focus is on `window`.
    pub fn window_focused_by_any_seat(&self, window: WindowId) -> bool {
        self.seats
            .iter()
            .any(|(seat, _)| self.focused_window_for_seat(seat) == Some(window))
    }

    pub fn window_is_fullscreen(&self, window: WindowId) -> bool {
        let Some(workspace_id) = self
            .managed_window_state(window)
            .map(|managed| managed.workspace_id)
        else {
            return false;
        };
        let Some(workspace) = self.workspaces.try_get(workspace_id) else {
            return false;
        };
        workspace
            .layout
            .fullscreen
            .as_ref()
            .is_some_and(|fullscreen| fullscreen.window == window)
    }

    pub fn root_surface_is_fullscreen(&self, surface: Resolved<WlSurfaceId>) -> bool {
        self.window_for_root(surface)
            .is_some_and(|window| self.window_is_fullscreen(window))
    }

    pub fn window_is_maximized(&self, window: WindowId) -> bool {
        let Some(workspace_id) = self
            .managed_window_state(window)
            .map(|managed| managed.workspace_id)
        else {
            return false;
        };
        let Some(workspace) = self.workspaces.try_get(workspace_id) else {
            return false;
        };
        workspace
            .layout
            .maximized
            .as_ref()
            .is_some_and(|maximized| maximized.window == window)
    }

    pub fn root_surface_is_maximized(&self, surface: Resolved<WlSurfaceId>) -> bool {
        self.window_for_root(surface)
            .is_some_and(|window| self.window_is_maximized(window))
    }

    pub fn window_is_tiled(&self, window: WindowId) -> bool {
        tiling::window_is_tiled(self, window)
    }

    pub fn window_is_floating(&self, window: WindowId) -> bool {
        tiling::window_is_floating(self, window)
    }

    /// Walk `Toplevel::parent_window()` while the parent is mapped on the same
    /// `workspace_id`, returning the topmost mapped ancestor on that workspace.
    /// Bounded to 32 hops to guard against malformed parent cycles.
    pub(crate) fn monocle_root_for_window(
        &self,
        workspace_id: WorkspaceId,
        window: WindowId,
    ) -> WindowId {
        let mut current = window;
        for _ in 0..32 {
            let Some(parent) = self
                .toplevel(current)
                .and_then(|toplevel| toplevel.parent_window())
            else {
                break;
            };
            if parent == current {
                break;
            }
            let same_workspace = self
                .managed_window_state(parent)
                .is_some_and(|managed| managed.workspace_id == workspace_id);
            let parent_mapped = self
                .window_root_surface(parent)
                .is_some_and(|root| self.root_surface_is_mapped(root));
            if !same_workspace || !parent_mapped {
                break;
            }
            current = parent;
        }
        current
    }

    /// Deterministic top-level mapped tiled window ring on `workspace_id` in tree order.
    pub(crate) fn workspace_monocle_ring(&self, workspace_id: WorkspaceId) -> Vec<WindowId> {
        let Some(workspace) = self.workspaces.try_get(workspace_id) else {
            return Vec::new();
        };
        let is_top_level_mapped = |window: WindowId| -> bool {
            let mapped = self
                .window_root_surface(window)
                .is_some_and(|root| self.root_surface_is_mapped(root));
            mapped && self.monocle_root_for_window(workspace_id, window) == window
        };
        workspace
            .layout
            .tiled_windows()
            .into_iter()
            .filter(|&w| is_top_level_mapped(w))
            .collect()
    }

    /// Active top-level monocle window on `workspace_id` (falling back to the
    /// focused leaf's root or the first window in the ring when `monocle_window`
    /// is unset or no longer mapped).
    pub(crate) fn active_monocle_root(&self, workspace_id: WorkspaceId) -> Option<WindowId> {
        let workspace = self.workspaces.try_get(workspace_id)?;
        let ring = self.workspace_monocle_ring(workspace_id);
        if ring.is_empty() {
            return None;
        }
        if let Some(active) = workspace.layout.monocle_window {
            let root = self.monocle_root_for_window(workspace_id, active);
            if ring.contains(&root) {
                return Some(root);
            }
        }
        if let Some(focused_leaf) = workspace.layout.focused_leaf {
            if let Some(crate::tiling::LayoutNode::Leaf(leaf)) =
                workspace.layout.nodes.get(&focused_leaf)
            {
                let root = self.monocle_root_for_window(workspace_id, leaf.window);
                if ring.contains(&root) {
                    return Some(root);
                }
            }
        }
        ring.first().copied()
    }

    /// True when `window` is visible under `workspace_id`'s monocle mode.
    pub(crate) fn workspace_monocle_allows_window(
        &self,
        workspace_id: WorkspaceId,
        window: WindowId,
    ) -> bool {
        let Some(workspace) = self.workspaces.try_get(workspace_id) else {
            return false;
        };
        if !workspace.layout.monocle {
            return true;
        }
        let root = self.monocle_root_for_window(workspace_id, window);
        if !workspace.layout.is_tiled_window(root) {
            return true;
        }
        let Some(active) = self.active_monocle_root(workspace_id) else {
            return true;
        };
        root == active
    }

    /// True when `window` is a tiled window on a workspace currently in monocle mode.
    pub(crate) fn window_is_in_monocle_tiled(&self, window: WindowId) -> bool {
        let Some(workspace_id) = self
            .managed_window_state(window)
            .map(|managed| managed.workspace_id)
        else {
            return false;
        };
        let Some(workspace) = self.workspaces.try_get(workspace_id) else {
            return false;
        };
        workspace.layout.monocle && workspace.layout.is_tiled_window(window)
    }

    /// Fullscreen root on the output's active workspace, when that window asked to tear
    /// and this output is allowed to. A session lock or a live workspace transition hides it.
    pub fn output_tearing_candidate(&self, output_id: OutputId) -> Option<Resolved<WlSurfaceId>> {
        self.classify_tearing_candidate(output_id).ok()
    }

    pub(crate) fn classify_tearing_candidate(
        &self,
        output_id: OutputId,
    ) -> Result<Resolved<WlSurfaceId>, TearingCandidateDenial> {
        let output = self
            .outputs
            .try_get(output_id)
            .ok_or(TearingCandidateDenial::Hint)?;
        if !self.config.output_allows_tearing(&output.name) {
            return Err(TearingCandidateDenial::Config);
        }
        if self.session_lock.input_gated() {
            return Err(TearingCandidateDenial::SessionLock);
        }
        if self.output_has_live_workspace_transition(output_id) {
            return Err(TearingCandidateDenial::WorkspaceTransition);
        }
        let workspace_id = self
            .active_workspace_for_output(output_id)
            .ok_or(TearingCandidateDenial::Hint)?;
        let window = self
            .workspaces
            .try_get(workspace_id)
            .and_then(|workspace| workspace.layout.fullscreen.as_ref())
            .map(|fullscreen| fullscreen.window)
            .ok_or(TearingCandidateDenial::Hint)?;
        let surface = self
            .window_root_surface(window)
            .ok_or(TearingCandidateDenial::Hint)?;
        let async_hint = surface.try_ref(self).is_some_and(|wl_surface| {
            wl_surface.committed_presentation_hint()
                == crate::wayland_objects::wl_surface::PresentationHint::Async
        });
        if !async_hint {
            return Err(TearingCandidateDenial::Hint);
        }
        Ok(surface)
    }

    /// Root surface of the fullscreen window on the output's active workspace.
    pub(crate) fn output_fullscreen_root(
        &self,
        output_id: OutputId,
    ) -> Option<Resolved<WlSurfaceId>> {
        let workspace_id = self.active_workspace_for_output(output_id)?;
        let window = self
            .workspaces
            .try_get(workspace_id)?
            .layout
            .fullscreen
            .as_ref()?
            .window;
        self.window_root_surface(window)
    }

    /// Committed content type of the output's fullscreen root. `None` without a
    /// fullscreen window and while the session lock hides the desktop.
    pub(crate) fn output_fullscreen_content_type(
        &self,
        output_id: OutputId,
    ) -> crate::wayland_objects::wp_content_type_v1::ContentType {
        use crate::wayland_objects::wp_content_type_v1::ContentType;
        if self.session_lock.input_gated() {
            return ContentType::None;
        }
        self.output_fullscreen_root(output_id)
            .and_then(|surface| surface.try_ref(self))
            .map_or(ContentType::None, |surface| surface.committed_content_type())
    }

    /// `general.vrr` / `[output.vrr]` allow variable refresh on this output now.
    /// Capability and the EDID range are checked by the scheduler.
    pub(crate) fn output_vrr_allowed(&self, output_id: OutputId) -> bool {
        let Some(output) = self.outputs.try_get(output_id) else {
            return false;
        };
        if let Some(enabled) = output.management.adaptive_sync {
            return enabled;
        }
        match self.config.output_vrr(&output.name) {
            crate::config::VrrMode::Off => false,
            crate::config::VrrMode::On => true,
            crate::config::VrrMode::Auto => matches!(
                self.output_fullscreen_content_type(output_id),
                crate::wayland_objects::wp_content_type_v1::ContentType::Video
                    | crate::wayland_objects::wp_content_type_v1::ContentType::Game
            ),
        }
    }

    /// Whether Dynamic Refresh Rate (DRR) idle step-down is currently eligible
    /// for `output_id` under the active DRR policy, power source, VRR state,
    /// and fullscreen content type.
    pub(crate) fn output_drr_eligible(&self, output_id: OutputId) -> bool {
        use crate::{config::DrrMode, wayland_objects::wp_content_type_v1::ContentType};

        let Some(output) = self.outputs.try_get(output_id) else {
            return false;
        };
        if !matches!(output.backend, OutputBackend::Drm { .. }) || !output.powered {
            return false;
        }
        let policy_active = match self.config.output_drr(&output.name) {
            DrrMode::Off => false,
            DrrMode::Battery => self.on_battery,
            DrrMode::Auto => true,
        };
        if !policy_active {
            return false;
        }
        if output.vrr_capable && self.output_vrr_allowed(output_id) {
            return false;
        }
        !matches!(
            self.output_fullscreen_content_type(output_id),
            ContentType::Video | ContentType::Game
        )
    }

    pub fn is_tiled_root_surface(&self, surface: Resolved<WlSurfaceId>) -> bool {
        self.window_for_root(surface)
            .is_some_and(|window| self.window_is_tiled(window))
    }

    pub fn is_floating_root_surface(&self, surface: Resolved<WlSurfaceId>) -> bool {
        self.window_for_root(surface)
            .is_some_and(|window| self.window_is_floating(window))
    }

    fn current_root_surface_remembered_floating_state(
        &self,
        surface: Resolved<WlSurfaceId>,
    ) -> Option<RememberedFloatingState> {
        let geometry = self.committed_root_geometry(surface)?;
        Some(RememberedFloatingState {
            root_pos: geometry.root_pos,
            configure_size: crate::root_geometry::project_configure_geometry(geometry).size,
            layout_rect: geometry.layout_rect_global,
        })
    }

    pub fn set_window_floating(&mut self, window: WindowId, floating: bool) -> bool {
        let Some(root) = self.window_root_surface(window) else {
            return false;
        };
        let Some(workspace_id) = self
            .managed_window_state(window)
            .map(|managed| managed.workspace_id)
            .or_else(|| self.root_surface_workspace(root))
        else {
            return false;
        };
        // Entering floating does not read this. Sampling it would try_ref the xdg
        // surface, which is grabbed for the whole initial commit.
        let leaving_floating = !floating
            && self.managed_window_state(window).is_some_and(|managed| {
                managed.mode == ManagedWindowMode::Floating
                    && !managed.fullscreen
                    && !managed.maximized
            });
        let current_state = leaving_floating
            .then(|| self.current_root_surface_remembered_floating_state(root))
            .flatten();
        let Some(managed) = self.managed_window_state_mut(window) else {
            return false;
        };
        let was_floating = managed.mode == ManagedWindowMode::Floating;
        let new_mode =
            if floating { ManagedWindowMode::Floating } else { ManagedWindowMode::Tiled };
        let mut changed = managed.mode != new_mode;
        if !floating && was_floating {
            if let Some(remembered_state) = current_state {
                managed.remembered_floating_state = Some(remembered_state);
            }
        }
        if managed.mode != new_mode {
            managed.tiled_content_basis = None;
        }
        managed.mode = new_mode;
        if !floating {
            managed.resize_anchor = None;
            managed.floating_frame_origin = None;
        }
        managed.awaiting_initial_layout = !floating && !managed.mapped;
        let restore_state = floating
            .then_some(managed.remembered_floating_state)
            .flatten();
        let restore_floating = floating && restore_state.is_some();
        managed.restore_floating_state_on_next_configure = restore_floating;
        managed.hold_floating_layout = restore_floating;
        if floating {
            managed.fullscreen = false;
            managed.maximized = false;
            if let Some(workspace) = self.workspaces.try_get_mut(workspace_id) {
                if workspace
                    .layout
                    .fullscreen
                    .as_ref()
                    .is_some_and(|fullscreen| fullscreen.window == window)
                {
                    changed = true;
                    workspace.layout.set_fullscreen(None);
                }
                if workspace
                    .layout
                    .maximized
                    .as_ref()
                    .is_some_and(|maximized| maximized.window == window)
                {
                    changed = true;
                    workspace.layout.set_maximized(None);
                }
                if workspace.layout.monocle_window == Some(window) {
                    changed = true;
                    workspace.layout.set_monocle_window(None);
                }
            }
        }
        if changed {
            tiling::mark_workspace_dirty(self, workspace_id);
            self.relayout_dirty_workspaces();
        }
        if floating {
            if let Some(remembered_state) = restore_state {
                self.restore_root_surface_floating_state(root, remembered_state);
            }
        }
        changed
    }

    pub fn set_root_surface_floating(
        &mut self,
        surface: Resolved<WlSurfaceId>,
        floating: bool,
    ) -> bool {
        self.window_for_root(surface)
            .is_some_and(|window| self.set_window_floating(window, floating))
    }

    /// Removes a tiled window from the split tree without applying its remembered
    /// floating geometry. The drag preview supplies the temporary size and position.
    pub fn float_window_for_drag(&mut self, window: WindowId, frame: RectI) -> bool {
        if !self.window_is_tiled(window) {
            return false;
        }
        let Some(root) = self.window_root_surface(window) else {
            return false;
        };
        let Some(workspace_id) = self
            .managed_window_state(window)
            .map(|managed| managed.workspace_id)
            .or_else(|| self.root_surface_workspace(root))
        else {
            return false;
        };
        let Some(managed) = self.managed_window_state_mut(window) else {
            return false;
        };
        managed.mode = ManagedWindowMode::TiledDragPreview { frame };
        managed.fullscreen = false;
        managed.maximized = false;
        managed.tiled_content_basis = None;
        managed.floating_frame_origin = None;
        managed.restore_floating_state_on_next_configure = false;
        managed.hold_floating_layout = false;
        if let Some(workspace) = self.workspaces.try_get_mut(workspace_id) {
            if workspace
                .layout
                .fullscreen
                .as_ref()
                .is_some_and(|fullscreen| fullscreen.window == window)
            {
                workspace.layout.set_fullscreen(None);
            }
            if workspace
                .layout
                .maximized
                .as_ref()
                .is_some_and(|maximized| maximized.window == window)
            {
                workspace.layout.set_maximized(None);
            }
        }
        tiling::mark_workspace_dirty(self, workspace_id);
        self.relayout_dirty_workspaces();
        true
    }

    /// Returns a drag preview to tiled mode without storing the preview geometry.
    pub fn retile_window_after_drag(&mut self, window: WindowId) -> bool {
        let Some(managed) = self.managed_window_state_mut(window) else {
            return false;
        };
        let workspace_id = managed.workspace_id;
        managed.mode = ManagedWindowMode::Tiled;
        managed.resize_anchor = None;
        managed.tiled_content_basis = None;
        managed.floating_frame_origin = None;
        managed.restore_floating_state_on_next_configure = false;
        managed.hold_floating_layout = false;
        tiling::mark_workspace_dirty(self, workspace_id);
        self.relayout_dirty_workspaces();
        true
    }

    pub fn retile_root_surface_after_drag(&mut self, surface: Resolved<WlSurfaceId>) -> bool {
        self.window_for_root(surface)
            .is_some_and(|window| self.retile_window_after_drag(window))
    }

    pub fn set_window_fullscreen(&mut self, window: WindowId, fullscreen: bool) -> bool {
        let Some(root) = self.window_root_surface(window) else {
            return false;
        };
        let Some(workspace_id) = self
            .managed_window_state(window)
            .map(|managed| managed.workspace_id)
            .or_else(|| self.root_surface_workspace(root))
        else {
            return false;
        };
        let current_state = self.current_root_surface_remembered_floating_state(root);
        let mut restore_state = None;
        if fullscreen {
            let managed_ids = self
                .managed_window_states()
                .filter_map(|(candidate, managed)| {
                    (managed.workspace_id == workspace_id && managed.fullscreen)
                        .then_some(candidate)
                })
                .collect::<Vec<_>>();
            for candidate in managed_ids {
                if candidate == window {
                    continue;
                }
                if let Some(managed) = self.managed_window_state_mut(candidate) {
                    if managed.mode == ManagedWindowMode::Floating {
                        managed.restore_floating_state_on_next_configure =
                            managed.remembered_floating_state.is_some();
                    }
                    managed.fullscreen = false;
                }
                if let Some(candidate_root) = self.window_root_surface(candidate) {
                    self.sync_root_surface_requested_fullscreen(candidate_root, false);
                }
            }
            let Some(managed) = self.managed_window_state_mut(window) else {
                return false;
            };
            let was_maximized = managed.maximized;
            if !managed.fullscreen && !was_maximized && managed.mode == ManagedWindowMode::Floating
            {
                if let Some(remembered_state) = current_state {
                    managed.remembered_floating_state = Some(remembered_state);
                }
            }
            if matches!(managed.mode, ManagedWindowMode::TiledDragPreview { .. }) {
                managed.mode = ManagedWindowMode::Tiled;
            }
            managed.restore_floating_state_on_next_configure = false;
            managed.hold_floating_layout = false;
            managed.fullscreen = true;
            managed.maximized = false;
            managed.resize_anchor = None;
            managed.floating_frame_origin = None;
            managed.tiled_content_basis = None;
            if let Some(workspace) = self.workspaces.try_get_mut(workspace_id) {
                if workspace
                    .layout
                    .maximized
                    .as_ref()
                    .is_some_and(|maximized| maximized.window == window)
                {
                    workspace.layout.set_maximized(None);
                }
            }
        } else {
            {
                let Some(managed) = self.managed_window_state_mut(window) else {
                    return false;
                };
                if !managed.fullscreen {
                    return false;
                }
                managed.fullscreen = false;
                if managed.mode == ManagedWindowMode::Floating {
                    restore_state = managed.remembered_floating_state;
                    let restore = restore_state.is_some();
                    managed.restore_floating_state_on_next_configure = restore;
                    managed.hold_floating_layout = restore;
                } else {
                    managed.restore_floating_state_on_next_configure = false;
                    managed.hold_floating_layout = false;
                }
            }
            self.sync_root_surface_requested_fullscreen(root, false);
        }
        tiling::mark_workspace_dirty(self, workspace_id);
        self.relayout_dirty_workspaces();
        if let Some(remembered_state) = restore_state {
            self.restore_root_surface_floating_state(root, remembered_state);
        }
        true
    }

    pub fn set_root_surface_fullscreen(
        &mut self,
        surface: Resolved<WlSurfaceId>,
        fullscreen: bool,
    ) -> bool {
        self.window_for_root(surface)
            .is_some_and(|window| self.set_window_fullscreen(window, fullscreen))
    }

    pub fn set_window_maximized(&mut self, window: WindowId, maximized: bool) -> bool {
        let Some(root) = self.window_root_surface(window) else {
            return false;
        };
        let Some(workspace_id) = self
            .managed_window_state(window)
            .map(|managed| managed.workspace_id)
            .or_else(|| self.root_surface_workspace(root))
        else {
            return false;
        };
        let current_state = self.current_root_surface_remembered_floating_state(root);
        let mut restore_state = None;
        let mut displaced_restores: Vec<(Resolved<WlSurfaceId>, RememberedFloatingState)> =
            Vec::new();
        if maximized {
            let managed_ids = self
                .managed_window_states()
                .filter_map(|(candidate, managed)| {
                    (managed.workspace_id == workspace_id && managed.maximized).then_some(candidate)
                })
                .collect::<Vec<_>>();
            for candidate in managed_ids {
                if candidate == window {
                    continue;
                }
                let mut displaced_floating = None;
                if let Some(managed) = self.managed_window_state_mut(candidate) {
                    if managed.mode == ManagedWindowMode::Floating {
                        let restore = managed.remembered_floating_state.is_some();
                        managed.restore_floating_state_on_next_configure = restore;
                        managed.hold_floating_layout = restore;
                        displaced_floating = managed.remembered_floating_state;
                    }
                    managed.maximized = false;
                }
                if let (Some(candidate_root), Some(remembered)) =
                    (self.window_root_surface(candidate), displaced_floating)
                {
                    displaced_restores.push((candidate_root, remembered));
                }
            }
            let was_fullscreen = self
                .managed_window_state(window)
                .is_some_and(|managed| managed.fullscreen);
            if was_fullscreen {
                if let Some(managed) = self.managed_window_state_mut(window) {
                    managed.fullscreen = false;
                }
                if let Some(workspace) = self.workspaces.try_get_mut(workspace_id) {
                    if workspace
                        .layout
                        .fullscreen
                        .as_ref()
                        .is_some_and(|fullscreen| fullscreen.window == window)
                    {
                        workspace.layout.set_fullscreen(None);
                    }
                }
                self.sync_root_surface_requested_fullscreen(root, false);
            }
            let Some(managed) = self.managed_window_state_mut(window) else {
                return false;
            };
            if !managed.maximized && !was_fullscreen && managed.mode == ManagedWindowMode::Floating
            {
                if let Some(remembered_state) = current_state {
                    managed.remembered_floating_state = Some(remembered_state);
                }
            }
            if matches!(managed.mode, ManagedWindowMode::TiledDragPreview { .. }) {
                managed.mode = ManagedWindowMode::Tiled;
            }
            managed.restore_floating_state_on_next_configure = false;
            managed.hold_floating_layout = false;
            managed.maximized = true;
            managed.resize_anchor = None;
            managed.floating_frame_origin = None;
            managed.tiled_content_basis = None;
        } else {
            let Some(managed) = self.managed_window_state_mut(window) else {
                return false;
            };
            if !managed.maximized {
                return false;
            }
            managed.maximized = false;
            if managed.mode == ManagedWindowMode::Floating {
                restore_state = managed.remembered_floating_state;
                let restore = restore_state.is_some();
                managed.restore_floating_state_on_next_configure = restore;
                managed.hold_floating_layout = restore;
            } else {
                managed.restore_floating_state_on_next_configure = false;
                managed.hold_floating_layout = false;
            }
        }
        tiling::mark_workspace_dirty(self, workspace_id);
        self.relayout_dirty_workspaces();
        for (candidate_root, remembered) in displaced_restores {
            self.restore_root_surface_floating_state(candidate_root, remembered);
        }
        if let Some(remembered_state) = restore_state {
            self.restore_root_surface_floating_state(root, remembered_state);
        }
        true
    }

    pub fn set_root_surface_maximized(
        &mut self,
        surface: Resolved<WlSurfaceId>,
        maximized: bool,
    ) -> bool {
        self.window_for_root(surface)
            .is_some_and(|window| self.set_window_maximized(window, maximized))
    }

    pub fn resize_tiled_window(&mut self, window: WindowId, edges: u32, dx: i32, dy: i32) -> bool {
        let changed = tiling::resize_tiled_window(self, window, edges, dx, dy);
        if changed {
            self.relayout_dirty_workspaces();
        }
        changed
    }

    pub fn begin_split_drags(
        &mut self,
        workspace_id: WorkspaceId,
        splits: SplitPair,
    ) -> Option<SplitDragPair> {
        self.relayout_dirty_workspaces();
        let drags = self
            .workspaces
            .try_get(workspace_id)?
            .layout
            .begin_split_drags(splits);
        (!drags.is_empty()).then_some(drags)
    }

    /// Ancestor walk for a window's edges. Relayouts first so split spans exist.
    pub fn begin_window_edge_drags(
        &mut self,
        window: WindowId,
        edges: u32,
    ) -> Option<(WorkspaceId, SplitDragPair)> {
        let root = self.window_root_surface(window)?;
        let workspace_id = self.root_surface_workspace(root)?;
        let splits = self
            .workspaces
            .try_get(workspace_id)?
            .layout
            .splits_for_window_edges(window, edges);
        let drags = self.begin_split_drags(workspace_id, splits)?;
        Some((workspace_id, drags))
    }

    /// Apply one pointer step of a tiled split resize.
    ///
    /// When [`tiling::SNAP_TILED_RESIZE`] is set, the tiles that change jump
    /// to the new rectangle. Relayout keeps that snap while the grab is active,
    /// because the configure pass relayouts again and would otherwise start the
    /// `windows` animation. Hyprland's `warpPositionSize()` does the same
    /// during a mouse resize. Keyboard resizes stay on [`Self::resize_tiled_window`]
    /// and keep the `windows` animation. The unanswered buffer is stretched
    /// into the jumped tile until the client commits, so the snap does not
    /// leave the old size sitting inside the new frame.
    pub fn apply_split_drags(
        &mut self,
        workspace_id: WorkspaceId,
        drags: &SplitDragPair,
        dx: i32,
        dy: i32,
    ) -> bool {
        let Some(workspace) = self.workspaces.try_get_mut(workspace_id) else {
            return false;
        };
        let changed = workspace.layout.apply_split_drags(drags, dx, dy);
        if changed {
            self.relayout_dirty_workspaces();
            let affected = self
                .workspaces
                .try_get(workspace_id)
                .map(|workspace| workspace.layout.split_drags_affected_windows(drags))
                .unwrap_or_default();
            for window in affected {
                self.sync_window_geometry_goal(window, WindowGeometryMotion::Warp);
            }
        }
        changed
    }

    pub fn move_workspace_to_group_output(
        &mut self,
        workspace_id: WorkspaceId,
        new_group_id: WorkspaceGroupId,
    ) {
        let old_output = self.workspace_output_id(workspace_id);
        if !self.assign_workspace_to_group(workspace_id, Some(new_group_id)) {
            return;
        }
        let Some(new_output) = self.workspace_output_id(workspace_id) else {
            return;
        };
        let Some(old_output) = old_output else {
            return;
        };
        if old_output == new_output {
            return;
        }
        let Some(old_bounds) = self.output_bounds(old_output) else {
            return;
        };
        let Some(new_bounds) = self.output_bounds(new_output) else {
            return;
        };
        let dx = new_bounds.x - old_bounds.x;
        let dy = new_bounds.y - old_bounds.y;
        if dx == 0 && dy == 0 {
            return;
        }
        self.translate_workspace_floating_windows(workspace_id, dx, dy);
        tiling::mark_workspace_dirty(self, workspace_id);
        tiling::relayout_dirty_workspaces_with_motion(self, WindowGeometryMotion::Relocation);
    }

    /// Move the floating roots of `workspace_id` (and their remembered floating
    /// frames) by `(dx, dy)`. Tiled roots are placed by the next relayout.
    pub(crate) fn translate_workspace_floating_windows(
        &mut self,
        workspace_id: WorkspaceId,
        dx: i32,
        dy: i32,
    ) {
        for managed in self.managed_windows.values_mut() {
            if managed.workspace_id != workspace_id {
                continue;
            }
            managed.remembered_floating_state =
                managed
                    .remembered_floating_state
                    .map(|remembered_state| RememberedFloatingState {
                        root_pos: (
                            remembered_state.root_pos.0 + dx,
                            remembered_state.root_pos.1 + dy,
                        ),
                        layout_rect: RectI {
                            x: remembered_state.layout_rect.x + dx,
                            y: remembered_state.layout_rect.y + dy,
                            ..remembered_state.layout_rect
                        },
                        ..remembered_state
                    });
        }
        let Some(surface_ids) = self.workspaces.try_get(workspace_id).map(|workspace| {
            workspace
                .root_surfaces
                .iter()
                .map(|surface| surface.object_id())
                .collect::<Vec<_>>()
        }) else {
            return;
        };
        for surface_object_id in surface_ids {
            let Some(surface) = self
                .root_surfaces
                .iter()
                .copied()
                .find(|surface| surface.object_id() == surface_object_id)
            else {
                continue;
            };
            if self.is_tiled_root_surface(surface) {
                continue;
            }
            self.translate_root_surface(surface, dx, dy);
        }
    }

    fn restore_root_surface_floating_state(
        &mut self,
        surface: Resolved<WlSurfaceId>,
        remembered_state: RememberedFloatingState,
    ) -> bool {
        if !self.set_root_surface_position(surface, remembered_state.root_pos) {
            return false;
        }
        if self.is_frame_positioned_root(surface) {
            let frame = remembered_state.layout_rect;
            self.apply_floating_frame_origin(surface, (frame.x, frame.y));
        }
        // The attached buffer is still the fullscreen frame. Sampling it would aim the
        // animation at that size, parked on the restored floating origin.
        let Some(window) = self.window_for_root(surface) else {
            return false;
        };
        let Some(managed) = self.managed_window_state_mut(window) else {
            return false;
        };
        managed
            .geometry_animation
            .set_goal(remembered_state.layout_rect, WindowGeometryMotion::Layout);
        true
    }

    fn sync_root_surface_requested_fullscreen(
        &mut self,
        surface: Resolved<WlSurfaceId>,
        fullscreen: bool,
    ) {
        let Some(window) = self.window_for_root(surface) else {
            return;
        };
        let Some(toplevel) = self.toplevel_mut(window) else {
            return;
        };
        toplevel.set_requested_fullscreen(fullscreen);
    }

    pub fn can_remove_workspace(&self, workspace_id: WorkspaceId) -> bool {
        let Some(workspace) = self.workspaces.try_get(workspace_id) else {
            return false;
        };
        if !workspace.root_surfaces.is_empty() {
            return false;
        }
        let Some(group_id) = workspace.group else {
            return true;
        };
        let Some(group) = self.workspace_groups.try_get(group_id) else {
            return true;
        };
        group.workspaces.len() > 1 && group.active_workspace != Some(workspace_id)
    }

    pub fn remove_workspace(&mut self, workspace_id: WorkspaceId) -> bool {
        if !self.can_remove_workspace(workspace_id) {
            return false;
        }
        let old_group_id = self
            .workspaces
            .try_get(workspace_id)
            .and_then(|workspace| workspace.group);
        if let Some(group_id) = old_group_id {
            if let Some(group) = self.workspace_groups.try_get_mut(group_id) {
                group
                    .workspaces
                    .retain(|candidate| *candidate != workspace_id);
                if group.active_workspace == Some(workspace_id) {
                    group.active_workspace = group.workspaces.first().copied();
                }
            }
            self.refresh_workspace_coordinates_for_group(group_id);
            self.ensure_group_has_active_workspace(group_id);
            self.clear_invalid_workspace_transition(group_id);
        }
        self.workspaces.remove(workspace_id).is_some()
    }

    /// Reconcile every output's workspace group count with `self.config.output_workspaces`:
    /// adds missing workspaces when the configured count increased, and prunes empty trailing
    /// workspaces when it decreased (never dropping a workspace that still has windows).
    /// Returns the IDs of workspace groups whose workspace list changed.
    pub fn sync_output_workspaces_with_config(&mut self) -> Vec<WorkspaceGroupId> {
        let targets: Vec<(WorkspaceGroupId, usize)> = self
            .output_workspace_groups
            .iter()
            .filter_map(|(&output_id, &group_id)| {
                let output = self.outputs.try_get(output_id)?;
                let target = self.config.output_workspaces(&output.name).clamp(
                    crate::config::MIN_WORKSPACES_PER_OUTPUT,
                    crate::config::MAX_WORKSPACES_PER_OUTPUT,
                );
                Some((group_id, target))
            })
            .collect();

        let mut seen = BTreeSet::new();
        let mut changed_groups = Vec::new();
        for (group_id, target) in targets {
            if !seen.insert(group_id) {
                continue;
            }
            let mut changed = false;

            loop {
                let len = self
                    .workspace_groups
                    .try_get(group_id)
                    .map(|g| g.workspaces.len())
                    .unwrap_or(0);
                if len >= target {
                    break;
                }
                self.create_workspace(Some(group_id), None);
                changed = true;
            }

            loop {
                let Some((len, last, fallback, is_active)) =
                    self.workspace_groups.try_get(group_id).and_then(|g| {
                        let len = g.workspaces.len();
                        if len <= target || len <= 1 {
                            return None;
                        }
                        let last = *g.workspaces.last()?;
                        let fallback = g.workspaces[len - 2];
                        let is_active = g.active_workspace == Some(last);
                        Some((len, last, fallback, is_active))
                    })
                else {
                    break;
                };
                let _ = len;
                let has_windows = self
                    .workspaces
                    .try_get(last)
                    .is_some_and(|ws| !ws.root_surfaces.is_empty());
                if has_windows {
                    break;
                }
                if is_active {
                    self.activate_workspace(fallback);
                }
                if !self.remove_workspace(last) {
                    break;
                }
                changed = true;
            }

            if changed {
                changed_groups.push(group_id);
            }
        }
        changed_groups
    }

    pub fn insert_object<O: Object>(&mut self, object: O) -> ObjectId {
        self.objects.insert(Box::new(object))
    }
    /// Removes the object if present, returning `None` if the slot was already empty.
    pub fn remove_object(&mut self, object_id: ObjectId) -> Option<Box<dyn Object>> {
        if let Some(surface) = self
            .root_surfaces
            .iter()
            .copied()
            .find(|surface| surface.object_id() == object_id)
        {
            self.unregister_root_surface(surface);
        }
        self.objects.remove(object_id)
    }

    pub fn register_root_surface(&mut self, surface: Resolved<WlSurfaceId>) {
        if !surface.exists(self) {
            return;
        }
        if surface
            .try_ref(self)
            .is_some_and(|wl_surface| wl_surface.has_lock_surface_role())
        {
            return;
        }
        self.forget_registered_root(surface);
        self.root_surfaces.push(surface);
        self.root_surface_process_info.insert(
            surface,
            self.client_process_info
                .get(&surface.client_id())
                .cloned()
                .flatten(),
        );
        self.root_geometry_cache
            .entry(surface)
            .or_insert_with(|| Cell::new(RootGeometryCacheEntry::default()));
        if let Some(workspace_id) = self.ensure_root_surface_workspace(surface) {
            tiling::mark_workspace_dirty(self, workspace_id);
        }
        self.mark_root_geometry_dirty(surface);
    }

    pub fn sanitize_ctm_control_owner(&mut self) {
        if let Some(owner) = self.ctm_control_owner {
            if !owner.exists(self) {
                self.ctm_control_owner = None;
            }
        }
    }

    pub fn clear_ctm_control_owner_if_matches(
        &mut self,
        candidate: Resolved<HyprlandCtmControlManagerV1Id>,
    ) {
        if self.ctm_control_owner == Some(candidate) {
            self.ctm_control_owner = None;
        }
    }

    /// Drop `output_id` from the CTM owner's state. Only the owner holds any:
    /// blocked managers ignore `set_ctm_for_output`.
    pub fn forget_ctm_output(&mut self, output_id: OutputId) {
        let Some(owner) = self.ctm_control_owner else {
            return;
        };
        if let Some(manager) = owner.try_ref_mut(self) {
            manager.forget_output(output_id);
        }
    }

    pub fn register_data_offer_for_source(
        &mut self,
        source: ObjectId,
        offer: Resolved<WlDataOfferId>,
    ) {
        self.data_offers_by_source
            .entry(source)
            .or_default()
            .insert(offer);
    }

    pub fn unregister_data_offer_for_source(
        &mut self,
        source: ObjectId,
        offer: Resolved<WlDataOfferId>,
    ) {
        if let Some(set) = self.data_offers_by_source.get_mut(&source) {
            set.remove(&offer);
            if set.is_empty() {
                self.data_offers_by_source.remove(&source);
            }
        }
    }

    pub fn take_data_offers_for_source(
        &mut self,
        source: ObjectId,
    ) -> Vec<Resolved<WlDataOfferId>> {
        self.data_offers_by_source
            .remove(&source)
            .map(|offers| offers.into_iter().collect())
            .unwrap_or_default()
    }

    pub fn register_layer_surface_object(&mut self, layer_surface: Resolved<ZwlrLayerSurfaceV1Id>) {
        self.layer_surface_objects.insert(layer_surface);
    }

    pub fn unregister_layer_surface_object(
        &mut self,
        layer_surface: Resolved<ZwlrLayerSurfaceV1Id>,
    ) {
        self.layer_surface_objects.remove(&layer_surface);
    }

    pub fn layer_surface(
        &self,
        layer_surface_id: Resolved<ZwlrLayerSurfaceV1Id>,
    ) -> Option<Resolved<ZwlrLayerSurfaceV1Id>> {
        self.layer_surface_objects
            .get(&layer_surface_id)
            .copied()
            .filter(|layer_surface| layer_surface.exists(self))
    }

    /// Returns `true` if `output_id` currently has at least one mapped `LAYER_BACKGROUND`
    /// layer surface (i.e. a client has committed a buffer after configure ack).
    pub fn output_has_mapped_background_layer(&self, output_id: OutputId) -> bool {
        self.layer_surface_objects.iter().any(|id| {
            id.try_ref(self).is_some_and(|layer| {
                layer.is_mapped()
                    && layer.layer()
                        == crate::wayland_objects::zwlr_layer_surface_v1::LayerShellLayer::Background
                    && layer.resolved_output_id(self) == Some(output_id)
            })
        })
    }

    pub fn unregister_root_surface(&mut self, surface: Resolved<WlSurfaceId>) {
        let Some(found) = self
            .root_surfaces
            .iter()
            .copied()
            .find(|candidate| *candidate == surface)
        else {
            return;
        };
        if let Some(window) = self.window_for_root(found) {
            self.destroy_window(window);
        }
        self.forget_registered_root(found);
    }

    /// Drop a root from the root list without releasing its window.
    ///
    /// `register_root_surface` refreshes an existing root this way. Raising a window does that,
    /// and the window has to stay.
    fn forget_registered_root(&mut self, surface: Resolved<WlSurfaceId>) {
        let Some(found) = self
            .root_surfaces
            .iter()
            .copied()
            .find(|candidate| *candidate == surface)
        else {
            return;
        };
        self.root_surfaces.retain(|candidate| *candidate != found);
        self.root_surface_process_info.remove(&found);
        if let Some(workspace_id) = self.detach_root_surface_from_workspace(found) {
            tiling::mark_workspace_dirty(self, workspace_id);
        }
        self.root_geometry_cache.remove(&found);
    }

    pub(crate) fn set_client_process_info(
        &mut self,
        client_id: ClientId,
        info: Option<Rc<ProcessInfo>>,
    ) {
        self.client_process_info.insert(client_id, info.clone());
        for surface in self
            .root_surfaces
            .iter()
            .copied()
            .filter(|surface| surface.client_id() == client_id)
        {
            self.root_surface_process_info.insert(surface, info.clone());
        }
    }

    pub(crate) fn set_client_security_context(
        &mut self,
        client_id: ClientId,
        metadata: Option<Rc<crate::security_context::SecurityContextMetadata>>,
    ) {
        match metadata {
            Some(metadata) => {
                self.client_security_contexts.insert(client_id, metadata);
            }
            None => {
                self.client_security_contexts.remove(&client_id);
            }
        }
    }

    pub(crate) fn client_security_context(
        &self,
        client_id: ClientId,
    ) -> Option<&Rc<crate::security_context::SecurityContextMetadata>> {
        self.client_security_contexts.get(&client_id)
    }

    pub fn clear_client_process_info(&mut self, client_id: ClientId) {
        self.client_process_info.remove(&client_id);
        for info in self
            .root_surface_process_info
            .iter_mut()
            .filter(|(surface, _)| surface.client_id() == client_id)
            .map(|(_, info)| info)
        {
            *info = None;
        }
    }

    pub fn root_surface_command(&self, surface: Resolved<WlSurfaceId>) -> Option<&str> {
        self.root_surface_process_info
            .get(&surface)
            .and_then(|info| info.as_ref())
            .map(|info| info.command())
    }

    pub fn raise_window(&mut self, window: WindowId) -> bool {
        let Some(root) = self.window_root_surface(window) else {
            return false;
        };
        if !root.exists(self) {
            return false;
        }
        tiling::raise_window(self, window)
    }

    pub fn raise_root_surface(&mut self, surface: Resolved<WlSurfaceId>) -> bool {
        if !surface.exists(self) {
            return false;
        }
        if let Some(window) = self.window_for_root(surface) {
            if self.raise_window(window) {
                return true;
            }
        }
        self.register_root_surface(surface);
        true
    }

    pub fn root_surfaces(&self) -> Vec<Resolved<WlSurfaceId>> {
        self.root_surfaces
            .iter()
            .filter(|surface| surface.exists(self))
            .copied()
            .collect()
    }

    pub fn insert_global(&mut self, global: Box<dyn Global>) -> GlobalName {
        self.globals.insert(global)
    }

    pub fn remove_global(&mut self, name: GlobalName) -> Option<Rc<dyn Global>> {
        self.globals.withdraw(name)
    }

    pub fn insert_output(&mut self, output: Output) -> OutputId {
        let mut output = output;
        output.scale = output.effective_scale(&self.config);
        if output.mirror_of.is_none() {
            output.mirror_of = self.config.output_mirror(&output.name).map(str::to_string);
        }
        let is_mirror = output.mirror_of.is_some();
        let apply_night_light = output.enabled && output.ctm_supported;
        let output_id = self.outputs.insert(output);
        if !is_mirror {
            self.active_output.get_or_insert(output_id);
            self.create_workspace_group_for_output(output_id);
        }
        if apply_night_light && self.effective_night_light_ctm().is_some() {
            let _ = self.apply_effective_output_ctm(output_id);
        }
        output_id
    }

    /// What an output leaving the layout takes with it: capture sessions, its lock
    /// surface, its workspace group (workspaces move to another output's group) and the
    /// active-output slot. A client disable calls it while the output is still enabled,
    /// so floating windows are translated to their new output.
    pub(crate) fn detach_output_from_layout(
        &mut self,
        output_id: OutputId,
        dispatcher: &mut crate::runner::Dispatcher,
    ) {
        let home = self
            .outputs
            .try_get(output_id)
            .map(|output| output.name.clone());
        let origin = self
            .output_bounds(output_id)
            .map(|bounds| (bounds.x, bounds.y));
        self.detach_output(output_id, home, origin, dispatcher);
    }

    /// `home` and `origin` are the leaving output's name and layout origin. Each
    /// evacuated workspace remembers the name, so it returns when the output does.
    fn detach_output(
        &mut self,
        output_id: OutputId,
        home: Option<String>,
        origin: Option<(i32, i32)>,
        dispatcher: &mut crate::runner::Dispatcher,
    ) {
        crate::capture::output_removed(self, dispatcher, output_id);
        if let Some(lock_surface) = self.session_lock.detach_output(output_id) {
            if let Some(lock_surface) = lock_surface.try_ref_mut(self) {
                lock_surface.make_inert();
            }
        }
        if let Some(group_id) = self.output_workspace_groups.remove(&output_id) {
            let fallback_group_id = self
                .output_workspace_groups
                .values()
                .copied()
                .find(|candidate| *candidate != group_id);
            let workspace_ids = self
                .workspace_groups
                .try_get(group_id)
                .map(|group| group.workspaces.clone())
                .unwrap_or_default();
            for workspace_id in workspace_ids {
                // A workspace already away from its own output keeps that home.
                let home = self
                    .workspaces
                    .try_get(workspace_id)
                    .and_then(|workspace| workspace.home_output.clone())
                    .or_else(|| home.clone());
                match fallback_group_id {
                    Some(fallback_group_id) => {
                        self.move_workspace_to_group_output(workspace_id, fallback_group_id)
                    }
                    None => {
                        let _ = self.assign_workspace_to_group(workspace_id, None);
                    }
                }
                if let Some(workspace) = self.workspaces.try_get_mut(workspace_id) {
                    workspace.home_output = home;
                    if fallback_group_id.is_none() {
                        workspace.orphan_origin = origin;
                    }
                }
            }
            // Emptying a group that still has its output makes it create a workspace.
            // That one goes away with the group.
            let fillers = self
                .workspace_groups
                .try_get(group_id)
                .map(|group| group.workspaces.clone())
                .unwrap_or_default();
            for workspace_id in fillers {
                let _ = self.workspaces.remove(workspace_id);
            }
            let _ = self.workspace_groups.remove(group_id);
        }
        if self.active_output == Some(output_id) {
            self.active_output = self
                .outputs
                .iter()
                .find(|(other_id, other)| {
                    *other_id != output_id && other.enabled && other.mirror_of.is_none()
                })
                .map(|(other_id, _)| other_id);
        }
        self.prune_off_output_closing_snapshots(Some(output_id));
    }

    pub fn remove_output(
        &mut self,
        output_id: OutputId,
        dispatcher: &mut crate::runner::Dispatcher,
    ) -> Option<Output> {
        let origin = self
            .output_bounds(output_id)
            .map(|bounds| (bounds.x, bounds.y));
        let removed = self.outputs.remove(output_id)?;
        let mirrors: Vec<OutputId> = self
            .outputs
            .iter()
            .filter_map(|(mirror_id, output)| {
                (output.mirror_of.as_deref() == Some(removed.name.as_str())).then_some(mirror_id)
            })
            .collect();
        self.detach_output(output_id, Some(removed.name.clone()), origin, dispatcher);
        for mirror_id in mirrors {
            crate::drm::request_output(self, mirror_id, dispatcher);
        }
        crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_dmabuf_feedback(
            self, dispatcher,
        );
        crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::reorder_surface_feedback(
            self, dispatcher,
        );
        Some(removed)
    }

    /// Resolves `mirror_id`'s `mirror_of` name to an active, non-mirror source output.
    pub fn output_mirror_source(&self, mirror_id: OutputId) -> Option<OutputId> {
        let source_name = self.outputs.try_get(mirror_id)?.mirror_of.as_deref()?;
        self.outputs.iter().find_map(|(id, output)| {
            (id != mirror_id
                && output.name == source_name
                && output.enabled
                && output.powered
                && output.mirror_of.is_none())
            .then_some(id)
        })
    }

    /// Returns all active (enabled and powered) outputs currently mirroring `source_id`.
    pub fn output_mirrors_of(&self, source_id: OutputId) -> Vec<OutputId> {
        let Some(source) = self.outputs.try_get(source_id) else {
            return Vec::new();
        };
        if source.mirror_of.is_some() {
            return Vec::new();
        }
        self.outputs
            .iter()
            .filter_map(|(id, output)| {
                (id != source_id
                    && output.enabled
                    && output.powered
                    && output.mirror_of.as_deref() == Some(source.name.as_str()))
                .then_some(id)
            })
            .collect()
    }

    /// Whether `source_id` currently has any enabled, powered mirror outputs.
    pub fn output_has_active_mirrors(&self, source_id: OutputId) -> bool {
        let Some(source) = self.outputs.try_get(source_id) else {
            return false;
        };
        if source.mirror_of.is_some() {
            return false;
        }
        self.outputs.iter().any(|(id, output)| {
            id != source_id
                && output.enabled
                && output.powered
                && output.mirror_of.as_deref() == Some(source.name.as_str())
        })
    }

    /// Configures or clears logical mirroring on `output_name` at runtime.
    pub fn set_output_mirror(
        &mut self,
        output_name: &str,
        source_name: Option<&str>,
        dispatcher: &mut crate::runner::Dispatcher,
    ) -> Result<(), String> {
        let output_id = self
            .outputs
            .iter()
            .find_map(|(id, output)| (output.name == output_name).then_some(id))
            .ok_or_else(|| format!("output '{output_name}' not found"))?;

        match source_name {
            Some(src) => {
                if src.trim().is_empty() {
                    return Err(format!(
                        "mirror source for output `{output_name}` must not be empty"
                    ));
                }
                if src == output_name {
                    return Err(format!("output `{output_name}` cannot mirror itself"));
                }
                if self.outputs.iter().any(|(id, output)| {
                    id != output_id && output.mirror_of.as_deref() == Some(output_name)
                }) {
                    return Err(format!(
                        "output `{output_name}` is already mirrored by another output"
                    ));
                }
                if self
                    .outputs
                    .iter()
                    .any(|(_, output)| output.name == src && output.mirror_of.is_some())
                {
                    return Err(format!(
                        "cannot mirror `{src}` because it is already a mirror output"
                    ));
                }

                let was_mirror = self.outputs[output_id].mirror_of.is_some();
                if !was_mirror {
                    self.detach_output_from_layout(output_id, dispatcher);
                }
                self.outputs[output_id].mirror_of = Some(src.to_string());
                if !was_mirror {
                    crate::output_management::publish_layout_after_disable(self, dispatcher);
                }
                if let Some(source_id) = self.output_mirror_source(output_id) {
                    self.force_output_redraw(source_id);
                    crate::drm::request_output(self, source_id, dispatcher);
                }
                crate::drm::request_output(self, output_id, dispatcher);
                Ok(())
            }
            None => {
                let Some(old_src) = self.outputs[output_id].mirror_of.take() else {
                    return Ok(());
                };
                if self.outputs[output_id].enabled {
                    self.create_workspace_group_for_output(output_id);
                    self.active_output.get_or_insert(output_id);
                    self.mark_all_workspaces_dirty();
                    let all: Vec<OutputId> = self.outputs.iter().map(|(id, _)| id).collect();
                    self.schedule_workspace_publish(dispatcher, all);
                    self.force_output_redraw(output_id);
                    crate::drm::request_output(self, output_id, dispatcher);
                }
                if let Some(old_src_id) = self
                    .outputs
                    .iter()
                    .find_map(|(id, output)| (output.name == old_src).then_some(id))
                {
                    crate::drm::request_output(self, old_src_id, dispatcher);
                }
                Ok(())
            }
        }
    }

    /// The output under `seat`'s pointer, else under its keyboard focus, else the stored fallback.
    pub fn active_output_id_for_seat(&self, seat: SeatId) -> Option<OutputId> {
        let seat_state = &self.seats[seat];
        let from_focus = || {
            seat_state.keyboard_focus().and_then(|focus| {
                focus
                    .try_ref(self)
                    .and_then(|surface| self.layout_output_id_for_surface(focus.surface, surface))
            })
        };
        let (pointer_x, pointer_y) = seat_state.pointer_position();
        let from_pointer = || {
            self.output_at_point(pointer_x.round() as i32, pointer_y.round() as i32)
                .or_else(|| {
                    self.clamp_point_to_outputs(pointer_x.round() as i32, pointer_y.round() as i32)
                        .and_then(|(x, y)| self.output_at_point(x, y))
                })
        };
        if seat != SeatId::SEAT0 && !seat_state.has_pointer() {
            from_focus()
                .or_else(from_pointer)
                .or_else(|| self.fallback_output_id())
        } else {
            from_pointer()
                .or_else(from_focus)
                .or_else(|| self.fallback_output_id())
        }
    }

    pub fn active_output_id(&self) -> Option<OutputId> {
        self.active_output_id_for_seat(SeatId::SEAT0)
    }

    pub fn output_layout(&self) -> OutputLayout {
        OutputLayout::from_outputs(&self.outputs)
    }

    pub fn output_layout_bounds(&self) -> Option<RectI> {
        self.output_layout().extents()
    }

    /// Global logical layout rect. The physical framebuffer is `DrmOutput::output_bounds`.
    pub fn output_bounds(&self, output_id: OutputId) -> Option<RectI> {
        self.output_layout().bounds(output_id)
    }

    pub fn output_at_point(&self, x: i32, y: i32) -> Option<OutputId> {
        self.output_layout().output_at(x, y)
    }

    pub fn clamp_point_to_outputs(&self, x: i32, y: i32) -> Option<(i32, i32)> {
        self.output_layout()
            .nearest_point(x, y)
            .map(|(_, point)| point)
    }

    pub fn outputs_intersecting_rect(&self, rect: RectI) -> Vec<OutputId> {
        self.output_layout().intersecting(rect)
    }

    pub fn primary_output_for_rect(
        &self,
        rect: RectI,
        preferred_output_id: Option<OutputId>,
    ) -> Option<OutputId> {
        let preferred_output_id = preferred_output_id.or(self.active_output_id());
        self.output_layout()
            .primary_output_for_rect(rect, preferred_output_id)
    }

    pub fn output_id_for_surface_object(
        &self,
        surface_id: Resolved<WlSurfaceId>,
        surface: &WlSurface,
    ) -> Option<OutputId> {
        self.layout_output_id_for_surface(surface_id, surface)
            .or_else(|| {
                let root_surface = if self.root_surfaces.contains(&surface_id) {
                    Some(surface_id)
                } else if let Some(parent_surface) = surface.parent_surface() {
                    self.root_surface_for_surface(*parent_surface)
                } else {
                    None
                };
                root_surface
                    .and_then(|surface| self.root_surface_workspace(surface))
                    .and_then(|workspace_id| self.workspace_output_id(workspace_id))
            })
            .or_else(|| self.active_output_id())
    }

    pub fn backend_for_output(&self, output_id: OutputId) -> Option<BackendOutputRef> {
        self.outputs
            .try_get(output_id)
            .and_then(Output::backend_ref)
    }

    pub fn output_crtc_id(&self, output_id: OutputId) -> Option<u32> {
        self.outputs
            .try_get(output_id)
            .and_then(Output::drm_crtc_id)
    }

    pub fn output_drm_ref(&self, output_id: OutputId) -> Option<(DrmId, u32)> {
        self.outputs.try_get(output_id).and_then(Output::drm_ref)
    }

    pub fn output_is_waiting_for_flip(&self, output_id: OutputId) -> bool {
        self.output_drm_ref(output_id)
            .is_some_and(|(drm_id, crtc_id)| {
                self.drm
                    .try_get(drm_id)
                    .is_some_and(|drm| drm.output_is_waiting_for_flip(crtc_id))
            })
    }

    pub fn output_gamma_lut_size(&self, output_id: OutputId) -> Option<u32> {
        self.outputs
            .try_get(output_id)
            .map(|output| output.gamma_lut_size)
    }

    pub fn output_supports_gamma_control(&self, output_id: OutputId) -> bool {
        self.output_gamma_lut_size(output_id)
            .is_some_and(|size| size > 0)
    }

    /// `false` for an unknown output and after a DPMS-style power off.
    pub fn output_powered(&self, output_id: OutputId) -> bool {
        self.outputs
            .try_get(output_id)
            .is_some_and(|output| output.powered)
    }

    pub fn output_is_active(&self, output_id: OutputId) -> bool {
        self.outputs
            .try_get(output_id)
            .is_some_and(|output| output.enabled && output.powered)
    }

    /// The CRTC should be lit: the output is in the layout and powered.
    /// A client-disabled output is never relit by the power path.
    pub fn output_wants_crtc(&self, output_id: OutputId) -> bool {
        self.output_is_active(output_id)
    }

    pub fn output_supports_ctm_control(&self, output_id: OutputId) -> bool {
        self.outputs
            .try_get(output_id)
            .is_some_and(|output| output.ctm_supported)
    }

    pub fn any_output_supports_gamma_control(&self) -> bool {
        self.outputs
            .iter()
            .any(|(_, output)| output.enabled && output.gamma_lut_size > 0)
    }

    pub fn any_output_supports_ctm_control(&self) -> bool {
        self.outputs
            .iter()
            .any(|(_, output)| output.enabled && output.ctm_supported)
    }

    pub fn client_allows_ctm_control(&self, _client: &crate::clients::Client) -> bool {
        true
    }

    /// `zwp_input_method_manager_v2` is advertised to every client. The check
    /// stays in one place so a later privilege model can refuse the bind.
    pub fn client_allows_input_method(&self, _client: &crate::clients::Client) -> bool {
        true
    }

    /// `zwp_virtual_keyboard_manager_v1` is advertised to every client. The
    /// check stays in one place so a later privilege model can refuse the bind.
    pub fn client_allows_virtual_keyboard(&self, _client: &crate::clients::Client) -> bool {
        true
    }

    /// `zwlr_virtual_pointer_manager_v1` is advertised to every client that is
    /// not sandboxed. The check stays in one place so a later privilege model
    /// can make a client's virtual pointers inert.
    pub fn client_allows_virtual_pointer(&self, _client: &crate::clients::Client) -> bool {
        true
    }

    /// `ext_transient_seat_manager_v1` is advertised to every client that is
    /// not sandboxed. The check stays in one place so a later privilege model
    /// can answer `create` with `denied`.
    pub fn client_allows_transient_seat(&self, _client: &crate::clients::Client) -> bool {
        true
    }

    pub fn gamma_control_owner(
        &self,
        output_id: OutputId,
    ) -> Option<Resolved<ZwlrGammaControlV1Id>> {
        self.outputs
            .try_get(output_id)
            .and_then(|output| output.gamma_control_object_id)
    }

    pub fn set_gamma_control_owner(
        &mut self,
        output_id: OutputId,
        gamma_object: Resolved<ZwlrGammaControlV1Id>,
    ) -> Result<(), std::io::Error> {
        let Some(output) = self.outputs.try_get_mut(output_id) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "output disappeared"));
        };
        output.gamma_control_object_id = Some(gamma_object);
        Ok(())
    }

    pub fn clear_gamma_control_owner(
        &mut self,
        output_id: OutputId,
        gamma_object: Resolved<ZwlrGammaControlV1Id>,
    ) {
        let Some(output) = self.outputs.try_get_mut(output_id) else {
            return;
        };
        if output.gamma_control_object_id == Some(gamma_object) {
            output.gamma_control_object_id = None;
        }
    }

    pub fn set_output_gamma_lut(
        &mut self,
        output_id: OutputId,
        lut: Option<Vec<u16>>,
    ) -> Result<(), std::io::Error> {
        let Some(output) = self.outputs.try_get(output_id) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "output disappeared"));
        };
        let Some((drm_id, drm_crtc_id)) = output.drm_ref() else {
            return Ok(());
        };
        let Some(drm) = self.drm.try_get_mut(drm_id) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "backend disappeared for output",
            ));
        };
        drm.set_output_gamma_lut(drm_crtc_id, lut)
    }

    pub fn set_output_ctm(
        &mut self,
        output_id: OutputId,
        ctm: Option<ColorTransformMatrix>,
    ) -> Result<(), std::io::Error> {
        let Some(output) = self.outputs.try_get(output_id) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "output disappeared"));
        };
        let Some((drm_id, drm_crtc_id)) = output.drm_ref() else {
            return Ok(());
        };
        let effective = crate::night_light::compose_ctm(ctm, self.effective_night_light_ctm());
        let Some(drm) = self.drm.try_get_mut(drm_id) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "backend disappeared for output",
            ));
        };
        drm.set_output_ctm(drm_crtc_id, effective)?;
        if let Some(output) = self.outputs.try_get_mut(output_id) {
            output.external_ctm = ctm;
        }
        Ok(())
    }

    pub(crate) fn apply_effective_output_ctm(
        &mut self,
        output_id: OutputId,
    ) -> Result<(), std::io::Error> {
        let Some(output) = self.outputs.try_get(output_id) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "output disappeared"));
        };
        let Some((drm_id, drm_crtc_id)) = output.drm_ref() else {
            return Ok(());
        };
        let effective =
            crate::night_light::compose_ctm(output.external_ctm, self.effective_night_light_ctm());
        let Some(drm) = self.drm.try_get_mut(drm_id) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "backend disappeared for output",
            ));
        };
        drm.set_output_ctm(drm_crtc_id, effective)
    }

    pub fn effective_night_light_ctm(&self) -> Option<ColorTransformMatrix> {
        self.night_light.effective_ctm(self.dim_brightness)
    }

    pub fn effective_night_light_linear_matrix(&self) -> Option<[[f64; 3]; 3]> {
        self.night_light
            .effective_linear_matrix(self.dim_brightness)
    }

    pub fn set_dim_brightness(
        &mut self,
        brightness: Option<crate::night_light::NightBrightness>,
        dispatcher: &mut crate::runner::Dispatcher,
    ) {
        let normalized = brightness.filter(|b| b.as_per_mille() < 1000);
        if self.dim_brightness == normalized {
            return;
        }
        self.dim_brightness = normalized;
        self.sync_night_light_outputs(dispatcher);
    }

    pub(crate) fn sync_night_light_outputs(&mut self, dispatcher: &mut crate::runner::Dispatcher) {
        let enabled_outputs = self
            .outputs
            .iter()
            .filter_map(|(output_id, output)| output.enabled.then_some(output_id))
            .collect::<Vec<_>>();
        for &output_id in &enabled_outputs {
            let ctm_supported = self
                .outputs
                .try_get(output_id)
                .is_some_and(|output| output.ctm_supported);
            if ctm_supported {
                let _ = self.apply_effective_output_ctm(output_id);
            } else {
                self.force_output_redraw(output_id);
            }
        }
        crate::drm::request_outputs(self, enabled_outputs, dispatcher);
    }

    pub(crate) fn apply_night_light_config(
        &mut self,
        config: crate::night_light::NightLightConfig,
        dispatcher: &mut crate::runner::Dispatcher,
    ) {
        self.night_light = crate::night_light::NightLightState::from_config(config);
        self.sync_night_light_outputs(dispatcher);
        crate::ipc::mark_dirty_topics(self, dispatcher, crate::ipc::TopicMask::NIGHT_LIGHT);
    }

    pub(crate) fn toggle_night_light(
        &mut self,
        dispatcher: &mut crate::runner::Dispatcher,
    ) -> bool {
        self.night_light.enabled = !self.night_light.enabled;
        self.sync_night_light_outputs(dispatcher);
        crate::ipc::mark_dirty_topics(self, dispatcher, crate::ipc::TopicMask::NIGHT_LIGHT);
        self.night_light.enabled
    }

    pub(crate) fn set_night_light(
        &mut self,
        enabled: Option<bool>,
        temperature: Option<u32>,
        brightness: Option<crate::night_light::NightBrightness>,
        dispatcher: &mut crate::runner::Dispatcher,
    ) {
        if let Some(enabled) = enabled {
            self.night_light.enabled = enabled;
        }
        if let Some(temperature) = temperature {
            self.night_light.temperature = temperature.clamp(
                crate::night_light::MIN_TEMPERATURE_KELVIN,
                crate::night_light::MAX_TEMPERATURE_KELVIN,
            );
        }
        if let Some(brightness) = brightness {
            self.night_light.brightness = brightness;
        }
        self.sync_night_light_outputs(dispatcher);
        crate::ipc::mark_dirty_topics(self, dispatcher, crate::ipc::TopicMask::NIGHT_LIGHT);
    }

    pub fn output_ids_for_drm(&self, drm_id: DrmId) -> Vec<OutputId> {
        self.outputs
            .iter()
            .filter_map(|(output_id, output)| {
                (output.drm_id() == Some(drm_id)).then_some(output_id)
            })
            .collect()
    }

    pub fn output_id_for_drm_crtc(&self, drm_id: DrmId, drm_crtc_id: u32) -> Option<OutputId> {
        self.outputs.iter().find_map(|(output_id, output)| {
            (output.drm_ref() == Some((drm_id, drm_crtc_id))).then_some(output_id)
        })
    }

    pub fn active_output_id_for_drm(&self, drm_id: DrmId) -> Option<OutputId> {
        self.active_output_id()
            .filter(|output_id| {
                self.backend_for_output(*output_id)
                    .is_some_and(|backend| backend.drm_id == drm_id)
            })
            .or_else(|| self.output_ids_for_drm(drm_id).into_iter().next())
    }

    fn fallback_output_id(&self) -> Option<OutputId> {
        self.active_output
            .filter(|output_id| {
                self.outputs
                    .try_get(*output_id)
                    .is_some_and(|output| output.enabled && output.mirror_of.is_none())
            })
            .or_else(|| {
                self.output_layout()
                    .entries()
                    .first()
                    .map(|entry| entry.output_id)
            })
    }

    fn layout_output_id_for_surface(
        &self,
        resolved_surface: Resolved<WlSurfaceId>,
        surface: &WlSurface,
    ) -> Option<OutputId> {
        let preferred_output_id = surface.active_output_id().filter(|output_id| {
            self.outputs
                .try_get(*output_id)
                .is_some_and(|output| output.enabled && output.mirror_of.is_none())
        });
        let root_surface = (self.root_surfaces.contains(&resolved_surface) || surface.is_root())
            .then_some(resolved_surface)
            .or_else(|| {
                surface
                    .parent_surface()
                    .and_then(|parent| self.root_surface_for_surface(*parent))
            });
        let geometry = root_surface.and_then(|root_surface| {
            if root_surface == resolved_surface {
                self.committed_root_geometry_with_surface_ref(root_surface, surface)
            } else {
                self.committed_root_geometry(root_surface)
            }
        });
        geometry
            .and_then(|geometry| {
                let surface_bounds_global = geometry.surface_bounds_global()?;
                self.output_layout()
                    .primary_output_for_rect(surface_bounds_global, preferred_output_id)
            })
            .or(preferred_output_id)
    }

    // TODO: Remove this
    pub(crate) fn surface_object_id_for_client(
        &self,
        client_id: ClientId,
        surface_id: WlSurfaceId,
    ) -> Option<ObjectId> {
        self.objects.iter().find_map(|(object_id, object)| {
            object
                .downcast_ref::<WlSurface>()
                .is_some_and(|surface| {
                    surface.client_id() == client_id && surface.surface_id() == surface_id
                })
                .then_some(object_id)
        })
    }

    pub fn refresh_output_from_backend(&mut self, output_id: OutputId) -> bool {
        let Some(backend) = self.backend_for_output(output_id) else {
            return false;
        };
        let scale_changed = {
            let Some(drm) = self.drm.try_get(backend.drm_id) else {
                return false;
            };
            let Some(output) = self.outputs.try_get_mut(output_id) else {
                return false;
            };
            let previous_scale = output.scale;
            output.refresh_from_backend(drm);
            output.scale = output.effective_scale(&self.config);
            output.scale != previous_scale
        };
        if scale_changed {
            self.force_output_redraw(output_id);
        }
        true
    }

    pub fn apply_output_scales_from_config(&mut self) -> Vec<OutputId> {
        let output_ids = self
            .outputs
            .iter()
            .map(|(output_id, _)| output_id)
            .collect::<Vec<_>>();
        let mut changed = Vec::new();
        for output_id in output_ids {
            let desired_scale = self.outputs[output_id].effective_scale(&self.config);
            let Some(output) = self.outputs.try_get_mut(output_id) else {
                continue;
            };
            if output.scale != desired_scale {
                output.scale = desired_scale;
                changed.push(output_id);
            }
        }
        for output_id in &changed {
            self.force_output_redraw(*output_id);
        }
        changed
    }

    /// Recomputes the Xwayland wire scale from the running mode and output scales.
    /// Returns the new scale only when it changed; Phase 3 and Phase 9 act on that.
    pub(crate) fn refresh_xwayland_wire_scale(&mut self) -> Option<WireScale> {
        let new = xwayland_wire_scale(
            self.config.xwayland.scaling_mode,
            self.outputs
                .iter()
                .filter(|(_, output)| output.enabled)
                .map(|(_, output)| output.scale),
        );
        if new == self.xwayland_wire_scale {
            return None;
        }
        self.xwayland_wire_scale = new;
        log::info!("Xwayland wire scale is now {scale}", scale = new.get());
        Some(new)
    }

    pub fn refresh_outputs_for_backend(&mut self, backend: BackendOutputRef) -> Vec<OutputId> {
        let mut changed = Vec::new();
        let mut scale_changed = Vec::new();
        let output_ids = {
            let Some(drm) = self.drm.try_get(backend.drm_id) else {
                return Vec::new();
            };
            let output_ids = self
                .outputs
                .iter()
                .filter_map(|(output_id, output)| {
                    (output.backend_ref() == Some(backend)).then_some(output_id)
                })
                .collect::<Vec<_>>();

            for output_id in &output_ids {
                let Some(output) = self.outputs.try_get_mut(*output_id) else {
                    continue;
                };
                let before = output.published_state();
                let previous_scale = output.scale;
                output.refresh_from_backend(drm);
                output.scale = output.effective_scale(&self.config);
                if output.scale != previous_scale {
                    scale_changed.push(*output_id);
                }
                if output.published_state() != before {
                    changed.push(*output_id);
                }
            }
            output_ids
        };
        for output_id in output_ids {
            self.refresh_output_color(output_id);
        }
        for output_id in scale_changed {
            self.force_output_redraw(output_id);
        }
        changed
    }

    /// Rebuilds every output description from config and connector EDID.
    pub fn refresh_output_colors(&mut self) -> Vec<OutputId> {
        let output_ids = self
            .outputs
            .iter()
            .map(|(output_id, _)| output_id)
            .collect::<Vec<_>>();
        output_ids
            .into_iter()
            .filter(|output_id| self.refresh_output_color(*output_id))
            .collect()
    }

    /// Replaces the output description when config or EDID produce a new id.
    /// A new id damages the output and records [`Self::note_output_description_changed`].
    pub fn refresh_output_color(&mut self, output_id: OutputId) -> bool {
        let Some(output) = self.outputs.try_get(output_id) else {
            return false;
        };
        let Some((drm_id, crtc_id)) = output.drm_ref() else {
            return false;
        };
        let name = output.name.clone();
        let previous = Rc::clone(&output.color_description);
        let setting = self.config.output_color(&name);
        if setting.mode != crate::config::OutputColorMode::Hdr {
            self.hdr_rejected_logged.remove(&name);
            if let Some(drm) = self.drm.try_get_mut(drm_id) {
                drm.clear_hdr_kms_rejected(crtc_id);
            }
        }
        let edid = self.connector_chromaticities(drm_id, crtc_id);
        let display = self
            .drm
            .try_get(drm_id)
            .and_then(|drm| drm.output_connector_in_use(crtc_id))
            .map(|in_use| in_use.connector.display_hdr())
            .unwrap_or_else(crate::color::hdr::DisplayHdr::unsupported);
        let kms_ok = self
            .drm
            .try_get(drm_id)
            .is_none_or(|drm| drm.hdr_kms_available(crtc_id));
        let hdr = (setting.mode == crate::config::OutputColorMode::Hdr && kms_ok)
            .then(|| {
                crate::color::hdr::prepare(
                    crate::color::hdr::HdrRequest {
                        white: setting.reference_white(true),
                        min_luminance: setting.min_luminance,
                        max_luminance: setting.max_luminance,
                        max_fall: setting.max_fall,
                    },
                    display,
                )
            })
            .flatten();
        if setting.mode == crate::config::OutputColorMode::Hdr
            && hdr.is_none()
            && self.hdr_rejected_logged.insert(name.clone())
        {
            if kms_ok {
                log::warn!(
                    "output {name}: HDR needs PQ, BT.2020 RGB, Colorspace=BT2020_RGB, and HDR_OUTPUT_METADATA; staying in SDR"
                );
            } else {
                log::warn!("output {name}: HDR modeset was rejected; staying in SDR");
            }
        }
        let metadata = hdr.as_ref().map(crate::color::hdr::metadata_bytes);
        let session_active = self.session_active;
        let outcome = self
            .drm
            .try_get_mut(drm_id)
            .map_or(crate::drm::HdrSetOutcome::Unchanged, |drm| {
                drm.set_output_hdr(crtc_id, metadata, session_active)
            });
        if outcome == crate::drm::HdrSetOutcome::Deferred {
            // Leave `output.color_description` unchanged (matching `drm.desired_hdr`) until
            // VT resume re-runs `refresh_output_color`.
            return false;
        }
        let effective_hdr = match outcome {
            crate::drm::HdrSetOutcome::Rejected => None,
            crate::drm::HdrSetOutcome::Accepted
            | crate::drm::HdrSetOutcome::Unchanged
            | crate::drm::HdrSetOutcome::Deferred => hdr,
        };
        let kms_changed = outcome == crate::drm::HdrSetOutcome::Accepted;
        if outcome == crate::drm::HdrSetOutcome::Rejected
            && self.hdr_rejected_logged.insert(name.clone())
        {
            log::warn!("output {name}: HDR modeset was rejected; staying in SDR");
        }
        let (next, fell_back) =
            output_image_description(&self.color_manager, setting, edid, effective_hdr.as_ref());
        if fell_back && self.edid_fallback_logged.insert(name.clone()) {
            log::warn!("output {name}: EDID chromaticities are unusable; using sRGB primaries");
        }
        if next.id() == previous.id() {
            if kms_changed {
                self.force_output_redraw(output_id);
            }
            return false;
        }
        if let Some(output) = self.outputs.try_get_mut(output_id) {
            output.color_description = next;
        }
        self.note_output_description_changed(output_id);
        true
    }

    /// Records an image-description id change and damages the whole output.
    ///
    /// `request_output_color_redraws` drains [`Self::take_output_description_changes`]
    /// and tells clients. The queue stays intact until that drain so a caller can
    /// observe the change itself.
    pub fn note_output_description_changed(&mut self, output_id: OutputId) {
        self.output_description_changes.push(output_id);
        self.output_color_redraws.push(output_id);
        self.force_output_redraw(output_id);
    }

    pub fn take_output_description_changes(&mut self) -> Vec<OutputId> {
        std::mem::take(&mut self.output_description_changes)
    }

    pub(crate) fn take_output_color_redraws(&mut self) -> Vec<OutputId> {
        std::mem::take(&mut self.output_color_redraws)
    }

    fn connector_chromaticities(&self, drm_id: DrmId, crtc_id: u32) -> Option<EdidChromaticities> {
        let edid = self
            .drm
            .try_get(drm_id)?
            .output_connector_in_use(crtc_id)?
            .connector
            .edid
            .as_ref()?;
        Some(EdidChromaticities::from_edid(&edid.color))
    }

    pub(crate) fn mark_output_scene_dirty(&self, output_id: OutputId) {
        if let Some(output) = self.outputs.try_get(output_id) {
            output.mark_scene_dirty();
        }
    }

    pub(crate) fn force_output_redraw(&mut self, output_id: OutputId) {
        self.mark_output_scene_dirty(output_id);
        let Some((drm_id, crtc_id)) = self.output_drm_ref(output_id) else {
            return;
        };
        if let Some(drm) = self.drm.try_get_mut(drm_id) {
            drm.force_full_redraw(crtc_id);
        }
    }

    pub fn set_output_active_supersample(
        &mut self,
        output_id: OutputId,
        active: Option<ActiveSupersample>,
    ) -> bool {
        let Some(output) = self.outputs.try_get_mut(output_id) else {
            return false;
        };
        if output.active_supersample == active {
            return false;
        }
        output.active_supersample = active;
        self.force_output_redraw(output_id);
        true
    }

    pub fn output_ids_for_backend(&self, backend: BackendOutputRef) -> Vec<OutputId> {
        self.outputs
            .iter()
            .filter_map(|(output_id, output)| {
                (output.backend_ref() == Some(backend)).then_some(output_id)
            })
            .collect()
    }
}

/// Base-block EDID chromaticities. CTA-861 HDR metadata stays on the connector.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EdidChromaticities {
    pub red: (f64, f64),
    pub green: (f64, f64),
    pub blue: (f64, f64),
    pub white: (f64, f64),
}

impl EdidChromaticities {
    fn from_edid(color: &edid_rs::ColorCharacteristics) -> Self {
        fn xy((x, y): (f32, f32)) -> (f64, f64) {
            (f64::from(x), f64::from(y))
        }
        Self {
            red: xy(color.red),
            green: xy(color.green),
            blue: xy(color.blue),
            white: xy(color.white),
        }
    }
}

/// Output description for `setting`. The second value is true when `primaries = "edid"`
/// was requested and the chromaticities were missing or unusable.
///
/// `hdr` replaces the SDR transfer and primaries with PQ and BT.2020. The
/// encoding maximum is the PQ swing (`min + 10000`). The display range is the
/// target luminance, `max_cll`, and `max_fall`.
pub(crate) fn output_image_description(
    manager: &ColorManager,
    setting: crate::config::OutputColorConfig,
    edid: Option<EdidChromaticities>,
    hdr: Option<&crate::color::hdr::HdrVolume>,
) -> (Rc<ImageDescription>, bool) {
    if let Some(hdr) = hdr {
        let description = manager.intern(ImageDescriptionParams {
            tf: TransferFunction::St2084Pq,
            primaries: Primaries::BT2020,
            named_primaries: Some(NamedPrimaries::Bt2020),
            luminances: Luminances {
                min: hdr.encoding_min,
                max: hdr.encoding_min + 10_000.0,
                white: hdr.white,
            },
            target_primaries: hdr.target,
            target_luminances: (hdr.mastering_min, hdr.mastering_max),
            max_cll: Some(hdr.mastering_max),
            max_fall: Some(hdr.max_fall),
        });
        return (description, false);
    }
    let white = setting.reference_white(false);
    let tf = match setting.tf {
        crate::config::OutputColorTransfer::Gamma22 => TransferFunction::Gamma22,
        crate::config::OutputColorTransfer::Srgb => TransferFunction::CompoundPower24,
    };
    let (primaries, named, fell_back) = match setting.primaries {
        crate::config::OutputColorPrimaries::Srgb => {
            (Primaries::SRGB, Some(NamedPrimaries::Srgb), false)
        }
        crate::config::OutputColorPrimaries::Edid => match edid.and_then(|color| {
            Primaries::from_chromaticities(color.red, color.green, color.blue, color.white)
        }) {
            Some(primaries) => (primaries, None, false),
            None => (Primaries::SRGB, Some(NamedPrimaries::Srgb), true),
        },
    };
    if tf == TransferFunction::Gamma22
        && named == Some(NamedPrimaries::Srgb)
        && white.to_bits() == 80.0_f64.to_bits()
    {
        return (manager.srgb_gamma22(), fell_back);
    }
    let luminances = Luminances { min: 0.2, max: white, white };
    let description = manager.intern(ImageDescriptionParams {
        tf,
        primaries,
        named_primaries: named,
        luminances,
        target_primaries: primaries,
        target_luminances: (0.2, white),
        max_cll: None,
        max_fall: None,
    });
    (description, fell_back)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            config::{RgbaColor, XwaylandScalingMode},
            protocol_generated::WlSurfaceId,
            test_support::{
                resolved_wl_surface as root, state_for_tests, state_for_tests_with_config,
                test_output, test_output_with_crtc_name,
            },
            wire_scale::WireScale,
            xkb::Xkb,
        },
        std::time::Duration,
    };

    #[test]
    fn detach_moves_workspaces_while_the_output_is_still_enabled() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let dp1 = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1920, 1080));
        let hdmi = state.insert_output(test_output_with_crtc_name(backend, 2, 1920, 0, 2560, 1440));
        let object_id = state.insert_object(WlSurface::new(
            WlSurfaceId::from(21u32),
            ClientId::from_raw(10),
            6,
        ));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(1usize), 0, 0, 120, 100);
        }
        let root_surface = root(&state, object_id);
        state.register_root_surface(root_surface);
        crate::test_support::insert_window(&mut state, root_surface);
        state.managed_window_mut(root_surface).unwrap().mode = ManagedWindowMode::Floating;
        let workspace = state.active_workspace_for_output(dp1).unwrap();
        state.assign_root_surface_to_workspace(root_surface, workspace);
        let before = root_surface.try_ref(&state).unwrap().root_position();

        let mut dispatcher = crate::runner::Dispatcher::default();
        state.detach_output_from_layout(dp1, &mut dispatcher);

        assert!(state.workspace_group_for_output(dp1).is_none());
        assert_eq!(state.workspace_output_id(workspace), Some(hdmi));
        let after = root_surface.try_ref(&state).unwrap().root_position();
        assert_eq!((after.0 - before.0, after.1 - before.1), (1920, 0));
    }

    fn group_workspaces(state: &State, output_id: OutputId) -> Vec<WorkspaceId> {
        state
            .workspace_group_for_output(output_id)
            .and_then(|group_id| state.workspace_groups.try_get(group_id))
            .map(|group| group.workspaces.clone())
            .unwrap_or_default()
    }

    #[test]
    fn a_reenabled_output_takes_its_workspaces_back() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let dp1 = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let hdmi = state.insert_output(test_output(backend, 2, 1920, 0, 2560, 1440, "HDMI-A-1"));
        let object_id = state.insert_object(WlSurface::new(
            WlSurfaceId::from(21u32),
            ClientId::from_raw(10),
            6,
        ));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(1usize), 0, 0, 120, 100);
        }
        let root_surface = root(&state, object_id);
        state.register_root_surface(root_surface);
        crate::test_support::insert_window(&mut state, root_surface);
        state.managed_window_mut(root_surface).unwrap().mode = ManagedWindowMode::Floating;
        let workspace = state.active_workspace_for_output(dp1).unwrap();
        state.assign_root_surface_to_workspace(root_surface, workspace);
        let before = root_surface.try_ref(&state).unwrap().root_position();
        let dp1_workspaces = group_workspaces(&state, dp1);
        let hdmi_workspaces = group_workspaces(&state, hdmi);
        let mut dispatcher = crate::runner::Dispatcher::default();

        for _ in 0..3 {
            // What a wlr-output-management disable and enable do to the layout.
            state.detach_output_from_layout(dp1, &mut dispatcher);
            state.outputs[dp1].enabled = false;
            assert_eq!(state.workspace_output_id(workspace), Some(hdmi));
            assert_eq!(state.workspaces[workspace].home_output.as_deref(), Some("DP-1"));

            state.outputs[dp1].enabled = true;
            state.create_workspace_group_for_output(dp1);
            assert_eq!(group_workspaces(&state, dp1), dp1_workspaces);
            assert_eq!(group_workspaces(&state, hdmi), hdmi_workspaces);
            assert_eq!(state.workspaces[workspace].home_output, None);
        }
        // No empty workspaces piled up, and the window is where it was.
        assert_eq!(state.workspace_ids().len(), dp1_workspaces.len() + hdmi_workspaces.len());
        assert_eq!(state.workspace_output_id(workspace), Some(dp1));
        assert_eq!(root_surface.try_ref(&state).unwrap().root_position(), before);
    }

    #[test]
    fn workspaces_without_an_output_are_adopted_and_go_home_when_it_returns() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let dp1 = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let workspaces = group_workspaces(&state, dp1);
        let mut dispatcher = crate::runner::Dispatcher::default();

        // The only monitor is unplugged.
        state.remove_output(dp1, &mut dispatcher);
        assert!(workspaces
            .iter()
            .all(|workspace| state.workspaces[*workspace].group.is_none()));

        // Another monitor appears first: it shows them instead of four new ones.
        let hdmi = state.insert_output(test_output(backend, 2, 0, 0, 2560, 1440, "HDMI-A-1"));
        assert_eq!(group_workspaces(&state, hdmi), workspaces);
        assert_eq!(state.workspace_ids().len(), workspaces.len());
        assert_eq!(state.active_output, Some(hdmi));

        // The first monitor is plugged back in: they return, and the other one keeps
        // a workspace of its own.
        let dp1 = state.insert_output(test_output(backend, 1, 2560, 0, 1920, 1080, "DP-1"));
        assert_eq!(group_workspaces(&state, dp1), workspaces);
        assert_eq!(group_workspaces(&state, hdmi).len(), 1);
        assert!(workspaces
            .iter()
            .all(|workspace| state.workspaces[*workspace].home_output.is_none()));
    }

    #[test]
    fn a_workspace_moved_by_hand_forgets_its_home() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let dp1 = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let hdmi = state.insert_output(test_output(backend, 2, 1920, 0, 2560, 1440, "HDMI-A-1"));
        let dp2 = state.insert_output(test_output(backend, 3, 4480, 0, 1920, 1080, "DP-2"));
        let workspace = state.active_workspace_for_output(dp1).unwrap();
        let mut dispatcher = crate::runner::Dispatcher::default();
        state.detach_output_from_layout(dp1, &mut dispatcher);
        state.outputs[dp1].enabled = false;
        let away = state.workspace_output_id(workspace).unwrap();
        let other = if away == hdmi { dp2 } else { hdmi };

        let other_group = state.workspace_group_for_output(other).unwrap();
        state.move_workspace_to_group_output(workspace, other_group);
        assert_eq!(state.workspaces[workspace].home_output, None);

        state.outputs[dp1].enabled = true;
        state.create_workspace_group_for_output(dp1);
        assert_eq!(state.workspace_output_id(workspace), Some(other));
    }

    #[test]
    fn active_output_skips_disabled_outputs() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let first = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let second = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let third = state.insert_output(test_output_with_crtc_name(backend, 3, 200, 0, 100, 100));
        state.outputs[second].enabled = false;
        state.active_output = Some(first);

        let mut dispatcher = crate::runner::Dispatcher::default();
        state.detach_output_from_layout(first, &mut dispatcher);

        assert_eq!(state.active_output, Some(third));
    }

    #[test]
    fn output_wants_crtc_needs_enabled_and_powered() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state
            .outputs
            .insert(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        assert!(state.output_wants_crtc(output_id));
        assert!(state.output_is_active(output_id));
        state.outputs[output_id].enabled = false;
        assert!(!state.output_wants_crtc(output_id));
        assert!(!state.output_is_active(output_id));
        state.outputs[output_id].enabled = true;
        state.outputs[output_id].powered = false;
        assert!(!state.output_wants_crtc(output_id));
        assert!(!state.output_is_active(output_id));
    }

    #[test]
    fn output_backend_drm_accessors_and_state_lookup() {
        let drm_id = DrmId::from(3usize);
        let crtc_id = 42;
        let backend = OutputBackend::Drm { drm_id, crtc_id };
        assert_eq!(backend.drm_id(), Some(drm_id));
        assert_eq!(backend.drm_crtc_id(), Some(crtc_id));
        assert_eq!(backend.drm_ref(), Some((drm_id, crtc_id)));
        assert_eq!(backend.backend_ref(), Some(BackendOutputRef::new(drm_id)));

        let mut state = state_for_tests();
        let output_id = state.outputs.insert(test_output(
            BackendOutputRef::new(drm_id),
            crtc_id,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));
        assert_eq!(state.output_drm_ref(output_id), Some((drm_id, crtc_id)));
        assert_eq!(state.output_id_for_drm_crtc(drm_id, crtc_id), Some(output_id));
        assert_eq!(state.output_id_for_drm_crtc(drm_id, crtc_id + 1), None);
        assert_eq!(state.output_id_for_drm_crtc(DrmId::from(4usize), crtc_id), None);
        assert_eq!(state.output_drm_ref(OutputId::from(999usize)), None);
    }

    #[test]
    fn effective_scale_prefers_the_override() {
        let mut state = state_for_tests();
        let xkb = crate::xkb::Xkb::new();
        state.config =
            crate::config::RuntimeConfig::parse_for_test("output \"DP-1\" { scale 1.0; }\n", &xkb)
                .unwrap();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        assert_eq!(state.outputs[output_id].effective_scale(&state.config), FractionalScale::ONE);
        state.outputs[output_id].management.scale_override = Some(FractionalScale::TWO);
        assert_eq!(state.outputs[output_id].effective_scale(&state.config), FractionalScale::TWO);
        state.outputs[output_id].management.scale_override = None;
        assert_eq!(state.outputs[output_id].effective_scale(&state.config), FractionalScale::ONE);
    }

    #[test]
    fn serial_number_prefers_the_descriptor_then_the_product_serial() {
        assert_eq!(serial_number_from(Some("  ABC123 \n"), 7), "ABC123");
        assert_eq!(serial_number_from(Some("   "), 0x1234), "0x00001234");
        assert_eq!(serial_number_from(None, 0), "");
    }

    fn stock_output_color() -> std::rc::Rc<crate::color::ImageDescription> {
        crate::color::ColorManager::new().srgb_gamma22()
    }

    #[test]
    fn output_description_follows_config_and_notifies_when_the_id_changes() {
        use crate::{
            color::{ColorManager, ColorTransform, Primaries, RenderIntent, TransferFunction},
            config::{OutputColorConfig, OutputColorPrimaries, OutputColorTransfer, RuntimeConfig},
        };

        let mut state = state_for_tests();
        let output_id = state.outputs.insert(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            100,
            100,
            "DP-1",
        ));
        assert!(!state.refresh_output_color(output_id));
        assert!(state.take_output_description_changes().is_empty());

        state.config = RuntimeConfig::parse_for_test(
            r#"
            output "DP-1" {
                color {
                    tf "srgb"
                    primaries "srgb"
                    sdr-white 100
                }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        assert!(state.refresh_output_color(output_id));
        assert_eq!(state.take_output_description_changes(), vec![output_id]);
        assert_eq!(state.take_output_color_redraws(), vec![output_id]);
        let description = &state.outputs[output_id].color_description;
        assert_eq!(description.transfer_function(), TransferFunction::CompoundPower24);
        assert_eq!(description.luminances().max, 100.0);
        assert_eq!(description.luminances().white, 100.0);
        assert!(ColorTransform::between(
            &state.color_manager.srgb_gamma22(),
            description,
            RenderIntent::Perceptual,
        )
        .is_transform());
        assert!(!state.refresh_output_color(output_id));

        let manager = ColorManager::new();
        let p3 = EdidChromaticities {
            red: Primaries::DISPLAY_P3.r,
            green: Primaries::DISPLAY_P3.g,
            blue: Primaries::DISPLAY_P3.b,
            white: Primaries::DISPLAY_P3.w,
        };
        let (wide, fell_back) = output_image_description(
            &manager,
            OutputColorConfig {
                tf: OutputColorTransfer::Gamma22,
                primaries: OutputColorPrimaries::Edid,
                ..OutputColorConfig::DEFAULT
            },
            Some(p3),
            None,
        );
        assert!(!fell_back);
        assert_ne!(wide.id(), manager.srgb_gamma22().id());
        assert!(wide.named_primaries().is_none());
        let (fallback, fell_back) = output_image_description(
            &manager,
            OutputColorConfig {
                tf: OutputColorTransfer::Gamma22,
                primaries: OutputColorPrimaries::Edid,
                ..OutputColorConfig::DEFAULT
            },
            Some(EdidChromaticities {
                red: (0.0, 0.0),
                green: (0.0, 0.0),
                blue: (0.0, 0.0),
                white: (0.3127, 0.0),
            }),
            None,
        );
        assert!(fell_back);
        assert_eq!(fallback.id(), manager.srgb_gamma22().id());
        let (missing, fell_back) = output_image_description(
            &manager,
            OutputColorConfig {
                tf: OutputColorTransfer::Gamma22,
                primaries: OutputColorPrimaries::Edid,
                ..OutputColorConfig::DEFAULT
            },
            None,
            None,
        );
        assert!(fell_back);
        assert_eq!(missing.id(), manager.srgb_gamma22().id());
        assert!(ColorTransform::between(&manager.srgb_gamma22(), &wide, RenderIntent::Perceptual)
            .is_transform());
        assert!(ColorTransform::between(
            &manager.srgb_gamma22(),
            &manager.srgb_gamma22(),
            RenderIntent::Perceptual,
        )
        .is_identity());
    }

    #[test]
    fn hdr_output_uses_pq_bt2020_and_maps_sdr_white_to_203() {
        use crate::{
            color::{
                hdr::{prepare, DisplayHdr, HdrRequest, ENCODING_MIN, REFERENCE_WHITE},
                ColorManager, ColorTransform, NamedPrimaries, Primaries, RenderIntent,
                TransferFunction,
            },
            config::{OutputColorConfig, OutputColorMode},
        };

        let manager = ColorManager::new();
        let mut display = DisplayHdr::unsupported();
        display.pq = true;
        display.bt2020_rgb = true;
        display.has_kms_properties = true;
        display.max_luminance = Some(800.0);
        display.max_fall = Some(400.0);
        display.primaries = Some(Primaries::DISPLAY_P3);
        let volume = prepare(
            HdrRequest {
                white: REFERENCE_WHITE,
                min_luminance: None,
                max_luminance: None,
                max_fall: None,
            },
            display,
        )
        .unwrap();
        let mut setting = OutputColorConfig::DEFAULT;
        setting.mode = OutputColorMode::Hdr;
        let (description, fell_back) =
            output_image_description(&manager, setting, None, Some(&volume));
        assert!(!fell_back);
        assert_eq!(description.transfer_function(), TransferFunction::St2084Pq);
        assert_eq!(description.named_primaries(), Some(NamedPrimaries::Bt2020));
        assert_eq!(description.luminances().min, ENCODING_MIN);
        assert_eq!(description.luminances().white, REFERENCE_WHITE);
        assert_eq!(description.luminances().max, ENCODING_MIN + 10_000.0);
        assert_eq!(description.target_luminances(), (0.0, 800.0));
        assert_eq!(description.max_cll(), Some(800.0));
        let mapped = ColorTransform::between(
            &manager.srgb_gamma22(),
            &description,
            RenderIntent::Perceptual,
        )
        .transform()
        .unwrap()
        .map_rgb([1.0, 1.0, 1.0]);
        let nits = TransferFunction::St2084Pq.decode(mapped[0]) * description.luminances().max;
        assert!((nits - REFERENCE_WHITE).abs() < 1.0, "sdr white maps to {nits} nits");
        let pq_to_hdr = ColorTransform::between(
            &manager.windows_bt2100(),
            &description,
            RenderIntent::Perceptual,
        )
        .transform()
        .expect("10000-nit PQ -> 800-nit PQ perceptual must tone map");
        assert!(pq_to_hdr.tonemap.is_some());
        assert!(ColorTransform::between(
            &manager.windows_bt2100(),
            &description,
            RenderIntent::Relative,
        )
        .is_identity());

        let (rejected, _) = output_image_description(&manager, setting, None, None);
        assert_eq!(rejected.id(), manager.srgb_gamma22().id());
    }

    #[test]
    fn hdr_output_rejected_logged_clears_when_switching_to_sdr() {
        use crate::config::RuntimeConfig;

        let mut state = state_for_tests();
        let output_id = state.outputs.insert(test_output(
            BackendOutputRef::new(DrmId::from(0usize)),
            1,
            0,
            0,
            100,
            100,
            "DP-1",
        ));
        let name = state.outputs[output_id].name.clone();
        state.hdr_rejected_logged.insert(name.clone());
        state.config = RuntimeConfig::parse_for_test(
            r#"
            output "DP-1" {
                color {
                    mode "sdr"
                }
            }
            "#,
            &state.xkb,
        )
        .unwrap();
        state.refresh_output_color(output_id);
        assert!(!state.hdr_rejected_logged.contains(&name));
    }

    #[test]
    fn root_surface_clip_clamps_radius_and_excludes_outer_corner_points() {
        let clip =
            RootSurfaceClip::new(RectI::new(10, 20, 40, 30).unwrap(), 99, RoundingPower::DEFAULT);

        assert_eq!(clip.corner_radius, 15);
        assert_eq!(clip.rounding_power, RoundingPower::DEFAULT);
        assert!(clip.contains_point(30.0, 35.0));
        assert!(!clip.contains_point(10.0, 20.0));
        assert!(!clip.contains_point(49.0, 20.0));
    }

    #[test]
    fn snap_scale_keeps_a_divisor_and_moves_off_a_fractional_edge() {
        let one_point_five = FractionalScale::ONE_POINT_FIVE;
        let two = FractionalScale::TWO;
        let one_point_three_three = FractionalScale::from_v120(160);
        assert_eq!(snap_scale(3840, 2160, one_point_five), Some(one_point_five));
        assert_eq!(snap_scale(3840, 2160, two), Some(two));
        assert_eq!(snap_scale(2560, 1440, one_point_three_three), Some(one_point_three_three));
        assert_eq!(
            snap_scale(2560, 1440, one_point_three_three)
                .unwrap()
                .logical_length(2560),
            1920
        );
        assert_eq!(
            snap_scale(2560, 1440, one_point_three_three)
                .unwrap()
                .logical_length(1440),
            1080
        );
        // 1.25 is 30 v120 steps above scale 1, and scale 1 is the nearest clean value.
        assert_eq!(
            snap_scale(1366, 768, FractionalScale::from_v120(150)),
            Some(FractionalScale::ONE)
        );
        // An odd mode is not an integer at scale 2. The nearest clean value is 1.5.
        assert_eq!(snap_scale(1365, 768, two), Some(one_point_five));
        assert_eq!(snap_scale(1920, 1081, two), None);
        assert_eq!(round_scale_to_integer(one_point_five), two);
        assert_eq!(round_scale_to_integer(FractionalScale::from_v120(168)), FractionalScale::ONE);
    }

    #[test]
    fn configured_scale_snaps_and_a_second_apply_is_quiet() {
        let config = crate::config::RuntimeConfig::parse_for_test(
            "output \"test-output\" { scale 2; }\n",
            &Xkb::new(),
        )
        .unwrap();
        let mut state = state_for_tests_with_config(config);
        let output_id = state.insert_output(crate::test_support::test_output_drm0_wh(3840, 2160));
        assert_eq!(state.outputs[output_id].scale, FractionalScale::TWO);
        assert!(state.apply_output_scales_from_config().is_empty());
        state.config.xwayland.scaling_mode = XwaylandScalingMode::Downscaled;
        assert_eq!(state.refresh_xwayland_wire_scale(), Some(WireScale::new(2)));
        assert_eq!(state.refresh_xwayland_wire_scale(), None);
        assert!(state.apply_output_scales_from_config().is_empty());

        let odd = test_output(
            crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize)),
            2,
            0,
            0,
            1920,
            1081,
            "odd-output",
        );
        let odd_config = crate::config::RuntimeConfig::parse_for_test(
            "output \"odd-output\" { scale 2; }\n",
            &Xkb::new(),
        )
        .unwrap();
        let mut state = state_for_tests_with_config(odd_config);
        let output_id = state.insert_output(odd);
        assert_eq!(state.outputs[output_id].scale, FractionalScale::ONE);

        let mut auto_output = test_output(
            crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize)),
            3,
            0,
            0,
            1365,
            768,
            "hidpi",
        );
        auto_output.physical_width = 100;
        auto_output.physical_height = 100;
        let auto_config = crate::config::RuntimeConfig::parse_for_test(
            "output \"hidpi\" { scale \"auto\"; }\n",
            &Xkb::new(),
        )
        .unwrap();
        let mut state = state_for_tests_with_config(auto_config);
        let output_id = state.insert_output(auto_output);
        assert_eq!(state.outputs[output_id].scale, FractionalScale::ONE_POINT_FIVE);
        let (width, height) = state.outputs[output_id].logical_size();
        assert_eq!((width, height), (910, 512));

        let mut omitted = test_output(
            crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize)),
            4,
            0,
            0,
            1365,
            768,
            "unlisted",
        );
        omitted.physical_width = 100;
        omitted.physical_height = 100;
        let mut state = state_for_tests_with_config(
            crate::config::RuntimeConfig::parse_for_test("", &Xkb::new()).unwrap(),
        );
        let output_id = state.insert_output(omitted);
        assert_eq!(state.outputs[output_id].scale, FractionalScale::ONE_POINT_FIVE);
    }

    #[test]
    fn configured_scale_deduplicates_snap_diagnostic_until_scale_changes() {
        let output = test_output(
            crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize)),
            1,
            0,
            0,
            2880,
            1864,
            "eDP-1",
        );
        let non_dividing = crate::config::RuntimeConfig::parse_for_test(
            "output \"eDP-1\" { scale 1.5; }\n",
            &Xkb::new(),
        )
        .unwrap();
        let exact = crate::config::RuntimeConfig::parse_for_test(
            "output \"eDP-1\" { scale 1.6; }\n",
            &Xkb::new(),
        )
        .unwrap();

        let applied = output.configured_scale(&non_dividing);
        assert_eq!(applied, FractionalScale::from_v120(192));
        let expected_diag = Some((2880, 1864, FractionalScale::ONE_POINT_FIVE, applied));
        assert_eq!(output.last_scale_diagnostic.get(), expected_diag);

        // Calling again with the same mode and scale keeps the same diagnostic recorded (quiet).
        assert_eq!(output.configured_scale(&non_dividing), applied);
        assert_eq!(output.last_scale_diagnostic.get(), expected_diag);

        // Switching to an exact dividing scale clears the diagnostic so a future mismatch logs again.
        assert_eq!(output.configured_scale(&exact), FractionalScale::from_v120(192));
        assert_eq!(output.last_scale_diagnostic.get(), None);
    }

    #[test]
    fn root_surface_clip_rounding_power_changes_corner_shape() {
        let circular = RootSurfaceClip::new(
            RectI::new(10, 20, 40, 40).unwrap(),
            12,
            RoundingPower::sanitize(2.0),
        );
        let squircle = RootSurfaceClip::new(
            RectI::new(10, 20, 40, 40).unwrap(),
            12,
            RoundingPower::sanitize(4.0),
        );

        assert!(!circular.contains_point(13.0, 23.0));
        assert!(squircle.contains_point(13.0, 23.0));
    }

    #[test]
    fn root_surface_visual_state_is_read_only_after_animation_tick() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(90u32), ClientId::from_raw(5), 6));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 30, 40, 160, 120);
        }
        state.config.effects.opacity.active_alpha = 255;
        state.config.effects.opacity.inactive_alpha = 120;
        state.config.effects.opacity.inactive_dim = 44;
        state.config.animations.set_focus_duration_msec(120);
        state.register_root_surface(root(&state, object_id));
        let managed_object_id = root(&state, object_id);
        crate::test_support::insert_window(&mut state, managed_object_id);
        state.assign_root_surface_to_workspace(root(&state, object_id), workspace_id);
        let surface = root(&state, object_id);
        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(surface));

        let now = Instant::now();
        assert!(state.advance_visual_animations(now).has_active_animations);
        let advance = state.advance_visual_animations(now + Duration::from_millis(60));
        assert!(advance.has_active_animations);

        let current = state
            .managed_window(surface)
            .unwrap()
            .focus_animation
            .current();
        assert_ne!(current.content_alpha, 120);
        assert_ne!(current.content_alpha, 255);
        let first = state.root_surface_visual_state(surface).unwrap();
        let second = state.root_surface_visual_state(surface).unwrap();

        assert_eq!(first.effects.opacity_alpha, current.content_alpha);
        assert_eq!(first.effects.dim_alpha, current.dim_alpha);
        assert_eq!(first.border_alpha, current.border_alpha);
        assert_eq!(first.shadow_alpha, current.shadow_alpha);
        assert_eq!(first.effects.opacity_alpha, second.effects.opacity_alpha);
        assert_eq!(first.effects.dim_alpha, second.effects.dim_alpha);
        assert_eq!(first.border_alpha, second.border_alpha);
        assert_eq!(first.shadow_alpha, second.shadow_alpha);
        assert_eq!(
            state
                .managed_window(surface)
                .unwrap()
                .focus_animation
                .current(),
            current
        );
    }

    #[test]
    fn focus_endpoints_snap_border_gradient_while_alpha_follows_the_track() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(94u32), ClientId::from_raw(9), 6));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 30, 40, 160, 120);
        }
        state.config.decorations.border.size = 4;
        state.config.decorations.border.active_start_color = RgbaColor::new(1, 2, 3, 4);
        state.config.decorations.border.active_end_color = RgbaColor::new(5, 6, 7, 8);
        state.config.decorations.border.inactive_start_color = RgbaColor::new(9, 10, 11, 12);
        state.config.decorations.border.inactive_end_color = RgbaColor::new(13, 14, 15, 16);
        state.config.effects.opacity.active_alpha = 255;
        state.config.effects.opacity.inactive_alpha = 100;
        state.config.effects.opacity.inactive_dim = 40;
        state.config.animations.set_focus_duration_msec(100);
        let surface = root(&state, object_id);
        state.register_root_surface(surface);
        crate::test_support::insert_window(&mut state, surface);
        state.assign_root_surface_to_workspace(surface, workspace_id);
        state.root_geometry_cache.insert(
            surface,
            Cell::new(RootGeometryCacheEntry {
                geometry: Some(crate::root_geometry::CommittedRootGeometry {
                    layout_rect_global: RectI::new(10, 20, 200, 140).unwrap(),
                    root_pos: (10, 20),
                    surface_bounds_local: Some(RectI::new(0, 0, 200, 140).unwrap()),
                    logical_window_local: Some(RectI::new(5, 5, 190, 130).unwrap()),
                    decoration_mode: Some(ToplevelDecorationMode::ServerSide),
                    decoration_insets: DecorationInsets { top: 5, right: 5, bottom: 5, left: 5 },
                    tiled_edges: 0,
                    fullscreen: false,
                }),
                dirty: false,
                revision: 0,
                built_from_revision: 0,
            }),
        );

        let inactive = state.root_surface_visual_state(surface).unwrap();
        assert_eq!(inactive.effects.opacity_alpha, 100);
        assert_eq!(inactive.effects.dim_alpha, 40);
        assert_eq!(
            inactive.border.unwrap().gradient.start_color,
            RgbaColor::new(9, 10, 11, 12).into()
        );

        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(surface));
        let before_advance = state.root_surface_visual_state(surface).unwrap();
        assert_eq!(before_advance.effects.opacity_alpha, 100);
        assert_eq!(before_advance.effects.dim_alpha, 40);
        assert_eq!(
            before_advance.border.unwrap().gradient.start_color,
            RgbaColor::new(1, 2, 3, 4).into()
        );
        assert_eq!(
            before_advance.border.unwrap().gradient.end_color,
            RgbaColor::new(5, 6, 7, 8).into()
        );

        let now = Instant::now();
        state.config.animations.set_focus_duration_msec(0);
        state.advance_visual_animations(now);
        let focused = state.root_surface_visual_state(surface).unwrap();
        assert_eq!(focused.effects.opacity_alpha, 255);
        assert_eq!(focused.effects.dim_alpha, 0);
        assert_eq!(focused.border_alpha, 255);
        assert_eq!(focused.shadow_alpha, 255);
        assert_eq!(focused.border.unwrap().gradient.start_color, RgbaColor::new(1, 2, 3, 4).into());

        state.seats.seat0.keyboard_focus = None;
        state.advance_visual_animations(now);
        let unfocused = state.root_surface_visual_state(surface).unwrap();
        assert_eq!(unfocused.effects.opacity_alpha, 100);
        assert_eq!(unfocused.effects.dim_alpha, 40);
        assert_eq!(unfocused.border_alpha, 100);
        assert_eq!(
            unfocused.border.unwrap().gradient.start_color,
            RgbaColor::new(9, 10, 11, 12).into()
        );
        assert_eq!(
            unfocused.border.unwrap().gradient.end_color,
            RgbaColor::new(13, 14, 15, 16).into()
        );
    }

    #[test]
    fn unmanaged_root_uses_the_logical_focus_style() {
        let mut state = state_for_tests();
        let object_id = state.insert_object(WlSurface::new(
            WlSurfaceId::from(95u32),
            ClientId::from_raw(10),
            6,
        ));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 12, 18, 80, 40);
        }
        state.config.effects.opacity.active_alpha = 255;
        state.config.effects.opacity.inactive_alpha = 90;
        state.config.effects.opacity.inactive_dim = 30;
        let surface = root(&state, object_id);
        state.register_root_surface(surface);

        let inactive = state.root_surface_visual_state(surface).unwrap();
        assert_eq!(inactive.effects.opacity_alpha, 90);
        assert_eq!(inactive.effects.dim_alpha, 30);
        assert!(!state.is_managed_window(surface));

        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(surface));
        let focused = state.root_surface_visual_state(surface).unwrap();
        assert_eq!(focused.effects.opacity_alpha, 255);
        assert_eq!(focused.effects.dim_alpha, 0);
        assert!(!state.is_managed_window(surface));
    }

    #[test]
    fn opening_hides_the_first_sample_and_restores_focus_alpha() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let object_id = state.insert_object(WlSurface::new(
            WlSurfaceId::from(96u32),
            ClientId::from_raw(11),
            6,
        ));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 30, 40, 160, 120);
        }
        state.config.effects.opacity.active_alpha = 200;
        state.config.effects.opacity.inactive_alpha = 100;
        state.config.effects.opacity.inactive_dim = 0;
        state.config.animations.set_focus_duration_msec(0);
        state.config.animations.set_open_duration_msec(100);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::FadeIn);
        let surface = root(&state, object_id);
        state.register_root_surface(surface);
        crate::test_support::insert_window(&mut state, surface);
        state.assign_root_surface_to_workspace(surface, workspace_id);
        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(surface));
        state
            .managed_window_mut(surface)
            .unwrap()
            .lifecycle_animation
            .start_opening();

        let hidden = state.root_surface_visual_state(surface).unwrap();
        let hidden_again = state.root_surface_visual_state(surface).unwrap();
        assert_eq!(hidden.effects.opacity_alpha, 0);
        assert_eq!(hidden.effects.dim_alpha, 0);
        assert_eq!(hidden.border_alpha, 0);
        assert_eq!(hidden.shadow_alpha, 0);
        assert_eq!(hidden_again.effects.opacity_alpha, 0);
        assert!(state
            .managed_window(surface)
            .unwrap()
            .lifecycle_animation
            .is_active());

        let now = Instant::now();
        let started = state.advance_visual_animations(now);
        assert!(started.has_active_animations);
        assert_eq!(
            state
                .root_surface_visual_state(surface)
                .unwrap()
                .effects
                .opacity_alpha,
            0
        );

        let mid = state.advance_visual_animations(now + Duration::from_millis(50));
        assert!(mid.has_active_animations);
        assert_eq!(
            state
                .root_surface_visual_state(surface)
                .unwrap()
                .effects
                .opacity_alpha,
            100
        );

        state.advance_visual_animations(now + Duration::from_millis(100));
        let restored = state.root_surface_visual_state(surface).unwrap();
        assert_eq!(restored.effects.opacity_alpha, 200);
        assert!(!state
            .managed_window(surface)
            .unwrap()
            .lifecycle_animation
            .is_active());
        let settled = state.advance_visual_animations(now + Duration::from_millis(100));
        assert!(!settled.has_active_animations);
        assert_eq!(
            state
                .root_surface_visual_state(surface)
                .unwrap()
                .effects
                .opacity_alpha,
            restored.effects.opacity_alpha
        );
    }

    #[test]
    fn root_surface_visual_state_skips_blur_without_visible_decoration_ring() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(91u32), ClientId::from_raw(6), 6));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 30, 40, 160, 120);
        }
        state.config.decorations.border.size = 0;
        state.config.effects.blur.enabled = true;
        state.register_root_surface(root(&state, object_id));
        state.assign_root_surface_to_workspace(root(&state, object_id), workspace_id);

        let visual = state
            .root_surface_visual_state(root(&state, object_id))
            .unwrap();

        assert_eq!(visual.outer_rect, visual.content_rect);
        assert!(visual.effects.blur.is_none());
    }

    #[test]
    fn border_and_shadow_follow_hyprland_for_either_decoration_mode() {
        let mut state = state_for_tests();
        state.config.decorations.shadow.radius = 8;
        state.config.effects.blur.enabled = true;
        let object_id = state.insert_object(WlSurface::new(
            WlSurfaceId::from(96u32),
            ClientId::from_raw(11),
            6,
        ));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 10, 20, 200, 140);
        }
        let surface = root(&state, object_id);
        state.register_root_surface(surface);

        state.config.decorations.border.size = 3;
        cache_window_geometry(
            &mut state,
            surface,
            Some(ToplevelDecorationMode::ClientSide),
            DecorationInsets { top: 3, right: 3, bottom: 3, left: 3 },
            false,
        );
        let client_side = state.root_surface_visual_state(surface).unwrap();
        assert!(client_side.border.is_some());
        assert!(client_side.shadow.is_some());
        assert!(client_side.effects.blur.is_some());

        state.config.decorations.border.size = 0;
        cache_window_geometry(
            &mut state,
            surface,
            Some(ToplevelDecorationMode::ClientSide),
            DecorationInsets::default(),
            false,
        );
        let zero_border = state.root_surface_visual_state(surface).unwrap();
        assert!(zero_border.border.is_none());
        assert!(zero_border.shadow.is_some());
        assert!(zero_border.effects.blur.is_none());

        state.config.decorations.border.size = 3;
        cache_window_geometry(
            &mut state,
            surface,
            Some(ToplevelDecorationMode::ServerSide),
            DecorationInsets { top: 3, right: 3, bottom: 3, left: 3 },
            true,
        );
        let fullscreen = state.root_surface_visual_state(surface).unwrap();
        assert!(fullscreen.border.is_none());
        assert!(fullscreen.shadow.is_none());
        assert!(fullscreen.effects.blur.is_none());

        cache_window_geometry(
            &mut state,
            surface,
            None,
            DecorationInsets { top: 3, right: 3, bottom: 3, left: 3 },
            false,
        );
        let not_a_window = state.root_surface_visual_state(surface).unwrap();
        assert!(not_a_window.border.is_none());
        assert!(not_a_window.shadow.is_none());
    }

    fn cache_window_geometry(
        state: &mut State,
        surface: crate::clients::Resolved<WlSurfaceId>,
        decoration_mode: Option<ToplevelDecorationMode>,
        decoration_insets: DecorationInsets,
        fullscreen: bool,
    ) {
        state.root_geometry_cache.insert(
            surface,
            std::cell::Cell::new(RootGeometryCacheEntry {
                geometry: Some(crate::root_geometry::CommittedRootGeometry {
                    layout_rect_global: RectI::new(10, 20, 200, 140).unwrap(),
                    root_pos: (10, 20),
                    surface_bounds_local: Some(RectI::new(0, 0, 200, 140).unwrap()),
                    logical_window_local: Some(RectI::new(0, 0, 200, 140).unwrap()),
                    decoration_mode,
                    decoration_insets,
                    tiled_edges: 0,
                    fullscreen,
                }),
                dirty: false,
                revision: 0,
                built_from_revision: 0,
            }),
        );
    }

    #[test]
    fn root_surface_window_clip_rounds_csd_windows_without_ssd_frame() {
        let mut state = state_for_tests();
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(94u32), ClientId::from_raw(9), 6));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 30, 40, 160, 120);
        }
        state.config.decorations.rounding = 20;
        state.config.decorations.border.size = 0;
        state.register_root_surface(root(&state, object_id));
        let surface = root(&state, object_id);

        // No xdg decoration object: the client stays in charge of drawing its
        // decorations, but the window box must still get corner-only rounding so
        // client-drawn shadows outside the box survive.
        let geometry = state.committed_root_geometry(surface).unwrap();
        assert_eq!(geometry.decoration_mode, None);
        assert_eq!(
            state.root_surface_window_clip(surface),
            Some(WindowClip::Corners(RootSurfaceClip::new(
                geometry.frame_rect_global(),
                20,
                RoundingPower::DEFAULT,
            )))
        );
        let visual = state.root_surface_visual_state(surface).unwrap();
        assert!(matches!(visual.clip, Some(WindowClip::Corners(_))));

        // A server-side window hard-clips the client to the rounded content box.
        // The border is drawn around that box, on the outer frame.
        state.root_geometry_cache.insert(
            surface,
            Cell::new(RootGeometryCacheEntry {
                geometry: Some(crate::root_geometry::CommittedRootGeometry {
                    layout_rect_global: geometry.layout_rect_global,
                    root_pos: geometry.root_pos,
                    surface_bounds_local: geometry.surface_bounds_local,
                    logical_window_local: geometry.logical_window_local,
                    decoration_mode: Some(ToplevelDecorationMode::ServerSide),
                    decoration_insets: DecorationInsets { top: 5, right: 5, bottom: 5, left: 5 },
                    tiled_edges: geometry.tiled_edges,
                    fullscreen: false,
                }),
                dirty: false,
                revision: 0,
                built_from_revision: 0,
            }),
        );
        let clip = state.root_surface_window_clip(surface).unwrap();
        let geometry = state.committed_root_geometry(surface).unwrap();
        assert_eq!(clip.clip().outer_rect, geometry.content_rect_global());
        assert_eq!(clip.clip().corner_radius, 20);
        assert!(matches!(clip, WindowClip::Frame(_)));
        let visual = state.root_surface_visual_state(surface).unwrap();
        assert_eq!(visual.frame_clip.outer_rect, geometry.frame_rect_global());
        assert_eq!(visual.frame_clip.corner_radius, 25);
        assert_eq!(visual.shadow_clip().corner_radius, 25);

        // Fullscreen windows never round.
        state.root_geometry_cache.insert(
            surface,
            Cell::new(RootGeometryCacheEntry {
                geometry: Some(crate::root_geometry::CommittedRootGeometry {
                    layout_rect_global: geometry.layout_rect_global,
                    root_pos: geometry.root_pos,
                    surface_bounds_local: geometry.surface_bounds_local,
                    logical_window_local: geometry.logical_window_local,
                    decoration_mode: Some(ToplevelDecorationMode::ServerSide),
                    decoration_insets: DecorationInsets { top: 5, right: 5, bottom: 5, left: 5 },
                    tiled_edges: geometry.tiled_edges,
                    fullscreen: true,
                }),
                dirty: false,
                revision: 0,
                built_from_revision: 0,
            }),
        );
        assert_eq!(state.root_surface_window_clip(surface), None);
    }

    #[test]
    fn layer_surface_skips_window_focus_dimming_opacity_and_rounding() {
        let mut state = state_for_tests();
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(95u32), ClientId::from_raw(9), 6));
        {
            let client = crate::clients::Client::new_for_tests(ClientId::from_raw(9));
            let mut root_dispatcher = crate::runner::Dispatcher::default();
            let mut dispatcher = client.test_dispatcher(&mut root_dispatcher);
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface
                .set_role(crate::wayland_objects::wl_surface::Role::LayerSurface, &mut dispatcher)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 0, 0, 2880, 409);
        }
        state.config.decorations.rounding = 20;
        state.config.effects.opacity.active_alpha = 255;
        state.config.effects.opacity.inactive_alpha = 230;
        state.config.effects.opacity.inactive_dim = 24;
        state.register_root_surface(root(&state, object_id));
        let surface = root(&state, object_id);

        assert_eq!(state.root_surface_window_clip(surface), None);
        let visual = state.root_surface_visual_state(surface).unwrap();
        assert_eq!(visual.clip, None);
        assert_eq!(visual.effects.dim_alpha, 0);
        assert_eq!(visual.effects.opacity_alpha, u8::MAX);
    }

    #[test]
    fn layer_surface_has_no_workspace_and_zero_slide_translation() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(1usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 2560, 1440));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let workspaces: Vec<WorkspaceId> = state
            .workspace_groups
            .try_get(group_id)
            .unwrap()
            .workspaces
            .clone();
        assert!(workspaces.len() >= 2);

        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(96u32), ClientId::from_raw(9), 6));
        let surface = root(&state, object_id);
        state.register_root_surface(surface);
        assert_eq!(state.root_surface_workspace(surface), Some(workspaces[0]));

        {
            let client = crate::clients::Client::new_for_tests(ClientId::from_raw(9));
            let mut root_dispatcher = crate::runner::Dispatcher::default();
            let mut dispatcher = client.test_dispatcher(&mut root_dispatcher);
            state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap()
                .set_role(crate::wayland_objects::wl_surface::Role::LayerSurface, &mut dispatcher)
                .unwrap();
        }
        state.unassign_root_surface_workspace(surface);

        assert_eq!(state.root_surface_workspace(surface), None);
        assert_eq!(state.ensure_root_surface_workspace(surface), None);
        assert!(!state.assign_root_surface_to_workspace(surface, workspaces[1]));
        assert!(!state
            .workspaces
            .try_get(workspaces[0])
            .unwrap()
            .root_surfaces
            .contains(&surface));

        // Register a normal window on workspace 1 so we can verify the slide
        // transition produces a non-zero offset for workspace windows while the
        // layer surface stays at zero translation.
        let normal_object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(92u32), ClientId::from_raw(9), 6));
        let normal_surface = root(&state, normal_object_id);
        state.register_root_surface(normal_surface);
        assert!(state.assign_root_surface_to_workspace(normal_surface, workspaces[1]));

        state.config.animations.set_workspace_duration_msec(250);
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::Slide { edge: None });
        assert!(state.activate_workspace(workspaces[1]));
        assert_ne!(state.workspace_translation_x_for_root(normal_surface, Some((98.0, 1412.0))), 0);
        assert_eq!(state.workspace_translation_x_for_root(surface, Some((98.0, 1412.0))), 0);
        assert_eq!(state.logical_pointer_for_surface(surface, (98.0, 1412.0)), (98.0, 1412.0));
    }

    #[test]
    fn protocol_geometry_override_rebuilds_when_cached_decoration_mode_differs() {
        let mut state = state_for_tests();
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(92u32), ClientId::from_raw(7), 6));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 0, 0, 160, 120);
        }
        state.register_root_surface(root(&state, object_id));
        let surface = root(&state, object_id);
        state.root_geometry_cache.insert(
            surface,
            Cell::new(RootGeometryCacheEntry {
                geometry: Some(crate::root_geometry::CommittedRootGeometry {
                    layout_rect_global: RectI::new(10, 20, 200, 140).unwrap(),
                    root_pos: (10, 20),
                    surface_bounds_local: Some(RectI::new(0, 0, 200, 140).unwrap()),
                    logical_window_local: Some(RectI::new(5, 5, 190, 130).unwrap()),
                    decoration_mode: Some(ToplevelDecorationMode::ServerSide),
                    decoration_insets: DecorationInsets { top: 5, right: 5, bottom: 5, left: 5 },
                    tiled_edges: 0,
                    fullscreen: false,
                }),
                dirty: false,
                revision: 0,
                built_from_revision: 0,
            }),
        );

        let surface_ref = surface.try_ref(&state).unwrap();
        let geometry = crate::root_geometry::resolve_committed_root_geometry_with_overrides(
            &state,
            surface,
            &surface_ref,
            crate::root_geometry::GeometryBuildOverrides {
                decoration_mode: Some(ToplevelDecorationMode::ClientSide),
                explicit_window_geometry: None,
                decoration_insets: None,
                root_pos: Some(surface_ref.root_position()),
            },
        )
        .unwrap();

        assert_eq!(geometry.decoration_mode, Some(ToplevelDecorationMode::ClientSide));
        assert_eq!(geometry.content_rect_global(), RectI::new(0, 0, 160, 120).unwrap());
        assert_eq!(geometry.window_target_rect(), RectI::new(0, 0, 160, 120).unwrap());
    }

    #[test]
    fn committed_root_geometry_rebuilds_dirty_entries_for_readers() {
        let mut state = state_for_tests();
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(93u32), ClientId::from_raw(8), 6));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 0, 0, 160, 120);
        }
        state.register_root_surface(root(&state, object_id));
        let surface = root(&state, object_id);

        {
            let surface_ref = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface_ref.set_root_position(45, 55);
        }
        state.mark_root_geometry_dirty(surface);

        let geometry = state
            .committed_root_geometry(surface)
            .expect("geometry should rebuild for dirty reader");

        assert_eq!(geometry.root_pos, (45, 55));
        assert_eq!(geometry.layout_rect_global, RectI::new(45, 55, 160, 120).unwrap());
        assert!(state.root_geometry_cache[&surface].get().is_fresh());
    }

    #[test]
    fn register_root_surface_prepopulates_geometry_cache_entry() {
        let mut state = state_for_tests();
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(94u32), ClientId::from_raw(9), 6));

        state.register_root_surface(root(&state, object_id));

        let surface = root(&state, object_id);
        assert!(state.root_geometry_cache.contains_key(&surface));
    }

    #[test]
    fn unregister_root_surface_without_workspace_clears_geometry_cache_entry() {
        let mut state = state_for_tests();
        let object_id = state.insert_object(WlSurface::new(
            WlSurfaceId::from(95u32),
            ClientId::from_raw(10),
            6,
        ));

        state.register_root_surface(root(&state, object_id));
        let surface = root(&state, object_id);
        state.root_surface_workspaces.remove(&surface);

        state.unregister_root_surface(surface);

        assert!(!state.root_geometry_cache.contains_key(&surface));
    }

    #[test]
    fn indexmap_stale_key_after_reuse_is_invalid() {
        let mut map = IndexMap::<ObjectId, u32>::default();
        let old_key = map.insert(10);

        assert_eq!(map.remove(old_key), Some(10));

        let new_key = map.insert(20);
        assert_eq!(new_key.index(), old_key.index());
        assert_ne!(new_key.generation(), old_key.generation());
        assert_eq!(map.try_get(old_key), None);
        assert!(!map.contains(old_key));
        assert_eq!(map.remove(old_key), None);
        assert_eq!(*map.get(new_key), 20);
    }

    #[test]
    fn output_layout_tracks_extents_and_lookup() {
        let mut outputs = IndexMap::<OutputId, Output>::default();
        let left_id = outputs.insert(Output {
            backend: OutputBackend::Drm { drm_id: DrmId::from(1usize), crtc_id: 1 },
            global_name: None,
            gamma_lut_size: 0,
            ctm_supported: false,
            external_ctm: None,
            vrr_capable: false,
            vrr_policy_enabled: false,
            vrr_enabled: false,
            tearing_active: false,
            vrr_range: None,
            gamma_control_object_id: None,
            x: -100,
            y: 20,
            physical_width: 0,
            physical_height: 0,
            scale: FractionalScale::ONE,
            transform: 0,
            make: String::new(),
            model: String::new(),
            name: "left".to_string(),
            description: String::new(),
            enabled: true,
            powered: true,
            current_mode: OutputMode { width: 100, height: 50, refresh_millihz: 60_000 },
            preferred_mode: None,
            drr_refresh_millihz: None,
            drr_stepped_down: false,
            color_description: stock_output_color(),
            management: Default::default(),
            mirror_of: None,
            active_supersample: None,
            scene_dirty_gen: Cell::new(1),
            last_scale_diagnostic: Cell::new(None),
        });
        let right_id = outputs.insert(Output {
            backend: OutputBackend::Drm { drm_id: DrmId::from(2usize), crtc_id: 2 },
            global_name: None,
            gamma_lut_size: 0,
            ctm_supported: false,
            external_ctm: None,
            vrr_capable: false,
            vrr_policy_enabled: false,
            vrr_enabled: false,
            tearing_active: false,
            vrr_range: None,
            gamma_control_object_id: None,
            x: 0,
            y: 0,
            physical_width: 0,
            physical_height: 0,
            scale: FractionalScale::ONE,
            transform: 0,
            make: String::new(),
            model: String::new(),
            name: "right".to_string(),
            description: String::new(),
            enabled: true,
            powered: true,
            current_mode: OutputMode { width: 120, height: 80, refresh_millihz: 60_000 },
            preferred_mode: None,
            drr_refresh_millihz: None,
            drr_stepped_down: false,
            color_description: stock_output_color(),
            management: Default::default(),
            mirror_of: None,
            active_supersample: None,
            scene_dirty_gen: Cell::new(1),
            last_scale_diagnostic: Cell::new(None),
        });
        let layout = OutputLayout::from_outputs(&outputs);
        assert_eq!(layout.extents(), RectI::from_extents(-100, 0, 120, 80));
        assert_eq!(layout.output_at(-50, 40), Some(left_id));
        assert_eq!(layout.output_at(10, 10), Some(right_id));
        assert_eq!(layout.output_at(1000, 1000), None);
    }

    #[test]
    fn output_layout_primary_output_prefers_overlap_then_hint() {
        let mut outputs = IndexMap::<OutputId, Output>::default();
        let first_id = outputs.insert(Output {
            backend: OutputBackend::Drm { drm_id: DrmId::from(1usize), crtc_id: 1 },
            global_name: None,
            gamma_lut_size: 0,
            ctm_supported: false,
            external_ctm: None,
            vrr_capable: false,
            vrr_policy_enabled: false,
            vrr_enabled: false,
            tearing_active: false,
            vrr_range: None,
            gamma_control_object_id: None,
            x: 0,
            y: 0,
            physical_width: 0,
            physical_height: 0,
            scale: FractionalScale::ONE,
            transform: 0,
            make: String::new(),
            model: String::new(),
            name: "first".to_string(),
            description: String::new(),
            enabled: true,
            powered: true,
            current_mode: OutputMode { width: 100, height: 100, refresh_millihz: 60_000 },
            preferred_mode: None,
            drr_refresh_millihz: None,
            drr_stepped_down: false,
            color_description: stock_output_color(),
            management: Default::default(),
            mirror_of: None,
            active_supersample: None,
            scene_dirty_gen: Cell::new(1),
            last_scale_diagnostic: Cell::new(None),
        });
        let second_id = outputs.insert(Output {
            backend: OutputBackend::Drm { drm_id: DrmId::from(2usize), crtc_id: 2 },
            global_name: None,
            gamma_lut_size: 0,
            ctm_supported: false,
            external_ctm: None,
            vrr_capable: false,
            vrr_policy_enabled: false,
            vrr_enabled: false,
            tearing_active: false,
            vrr_range: None,
            gamma_control_object_id: None,
            x: 100,
            y: 0,
            physical_width: 0,
            physical_height: 0,
            scale: FractionalScale::ONE,
            transform: 0,
            make: String::new(),
            model: String::new(),
            name: "second".to_string(),
            description: String::new(),
            enabled: true,
            powered: true,
            current_mode: OutputMode { width: 100, height: 100, refresh_millihz: 60_000 },
            preferred_mode: None,
            drr_refresh_millihz: None,
            drr_stepped_down: false,
            color_description: stock_output_color(),
            management: Default::default(),
            mirror_of: None,
            active_supersample: None,
            scene_dirty_gen: Cell::new(1),
            last_scale_diagnostic: Cell::new(None),
        });
        let layout = OutputLayout::from_outputs(&outputs);
        let even_split = RectI::new(50, 0, 100, 100).unwrap();
        assert_eq!(layout.primary_output_for_rect(even_split, Some(second_id)), Some(second_id));
        let mostly_first = RectI::new(10, 0, 120, 100).unwrap();
        assert_eq!(layout.primary_output_for_rect(mostly_first, Some(second_id)), Some(first_id));
    }

    #[test]
    fn output_layout_clamps_points_to_nearest_output_region() {
        let mut outputs = IndexMap::<OutputId, Output>::default();
        outputs.insert(Output {
            backend: OutputBackend::Drm { drm_id: DrmId::from(1usize), crtc_id: 1 },
            global_name: None,
            gamma_lut_size: 0,
            ctm_supported: false,
            external_ctm: None,
            vrr_capable: false,
            vrr_policy_enabled: false,
            vrr_enabled: false,
            tearing_active: false,
            vrr_range: None,
            gamma_control_object_id: None,
            x: 0,
            y: 0,
            physical_width: 0,
            physical_height: 0,
            scale: FractionalScale::ONE,
            transform: 0,
            make: String::new(),
            model: String::new(),
            name: "left".to_string(),
            description: String::new(),
            enabled: true,
            powered: true,
            current_mode: OutputMode { width: 100, height: 100, refresh_millihz: 60_000 },
            preferred_mode: None,
            drr_refresh_millihz: None,
            drr_stepped_down: false,
            color_description: stock_output_color(),
            management: Default::default(),
            mirror_of: None,
            active_supersample: None,
            scene_dirty_gen: Cell::new(1),
            last_scale_diagnostic: Cell::new(None),
        });
        let right_id = outputs.insert(Output {
            backend: OutputBackend::Drm { drm_id: DrmId::from(2usize), crtc_id: 2 },
            global_name: None,
            gamma_lut_size: 0,
            ctm_supported: false,
            external_ctm: None,
            vrr_capable: false,
            vrr_policy_enabled: false,
            vrr_enabled: false,
            tearing_active: false,
            vrr_range: None,
            gamma_control_object_id: None,
            x: 200,
            y: 0,
            physical_width: 0,
            physical_height: 0,
            scale: FractionalScale::ONE,
            transform: 0,
            make: String::new(),
            model: String::new(),
            name: "right".to_string(),
            description: String::new(),
            enabled: true,
            powered: true,
            current_mode: OutputMode { width: 100, height: 100, refresh_millihz: 60_000 },
            preferred_mode: None,
            drr_refresh_millihz: None,
            drr_stepped_down: false,
            color_description: stock_output_color(),
            management: Default::default(),
            mirror_of: None,
            active_supersample: None,
            scene_dirty_gen: Cell::new(1),
            last_scale_diagnostic: Cell::new(None),
        });
        let layout = OutputLayout::from_outputs(&outputs);
        assert_eq!(layout.nearest_point(150, 10), Some((right_id, (200, 10))));
        assert_eq!(layout.nearest_point(250, 50), Some((right_id, (250, 50))));
    }

    #[test]
    fn zero_size_output_is_left_out_of_pointer_clamping() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            0,
            0,
        ));

        assert!(state.output_layout().is_empty());
        assert_eq!(state.clamp_point_to_outputs(10, 10), None);
        assert_eq!(state.primary_output_for_rect(RectI::new(0, 0, 80, 40).unwrap(), None), None);
        // The enabled output remains the stored fallback, without clamping into it.
        assert_eq!(state.active_output_id(), Some(output_id));

        let mut outputs = IndexMap::<OutputId, Output>::default();
        outputs.insert(Output {
            backend: OutputBackend::Drm { drm_id: DrmId::from(1usize), crtc_id: 1 },
            global_name: None,
            gamma_lut_size: 0,
            ctm_supported: false,
            external_ctm: None,
            vrr_capable: false,
            vrr_policy_enabled: false,
            vrr_enabled: false,
            tearing_active: false,
            vrr_range: None,
            gamma_control_object_id: None,
            x: 0,
            y: 0,
            physical_width: 0,
            physical_height: 0,
            scale: FractionalScale::ONE,
            transform: 0,
            make: String::new(),
            model: String::new(),
            name: "blank".to_string(),
            description: String::new(),
            enabled: true,
            powered: true,
            current_mode: OutputMode { width: 0, height: 0, refresh_millihz: 0 },
            preferred_mode: None,
            drr_refresh_millihz: None,
            drr_stepped_down: false,
            color_description: stock_output_color(),
            management: Default::default(),
            mirror_of: None,
            active_supersample: None,
            scene_dirty_gen: Cell::new(1),
            last_scale_diagnostic: Cell::new(None),
        });
        let real_id = outputs.insert(Output {
            backend: OutputBackend::Drm { drm_id: DrmId::from(1usize), crtc_id: 2 },
            global_name: None,
            gamma_lut_size: 0,
            ctm_supported: false,
            external_ctm: None,
            vrr_capable: false,
            vrr_policy_enabled: false,
            vrr_enabled: false,
            tearing_active: false,
            vrr_range: None,
            gamma_control_object_id: None,
            x: 0,
            y: 0,
            physical_width: 0,
            physical_height: 0,
            scale: FractionalScale::ONE,
            transform: 0,
            make: String::new(),
            model: String::new(),
            name: "real".to_string(),
            description: String::new(),
            enabled: true,
            powered: true,
            current_mode: OutputMode { width: 100, height: 80, refresh_millihz: 60_000 },
            preferred_mode: None,
            drr_refresh_millihz: None,
            drr_stepped_down: false,
            color_description: stock_output_color(),
            management: Default::default(),
            mirror_of: None,
            active_supersample: None,
            scene_dirty_gen: Cell::new(1),
            last_scale_diagnostic: Cell::new(None),
        });
        let layout = OutputLayout::from_outputs(&outputs);
        assert_eq!(layout.entries().len(), 1);
        assert_eq!(layout.nearest_point(-4, 200), Some((real_id, (0, 79))));
    }

    #[test]
    fn published_output_state_changes_with_the_mode() {
        let mut output = test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            100,
            80,
        );
        let before = output.published_state();
        output.global_name = Some(crate::globals::GlobalName::from_raw(4));
        assert_eq!(output.published_state(), before);
        output.current_mode.width += 1;
        assert_ne!(output.published_state(), before);
    }

    #[test]
    fn output_supersample_candidate_size_only_for_fractional_between_one_and_two() {
        let mut output = test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            3840,
            2160,
        );
        output.scale = FractionalScale::ONE;
        assert_eq!(output.supersample_candidate_size(), None);

        output.scale = FractionalScale::TWO;
        assert_eq!(output.supersample_candidate_size(), None);

        output.scale = FractionalScale::try_from_f64(2.5).unwrap();
        assert_eq!(output.supersample_candidate_size(), None);

        output.scale = FractionalScale::ONE_POINT_FIVE;
        assert_eq!(output.supersample_candidate_size(), Some((5120, 2880)));

        output.scale = FractionalScale::try_from_f64(1.25).unwrap();
        assert_eq!(output.supersample_candidate_size(), Some((6144, 3456)));

        // Uses unrotated panel orientation even when output transform rotates logical layout.
        output.transform = 1;
        assert_eq!(output.supersample_candidate_size(), Some((6144, 3456)));

        output.current_mode.width = 0;
        assert_eq!(output.supersample_candidate_size(), None);
    }

    #[test]
    fn output_render_scale_reports_two_when_supersampled_and_preserves_logical_size() {
        let mut state = state_for_tests();
        let output = test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            3840,
            2160,
        );
        let output_id = state.insert_output(output);
        state.outputs.try_get_mut(output_id).unwrap().scale = FractionalScale::ONE_POINT_FIVE;

        let initial_published = state.outputs.try_get(output_id).unwrap().published_state();
        assert_eq!(
            state.outputs.try_get(output_id).unwrap().render_scale(),
            FractionalScale::ONE_POINT_FIVE
        );
        assert_eq!(state.outputs.try_get(output_id).unwrap().logical_size(), (2560, 1440));

        let active = ActiveSupersample {
            mode: ActiveSupersampleMode::HwKms,
            render_width: 5120,
            render_height: 2880,
        };
        assert!(state.set_output_active_supersample(output_id, Some(active)));
        assert!(!state.set_output_active_supersample(output_id, Some(active)));

        let updated = state.outputs.try_get(output_id).unwrap();
        assert_eq!(updated.render_scale(), FractionalScale::TWO);
        assert_eq!(updated.logical_size(), (2560, 1440));
        assert_ne!(updated.published_state(), initial_published);

        assert!(state.set_output_active_supersample(output_id, None));
        let reverted = state.outputs.try_get(output_id).unwrap();
        assert_eq!(reverted.render_scale(), FractionalScale::ONE_POINT_FIVE);
        assert_eq!(reverted.published_state(), initial_published);
    }

    #[test]
    fn output_supersample_ipc_label_formats_hw_kms_and_gpu_2pass() {
        let mut output = test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            3840,
            2160,
        );
        assert_eq!(output.supersample_ipc_label(), None);

        output.active_supersample = Some(ActiveSupersample {
            mode: ActiveSupersampleMode::HwKms,
            render_width: 5120,
            render_height: 2880,
        });
        assert_eq!(
            output.supersample_ipc_label().as_deref(),
            Some("hw-kms (5120x2880 -> 3840x2160)")
        );

        output.active_supersample = Some(ActiveSupersample {
            mode: ActiveSupersampleMode::GpuTwoPass,
            render_width: 5120,
            render_height: 2880,
        });
        assert_eq!(
            output.supersample_ipc_label().as_deref(),
            Some("gpu-2pass (5120x2880 -> 3840x2160)")
        );
    }

    #[test]
    fn refresh_without_a_drm_backend_reports_no_changes() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(7usize));
        state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 80));
        assert!(state.refresh_outputs_for_backend(backend).is_empty());
    }

    #[test]
    fn active_output_prefers_pointer_location_over_stored_fallback() {
        let mut state = state_for_tests();
        let left = state.insert_output(test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            100,
            100,
        ));
        let right = state.insert_output(test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(1usize)),
            2,
            100,
            0,
            100,
            100,
        ));

        assert_eq!(state.active_output, Some(left));
        assert_eq!(state.active_output_id(), Some(left));

        state.outputs.try_get_mut(left).unwrap().x = -200;
        state.outputs.try_get_mut(right).unwrap().x = 0;

        assert_eq!(state.active_output_id(), Some(right));
    }

    #[test]
    fn output_for_surface_falls_back_to_current_output_without_bounds() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            100,
            100,
        ));
        let surface_object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(1), ClientId::from_raw(2), 6));
        let surface_resolved = crate::clients::Resolved::new(
            ClientId::from_raw(2),
            WlSurfaceId::from(1),
            surface_object_id,
        );
        let surface = state
            .objects
            .try_ref_object::<WlSurface>(surface_object_id)
            .unwrap();

        assert_eq!(state.output_id_for_surface_object(surface_resolved, surface), Some(output_id));
    }

    fn state_with_output_scales(mode: XwaylandScalingMode, scales: &[f64]) -> State {
        let mut state = state_for_tests();
        state.config.xwayland.scaling_mode = mode;
        for (index, scale) in scales.iter().enumerate() {
            let mut output = test_output_with_crtc_name(
                BackendOutputRef::new(DrmId::from(1usize)),
                index as u32 + 1,
                0,
                0,
                1280,
                720,
            );
            output.scale = FractionalScale::try_from_f64(*scale).unwrap();
            state.outputs.insert(output);
        }
        state
    }

    #[test]
    fn refresh_xwayland_wire_scale_follows_the_mode_and_output_scales() {
        let downscaled = XwaylandScalingMode::Downscaled;
        let default = XwaylandScalingMode::Default;
        let cases: &[(XwaylandScalingMode, &[f64], Option<WireScale>)] = &[
            (default, &[2.0], None),
            (downscaled, &[], None),
            (downscaled, &[1.0], None),
            (downscaled, &[1.25], Some(WireScale::new(2))),
            (downscaled, &[1.0, 2.0], Some(WireScale::new(2))),
            (downscaled, &[1.5, 3.0], Some(WireScale::new(3))),
        ];
        for (mode, scales, expected) in cases {
            let mut state = state_with_output_scales(*mode, scales);
            assert_eq!(state.xwayland_wire_scale, WireScale::ONE);
            assert_eq!(state.refresh_xwayland_wire_scale(), *expected);
            assert_eq!(state.xwayland_wire_scale, expected.unwrap_or(WireScale::ONE));
        }
    }

    #[test]
    fn refresh_xwayland_wire_scale_returns_none_when_unchanged() {
        let mut state = state_with_output_scales(XwaylandScalingMode::Downscaled, &[2.0]);
        assert_eq!(state.refresh_xwayland_wire_scale(), Some(WireScale::new(2)));
        assert_eq!(state.refresh_xwayland_wire_scale(), None);

        state.config.xwayland.scaling_mode = XwaylandScalingMode::Default;
        assert_eq!(state.refresh_xwayland_wire_scale(), Some(WireScale::ONE));
        assert_eq!(state.refresh_xwayland_wire_scale(), None);

        state.config.xwayland.scaling_mode = XwaylandScalingMode::Downscaled;
        assert_eq!(state.refresh_xwayland_wire_scale(), Some(WireScale::new(2)));

        let mut highest = test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(1usize)),
            2,
            1280,
            0,
            1280,
            720,
        );
        highest.scale = FractionalScale::try_from_f64(3.0).unwrap();
        state.outputs.insert(highest);
        assert_eq!(state.refresh_xwayland_wire_scale(), Some(WireScale::new(3)));
        assert_eq!(state.xwayland_wire_scale, WireScale::new(3));
    }

    #[test]
    fn refresh_xwayland_wire_scale_counts_only_enabled_outputs() {
        let mut state = state_with_output_scales(XwaylandScalingMode::Downscaled, &[1.0]);
        let mut disabled = test_output_with_crtc_name(
            BackendOutputRef::new(DrmId::from(1usize)),
            2,
            1280,
            0,
            1280,
            720,
        );
        disabled.scale = FractionalScale::try_from_f64(3.0).unwrap();
        disabled.enabled = false;
        state.outputs.insert(disabled);
        assert_eq!(state.refresh_xwayland_wire_scale(), None);
        assert_eq!(state.xwayland_wire_scale, WireScale::ONE);

        let output_id = state.outputs.iter().nth(1).map(|(id, _)| id).unwrap();
        state.outputs.try_get_mut(output_id).unwrap().enabled = true;
        assert_eq!(state.refresh_xwayland_wire_scale(), Some(WireScale::new(3)));
        assert_eq!(state.xwayland_wire_scale, WireScale::new(3));
    }

    #[test]
    fn insert_output_creates_workspace_group_and_default_workspace() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));

        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let group = state.workspace_groups.try_get(group_id).unwrap();
        let workspace = state.workspaces.try_get(workspace_id).unwrap();

        assert_eq!(group.active_workspace, Some(workspace_id));
        assert_eq!(group.workspaces.len(), super::INITIAL_WORKSPACES_PER_OUTPUT);
        assert_eq!(group.workspaces[0], workspace_id);
        assert_eq!(workspace.group, Some(group_id));
        assert_eq!(workspace.name, "1");
        assert_eq!(workspace.coordinates, vec![1]);
        let last = state
            .workspaces
            .try_get(*group.workspaces.last().unwrap())
            .unwrap();
        assert_eq!(last.name, super::INITIAL_WORKSPACES_PER_OUTPUT.to_string());
        assert_eq!(last.coordinates, vec![super::INITIAL_WORKSPACES_PER_OUTPUT as u32]);
    }

    #[test]
    fn root_surface_visibility_tracks_active_workspace() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let first_workspace = state.active_workspace_for_output(output_id).unwrap();
        let second_workspace = state.create_workspace(Some(group_id), Some("2".to_string()));

        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(10u32), ClientId::from_raw(1), 6));
        state.register_root_surface(root(&state, object_id));
        state.assign_root_surface_to_workspace(root(&state, object_id), second_workspace);

        assert!(!crate::scene::visibility::root_is_globally_visible(
            &state,
            root(&state, object_id),
        ));
        assert!(state.activate_workspace(second_workspace));
        assert!(crate::scene::visibility::root_is_globally_visible(
            &state,
            root(&state, object_id),
        ));
        assert!(!state.workspace_is_active(first_workspace));
    }

    #[test]
    fn a_registered_root_gains_managed_state_when_it_becomes_a_window() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();

        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(12u32), ClientId::from_raw(3), 6));
        state.register_root_surface(root(&state, object_id));
        assert_eq!(state.root_surface_workspace(root(&state, object_id)), Some(workspace_id));
        assert!(state
            .managed_root_surface_state(root(&state, object_id))
            .is_none());
        let managed_object_id = root(&state, object_id);
        crate::test_support::insert_window(&mut state, managed_object_id);

        let managed = state
            .managed_root_surface_state(root(&state, object_id))
            .unwrap();
        assert_eq!(managed.workspace_id, workspace_id);
        assert_eq!(managed.mode, ManagedWindowMode::Tiled);
        assert!(!managed.fullscreen);
        assert!(!managed.restore_floating_state_on_next_configure);

        assert!(state.set_root_surface_floating(root(&state, object_id), true));
        assert_eq!(
            state
                .managed_root_surface_state(root(&state, object_id))
                .unwrap()
                .mode,
            ManagedWindowMode::Floating
        );
    }

    #[test]
    fn xdg_decoration_mode_follows_whether_the_client_negotiates() {
        let state = state_for_tests();

        assert_eq!(
            state.xdg_decoration_mode_for_surface(false),
            ToplevelDecorationMode::ClientSide
        );
        assert_eq!(state.xdg_decoration_mode_for_surface(true), ToplevelDecorationMode::ServerSide);
    }

    #[test]
    fn floating_mode_restores_remembered_floating_state_when_reenabled() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let _workspace_id = state.active_workspace_for_output(output_id).unwrap();

        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(15u32), ClientId::from_raw(6), 6));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 20, 30, 120, 90);
        }
        state.register_root_surface(root(&state, object_id));
        let managed_object_id = root(&state, object_id);
        crate::test_support::insert_window(&mut state, managed_object_id);

        assert!(state.set_root_surface_floating(root(&state, object_id), true));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.set_root_position(250, 180);
        }
        state.mark_root_geometry_dirty(root(&state, object_id));
        let _ = state.committed_root_geometry(root(&state, object_id));

        assert!(state.set_root_surface_floating(root(&state, object_id), false));
        assert_eq!(
            state
                .managed_root_surface_state(root(&state, object_id))
                .unwrap()
                .remembered_floating_state,
            Some(RememberedFloatingState {
                root_pos: (250, 180),
                configure_size: (120, 90),
                layout_rect: RectI { x: 250, y: 180, width: 120, height: 90 },
            })
        );

        assert!(state.set_root_surface_floating(root(&state, object_id), true));
        let surface = state
            .objects
            .try_ref_object::<WlSurface>(object_id)
            .unwrap();
        assert_eq!(surface.root_position(), (250, 180));
        assert_eq!(
            state
                .managed_root_surface_state(root(&state, object_id))
                .unwrap()
                .restore_floating_state_on_next_configure,
            true
        );
    }

    #[test]
    fn fullscreen_state_is_workspace_scoped_and_replaced_cleanly() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();

        let first_object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(13u32), ClientId::from_raw(4), 6));
        let second_object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(14u32), ClientId::from_raw(5), 6));
        state.register_root_surface(root(&state, first_object_id));
        state.register_root_surface(root(&state, second_object_id));
        let managed_first_object_id = root(&state, first_object_id);
        crate::test_support::insert_window(&mut state, managed_first_object_id);
        let managed_second_object_id = root(&state, second_object_id);
        crate::test_support::insert_window(&mut state, managed_second_object_id);
        assert_eq!(state.root_surface_workspace(root(&state, first_object_id)), Some(workspace_id));
        assert_eq!(
            state.root_surface_workspace(root(&state, second_object_id)),
            Some(workspace_id)
        );

        assert!(state.set_root_surface_fullscreen(root(&state, first_object_id), true));
        assert!(
            state
                .managed_root_surface_state(root(&state, first_object_id))
                .unwrap()
                .fullscreen
        );
        assert!(
            !state
                .managed_root_surface_state(root(&state, second_object_id))
                .unwrap()
                .fullscreen
        );

        assert!(state.set_root_surface_fullscreen(root(&state, second_object_id), true));
        assert!(
            !state
                .managed_root_surface_state(root(&state, first_object_id))
                .unwrap()
                .fullscreen
        );
        assert!(
            state
                .managed_root_surface_state(root(&state, second_object_id))
                .unwrap()
                .fullscreen
        );
    }

    #[test]
    fn fullscreen_round_trip_restores_floating_rect() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let _workspace_id = state.active_workspace_for_output(output_id).unwrap();

        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(18u32), ClientId::from_raw(9), 6));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 30, 40, 160, 120);
        }
        state.register_root_surface(root(&state, object_id));
        let managed_object_id = root(&state, object_id);
        crate::test_support::insert_window(&mut state, managed_object_id);
        assert!(state.set_root_surface_floating(root(&state, object_id), true));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.set_root_position(320, 240);
        }
        state.mark_root_geometry_dirty(root(&state, object_id));
        let _ = state.committed_root_geometry(root(&state, object_id));

        let floating_rect = state
            .committed_root_geometry(root(&state, object_id))
            .unwrap()
            .layout_rect_global;
        assert!(state.set_root_surface_fullscreen(root(&state, object_id), true));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 0, 0, 1280, 720);
        }
        state.mark_root_geometry_dirty(root(&state, object_id));
        assert!(state.set_root_surface_fullscreen(root(&state, object_id), false));

        let surface = state
            .objects
            .try_ref_object::<WlSurface>(object_id)
            .unwrap();
        assert_eq!(surface.root_position(), (320, 240));
        assert_eq!(
            state
                .managed_root_surface_state(root(&state, object_id))
                .unwrap()
                .geometry_animation
                .goal_rect(),
            Some(floating_rect)
        );
        assert!(
            state
                .managed_root_surface_state(root(&state, object_id))
                .unwrap()
                .restore_floating_state_on_next_configure
        );
        state.take_scheduled_floating_restore_state(root(&state, object_id));
        state.relayout_dirty_workspaces();
        assert_eq!(
            state
                .managed_root_surface_state(root(&state, object_id))
                .unwrap()
                .geometry_animation
                .goal_rect(),
            Some(floating_rect)
        );
    }

    #[test]
    fn remembered_floating_state_uses_root_pos_and_configure_size() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let _workspace_id = state.active_workspace_for_output(output_id).unwrap();

        let object_id = state.insert_object(WlSurface::new(
            WlSurfaceId::from(19u32),
            ClientId::from_raw(10),
            6,
        ));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(1usize), 20, 30, 120, 90);
        }
        state.register_root_surface(root(&state, object_id));
        let root_surface = root(&state, object_id);
        crate::test_support::insert_window(&mut state, root_surface);
        state.root_geometry_cache.insert(
            root_surface,
            Cell::new(RootGeometryCacheEntry {
                geometry: Some(crate::root_geometry::CommittedRootGeometry {
                    layout_rect_global: RectI { x: 40, y: 50, width: 120, height: 90 },
                    root_pos: (40, 50),
                    surface_bounds_local: Some(RectI { x: 0, y: 0, width: 120, height: 90 }),
                    logical_window_local: Some(RectI { x: 10, y: 10, width: 100, height: 70 }),
                    decoration_mode: None,
                    decoration_insets: DecorationInsets::default(),
                    tiled_edges: 0,
                    fullscreen: false,
                }),
                dirty: false,
                revision: 0,
                built_from_revision: 0,
            }),
        );
        state.managed_window_mut(root_surface).unwrap().mode = ManagedWindowMode::Floating;

        assert!(state.set_root_surface_floating(root_surface, false));
        assert_eq!(
            state
                .managed_root_surface_state(root_surface)
                .unwrap()
                .remembered_floating_state,
            Some(RememberedFloatingState {
                root_pos: (40, 50),
                configure_size: (120, 90),
                layout_rect: RectI { x: 40, y: 50, width: 120, height: 90 },
            })
        );
    }

    fn floating_frame_fixture() -> (State, Resolved<WlSurfaceId>, WindowId) {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let _output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let object_id = state.insert_object(WlSurface::new(
            WlSurfaceId::from(19u32),
            ClientId::from_raw(10),
            6,
        ));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(1usize), 0, 0, 120, 100);
        }
        state.register_root_surface(root(&state, object_id));
        let root_surface = root(&state, object_id);
        let window = crate::test_support::insert_window(&mut state, root_surface);
        state.managed_window_mut(root_surface).unwrap().mode = ManagedWindowMode::Floating;
        (state, root_surface, window)
    }

    fn build_floating_geometry(
        state: &State,
        root_surface: Resolved<WlSurfaceId>,
        explicit_window_geometry: RectI,
    ) -> crate::root_geometry::CommittedRootGeometry {
        let overrides = crate::root_geometry::GeometryBuildOverrides {
            explicit_window_geometry: Some(explicit_window_geometry),
            decoration_insets: Some(DecorationInsets { top: 3, right: 2, bottom: 3, left: 2 }),
            ..Default::default()
        };
        crate::root_geometry::build_committed_root_geometry(
            state,
            root_surface,
            root_surface.try_ref(state).unwrap(),
            None,
            overrides,
        )
        .unwrap()
    }

    #[test]
    fn a_floating_frame_origin_places_the_frame_and_derives_the_root() {
        let (mut state, root_surface, _window) = floating_frame_fixture();
        state
            .managed_window_mut(root_surface)
            .unwrap()
            .floating_frame_origin = Some((300, 200));

        let geometry = build_floating_geometry(
            &state,
            root_surface,
            RectI { x: 20, y: 20, width: 80, height: 60 },
        );

        assert_eq!(geometry.layout_rect_global, RectI { x: 300, y: 200, width: 84, height: 66 });
        assert_eq!(geometry.root_pos, (282, 183));
        assert_eq!(
            geometry.logical_window_local,
            Some(RectI { x: 20, y: 20, width: 80, height: 60 })
        );
    }

    #[test]
    fn the_frame_origin_survives_a_window_geometry_offset_change() {
        let (mut state, root_surface, _window) = floating_frame_fixture();
        state
            .managed_window_mut(root_surface)
            .unwrap()
            .floating_frame_origin = Some((300, 200));

        let shadowed = build_floating_geometry(
            &state,
            root_surface,
            RectI { x: 20, y: 20, width: 80, height: 60 },
        );
        let shadow_dropped = build_floating_geometry(
            &state,
            root_surface,
            RectI { x: 0, y: 0, width: 80, height: 60 },
        );

        assert_eq!(shadowed.layout_rect_global, shadow_dropped.layout_rect_global);
        assert_eq!(shadow_dropped.root_pos, (302, 203));
    }

    #[test]
    fn without_a_frame_origin_the_root_position_is_kept() {
        let (state, root_surface, _window) = floating_frame_fixture();

        let geometry = build_floating_geometry(
            &state,
            root_surface,
            RectI { x: 20, y: 20, width: 80, height: 60 },
        );

        assert_eq!(geometry.root_pos, root_surface.try_ref(&state).unwrap().root_position());
    }

    #[test]
    fn a_root_without_an_xdg_role_never_adopts_a_frame_origin() {
        let (mut state, root_surface, _window) = floating_frame_fixture();

        assert!(!state.sync_floating_root_position(root_surface));
        assert_eq!(
            state
                .managed_window(root_surface)
                .unwrap()
                .floating_frame_origin,
            None
        );
    }

    #[test]
    fn leaving_floating_clears_the_frame_origin() {
        let (mut state, root_surface, window) = floating_frame_fixture();
        state
            .managed_window_mut(root_surface)
            .unwrap()
            .floating_frame_origin = Some((1, 2));

        assert!(state.set_window_floating(window, false));

        assert_eq!(
            state
                .managed_window(root_surface)
                .unwrap()
                .floating_frame_origin,
            None
        );
    }

    #[test]
    fn translating_a_root_without_a_frame_origin_moves_the_surface() {
        let (mut state, root_surface, _window) = floating_frame_fixture();
        {
            let surface = root_surface.try_ref_mut(&mut state).unwrap();
            surface.set_root_position(10, 20);
        }

        assert!(state.translate_root_surface(root_surface, 5, -3));

        assert_eq!(root_surface.try_ref(&state).unwrap().root_position(), (15, 17));
    }

    #[test]
    fn a_surface_without_an_xdg_role_is_not_frame_positioned() {
        let (mut state, root_surface, _window) = floating_frame_fixture();
        state
            .managed_window_mut(root_surface)
            .unwrap()
            .floating_frame_origin = Some((0, 0));

        assert!(!state.is_frame_positioned_root(root_surface));
        assert!(state.set_root_surface_position(root_surface, (40, 50)));

        assert_eq!(root_surface.try_ref(&state).unwrap().root_position(), (40, 50));
    }

    #[test]
    fn moving_workspace_between_outputs_translates_assigned_root_surfaces() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left_output =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right_output =
            state.insert_output(test_output_with_crtc_name(backend, 2, 200, 0, 100, 100));
        let left_workspace = state.active_workspace_for_output(left_output).unwrap();
        let right_group = state.workspace_group_for_output(right_output).unwrap();

        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(11u32), ClientId::from_raw(2), 6));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 10, 20, 50, 50);
        }
        state.register_root_surface(root(&state, object_id));
        state.assign_root_surface_to_workspace(root(&state, object_id), left_workspace);

        state.move_workspace_to_group_output(left_workspace, right_group);

        let surface = state
            .objects
            .try_ref_object::<WlSurface>(object_id)
            .unwrap();
        assert_eq!(surface.root_position(), (210, 20));
        assert_eq!(state.workspace_output_id(left_workspace), Some(right_output));
    }

    #[test]
    fn moving_workspace_between_outputs_translates_stored_floating_rects() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left_output =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right_output =
            state.insert_output(test_output_with_crtc_name(backend, 2, 200, 0, 100, 100));
        let left_workspace = state.active_workspace_for_output(left_output).unwrap();
        let right_group = state.workspace_group_for_output(right_output).unwrap();

        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(16u32), ClientId::from_raw(7), 6));
        state.register_root_surface(root(&state, object_id));
        let managed_object_id = root(&state, object_id);
        crate::test_support::insert_window(&mut state, managed_object_id);
        state.assign_root_surface_to_workspace(root(&state, object_id), left_workspace);
        let surface = root(&state, object_id);
        state
            .managed_window_mut(surface)
            .unwrap()
            .remembered_floating_state = Some(RememberedFloatingState {
            root_pos: (10, 20),
            configure_size: (50, 50),
            layout_rect: RectI { x: 10, y: 20, width: 50, height: 50 },
        });

        state.move_workspace_to_group_output(left_workspace, right_group);

        assert_eq!(
            state
                .managed_root_surface_state(root(&state, object_id))
                .unwrap()
                .remembered_floating_state,
            Some(RememberedFloatingState {
                root_pos: (210, 20),
                configure_size: (50, 50),
                layout_rect: RectI { x: 210, y: 20, width: 50, height: 50 },
            })
        );
    }

    #[test]
    fn moving_workspace_between_outputs_keeps_scheduled_floating_restore() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left_output =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right_output =
            state.insert_output(test_output_with_crtc_name(backend, 2, 200, 0, 100, 100));
        let left_workspace = state.active_workspace_for_output(left_output).unwrap();
        let right_group = state.workspace_group_for_output(right_output).unwrap();

        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(17u32), ClientId::from_raw(8), 6));
        state.register_root_surface(root(&state, object_id));
        let managed_object_id = root(&state, object_id);
        crate::test_support::insert_window(&mut state, managed_object_id);
        state.assign_root_surface_to_workspace(root(&state, object_id), left_workspace);
        let surface = root(&state, object_id);
        state
            .managed_window_mut(surface)
            .unwrap()
            .remembered_floating_state = Some(RememberedFloatingState {
            root_pos: (10, 20),
            configure_size: (50, 50),
            layout_rect: RectI { x: 10, y: 20, width: 50, height: 50 },
        });
        state
            .managed_window_mut(surface)
            .unwrap()
            .restore_floating_state_on_next_configure = true;

        state.move_workspace_to_group_output(left_workspace, right_group);

        assert_eq!(
            state
                .managed_root_surface_state(root(&state, object_id))
                .unwrap()
                .remembered_floating_state,
            Some(RememberedFloatingState {
                root_pos: (210, 20),
                configure_size: (50, 50),
                layout_rect: RectI { x: 210, y: 20, width: 50, height: 50 },
            })
        );
        assert!(
            state
                .managed_root_surface_state(root(&state, object_id))
                .unwrap()
                .restore_floating_state_on_next_configure
        );
    }

    #[test]
    fn create_workspace_with_missing_group_stays_unassigned() {
        let mut state = state_for_tests();

        let workspace_id = state.create_workspace(Some(WorkspaceGroupId::from(999usize)), None);
        let workspace = state.workspaces.try_get(workspace_id).unwrap();

        assert_eq!(workspace.group, None);
        assert!(workspace.coordinates.is_empty());
    }

    #[test]
    fn assign_workspace_to_missing_group_is_rejected() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let original_group = state.workspaces.try_get(workspace_id).unwrap().group;

        assert!(
            !state.assign_workspace_to_group(workspace_id, Some(WorkspaceGroupId::from(999usize)))
        );
        assert_eq!(state.workspaces.try_get(workspace_id).unwrap().group, original_group);
    }

    #[test]
    fn unassigning_workspace_clears_coordinates() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();

        assert_eq!(state.workspaces.try_get(workspace_id).unwrap().coordinates, vec![1]);
        assert!(state.assign_workspace_to_group(workspace_id, None));

        let workspace = state.workspaces.try_get(workspace_id).unwrap();
        assert_eq!(workspace.group, None);
        assert!(workspace.coordinates.is_empty());
    }

    fn urgent_workspaces(state: &mut State) -> (WorkspaceId, WorkspaceId, WorkspaceId) {
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let workspaces = state.workspace_groups[group_id].workspaces.clone();
        (workspaces[0], workspaces[1], workspaces[2])
    }

    fn urgent_window(state: &mut State, raw: u32) -> WindowId {
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(raw), ClientId::from_raw(1), 6));
        let surface = root(state, object_id);
        state.register_root_surface(surface);
        crate::test_support::insert_window(state, surface)
    }

    #[test]
    fn set_window_urgent_reports_whether_the_flag_changed() {
        let mut state = state_for_tests();
        let _ = urgent_workspaces(&mut state);
        let window = urgent_window(&mut state, 40);

        assert!(!state.set_window_urgent(WindowId::for_tests(999), true));
        assert!(state.set_window_urgent(window, true));
        assert!(!state.set_window_urgent(window, true));
        assert!(state.set_window_urgent(window, false));
        assert!(!state.set_window_urgent(window, false));
        assert!(!state.managed_window_state(window).unwrap().urgent);
    }

    #[test]
    fn workspace_is_urgent_when_any_of_its_windows_is() {
        let mut state = state_for_tests();
        let (active, _, _) = urgent_workspaces(&mut state);
        let first = urgent_window(&mut state, 41);
        let second = urgent_window(&mut state, 42);

        assert!(!state.workspace_is_urgent(active));
        assert!(state.set_window_urgent(first, true));
        assert!(state.workspace_is_urgent(active));
        assert!(state.set_window_urgent(second, true));
        assert!(state.set_window_urgent(first, false));
        assert!(state.workspace_is_urgent(active));
        assert!(state.set_window_urgent(second, false));
        assert!(!state.workspace_is_urgent(active));
    }

    #[test]
    fn destroying_a_window_drops_its_urgency() {
        let mut state = state_for_tests();
        let (active, _, _) = urgent_workspaces(&mut state);
        let window = urgent_window(&mut state, 43);
        assert!(state.set_window_urgent(window, true));

        state.destroy_window(window);

        assert!(state.managed_window_state(window).is_none());
        assert!(!state.workspace_is_urgent(active));
    }

    #[test]
    fn moving_a_window_onto_the_active_workspace_clears_urgency() {
        let mut state = state_for_tests();
        let (active, inactive, other_inactive) = urgent_workspaces(&mut state);
        let window = urgent_window(&mut state, 44);
        assert!(state.assign_window_to_workspace(window, inactive));
        assert!(state.set_window_urgent(window, true));

        assert!(state.assign_window_to_workspace(window, other_inactive));
        assert!(state.managed_window_state(window).unwrap().urgent);
        assert!(state.workspace_is_urgent(other_inactive));

        assert!(state.assign_window_to_workspace(window, active));
        assert!(!state.managed_window_state(window).unwrap().urgent);
        assert!(!state.workspace_is_urgent(active));
        assert!(!state.workspace_is_urgent(other_inactive));
    }

    #[test]
    fn activating_a_workspace_clears_only_its_focused_window() {
        let mut state = state_for_tests();
        let (_active, inactive, _) = urgent_workspaces(&mut state);
        let focused = urgent_window(&mut state, 45);
        let other = urgent_window(&mut state, 46);
        let focused_surface = state.window_root_surface(focused).unwrap();
        assert!(state.assign_window_to_workspace(focused, inactive));
        assert!(state.assign_window_to_workspace(other, inactive));
        assert!(state.set_window_urgent(focused, true));
        assert!(state.set_window_urgent(other, true));
        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(focused_surface));

        assert!(state.activate_workspace(inactive));

        assert!(!state.managed_window_state(focused).unwrap().urgent);
        assert!(state.managed_window_state(other).unwrap().urgent);
        assert!(state.workspace_is_urgent(inactive));
    }

    #[test]
    fn activating_a_workspace_keeps_urgency_when_focus_is_elsewhere() {
        let mut state = state_for_tests();
        let (active, inactive, _) = urgent_workspaces(&mut state);
        let stayed = urgent_window(&mut state, 47);
        let away = urgent_window(&mut state, 48);
        let away_surface = state.window_root_surface(away).unwrap();
        assert!(state.assign_window_to_workspace(stayed, inactive));
        assert!(state.set_window_urgent(stayed, true));
        assert_eq!(state.managed_window_state(away).unwrap().workspace_id, active);
        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(away_surface));

        assert!(state.activate_workspace(inactive));

        assert!(state.managed_window_state(stayed).unwrap().urgent);
        assert!(state.workspace_is_urgent(inactive));
    }

    #[test]
    fn client_blur_follows_the_texture_only_while_blur_is_enabled() {
        let mut state = state_for_tests();
        let object_id = crate::test_support::insert_root_surface(&mut state, 70);
        let surface = root(&state, object_id);
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            wl.test_map(ObjectId::from(1usize), 8, 9, 20, 10);
            wl.set_layer_surface_impl(Resolved::new(
                ClientId::from_raw(1),
                ZwlrLayerSurfaceV1Id::from(71),
                ObjectId::from(71usize),
            ));
            let mut spec = crate::region::RegionSpec::default();
            spec.add_rect(RectI::new(-4, -4, 100, 100).unwrap());
            wl.test_set_committed_blur_region(Some(crate::region::RegionValue::from_spec(spec)));
        }

        assert!(state.root_surface_blur_region(surface).is_none());

        state.config.effects.blur.enabled = true;
        let blur = state.root_surface_blur_region(surface).unwrap();
        assert_eq!(blur.rects.as_ref(), &[RectI::new(8, 9, 20, 10).unwrap()]);
        // Default radius 12 and 2 passes pad by 12 * 2 * 4.
        assert_eq!(
            state.client_blur_padded_bounds(surface),
            Some(RectI::new(-88, -87, 212, 202).unwrap())
        );
    }

    #[test]
    fn client_blur_ignores_a_subsurface() {
        let mut state = state_for_tests();
        state.config.effects.blur.enabled = true;
        let parent_id = crate::test_support::insert_root_surface(&mut state, 72);
        let child_object =
            state.insert_object(WlSurface::new(WlSurfaceId::from(73), ClientId::from_raw(1), 6));
        let child = root(&state, child_object);
        let parent = root(&state, parent_id);
        let subsurface = crate::test_support::insert_wl_subsurface_client1(
            &mut state,
            crate::protocol_generated::WlSubsurfaceId::from(74),
            child_object,
            parent_id,
        );
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(child_object)
                .unwrap();
            wl.assign_subsurface(subsurface, parent);
            wl.test_map(ObjectId::from(1usize), 0, 0, 10, 10);
            wl.test_set_committed_blur_region(Some(crate::region::RegionValue::infinite()));
        }

        assert!(state.root_surface_blur_region(child).is_none());
    }

    #[test]
    fn release_closing_snapshots_for_drm_removes_only_matching_device_and_preserves_order() {
        let mut state = state_for_tests();
        let make_snapshot = |id: u64, drm_raw: usize| {
            let bounds = RectI::new(0, 0, 40, 20).unwrap();
            crate::visual_animation::RetainedClosingSnapshot::new(
                id,
                crate::test_support::test_resolved_wl_surface_client1(id as usize),
                crate::window::WindowId::for_tests(id),
                None,
                bounds,
                bounds,
                None,
                DrmId::from(drm_raw),
                crate::render::inert_texture(),
                crate::color::ColorManager::untagged_srgb_gamma22(),
            )
        };
        state.closing_snapshots.push(make_snapshot(1, 0));
        state.closing_snapshots.push(make_snapshot(2, 1));
        state.closing_snapshots.push(make_snapshot(3, 0));

        state.release_closing_snapshots_for_drm(DrmId::from(0usize));

        assert_eq!(state.closing_snapshots.len(), 1);
        assert_eq!(state.closing_snapshots[0].id(), 2);
        assert_eq!(state.closing_snapshots[0].drm_id(), DrmId::from(1usize));
    }

    #[test]
    fn from_drm_mode_rejects_interlaced_doublescan_and_vscan() {
        let make_mode = |flags: u32, vscan: u16| -> crate::kms::Mode {
            crate::kms::Mode::from_raw(crate::kms::ModeInfo {
                clock: 148_500,
                hdisplay: 1920,
                vdisplay: 1080,
                htotal: 2200,
                vtotal: 1125,
                flags,
                vscan,
                ..Default::default()
            })
        };

        let progressive = make_mode(0, 0);
        let interlaced = make_mode(crate::kms::ModeFlags::INTERLACE.bits(), 0);
        let doublescan = make_mode(crate::kms::ModeFlags::DBLSCAN.bits(), 0);
        let vscan_two = make_mode(0, 2);

        assert!(OutputMode::from_drm_mode(&progressive).is_some());
        assert!(OutputMode::from_drm_mode(&interlaced).is_none());
        assert!(OutputMode::from_drm_mode(&doublescan).is_none());
        assert!(OutputMode::from_drm_mode(&vscan_two).is_none());
    }

    fn rect_covers(outer: RectI, inner: RectI) -> bool {
        outer.x <= inner.x
            && outer.y <= inner.y
            && outer.x2() >= inner.x2()
            && outer.y2() >= inner.y2()
    }

    #[test]
    fn alpha_only_animation_step_damages_active_visual_pose() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let object_id = state.insert_object(WlSurface::new(
            WlSurfaceId::from(110u32),
            ClientId::from_raw(12),
            6,
        ));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            surface.test_map(ObjectId::from(1usize), 0, 0, 160, 120);
            surface.set_root_position(10, 20);
        }
        state.config.effects.opacity.active_alpha = 255;
        state.config.effects.opacity.inactive_alpha = 100;
        state.config.animations.set_focus_duration_msec(100);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::Fade);
        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::Windows, 100_000);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::Windows);

        let surface = root(&state, object_id);
        state.register_root_surface(surface);
        crate::test_support::insert_window(&mut state, surface);
        state.assign_root_surface_to_workspace(surface, workspace_id);
        state.managed_window_mut(surface).unwrap().mode = ManagedWindowMode::Floating;
        state.mark_root_geometry_dirty(surface);

        let logical_rect = state
            .committed_root_geometry(surface)
            .unwrap()
            .layout_rect_global;
        assert_eq!(logical_rect, RectI::new(10, 20, 160, 120).unwrap());

        let pose_rect = RectI::new(600, 400, 160, 120).unwrap();
        let now = Instant::now();
        {
            let managed = state.managed_window_mut(surface).unwrap();
            managed
                .geometry_animation
                .set_goal(pose_rect, WindowGeometryMotion::Warp);
        }
        state.advance_visual_animations(now);
        {
            let managed = state.managed_window_mut(surface).unwrap();
            managed
                .geometry_animation
                .set_goal(logical_rect, WindowGeometryMotion::Layout);
        }
        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(surface));
        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::Windows, 1_000_000);
        state.advance_visual_animations(now);

        let step = state.advance_visual_animations(now + Duration::from_millis(2));
        assert!(step.has_active_animations);
        assert_eq!(
            state
                .managed_window(surface)
                .unwrap()
                .geometry_animation
                .visual_rect(),
            Some(pose_rect)
        );
        assert!(
            step.damaged_rects
                .iter()
                .any(|rect| rect_covers(*rect, pose_rect)),
            "expected damage to cover active visual pose {pose_rect:?}, got {:?}",
            step.damaged_rects
        );
    }

    #[test]
    fn geometry_animation_damage_includes_overhanging_popup_and_settled_logical_rect() {
        use crate::{
            protocol_generated::{XdgPopupId, XdgSurfaceId, XdgWmBaseId},
            wayland_objects::{xdg_popup::XdgPopup, xdg_positioner::PositionerState},
        };

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();

        let parent_oid = state.insert_object(WlSurface::new(
            WlSurfaceId::from(111u32),
            ClientId::from_raw(1),
            6,
        ));
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(parent_oid)
                .unwrap();
            wl.test_map(ObjectId::from(1usize), 0, 0, 160, 120);
            wl.set_root_position(100, 100);
        }
        let parent_wl = root(&state, parent_oid);
        let parent_xdg_oid = state.insert_object(XdgSurface::new(
            XdgSurfaceId::from(112u32),
            Resolved::new(ClientId::from_raw(1), XdgWmBaseId::from(1u32), ObjectId::from(1usize)),
            parent_wl,
            7,
        ));
        let parent_xdg =
            Resolved::new(ClientId::from_raw(1), XdgSurfaceId::from(112u32), parent_xdg_oid);
        state
            .objects
            .try_ref_object_mut::<WlSurface>(parent_oid)
            .unwrap()
            .set_xdg_surface_impl(parent_xdg);

        state.register_root_surface(parent_wl);
        crate::test_support::insert_window(&mut state, parent_wl);
        state.assign_root_surface_to_workspace(parent_wl, workspace_id);
        state.managed_window_mut(parent_wl).unwrap().mode = ManagedWindowMode::Floating;
        state.mark_root_geometry_dirty(parent_wl);

        let popup_oid = state.insert_object(WlSurface::new(
            WlSurfaceId::from(113u32),
            ClientId::from_raw(1),
            6,
        ));
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(popup_oid)
                .unwrap();
            wl.test_map(ObjectId::from(2usize), 0, 0, 80, 60);
        }
        let popup_wl = root(&state, popup_oid);
        let popup_xdg_oid = state.insert_object(XdgSurface::new(
            XdgSurfaceId::from(114u32),
            Resolved::new(ClientId::from_raw(1), XdgWmBaseId::from(1u32), ObjectId::from(1usize)),
            popup_wl,
            7,
        ));
        let popup_xdg =
            Resolved::new(ClientId::from_raw(1), XdgSurfaceId::from(114u32), popup_xdg_oid);
        state
            .objects
            .try_ref_object_mut::<WlSurface>(popup_oid)
            .unwrap()
            .set_xdg_surface_impl(popup_xdg);

        let popup_role_oid = state.insert_object(XdgPopup::new(
            XdgPopupId::from(115u32),
            popup_xdg,
            Some(parent_xdg),
            PositionerState::default(),
            7,
        ));
        let popup_role =
            Resolved::new(ClientId::from_raw(1), XdgPopupId::from(115u32), popup_role_oid);
        popup_role
            .ref_mut(&mut state)
            .apply_acked_configure(RectI::new(180, 40, 80, 60).unwrap());
        {
            let xdg = popup_xdg.ref_mut(&mut state);
            xdg.test_set_current_window_geometry(Some(RectI::new(0, 0, 80, 60).unwrap()));
            xdg.test_set_popup_role(popup_role);
        }
        parent_xdg.ref_mut(&mut state).add_popup_child(popup_role);

        let logical_rect = state
            .committed_root_geometry(parent_wl)
            .unwrap()
            .layout_rect_global;
        assert_eq!(logical_rect, RectI::new(100, 100, 160, 120).unwrap());
        let popup_bounds = RectI::new(280, 140, 80, 60).unwrap();
        let settled_tree = RectI::new(100, 100, 260, 120).unwrap();
        assert_eq!(state.root_surface_tree_global_bounds(parent_wl), Some(settled_tree));

        state.config.animations.set_focus_duration_msec(0);
        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::Windows, 100);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::Windows);

        let pose_rect = RectI::new(400, 300, 320, 240).unwrap();
        let now = Instant::now();
        {
            let managed = state.managed_window_mut(parent_wl).unwrap();
            managed
                .geometry_animation
                .set_goal(pose_rect, WindowGeometryMotion::Warp);
        }
        state.advance_visual_animations(now);
        {
            let managed = state.managed_window_mut(parent_wl).unwrap();
            managed
                .geometry_animation
                .set_goal(logical_rect, WindowGeometryMotion::Layout);
        }
        state.advance_visual_animations(now);

        let mid = state.advance_visual_animations(now + Duration::from_millis(50));
        assert!(mid.has_active_animations);
        let mid_pose = state
            .managed_window(parent_wl)
            .unwrap()
            .geometry_animation
            .visual_rect()
            .unwrap();
        let mid_popup = state
            .window_content_mapping_for_visual(parent_wl, Some(mid_pose))
            .unwrap()
            .map_rect(popup_bounds);
        assert!(
            !rect_covers(mid_pose, mid_popup),
            "test setup requires overhanging popup outside frame {mid_pose:?}, got {mid_popup:?}"
        );
        assert!(
            mid.damaged_rects
                .iter()
                .any(|rect| rect_covers(*rect, mid_popup)),
            "expected mid-animation damage to cover overhanging popup {mid_popup:?}, got {:?}",
            mid.damaged_rects
        );

        let settled = state.advance_visual_animations(now + Duration::from_millis(100));
        assert!(!settled.has_active_animations);
        assert!(
            settled
                .damaged_rects
                .iter()
                .any(|rect| rect_covers(*rect, settled_tree)),
            "expected settled damage to cover logical + popup bounds {settled_tree:?}, got {:?}",
            settled.damaged_rects
        );
        assert_eq!(state.root_surface_posed_damage_rect(parent_wl, None), Some(settled_tree));
    }

    #[test]
    fn idle_kick_output_fast_path_skips_work_when_nothing_is_animating() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();

        let object_id = state.insert_object(WlSurface::new(
            WlSurfaceId::from(120u32),
            ClientId::from_raw(13),
            6,
        ));
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            wl.test_map(ObjectId::from(1usize), 0, 0, 160, 120);
        }
        let surface = root(&state, object_id);
        state.register_root_surface(surface);
        crate::test_support::insert_window(&mut state, surface);
        state.assign_root_surface_to_workspace(surface, workspace_id);

        state.config.effects.opacity.active_alpha = 255;
        state.config.effects.opacity.inactive_alpha = 180;
        state.config.animations.set_focus_duration_msec(0);
        state.config.animations.set_open_duration_msec(0);
        let now = Instant::now();
        {
            let managed = state.managed_window_mut(surface).unwrap();
            managed
                .geometry_animation
                .set_goal(RectI::new(0, 0, 160, 120).unwrap(), WindowGeometryMotion::Warp);
            managed.lifecycle_animation.settle_idle();
        }
        let _ = state.advance_visual_animations(now);
        assert!(!state.has_pending_visual_animation_work());

        let idle = state.advance_visual_animations_for_output(output_id, now);
        assert!(!idle.has_active_animations);
        assert!(idle.damaged_rects.is_empty());
        assert!(idle.completed_transition_outputs.is_empty());

        // Focus change wakes up pending work.
        state.config.animations.set_focus_duration_msec(100);
        state.seats.seat0.keyboard_focus = Some(crate::input::SurfaceFocus::new(surface));
        assert!(state.has_pending_visual_animation_work());
        let _ = state.advance_visual_animations_for_output(output_id, now);
        let _ =
            state.advance_visual_animations_for_output(output_id, now + Duration::from_millis(100));
        assert!(!state.has_pending_visual_animation_work());

        // Queued geometry goal wakes up pending work.
        state
            .managed_window_mut(surface)
            .unwrap()
            .geometry_animation
            .set_goal(RectI::new(20, 20, 160, 120).unwrap(), WindowGeometryMotion::Layout);
        assert!(state.has_pending_visual_animation_work());
        let _ =
            state.advance_visual_animations_for_output(output_id, now + Duration::from_millis(100));
        let _ = state
            .advance_visual_animations_for_output(output_id, now + Duration::from_millis(1000));
        assert!(!state.has_pending_visual_animation_work());

        // Closing snapshot wakes up pending work.
        let closing_bounds = RectI::new(0, 0, 40, 20).unwrap();
        state
            .closing_snapshots
            .push(crate::visual_animation::RetainedClosingSnapshot::new(
                99,
                surface,
                crate::window::WindowId::for_tests(99),
                Some(workspace_id),
                closing_bounds,
                closing_bounds,
                None,
                DrmId::from(0usize),
                crate::render::inert_texture(),
                crate::color::ColorManager::untagged_srgb_gamma22(),
            ));
        assert!(state.has_pending_visual_animation_work());
        state.closing_snapshots.clear();
        assert!(!state.has_pending_visual_animation_work());

        // Workspace transition wakes up pending work.
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let second_ws = state.create_workspace(Some(group_id), Some("2".to_string()));
        state.config.animations.set_workspace_duration_msec(100);
        assert!(state.activate_workspace(second_ws));
        assert!(state.has_pending_visual_animation_work());
    }

    #[test]
    fn drag_preview_frame_survives_animation_settlement_and_floating_commits_until_retiled() {
        use crate::{
            protocol_generated::{XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            wayland_objects::{wl_surface::Role, xdg_surface::xdg_toplevel::XdgToplevel},
        };

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let (mut client, mut dispatcher) = crate::test_support::test_client_and_dispatcher(14);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (surface, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(121u32), client.client_id(), 6),
        );
        let object_id = surface.object_id();
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            assert!(wl
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .is_ok());
            wl.test_map(ObjectId::from(1usize), 0, 0, 1280, 720);
        }
        state.register_root_surface(surface);
        let (xdg, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(122u32),
                Resolved::new(client.client_id(), XdgWmBaseId::from(1u32), ObjectId::from(1usize)),
                surface,
                7,
            ),
        );
        state
            .objects
            .try_ref_object_mut::<WlSurface>(object_id)
            .unwrap()
            .set_xdg_surface_impl(xdg);

        let window = state.allocate_window_id();
        let (toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(XdgToplevelId::from(123u32), xdg, 7, window),
        );
        state.insert_window(window, surface, toplevel.object_id());
        state.assign_root_surface_to_workspace(surface, workspace_id);
        state.confirm_window_mapped(window);
        state.config.decorations.border.size = 0;
        state.relayout_dirty_workspaces();

        let tile = state
            .committed_root_geometry(surface)
            .unwrap()
            .layout_rect_global;
        let now = Instant::now();
        {
            let managed = state.managed_window_mut(surface).unwrap();
            managed
                .geometry_animation
                .set_goal(tile, WindowGeometryMotion::Warp);
        }
        let _ = state.advance_visual_animations(now);

        let preview = RectI::new(100, 80, 1088, 612).unwrap();
        assert!(state.float_window_for_drag(window, preview));
        state.set_window_drag_preview_frame(window, preview, WindowGeometryMotion::Layout);
        assert!(state.window_has_drag_preview(window));

        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::Windows, 100);
        let _ = state.advance_visual_animations(now);
        let _ = state.advance_visual_animations(now + Duration::from_secs(2));

        assert_eq!(
            state
                .managed_window(surface)
                .unwrap()
                .geometry_animation
                .visual_rect(),
            Some(preview)
        );
        assert!(!state.snap_settled_floating_geometry(surface));
        state.sync_window_geometry_goal(window, WindowGeometryMotion::Layout);
        assert_eq!(
            state
                .managed_window(surface)
                .unwrap()
                .geometry_animation
                .goal_rect(),
            Some(preview)
        );

        let moved_preview = RectI::new(220, 140, 1088, 612).unwrap();
        state.follow_window_drag_preview_frame(window, moved_preview);
        assert_eq!(
            state
                .managed_window(surface)
                .unwrap()
                .geometry_animation
                .visual_rect(),
            Some(moved_preview)
        );

        assert!(state.retile_window_after_drag(window));
        assert!(!state.window_has_drag_preview(window));
        assert_eq!(
            state
                .managed_window(surface)
                .unwrap()
                .geometry_animation
                .goal_rect(),
            Some(tile)
        );
    }

    #[test]
    fn tiled_drag_preview_transitions_cleanly_to_fullscreen_and_floating() {
        use crate::{
            protocol_generated::{XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            wayland_objects::{wl_surface::Role, xdg_surface::xdg_toplevel::XdgToplevel},
        };

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let (mut client, mut dispatcher) = crate::test_support::test_client_and_dispatcher(15);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (surface, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(131u32), client.client_id(), 6),
        );
        let object_id = surface.object_id();
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(object_id)
                .unwrap();
            assert!(wl
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .is_ok());
            wl.test_map(ObjectId::from(1usize), 0, 0, 1280, 720);
        }
        state.register_root_surface(surface);
        let (xdg, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(132u32),
                Resolved::new(client.client_id(), XdgWmBaseId::from(1u32), ObjectId::from(1usize)),
                surface,
                7,
            ),
        );
        state
            .objects
            .try_ref_object_mut::<WlSurface>(object_id)
            .unwrap()
            .set_xdg_surface_impl(xdg);

        let window = state.allocate_window_id();
        let (toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(XdgToplevelId::from(133u32), xdg, 7, window),
        );
        state.insert_window(window, surface, toplevel.object_id());
        state.assign_root_surface_to_workspace(surface, workspace_id);
        state.confirm_window_mapped(window);
        state.relayout_dirty_workspaces();
        assert!(state.window_is_tiled(window));

        let preview_frame = RectI::new(100, 80, 1088, 612).unwrap();
        assert!(state.float_window_for_drag(window, preview_frame));
        assert_eq!(
            state.managed_window_state(window).unwrap().mode,
            ManagedWindowMode::TiledDragPreview { frame: preview_frame }
        );
        assert!(state.window_has_drag_preview(window));
        assert!(!state.window_is_tiled(window));
        assert!(state.window_is_floating(window));

        assert!(state.set_window_fullscreen(window, true));
        {
            let managed = state.managed_window_state(window).unwrap();
            assert!(managed.fullscreen);
            assert_eq!(managed.mode, ManagedWindowMode::Tiled);
        }
        assert!(!state.window_has_drag_preview(window));

        assert!(state.set_window_fullscreen(window, false));
        {
            let managed = state.managed_window_state(window).unwrap();
            assert!(!managed.fullscreen);
            assert_eq!(managed.mode, ManagedWindowMode::Tiled);
        }
        assert!(state.window_is_tiled(window));

        assert!(state.float_window_for_drag(window, preview_frame));
        assert!(state.set_window_floating(window, true));
        {
            let managed = state.managed_window_state(window).unwrap();
            assert_eq!(managed.mode, ManagedWindowMode::Floating);
            assert!(managed.remembered_floating_state.is_none());
        }
        assert!(!state.window_has_drag_preview(window));
    }

    #[test]
    fn night_light_toggle_forces_redraw_on_non_ctm_output_and_requests_frame() {
        use crate::{
            ipc::IpcServerAction,
            scheduler::output_scheduler::{output_scheduler_id, OutputSchedulerAction},
        };

        let mut state = state_for_tests();
        state.ipc_enabled = true;
        let output_id = state.insert_output(crate::test_support::test_output_drm1(0, 0, 1280, 720));
        assert!(!state.outputs.get(output_id).ctm_supported);

        let mut dispatcher = crate::runner::Dispatcher::default();
        assert!(!state.night_light.enabled);

        let enabled = state.toggle_night_light(&mut dispatcher);
        assert!(enabled);
        assert!(state.night_light.enabled);
        assert!(dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output_id),
            |action| matches!(action, OutputSchedulerAction::RequestFrame { .. }),
        ));
        assert_eq!(
            dispatcher.test_count_queued_action::<IpcServerAction>(|action| matches!(
                action,
                IpcServerAction::Refresh
            )),
            1
        );
    }

    #[test]
    fn set_dim_brightness_updates_outputs_without_mutating_night_light() {
        use crate::{
            night_light::NightBrightness,
            scheduler::output_scheduler::{output_scheduler_id, OutputSchedulerAction},
        };

        let mut state = state_for_tests();
        let output_id = state.insert_output(crate::test_support::test_output_drm1(0, 0, 1280, 720));
        state.night_light.enabled = true;
        state.night_light.temperature = 4000;
        state.night_light.brightness = NightBrightness::from_f32(0.8).unwrap();
        let initial_nl = state.night_light;
        let base_ctm = state.night_light.ctm().unwrap();

        let mut dispatcher = crate::runner::Dispatcher::default();
        let half = NightBrightness::from_f32(0.5).unwrap();
        state.set_dim_brightness(Some(half), &mut dispatcher);

        assert_eq!(state.night_light, initial_nl);
        assert_eq!(state.dim_brightness, Some(half));
        let dimmed_ctm = state.effective_night_light_ctm().unwrap();
        assert!((dimmed_ctm.values[0] - base_ctm.values[0] * 0.5).abs() < 1e-6);
        assert!((dimmed_ctm.values[4] - base_ctm.values[4] * 0.5).abs() < 1e-6);
        assert!((dimmed_ctm.values[8] - base_ctm.values[8] * 0.5).abs() < 1e-6);
        assert!(dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output_id),
            |action| matches!(action, OutputSchedulerAction::RequestFrame { .. }),
        ));

        // Setting 1.0 normalizes to None and restores the Night Light CTM.
        let mut dispatcher = crate::runner::Dispatcher::default();
        state.set_dim_brightness(Some(NightBrightness::from_f32(1.0).unwrap()), &mut dispatcher);
        assert_eq!(state.night_light, initial_nl);
        assert_eq!(state.dim_brightness, None);
        assert_eq!(state.effective_night_light_ctm(), Some(base_ctm));
        assert!(dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
            output_scheduler_id(output_id),
            |action| matches!(action, OutputSchedulerAction::RequestFrame { .. }),
        ));

        // Explicit None clears dim_brightness as well.
        state.set_dim_brightness(Some(half), &mut dispatcher);
        let mut dispatcher = crate::runner::Dispatcher::default();
        state.set_dim_brightness(None, &mut dispatcher);
        assert_eq!(state.night_light, initial_nl);
        assert_eq!(state.dim_brightness, None);
        assert_eq!(state.effective_night_light_ctm(), Some(base_ctm));
    }

    #[test]
    fn set_window_maximized_mutual_exclusion_and_floating_restore() {
        use crate::{
            protocol_generated::{XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            wayland_objects::{
                wl_surface::Role,
                xdg_surface::{xdg_toplevel::XdgToplevel, XdgSurface},
            },
        };

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 1280, 720));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let workspaces = state.workspace_groups[group_id].workspaces.clone();
        let ws0 = workspaces[0];
        let ws1 = workspaces[1];

        let (mut client, mut dispatcher) = crate::test_support::test_client_and_dispatcher(21);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let insert_mapped_toplevel =
            |state: &mut State,
             client: &mut crate::clients::Client,
             client_dispatcher: &mut crate::clients::ClientDispatcher<'_>,
             base_id: u32,
             rect: (i32, i32, i32, i32)|
             -> (ObjectId, Resolved<WlSurfaceId>, WindowId) {
                let (surface, _) = client.insert_object(
                    state,
                    WlSurface::new(WlSurfaceId::from(base_id), client.client_id(), 6),
                );
                let object_id = surface.object_id();
                {
                    let wl = state
                        .objects
                        .try_ref_object_mut::<WlSurface>(object_id)
                        .unwrap();
                    assert!(wl.set_role(Role::XdgSurface, client_dispatcher).is_ok());
                    wl.test_map(ObjectId::from(1usize), rect.0, rect.1, rect.2, rect.3);
                }
                state.register_root_surface(surface);
                let (xdg, _) = client.insert_object(
                    state,
                    XdgSurface::new(
                        XdgSurfaceId::from(base_id + 1),
                        Resolved::new(
                            client.client_id(),
                            XdgWmBaseId::from(1u32),
                            ObjectId::from(1usize),
                        ),
                        surface,
                        7,
                    ),
                );
                state
                    .objects
                    .try_ref_object_mut::<WlSurface>(object_id)
                    .unwrap()
                    .set_xdg_surface_impl(xdg);
                let window = state.allocate_window_id();
                let (toplevel, _) = client.insert_object(
                    state,
                    XdgToplevel::new(XdgToplevelId::from(base_id + 2), xdg, 7, window),
                );
                state.insert_window(window, surface, toplevel.object_id());
                state.assign_root_surface_to_workspace(surface, ws0);
                state.confirm_window_mapped(window);
                state.relayout_dirty_workspaces();
                (object_id, surface, window)
            };

        let (_first_id, _first_root, first_win) = insert_mapped_toplevel(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            210,
            (0, 0, 300, 200),
        );
        let (_second_id, _second_root, second_win) = insert_mapped_toplevel(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            220,
            (0, 0, 300, 200),
        );

        // Maximizing a tiled window sets window_is_maximized; maximizing a second clears the first.
        assert!(state.set_window_maximized(first_win, true));
        assert!(state.window_is_maximized(first_win));
        assert!(state.managed_window_state(first_win).unwrap().maximized);

        assert!(state.set_window_maximized(second_win, true));
        assert!(!state.window_is_maximized(first_win));
        assert!(!state.managed_window_state(first_win).unwrap().maximized);
        assert!(state.window_is_maximized(second_win));
        assert!(state.managed_window_state(second_win).unwrap().maximized);

        // Transitioning maximized -> fullscreen clears maximized; fullscreen -> maximized clears fullscreen.
        assert!(state.set_window_fullscreen(second_win, true));
        assert!(state.window_is_fullscreen(second_win));
        assert!(!state.window_is_maximized(second_win));
        assert!(!state.managed_window_state(second_win).unwrap().maximized);

        assert!(state.set_window_maximized(second_win, true));
        assert!(state.window_is_maximized(second_win));
        assert!(!state.window_is_fullscreen(second_win));
        assert!(!state.managed_window_state(second_win).unwrap().fullscreen);

        // Floating a maximized window clears maximized.
        assert!(state.set_window_floating(second_win, true));
        assert!(!state.window_is_maximized(second_win));
        assert!(!state.managed_window_state(second_win).unwrap().maximized);
        assert!(state.window_is_floating(second_win));

        // Maximizing then unmaximizing a floating window restores its remembered_floating_state.
        let (third_id, third_root, third_win) = insert_mapped_toplevel(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            230,
            (30, 40, 160, 120),
        );
        assert!(state.set_window_floating(third_win, true));
        assert!(state.set_root_surface_position(third_root, (320, 240)));
        state.mark_root_geometry_dirty(third_root);
        let floating_rect = state
            .committed_root_geometry(third_root)
            .unwrap()
            .layout_rect_global;

        assert!(state.set_window_maximized(third_win, true));
        assert!(state.window_is_maximized(third_win));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(third_id)
                .unwrap();
            surface.test_map(ObjectId::from(1usize), 0, 0, 1280, 720);
        }
        state.mark_root_geometry_dirty(third_root);
        assert!(state.set_window_maximized(third_win, false));

        let surface = state.objects.try_ref_object::<WlSurface>(third_id).unwrap();
        assert_eq!(surface.root_position(), (320, 240));
        let managed = state.managed_window_state(third_win).unwrap();
        assert!(!managed.maximized);
        assert_eq!(managed.mode, ManagedWindowMode::Floating);
        assert_eq!(managed.geometry_animation.goal_rect(), Some(floating_rect));
        assert_eq!(managed.remembered_floating_state.map(|s| s.layout_rect), Some(floating_rect));
        assert!(managed.restore_floating_state_on_next_configure);

        // Moving a maximized window to another workspace clears previous_workspace.layout.maximized.
        assert!(state.set_window_maximized(third_win, true));
        assert_eq!(
            state
                .workspaces
                .try_get(ws0)
                .unwrap()
                .layout
                .maximized
                .as_ref()
                .map(|m| m.window),
            Some(third_win)
        );
        assert!(state.assign_window_to_workspace(third_win, ws1));
        assert!(state
            .workspaces
            .try_get(ws0)
            .unwrap()
            .layout
            .maximized
            .is_none());
    }

    #[test]
    fn mirror_output_excluded_from_layout_workspaces_and_pointer_clamping() {
        let mut state = state_for_tests();
        let xkb = crate::xkb::Xkb::new();
        state.config = crate::config::RuntimeConfig::parse_for_test(
            "output \"HDMI-A-1\" {\n    mirror \"DP-1\"\n}\n",
            &xkb,
        )
        .unwrap();

        let backend = BackendOutputRef::new(DrmId::from(0usize));
        // Insert the mirror output first to verify it neither claims active_output nor creates workspaces.
        let hdmi = state.insert_output(test_output(backend, 2, 1920, 0, 1280, 720, "HDMI-A-1"));
        assert_eq!(state.outputs[hdmi].mirror_of.as_deref(), Some("DP-1"));
        assert_eq!(state.active_output, None);
        assert_eq!(state.workspace_group_for_output(hdmi), None);
        assert!(state.output_layout().is_empty());

        let dp1 = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        assert_eq!(state.active_output, Some(dp1));
        assert!(state.workspace_group_for_output(dp1).is_some());
        assert_eq!(state.workspace_group_for_output(hdmi), None);

        let layout = state.output_layout();
        assert_eq!(layout.entries().len(), 1);
        assert_eq!(layout.entries()[0].output_id, dp1);
        assert_eq!(state.output_bounds(hdmi), None);
        assert_eq!(state.output_at_point(2000, 100), None);
        assert_eq!(state.clamp_point_to_outputs(2000, 100), Some((1919, 100)));

        assert_eq!(state.output_mirror_source(hdmi), Some(dp1));
        assert_eq!(state.output_mirrors_of(dp1), vec![hdmi]);
        assert!(state.output_has_active_mirrors(dp1));

        // Disconnecting the source clears the resolved source and requests a frame on the mirror.
        let mut dispatcher = crate::runner::Dispatcher::default();
        assert!(state.remove_output(dp1, &mut dispatcher).is_some());
        assert_eq!(state.output_mirror_source(hdmi), None);
        assert!(dispatcher.test_has_queued_action_for(
            crate::scheduler::output_scheduler_id(hdmi),
            |action: &crate::scheduler::OutputSchedulerAction| {
                matches!(action, crate::scheduler::OutputSchedulerAction::RequestFrame { .. })
            }
        ));

        // Reconnecting the source restores the name-based mirror link automatically.
        let dp1_reconnected =
            state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        assert_eq!(state.output_mirror_source(hdmi), Some(dp1_reconnected));
        assert_eq!(state.output_mirrors_of(dp1_reconnected), vec![hdmi]);
        assert!(state.output_has_active_mirrors(dp1_reconnected));
    }

    #[test]
    fn set_output_mirror_evacuates_and_restores_workspaces_and_rejects_cycles_and_chains() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let dp1 = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let hdmi = state.insert_output(test_output(backend, 2, 1920, 0, 1280, 720, "HDMI-A-1"));
        let dp2 = state.insert_output(test_output(backend, 3, 3200, 0, 1920, 1080, "DP-2"));
        let hdmi_workspaces = group_workspaces(&state, hdmi);
        state.active_output = Some(hdmi);

        let mut dispatcher = crate::runner::Dispatcher::default();

        // Unknown target, empty source, and self-mirror are rejected.
        assert!(state
            .set_output_mirror("NOPE", Some("DP-1"), &mut dispatcher)
            .is_err());
        assert!(state
            .set_output_mirror("HDMI-A-1", Some("  "), &mut dispatcher)
            .is_err());
        assert!(state
            .set_output_mirror("HDMI-A-1", Some("HDMI-A-1"), &mut dispatcher)
            .is_err());

        // Enabling mirroring evacuates HDMI-A-1's workspaces and drops it from layout/active_output.
        state
            .set_output_mirror("HDMI-A-1", Some("DP-1"), &mut dispatcher)
            .expect("mirror HDMI-A-1 -> DP-1");
        assert_eq!(state.outputs[hdmi].mirror_of.as_deref(), Some("DP-1"));
        assert_eq!(state.workspace_group_for_output(hdmi), None);
        assert_ne!(state.active_output, Some(hdmi));
        assert_eq!(state.output_bounds(hdmi), None);
        assert_eq!(state.output_mirrors_of(dp1), vec![hdmi]);
        assert!(hdmi_workspaces
            .iter()
            .all(|ws| state.workspaces[*ws].home_output.as_deref() == Some("HDMI-A-1")));

        // Cycles and chains are rejected.
        assert!(state
            .set_output_mirror("DP-1", Some("HDMI-A-1"), &mut dispatcher)
            .is_err());
        assert!(state
            .set_output_mirror("DP-1", Some("DP-2"), &mut dispatcher)
            .is_err());
        assert!(state
            .set_output_mirror("DP-2", Some("HDMI-A-1"), &mut dispatcher)
            .is_err());

        // Retargeting an active mirror to another non-mirror source succeeds.
        state
            .set_output_mirror("HDMI-A-1", Some("DP-2"), &mut dispatcher)
            .expect("retarget HDMI-A-1 -> DP-2");
        assert!(state.output_mirrors_of(dp1).is_empty());
        assert_eq!(state.output_mirrors_of(dp2), vec![hdmi]);

        // Disabling mirroring restores the evacuated workspaces and layout membership.
        state
            .set_output_mirror("HDMI-A-1", None, &mut dispatcher)
            .expect("unmirror HDMI-A-1");
        assert_eq!(state.outputs[hdmi].mirror_of, None);
        assert!(state.output_mirrors_of(dp2).is_empty());
        assert!(state.output_bounds(hdmi).is_some());
        assert_eq!(group_workspaces(&state, hdmi), hdmi_workspaces);
        assert!(hdmi_workspaces
            .iter()
            .all(|ws| state.workspaces[*ws].home_output.is_none()));
    }

    #[test]
    fn keyboard_adjacent_workspace_still_wraps_around() {
        let mut state = state_for_tests();
        let output = state.insert_output(crate::test_support::test_output_drm0_wh(800, 600));
        let group_id = state.workspace_group_for_output(output).unwrap();
        let workspaces = group_workspaces(&state, output);
        assert!(workspaces.len() >= 2);
        assert_eq!(
            state
                .workspace_groups
                .try_get(group_id)
                .unwrap()
                .active_workspace,
            Some(workspaces[0])
        );

        assert_eq!(
            state
                .activate_adjacent_workspace(SeatId::SEAT0, WorkspaceTransitionDirection::Previous),
            Some(group_id)
        );
        assert_eq!(
            state
                .workspace_groups
                .try_get(group_id)
                .unwrap()
                .active_workspace,
            Some(*workspaces.last().unwrap())
        );

        assert_eq!(
            state.activate_adjacent_workspace(SeatId::SEAT0, WorkspaceTransitionDirection::Next),
            Some(group_id)
        );
        assert_eq!(
            state
                .workspace_groups
                .try_get(group_id)
                .unwrap()
                .active_workspace,
            Some(workspaces[0])
        );
    }

    #[test]
    fn begin_workspace_swipe_and_settle_workspace_swipe_handle_one_workspace_rubberband() {
        let mut state = state_for_tests();
        state.config.general.workspaces = 1;
        state.config.animations.set_workspace_duration_msec(250);
        let output = state.insert_output(crate::test_support::test_output_drm0_wh(800, 600));
        let group_id = state.workspace_group_for_output(output).unwrap();
        let workspaces = group_workspaces(&state, output);
        assert_eq!(workspaces.len(), 1);

        for direction in
            [WorkspaceTransitionDirection::Next, WorkspaceTransitionDirection::Previous]
        {
            let swipe = state
                .begin_workspace_swipe(SeatId::SEAT0, direction)
                .expect("1-workspace group should enter rubberband");
            assert!(swipe.rubberband);
            assert_eq!(swipe.from, workspaces[0]);
            assert_eq!(swipe.to, workspaces[0]);
            assert_eq!(swipe.direction, direction);

            assert_eq!(state.set_workspace_swipe_target(swipe, 0.4, 0.5), Some(true));
            let base = Instant::now();
            state.advance_visual_animations(base);
            state.advance_visual_animations(base + Duration::from_millis(8));

            assert_eq!(
                state.settle_workspace_swipe(swipe, true),
                Some(WorkspaceSwipeSettle::Returning)
            );
            assert_eq!(
                state
                    .workspace_groups
                    .try_get(group_id)
                    .unwrap()
                    .active_workspace,
                Some(workspaces[0])
            );

            for step in 0..120 {
                state.advance_visual_animations(base + Duration::from_millis(16 + step * 8));
                if state
                    .workspace_groups
                    .try_get(group_id)
                    .unwrap()
                    .transition
                    .is_none()
                {
                    break;
                }
            }
            assert!(state
                .workspace_groups
                .try_get(group_id)
                .unwrap()
                .transition
                .is_none());
        }
    }

    #[test]
    fn workspace_divider_rect_present_during_slide_and_absent_for_fade_only_or_rubberband() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesIn);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesOut);
        let mut output = crate::test_support::test_output_drm0_wh(800, 600);
        output.x = 100;
        output.y = 50;
        let output_id = state.insert_output(output);
        let output_bounds = state.output_bounds(output_id).unwrap();
        let workspaces = group_workspaces(&state, output_id);

        assert_eq!(state.workspace_divider_rect_for_output(output_id, output_bounds), None);

        // Fade-only keyboard transition must not emit a divider.
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::Fade);
        assert!(state.activate_workspace(workspaces[1]));
        let now = Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));
        assert_eq!(state.workspace_divider_rect_for_output(output_id, output_bounds), None);
        state.advance_visual_animations(now + Duration::from_millis(200));

        // Slide keyboard transition emits the 16px divider at global output coordinates.
        state.config.animations.set_workspace_style(
            crate::animation_config::AnimationStyle::SlideFade { percent: 100 },
        );
        assert!(state.activate_workspace(workspaces[0]));
        let t1 = now + Duration::from_millis(200);
        state.advance_visual_animations(t1);
        state.advance_visual_animations(t1 + Duration::from_millis(100));
        let divider = state
            .workspace_divider_rect_for_output(output_id, output_bounds)
            .expect("sliding transition should produce a divider rect");
        let incoming_motion = state.workspace_motion_for_output(output_id, Some(workspaces[0]));
        assert_eq!(divider.width, WORKSPACE_DIVIDER_LOGICAL_PX);
        assert_eq!(divider.height, output_bounds.height);
        assert_eq!(divider.y, output_bounds.y);
        assert_eq!(
            divider.x,
            output_bounds.x + incoming_motion.translation_x + output_bounds.width
        );
        assert_eq!(divider.intersection(output_bounds), Some(divider));
        state.advance_visual_animations(t1 + Duration::from_millis(200));

        // Touchpad swipe still shows the divider even when workspace style is Fade.
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::Fade);
        let swipe = state
            .begin_workspace_swipe(SeatId::SEAT0, WorkspaceTransitionDirection::Next)
            .unwrap();
        state.set_workspace_swipe_progress(
            swipe,
            crate::visual_animation::UnitValue::saturating_from_ratio(1, 2),
        );
        let swipe_divider = state
            .workspace_divider_rect_for_output(output_id, output_bounds)
            .expect("tracked swipe should produce a divider rect");
        let outgoing_motion = state.workspace_motion_for_output(output_id, Some(swipe.from));
        assert_eq!(
            swipe_divider.x,
            output_bounds.x + outgoing_motion.translation_x + output_bounds.width
        );
        state.settle_workspace_swipe(swipe, false);
        let t2 = t1 + Duration::from_millis(200);
        state.advance_visual_animations(t2);
        state.advance_visual_animations(t2 + Duration::from_millis(200));

        // Rubberband at the first workspace must never emit a divider.
        let rubberband = state
            .begin_workspace_swipe(SeatId::SEAT0, WorkspaceTransitionDirection::Previous)
            .unwrap();
        assert!(rubberband.rubberband);
        assert_eq!(state.set_workspace_swipe_target(rubberband, 0.4, 0.5), Some(true));
        let t3 = t2 + Duration::from_millis(200);
        state.advance_visual_animations(t3);
        state.advance_visual_animations(t3 + Duration::from_millis(16));
        assert_eq!(state.workspace_divider_rect_for_output(output_id, output_bounds), None);
    }

    #[test]
    fn workspace_motion_uses_divider_stride_when_sliding() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesIn);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesOut);
        let output_id = state.insert_output(crate::test_support::test_output_drm0_wh(1000, 600));
        let workspaces = group_workspaces(&state, output_id);

        // Slide transition uses output_width + 16 stride (1016 px -> ±508 px at 50%).
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::Slide { edge: None });
        assert!(state.activate_workspace(workspaces[1]));
        let now = Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));
        let outgoing = state.workspace_motion_for_output(output_id, Some(workspaces[0]));
        let incoming = state.workspace_motion_for_output(output_id, Some(workspaces[1]));
        assert_eq!(outgoing.translation_x, -508);
        assert_eq!(incoming.translation_x, 508);
        assert_eq!(
            incoming.translation_x - (outgoing.translation_x + 1000),
            WORKSPACE_DIVIDER_LOGICAL_PX
        );
        state.advance_visual_animations(now + Duration::from_millis(200));

        // Rubberband keeps output_width stride (1000 px) without adding divider_px.
        assert!(state.activate_workspace(workspaces[0]));
        let t1 = now + Duration::from_millis(200);
        state.advance_visual_animations(t1);
        state.advance_visual_animations(t1 + Duration::from_millis(200));
        let rubberband = state
            .begin_workspace_swipe(SeatId::SEAT0, WorkspaceTransitionDirection::Previous)
            .unwrap();
        state.set_workspace_swipe_progress(
            rubberband,
            crate::visual_animation::UnitValue::saturating_from_ratio(1, 2),
        );
        let rb_motion = state.workspace_motion_for_output(output_id, Some(workspaces[0]));
        assert_eq!(rb_motion.translation_x, 500);
    }

    #[test]
    fn partial_slidefade_scales_translation_and_hides_divider() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesIn);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesOut);
        state.config.animations.set_workspace_style(
            crate::animation_config::AnimationStyle::SlideFade { percent: 20 },
        );
        let output_id = state.insert_output(crate::test_support::test_output_drm0_wh(1000, 600));
        let output_bounds = state.output_bounds(output_id).unwrap();
        let workspaces = group_workspaces(&state, output_id);

        assert!(state.activate_workspace(workspaces[1]));
        let now = Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));

        let outgoing = state.workspace_motion_for_output(output_id, Some(workspaces[0]));
        let incoming = state.workspace_motion_for_output(output_id, Some(workspaces[1]));
        assert_eq!(outgoing.translation_x, -100);
        assert_eq!(incoming.translation_x, 100);
        assert!(outgoing.alpha < u8::MAX);
        assert!(incoming.alpha < u8::MAX);
        assert_eq!(state.workspace_divider_rect_for_output(output_id, output_bounds), None);
    }

    #[test]
    fn zero_percent_slidefade_behaves_like_fade() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesIn);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesOut);
        state
            .config
            .animations
            .set_workspace_style(crate::animation_config::AnimationStyle::SlideFade { percent: 0 });
        let output_id = state.insert_output(crate::test_support::test_output_drm0_wh(1000, 600));
        let output_bounds = state.output_bounds(output_id).unwrap();
        let workspaces = group_workspaces(&state, output_id);

        assert!(state.activate_workspace(workspaces[1]));
        let now = Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));

        let outgoing = state.workspace_motion_for_output(output_id, Some(workspaces[0]));
        let incoming = state.workspace_motion_for_output(output_id, Some(workspaces[1]));
        assert_eq!(outgoing.translation_x, 0);
        assert_eq!(incoming.translation_x, 0);
        assert!(outgoing.alpha < u8::MAX);
        assert!(incoming.alpha < u8::MAX);
        assert_eq!(state.workspace_divider_rect_for_output(output_id, output_bounds), None);
    }

    #[test]
    fn tracked_swipe_ignores_partial_slidefade_scale() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesIn);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WorkspacesOut);
        state.config.animations.set_workspace_style(
            crate::animation_config::AnimationStyle::SlideFade { percent: 20 },
        );
        let output_id = state.insert_output(crate::test_support::test_output_drm0_wh(1000, 600));
        let output_bounds = state.output_bounds(output_id).unwrap();
        let workspaces = group_workspaces(&state, output_id);

        // Fresh tracked swipe uses full-width travel with the 16 px divider present.
        let swipe = state
            .begin_workspace_swipe(SeatId::SEAT0, WorkspaceTransitionDirection::Next)
            .unwrap();
        state.set_workspace_swipe_progress(
            swipe,
            crate::visual_animation::UnitValue::saturating_from_ratio(1, 2),
        );
        let outgoing = state.workspace_motion_for_output(output_id, Some(swipe.from));
        let incoming = state.workspace_motion_for_output(output_id, Some(swipe.to));
        assert_eq!(outgoing.translation_x, -508);
        assert_eq!(incoming.translation_x, 508);
        let divider = state
            .workspace_divider_rect_for_output(output_id, output_bounds)
            .expect("tracked swipe should produce a divider even when SlideFade is 20%");
        assert_eq!(divider.width, WORKSPACE_DIVIDER_LOGICAL_PX);

        state.settle_workspace_swipe(swipe, false);
        let t0 = Instant::now();
        state.advance_visual_animations(t0);
        state.advance_visual_animations(t0 + Duration::from_millis(200));

        // Interrupting an in-progress SlideFade { percent: 20 } transition with a swipe starts
        // the swipe from the scaled partial-slide visual offset rather than jumping to 50%.
        assert!(state.activate_workspace(workspaces[1]));
        let t1 = t0 + Duration::from_millis(200);
        state.advance_visual_animations(t1);
        state.advance_visual_animations(t1 + Duration::from_millis(100));
        let pre_swipe = state.workspace_motion_for_output(output_id, Some(workspaces[1]));
        assert_eq!(pre_swipe.translation_x, 100);

        let interrupted_swipe = state
            .begin_workspace_swipe(SeatId::SEAT0, WorkspaceTransitionDirection::Next)
            .unwrap();
        assert_eq!(interrupted_swipe.from, workspaces[1]);
        let swipe_start =
            state.workspace_motion_for_output(output_id, Some(interrupted_swipe.from));
        assert_eq!(
            swipe_start.translation_x,
            (0.1_f64 * f64::from(1000 + WORKSPACE_DIVIDER_LOGICAL_PX)).round() as i32
        );
        assert_eq!(swipe_start.alpha, pre_swipe.alpha);
        state.set_workspace_swipe_progress(
            interrupted_swipe,
            crate::visual_animation::UnitValue::saturating_from_ratio(1, 2),
        );
        assert!(state
            .workspace_divider_rect_for_output(output_id, output_bounds)
            .is_some());
    }

    #[test]
    fn rule_monocle_survives_detach_but_reverts_on_workspace_move_and_drop() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(crate::test_support::test_output_drm0_wh(1000, 600));
        let workspaces = group_workspaces(&state, output_id);
        let ws0 = workspaces[0];
        let ws1 = workspaces[1];

        let obj_id = state.insert_object(WlSurface::new(
            WlSurfaceId::from(101u32),
            ClientId::from_raw(11),
            6,
        ));
        let surface = root(&state, obj_id);
        state.register_root_surface(surface);
        let window = crate::test_support::insert_window(&mut state, surface);
        assert_eq!(state.root_surface_workspace(surface), Some(ws0));

        assert!(state
            .workspaces
            .try_get_mut(ws0)
            .unwrap()
            .layout
            .apply_rule_monocle(window));
        assert!(state.workspaces.try_get(ws0).unwrap().layout.monocle);

        // Raising/re-registering detaches and re-attaches on the same workspace.
        state.register_root_surface(surface);
        assert_eq!(state.root_surface_workspace(surface), Some(ws0));
        assert!(state.workspaces.try_get(ws0).unwrap().layout.monocle);

        // Direct detach preserves rule-induced monocle too.
        assert_eq!(state.detach_root_surface_from_workspace(surface), Some(ws0));
        assert!(state.workspaces.try_get(ws0).unwrap().layout.monocle);
        state.register_root_surface(surface);

        // Moving to another workspace reverts rule-induced monocle on the source workspace.
        assert!(state.assign_root_surface_to_workspace(surface, ws1));
        assert!(!state.workspaces.try_get(ws0).unwrap().layout.monocle);

        // Closing the window reverts rule-induced monocle on its workspace.
        assert!(state
            .workspaces
            .try_get_mut(ws1)
            .unwrap()
            .layout
            .apply_rule_monocle(window));
        assert!(state.workspaces.try_get(ws1).unwrap().layout.monocle);
        state.drop_managed_window(window, surface);
        assert!(!state.workspaces.try_get(ws1).unwrap().layout.monocle);
    }

    #[test]
    fn output_drr_eligible_respects_mode_battery_vrr_and_content_type() {
        use crate::{config::RuntimeConfig, wayland_objects::wp_content_type_v1::ContentType};

        let xkb = crate::xkb::Xkb::new();
        let config =
            RuntimeConfig::parse_for_test("general {\n    drr \"battery\"\n}\n", &xkb).unwrap();
        let mut state = crate::test_support::state_for_tests_with_config(config);

        let mut drm_out = crate::test_support::test_output(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            1920,
            1080,
            "eDP-1",
        );
        drm_out.current_mode.refresh_millihz = 120_000;
        assert_eq!(drm_out.effective_refresh_millihz(), 120_000);
        drm_out.drr_refresh_millihz = Some(60_000);
        assert_eq!(drm_out.effective_refresh_millihz(), 60_000);
        drm_out.drr_refresh_millihz = None;

        let output_id = state.insert_output(drm_out);
        let virtual_id = state.insert_output(Output::new_virtual(
            1,
            "HEADLESS-1".to_string(),
            OutputMode { width: 1920, height: 1080, refresh_millihz: 120_000 },
            None,
            None,
            &state.color_manager,
        ));

        // Unknown output is ineligible.
        assert!(!state.output_drr_eligible(OutputId::invalid()));

        // Battery mode: ineligible on AC, eligible on battery.
        state.on_battery = false;
        assert!(!state.output_drr_eligible(output_id));
        state.on_battery = true;
        assert!(state.output_drr_eligible(output_id));

        // Virtual output is never eligible even under Auto.
        state.config =
            RuntimeConfig::parse_for_test("general {\n    drr \"auto\"\n}\n", &xkb).unwrap();
        assert!(!state.output_drr_eligible(virtual_id));

        // Auto mode allows DRR on AC.
        state.on_battery = false;
        assert!(state.output_drr_eligible(output_id));

        // Off mode disables DRR even on battery.
        state.config =
            RuntimeConfig::parse_for_test("general {\n    drr \"off\"\n}\n", &xkb).unwrap();
        state.on_battery = true;
        assert!(!state.output_drr_eligible(output_id));

        // Unpowered output is ineligible even under Auto.
        state.config =
            RuntimeConfig::parse_for_test("general {\n    drr \"auto\"\n}\n", &xkb).unwrap();
        state.outputs.try_get_mut(output_id).unwrap().powered = false;
        assert!(!state.output_drr_eligible(output_id));
        state.outputs.try_get_mut(output_id).unwrap().powered = true;

        // VRR active (vrr_capable && output_vrr_allowed) disables DRR.
        state.outputs.try_get_mut(output_id).unwrap().vrr_capable = true;
        state.config =
            RuntimeConfig::parse_for_test("general {\n    drr \"auto\"\n    vrr \"on\"\n}\n", &xkb)
                .unwrap();
        assert!(!state.output_drr_eligible(output_id));
        state.config = RuntimeConfig::parse_for_test(
            "general {\n    drr \"auto\"\n    vrr \"off\"\n}\n",
            &xkb,
        )
        .unwrap();
        assert!(state.output_drr_eligible(output_id));
        state.outputs.try_get_mut(output_id).unwrap().vrr_capable = false;

        // Fullscreen Video or Game disables DRR; Photo does not.
        let root_oid = crate::test_support::insert_root_surface(&mut state, 777);
        let root_surface = crate::test_support::resolved_wl_surface(&state, root_oid);
        crate::test_support::make_fullscreen_root(&mut state, root_surface);
        root_surface
            .ref_mut(&mut state)
            .test_set_committed_content_type(ContentType::Video);
        assert!(!state.output_drr_eligible(output_id));
        root_surface
            .ref_mut(&mut state)
            .test_set_committed_content_type(ContentType::Game);
        assert!(!state.output_drr_eligible(output_id));
        root_surface
            .ref_mut(&mut state)
            .test_set_committed_content_type(ContentType::Photo);
        assert!(state.output_drr_eligible(output_id));
    }
}
