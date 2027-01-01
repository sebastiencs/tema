use std::time::Instant;

use xkbcommon::xkb::keysyms;

use crate::{
    config::{RecordingUserConfig, Rgba, ShellConfig},
    recorder::AudioCaptureMode,
    render::{GlesRenderer, RectF, RoundedRectStyle, TextEngine},
    ui::layout::fade_rgba,
};

const SCRIM_COLOR: Rgba = Rgba::new(10, 14, 22, 115);
const MIN_SELECTION_PX: u32 = 4;
const TOOLBAR_HOVER_ANIM_SECS: f32 = 0.120;
const TOOLBAR_BUTTON_COUNT: usize = 7;
const CAPTURE_HUD_BUTTON_COUNT: usize = 11;

/// Cursor target classification for [`ScreenshotOverlayView`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayCursorTarget {
    CanvasCrosshair,
    CanvasPointer,
    ToolbarBackground,
    ToolbarButton,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordingToolbarButton {
    Output,
    Zone,
    Window,
    SysAudio,
    Mic,
    Cursor,
    Record,
}

impl RecordingToolbarButton {
    const fn index(self) -> usize {
        match self {
            Self::Output => 0,
            Self::Zone => 1,
            Self::Window => 2,
            Self::SysAudio => 3,
            Self::Mic => 4,
            Self::Cursor => 5,
            Self::Record => 6,
        }
    }
}

/// A candidate window displayed in interactive Window screenshot picking mode.
#[derive(Clone, Debug)]
pub struct WindowPickTarget {
    pub window_id: u64,
    pub title: String,
    pub foreign_toplevel_id: Option<String>,
    pub rect: RectF,
    pub floating: bool,
}

/// Capture target mode for interactive screen recording selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingPickMode {
    Output,
    Zone,
    Window,
}

/// Interactive recording options configured in the recording overlay toolbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordingOverlayOptions {
    pub mode: RecordingPickMode,
    pub system_audio: bool,
    pub mic_audio: bool,
    pub paint_cursors: bool,
}

impl RecordingOverlayOptions {
    /// Build initial [`RecordingOverlayOptions`] from [`RecordingUserConfig`], defaulting to [`RecordingPickMode::Output`].
    pub fn from_config(cfg: &RecordingUserConfig) -> Self {
        Self {
            mode: RecordingPickMode::Output,
            system_audio: matches!(
                cfg.audio,
                AudioCaptureMode::SystemMonitor | AudioCaptureMode::Both
            ),
            mic_audio: matches!(cfg.audio, AudioCaptureMode::Microphone | AudioCaptureMode::Both),
            paint_cursors: cfg.paint_cursors,
        }
    }

    /// Combine the system audio and microphone toggles into [`AudioCaptureMode`].
    pub fn audio_mode(self) -> AudioCaptureMode {
        match (self.system_audio, self.mic_audio) {
            (true, true) => AudioCaptureMode::Both,
            (true, false) => AudioCaptureMode::SystemMonitor,
            (false, true) => AudioCaptureMode::Microphone,
            (false, false) => AudioCaptureMode::None,
        }
    }
}

/// Result of handling a left pointer press on a recording overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordingOverlayPressOutcome {
    ToolbarUpdated,
    StartRecording,
    CanvasPress,
}

/// Active media category in the unified Capture HUD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureHudMedia {
    Photo,
    Record,
}

/// Capture target mode in the unified Capture HUD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureHudTarget {
    Zone,
    Window,
    Full,
}

/// Interactive options configured in the unified Capture HUD toolbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureHudOptions {
    pub media: CaptureHudMedia,
    pub target: CaptureHudTarget,
    /// Delay in seconds (`0`, `3`, `5`, or `10`; normalized via `screenshot::normalize_screenshot_delay`).
    pub delay_secs: u8,
    pub paint_cursors: bool,
    pub system_audio: bool,
    pub mic_audio: bool,
}

impl CaptureHudOptions {
    /// Build initial options for Photo mode, normalizing `delay_secs` via `screenshot::normalize_screenshot_delay`
    /// and populating `paint_cursors`, `system_audio`, and `mic_audio` from `cfg` (same mapping as `RecordingOverlayOptions::from_config`).
    pub fn for_photo(target: CaptureHudTarget, delay_secs: u8, cfg: &RecordingUserConfig) -> Self {
        let rec = RecordingOverlayOptions::from_config(cfg);
        Self {
            media: CaptureHudMedia::Photo,
            target,
            delay_secs: crate::screenshot::normalize_screenshot_delay(delay_secs),
            paint_cursors: rec.paint_cursors,
            system_audio: rec.system_audio,
            mic_audio: rec.mic_audio,
        }
    }

    /// Build initial options for Record mode, defaulting `target` to `CaptureHudTarget::Full`
    /// (matching `RecordingOverlayOptions::from_config`'s `RecordingPickMode::Output`), normalizing `delay_secs`,
    /// and populating `paint_cursors`, `system_audio`, and `mic_audio` from `cfg`.
    pub fn for_record(cfg: &RecordingUserConfig, delay_secs: u8) -> Self {
        let rec = RecordingOverlayOptions::from_config(cfg);
        Self {
            media: CaptureHudMedia::Record,
            target: CaptureHudTarget::Full,
            delay_secs: crate::screenshot::normalize_screenshot_delay(delay_secs),
            paint_cursors: rec.paint_cursors,
            system_audio: rec.system_audio,
            mic_audio: rec.mic_audio,
        }
    }

    /// Combine the system audio and microphone toggles into [`AudioCaptureMode`].
    pub fn audio_mode(self) -> AudioCaptureMode {
        match (self.system_audio, self.mic_audio) {
            (true, true) => AudioCaptureMode::Both,
            (true, false) => AudioCaptureMode::SystemMonitor,
            (false, true) => AudioCaptureMode::Microphone,
            (false, false) => AudioCaptureMode::None,
        }
    }

    /// Convert to `RecordingOverlayOptions` for `start_recording_session`.
    pub fn to_recording_options(self) -> RecordingOverlayOptions {
        RecordingOverlayOptions {
            mode: match self.target {
                CaptureHudTarget::Full => RecordingPickMode::Output,
                CaptureHudTarget::Zone => RecordingPickMode::Zone,
                CaptureHudTarget::Window => RecordingPickMode::Window,
            },
            system_audio: self.system_audio,
            mic_audio: self.mic_audio,
            paint_cursors: self.paint_cursors,
        }
    }

    /// Cycle `delay_secs` through `0 -> 3 -> 5 -> 10 -> 0` and return the new value.
    pub fn cycle_delay(&mut self) -> u8 {
        self.delay_secs = match self.delay_secs {
            0 => 3,
            3 => 5,
            5 => 10,
            _ => 0,
        };
        self.delay_secs
    }
}

/// Result of handling a left pointer press on the unified Capture HUD.
#[derive(Clone, Debug)]
pub enum CaptureHudPressOutcome {
    ToolbarUpdated { delay_changed: bool },
    StartZoneDrag,
    CaptureWindow(WindowPickTarget),
    CaptureFull,
    StartRecording,
    Cancel,
}

/// Result of handling a key event on the unified Capture HUD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureHudKeyOutcome {
    Handled { delay_changed: bool },
    TriggerCapture,
    Cancel,
    Ignored,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureHudButton {
    Zone,
    Window,
    Full,
    Photo,
    Record,
    Delay,
    SysAudio,
    Mic,
    Cursor,
    Primary,
    Close,
}

impl CaptureHudButton {
    const fn index(self) -> usize {
        match self {
            Self::Zone => 0,
            Self::Window => 1,
            Self::Full => 2,
            Self::Photo => 3,
            Self::Record => 4,
            Self::Delay => 5,
            Self::SysAudio => 6,
            Self::Mic => 7,
            Self::Cursor => 8,
            Self::Primary => 9,
            Self::Close => 10,
        }
    }
}

#[derive(Clone, Debug)]
enum OverlayMode {
    Zone {
        anchor: Option<(f32, f32)>,
        current: Option<(f32, f32)>,
        dragging: bool,
    },
    WindowPick {
        targets: Vec<WindowPickTarget>,
        hovered: Option<usize>,
    },
    Recording {
        options: RecordingOverlayOptions,
        targets: Vec<WindowPickTarget>,
        hovered: Option<usize>,
        selected_window: Option<usize>,
        anchor: Option<(f32, f32)>,
        current: Option<(f32, f32)>,
        dragging: bool,
        selected_zone: Option<(u32, u32, u32, u32)>,
        hovered_toolbar_btn: Option<RecordingToolbarButton>,
        toolbar_hover_t: [f32; TOOLBAR_BUTTON_COUNT],
        toolbar_anim_last: Option<Instant>,
    },
    CaptureHud {
        options: CaptureHudOptions,
        targets: Vec<WindowPickTarget>,
        hovered: Option<usize>,
        anchor: Option<(f32, f32)>,
        current: Option<(f32, f32)>,
        dragging: bool,
        space_reposition: bool,
        last_drag_pos: Option<(f32, f32)>,
        hovered_toolbar_btn: Option<CaptureHudButton>,
        toolbar_hover_t: [f32; CAPTURE_HUD_BUTTON_COUNT],
        toolbar_anim_last: Option<Instant>,
    },
}

/// Interactive fullscreen overlay for Zone region crop or Window click-to-select screenshots.
#[derive(Clone, Debug)]
pub struct ScreenshotOverlayView {
    mode: OverlayMode,
}

impl Default for ScreenshotOverlayView {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenshotOverlayView {
    /// Create an idle [`ScreenshotOverlayView`] in Zone drag-selection mode.
    pub fn new() -> Self {
        Self {
            mode: OverlayMode::Zone { anchor: None, current: None, dragging: false },
        }
    }

    /// Create a [`ScreenshotOverlayView`] in interactive Window click-to-select mode.
    pub fn new_window_pick(targets: Vec<WindowPickTarget>) -> Self {
        Self { mode: OverlayMode::WindowPick { targets, hovered: None } }
    }

    /// Create a [`ScreenshotOverlayView`] in interactive Recording mode with a bottom toolbar.
    pub fn new_recording(targets: Vec<WindowPickTarget>, options: RecordingOverlayOptions) -> Self {
        Self {
            mode: OverlayMode::Recording {
                options,
                targets,
                hovered: None,
                selected_window: None,
                anchor: None,
                current: None,
                dragging: false,
                selected_zone: None,
                hovered_toolbar_btn: None,
                toolbar_hover_t: [0.0; TOOLBAR_BUTTON_COUNT],
                toolbar_anim_last: None,
            },
        }
    }

    /// Create a [`ScreenshotOverlayView`] in unified interactive Capture HUD mode.
    pub fn new_capture_hud(targets: Vec<WindowPickTarget>, options: CaptureHudOptions) -> Self {
        Self {
            mode: OverlayMode::CaptureHud {
                options,
                targets,
                hovered: None,
                anchor: None,
                current: None,
                dragging: false,
                space_reposition: false,
                last_drag_pos: None,
                hovered_toolbar_btn: None,
                toolbar_hover_t: [0.0; CAPTURE_HUD_BUTTON_COUNT],
                toolbar_anim_last: None,
            },
        }
    }

    /// Whether this overlay is in unified Capture HUD mode.
    pub fn is_capture_hud(&self) -> bool {
        matches!(self.mode, OverlayMode::CaptureHud { .. })
    }

    /// Return the current Capture HUD options when in Capture HUD mode.
    pub fn capture_hud_options(&self) -> Option<CaptureHudOptions> {
        match &self.mode {
            OverlayMode::CaptureHud { options, .. } => Some(*options),
            _ => None,
        }
    }

    /// Return `true` while actively dragging a Zone selection box.
    pub fn is_dragging_zone(&self) -> bool {
        match &self.mode {
            OverlayMode::Zone { dragging, .. } => *dragging,
            OverlayMode::Recording { options, dragging, .. } => {
                options.mode == RecordingPickMode::Zone && *dragging
            }
            OverlayMode::CaptureHud { options, dragging, .. } => {
                options.target == CaptureHudTarget::Zone && *dragging
            }
            OverlayMode::WindowPick { .. } => false,
        }
    }

    /// Enable or disable `Space` hold-to-slide repositioning while actively dragging a Zone box.
    pub fn set_space_reposition(&mut self, held: bool) {
        if let OverlayMode::CaptureHud { dragging, space_reposition, .. } = &mut self.mode {
            *space_reposition = *dragging && held;
        }
    }

    /// Return `true` when the `Record` action is ready to start (always in Output mode,
    /// or after a Zone drag / Window click selection has been made).
    pub fn is_record_ready(&self) -> bool {
        match &self.mode {
            OverlayMode::Recording {
                options, dragging, selected_zone, selected_window, ..
            } => match options.mode {
                RecordingPickMode::Output => true,
                RecordingPickMode::Zone => !*dragging && selected_zone.is_some(),
                RecordingPickMode::Window => selected_window.is_some(),
            },
            OverlayMode::CaptureHud { options, .. } => options.media == CaptureHudMedia::Record,
            OverlayMode::Zone { .. } | OverlayMode::WindowPick { .. } => false,
        }
    }

    /// Return the currently locked Zone selection `(x, y, w, h)` in physical pixels, if any.
    pub fn selected_recording_zone(&self) -> Option<(u32, u32, u32, u32)> {
        match &self.mode {
            OverlayMode::Recording { options, selected_zone, .. }
                if options.mode == RecordingPickMode::Zone =>
            {
                *selected_zone
            }
            _ => None,
        }
    }

    /// Return the currently locked Window target in Recording mode, if any.
    pub fn selected_recording_window(&self) -> Option<&WindowPickTarget> {
        match &self.mode {
            OverlayMode::Recording { options, targets, selected_window, .. }
                if options.mode == RecordingPickMode::Window =>
            {
                selected_window.and_then(|idx| targets.get(idx))
            }
            _ => None,
        }
    }

    /// Lock the window under `(phys_x, phys_y)` as the selected recording target.
    pub fn select_recording_window(&mut self, phys_x: f32, phys_y: f32) -> bool {
        let OverlayMode::Recording { options, targets, hovered, selected_window, .. } =
            &mut self.mode
        else {
            return false;
        };
        if options.mode != RecordingPickMode::Window {
            return false;
        }
        let next = find_hovered_target(targets, phys_x, phys_y);
        *hovered = next;
        let changed = *selected_window != next;
        *selected_window = next;
        changed || next.is_some()
    }

    /// Finish a Zone drag in Recording mode, storing the selected region for 2-step confirmation.
    pub fn finish_recording_zone_drag(&mut self) -> bool {
        let rect = self.on_release();
        let OverlayMode::Recording { options, selected_zone, .. } = &mut self.mode else {
            return false;
        };
        if options.mode != RecordingPickMode::Zone {
            return false;
        }
        if let Some(r) = rect {
            *selected_zone = Some(r);
            true
        } else {
            selected_zone.take().is_some()
        }
    }

    /// Classify the pointer target at `(phys_x, phys_y)` for cursor shape selection.
    pub fn cursor_target_at(
        &self,
        phys_x: f32,
        phys_y: f32,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
    ) -> OverlayCursorTarget {
        match &self.mode {
            OverlayMode::Recording { .. } => {
                let record_ready = self.is_record_ready();
                let rects = recording_toolbar_rects(phys_w, phys_h, scale);
                match hit_test_toolbar_button(&rects, phys_x, phys_y) {
                    Some(RecordingToolbarButton::Record) if !record_ready => {
                        OverlayCursorTarget::ToolbarBackground
                    }
                    Some(_) => OverlayCursorTarget::ToolbarButton,
                    None if rect_contains(rects.bar, phys_x, phys_y) => {
                        OverlayCursorTarget::ToolbarBackground
                    }
                    None => OverlayCursorTarget::CanvasCrosshair,
                }
            }
            OverlayMode::CaptureHud { options, dragging, .. } => {
                if *dragging {
                    return OverlayCursorTarget::CanvasCrosshair;
                }
                let rects = capture_hud_toolbar_rects(phys_w, phys_h, scale, options.media);
                if hit_test_capture_hud_button(&rects, phys_x, phys_y).is_some() {
                    OverlayCursorTarget::ToolbarButton
                } else if rect_contains(rects.bar, phys_x, phys_y) {
                    OverlayCursorTarget::ToolbarBackground
                } else {
                    match options.target {
                        CaptureHudTarget::Zone => OverlayCursorTarget::CanvasCrosshair,
                        CaptureHudTarget::Window | CaptureHudTarget::Full => {
                            OverlayCursorTarget::CanvasPointer
                        }
                    }
                }
            }
            OverlayMode::WindowPick { .. } => OverlayCursorTarget::CanvasPointer,
            OverlayMode::Zone { .. } => OverlayCursorTarget::CanvasCrosshair,
        }
    }

    /// Update toolbar button hover state at `(phys_x, phys_y)` and start a 120 ms ease transition.
    pub fn on_toolbar_motion(
        &mut self,
        phys_x: f32,
        phys_y: f32,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        now: Instant,
    ) -> bool {
        let record_ready = self.is_record_ready();
        match &mut self.mode {
            OverlayMode::Recording { hovered_toolbar_btn, toolbar_anim_last, .. } => {
                let rects = recording_toolbar_rects(phys_w, phys_h, scale);
                let next = hit_test_toolbar_button(&rects, phys_x, phys_y)
                    .filter(|&btn| btn != RecordingToolbarButton::Record || record_ready);
                if *hovered_toolbar_btn == next {
                    return false;
                }
                *hovered_toolbar_btn = next;
                *toolbar_anim_last = Some(now);
                true
            }
            OverlayMode::CaptureHud {
                options,
                dragging,
                hovered_toolbar_btn,
                toolbar_anim_last,
                ..
            } => {
                let next = if *dragging {
                    None
                } else {
                    let rects = capture_hud_toolbar_rects(phys_w, phys_h, scale, options.media);
                    hit_test_capture_hud_button(&rects, phys_x, phys_y)
                };
                if *hovered_toolbar_btn == next {
                    return false;
                }
                *hovered_toolbar_btn = next;
                *toolbar_anim_last = Some(now);
                true
            }
            OverlayMode::Zone { .. } | OverlayMode::WindowPick { .. } => false,
        }
    }

    /// Clear toolbar button hover state (e.g. on `PointerLeave`), easing any active button back down.
    pub fn clear_toolbar_hover(&mut self, now: Instant) -> bool {
        match &mut self.mode {
            OverlayMode::Recording { hovered_toolbar_btn, toolbar_anim_last, .. } => {
                if hovered_toolbar_btn.take().is_some() {
                    *toolbar_anim_last = Some(now);
                    true
                } else {
                    false
                }
            }
            OverlayMode::CaptureHud { hovered_toolbar_btn, toolbar_anim_last, .. } => {
                if hovered_toolbar_btn.take().is_some() {
                    *toolbar_anim_last = Some(now);
                    true
                } else {
                    false
                }
            }
            OverlayMode::Zone { .. } | OverlayMode::WindowPick { .. } => false,
        }
    }

    /// Advance the 120 ms per-button hover animations to `now`, returning `true` if any button is still animating.
    pub fn tick_toolbar_animation(&mut self, now: Instant) -> bool {
        match &mut self.mode {
            OverlayMode::Recording {
                hovered_toolbar_btn,
                toolbar_hover_t,
                toolbar_anim_last,
                ..
            } => tick_toolbar_hover_array(
                hovered_toolbar_btn.map(RecordingToolbarButton::index),
                toolbar_hover_t,
                toolbar_anim_last,
                now,
            ),
            OverlayMode::CaptureHud {
                hovered_toolbar_btn,
                toolbar_hover_t,
                toolbar_anim_last,
                ..
            } => tick_toolbar_hover_array(
                hovered_toolbar_btn.map(CaptureHudButton::index),
                toolbar_hover_t,
                toolbar_anim_last,
                now,
            ),
            OverlayMode::Zone { .. } | OverlayMode::WindowPick { .. } => false,
        }
    }

    /// Return `true` while any recording or Capture HUD toolbar button hover animation is still in progress.
    pub fn is_toolbar_animating(&self) -> bool {
        match &self.mode {
            OverlayMode::Recording { hovered_toolbar_btn, toolbar_hover_t, .. } => {
                is_toolbar_hover_animating(
                    hovered_toolbar_btn.map(RecordingToolbarButton::index),
                    toolbar_hover_t,
                )
            }
            OverlayMode::CaptureHud { hovered_toolbar_btn, toolbar_hover_t, .. } => {
                is_toolbar_hover_animating(
                    hovered_toolbar_btn.map(CaptureHudButton::index),
                    toolbar_hover_t,
                )
            }
            OverlayMode::Zone { .. } | OverlayMode::WindowPick { .. } => false,
        }
    }

    /// Whether this overlay is in interactive Recording mode.
    pub fn is_recording(&self) -> bool {
        matches!(self.mode, OverlayMode::Recording { .. })
    }

    /// Return the current recording overlay options when in Recording mode.
    pub fn recording_options(&self) -> Option<RecordingOverlayOptions> {
        match &self.mode {
            OverlayMode::Recording { options, .. } => Some(*options),
            OverlayMode::Zone { .. }
            | OverlayMode::WindowPick { .. }
            | OverlayMode::CaptureHud { .. } => None,
        }
    }

    /// Whether this overlay is in interactive Window click-to-select mode.
    pub fn is_window_pick(&self) -> bool {
        matches!(self.mode, OverlayMode::WindowPick { .. })
            || matches!(
                &self.mode,
                OverlayMode::Recording { options, .. } if options.mode == RecordingPickMode::Window
            )
            || matches!(
                &self.mode,
                OverlayMode::CaptureHud { options, .. } if options.target == CaptureHudTarget::Window
            )
    }

    /// Currently hovered window target in WindowPick mode, if any.
    pub fn hovered_window_target(&self) -> Option<&WindowPickTarget> {
        match &self.mode {
            OverlayMode::WindowPick { targets, hovered } => {
                hovered.and_then(|idx| targets.get(idx))
            }
            OverlayMode::Recording { options, targets, hovered, .. }
                if options.mode == RecordingPickMode::Window =>
            {
                hovered.and_then(|idx| targets.get(idx))
            }
            OverlayMode::CaptureHud { options, targets, hovered, .. }
                if options.target == CaptureHudTarget::Window =>
            {
                hovered.and_then(|idx| targets.get(idx))
            }
            OverlayMode::Zone { .. }
            | OverlayMode::Recording { .. }
            | OverlayMode::CaptureHud { .. } => None,
        }
    }

    /// Rescale WindowPick target rectangles when the overlay fractional scale changes.
    pub fn rescale_targets(&mut self, factor: f32) {
        let targets = match &mut self.mode {
            OverlayMode::WindowPick { targets, .. }
            | OverlayMode::Recording { targets, .. }
            | OverlayMode::CaptureHud { targets, .. } => targets,
            OverlayMode::Zone { .. } => return,
        };
        for target in targets {
            target.rect.x *= factor;
            target.rect.y *= factor;
            target.rect.width *= factor;
            target.rect.height *= factor;
        }
    }

    /// Handle a left press in Recording mode against the bottom toolbar before falling through to canvas selection.
    pub fn on_press_recording(
        &mut self,
        phys_x: f32,
        phys_y: f32,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
    ) -> RecordingOverlayPressOutcome {
        let record_ready = self.is_record_ready();
        let OverlayMode::Recording {
            options,
            hovered,
            selected_window,
            anchor,
            current,
            dragging,
            selected_zone,
            ..
        } = &mut self.mode
        else {
            return RecordingOverlayPressOutcome::CanvasPress;
        };

        let rects = recording_toolbar_rects(phys_w, phys_h, scale);

        let mut switch_mode = |next_mode: RecordingPickMode| {
            options.mode = next_mode;
            *dragging = false;
            *anchor = None;
            *current = None;
            *hovered = None;
            *selected_window = None;
            *selected_zone = None;
            RecordingOverlayPressOutcome::ToolbarUpdated
        };

        if rect_contains(rects.output, phys_x, phys_y) {
            return switch_mode(RecordingPickMode::Output);
        }
        if rect_contains(rects.zone, phys_x, phys_y) {
            return switch_mode(RecordingPickMode::Zone);
        }
        if rect_contains(rects.window, phys_x, phys_y) {
            return switch_mode(RecordingPickMode::Window);
        }
        if rect_contains(rects.sys_audio, phys_x, phys_y) {
            options.system_audio = !options.system_audio;
            return RecordingOverlayPressOutcome::ToolbarUpdated;
        }
        if rect_contains(rects.mic, phys_x, phys_y) {
            options.mic_audio = !options.mic_audio;
            return RecordingOverlayPressOutcome::ToolbarUpdated;
        }
        if rect_contains(rects.cursor, phys_x, phys_y) {
            options.paint_cursors = !options.paint_cursors;
            return RecordingOverlayPressOutcome::ToolbarUpdated;
        }
        if rect_contains(rects.record, phys_x, phys_y) {
            if record_ready {
                return RecordingOverlayPressOutcome::StartRecording;
            }
            return RecordingOverlayPressOutcome::ToolbarUpdated;
        }
        if rect_contains(rects.bar, phys_x, phys_y) {
            return RecordingOverlayPressOutcome::ToolbarUpdated;
        }

        RecordingOverlayPressOutcome::CanvasPress
    }

    /// Handle a left press in Capture HUD mode against the floating bottom toolbar or canvas.
    pub fn on_press_capture_hud(
        &mut self,
        phys_x: f32,
        phys_y: f32,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
    ) -> CaptureHudPressOutcome {
        let OverlayMode::CaptureHud {
            options,
            targets,
            hovered,
            anchor,
            current,
            dragging,
            space_reposition,
            last_drag_pos,
            hovered_toolbar_btn,
            ..
        } = &mut self.mode
        else {
            return CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false };
        };

        if !*dragging {
            let rects = capture_hud_toolbar_rects(phys_w, phys_h, scale, options.media);
            if let Some(btn) = hit_test_capture_hud_button(&rects, phys_x, phys_y) {
                let mut switch_target = |next_target: CaptureHudTarget| {
                    options.target = next_target;
                    *dragging = false;
                    *anchor = None;
                    *current = None;
                    *hovered = None;
                    *space_reposition = false;
                    *last_drag_pos = None;
                    CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
                };
                return match btn {
                    CaptureHudButton::Zone => switch_target(CaptureHudTarget::Zone),
                    CaptureHudButton::Window => switch_target(CaptureHudTarget::Window),
                    CaptureHudButton::Full => switch_target(CaptureHudTarget::Full),
                    CaptureHudButton::Photo => {
                        if options.media != CaptureHudMedia::Photo {
                            options.media = CaptureHudMedia::Photo;
                            *hovered_toolbar_btn = None;
                        }
                        CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
                    }
                    CaptureHudButton::Record => {
                        if options.media != CaptureHudMedia::Record {
                            options.media = CaptureHudMedia::Record;
                            *hovered_toolbar_btn = None;
                        }
                        CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
                    }
                    CaptureHudButton::Delay => {
                        options.cycle_delay();
                        CaptureHudPressOutcome::ToolbarUpdated { delay_changed: true }
                    }
                    CaptureHudButton::SysAudio => {
                        options.system_audio = !options.system_audio;
                        CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
                    }
                    CaptureHudButton::Mic => {
                        options.mic_audio = !options.mic_audio;
                        CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
                    }
                    CaptureHudButton::Cursor => {
                        options.paint_cursors = !options.paint_cursors;
                        CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
                    }
                    CaptureHudButton::Primary => match options.media {
                        CaptureHudMedia::Photo => CaptureHudPressOutcome::CaptureFull,
                        CaptureHudMedia::Record => CaptureHudPressOutcome::StartRecording,
                    },
                    CaptureHudButton::Close => CaptureHudPressOutcome::Cancel,
                };
            }
            if rect_contains(rects.bar, phys_x, phys_y) {
                return CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false };
            }
        }

        match options.target {
            CaptureHudTarget::Zone => {
                *anchor = Some((phys_x, phys_y));
                *current = Some((phys_x, phys_y));
                *last_drag_pos = Some((phys_x, phys_y));
                *dragging = true;
                *space_reposition = false;
                *hovered_toolbar_btn = None;
                CaptureHudPressOutcome::StartZoneDrag
            }
            CaptureHudTarget::Window => {
                *hovered = find_hovered_target(targets, phys_x, phys_y);
                if let Some(target) = hovered.and_then(|idx| targets.get(idx)) {
                    CaptureHudPressOutcome::CaptureWindow(target.clone())
                } else {
                    CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
                }
            }
            CaptureHudTarget::Full => match options.media {
                CaptureHudMedia::Photo => CaptureHudPressOutcome::CaptureFull,
                CaptureHudMedia::Record => CaptureHudPressOutcome::StartRecording,
            },
        }
    }

    /// Finish a Capture HUD Zone drag and return `(x, y, width, height)` in physical pixels
    /// if the selection box is at least `4×4 px`, or `None` otherwise.
    pub fn on_release_capture_hud(&mut self) -> Option<(u32, u32, u32, u32)> {
        let rect = self.selection_rect();
        let OverlayMode::CaptureHud {
            options,
            anchor,
            current,
            dragging,
            space_reposition,
            last_drag_pos,
            ..
        } = &mut self.mode
        else {
            return None;
        };
        if options.target != CaptureHudTarget::Zone || !*dragging {
            return None;
        }
        *dragging = false;
        *space_reposition = false;
        *last_drag_pos = None;
        *anchor = None;
        *current = None;

        normalized_selection_u32(rect?)
    }

    /// Handle a key event (`xkbcommon::xkb::keysyms::KEY_*`) in Capture HUD mode.
    pub fn handle_key_capture_hud(&mut self, keysym: u32, pressed: bool) -> CaptureHudKeyOutcome {
        let OverlayMode::CaptureHud {
            options,
            hovered,
            anchor,
            current,
            dragging,
            space_reposition,
            last_drag_pos,
            hovered_toolbar_btn,
            ..
        } = &mut self.mode
        else {
            return CaptureHudKeyOutcome::Ignored;
        };

        if keysym == keysyms::KEY_space {
            if *dragging {
                *space_reposition = pressed;
                return CaptureHudKeyOutcome::Handled { delay_changed: false };
            }
            return CaptureHudKeyOutcome::Ignored;
        }

        if !pressed {
            return CaptureHudKeyOutcome::Ignored;
        }

        let mut switch_target = |next_target: CaptureHudTarget| {
            options.target = next_target;
            *dragging = false;
            *anchor = None;
            *current = None;
            *hovered = None;
            *space_reposition = false;
            *last_drag_pos = None;
            CaptureHudKeyOutcome::Handled { delay_changed: false }
        };

        match keysym {
            keysyms::KEY_Escape => CaptureHudKeyOutcome::Cancel,
            keysyms::KEY_Return | keysyms::KEY_KP_Enter => CaptureHudKeyOutcome::TriggerCapture,
            keysyms::KEY_1 | keysyms::KEY_z | keysyms::KEY_Z => {
                switch_target(CaptureHudTarget::Zone)
            }
            keysyms::KEY_2 | keysyms::KEY_w | keysyms::KEY_W => {
                switch_target(CaptureHudTarget::Window)
            }
            keysyms::KEY_3 | keysyms::KEY_f | keysyms::KEY_F => {
                switch_target(CaptureHudTarget::Full)
            }
            keysyms::KEY_r | keysyms::KEY_R => {
                options.media = match options.media {
                    CaptureHudMedia::Photo => CaptureHudMedia::Record,
                    CaptureHudMedia::Record => CaptureHudMedia::Photo,
                };
                *hovered_toolbar_btn = None;
                CaptureHudKeyOutcome::Handled { delay_changed: false }
            }
            keysyms::KEY_d | keysyms::KEY_D => {
                if options.media == CaptureHudMedia::Photo {
                    options.cycle_delay();
                    CaptureHudKeyOutcome::Handled { delay_changed: true }
                } else {
                    CaptureHudKeyOutcome::Ignored
                }
            }
            keysyms::KEY_c | keysyms::KEY_C => {
                options.paint_cursors = !options.paint_cursors;
                CaptureHudKeyOutcome::Handled { delay_changed: false }
            }
            _ => CaptureHudKeyOutcome::Ignored,
        }
    }

    /// Begin a drag selection anchored at physical coordinates `(phys_x, phys_y)`.
    pub fn on_press(&mut self, phys_x: f32, phys_y: f32) {
        match &mut self.mode {
            OverlayMode::Zone { anchor, current, dragging } => {
                *anchor = Some((phys_x, phys_y));
                *current = Some((phys_x, phys_y));
                *dragging = true;
            }
            OverlayMode::Recording {
                options, anchor, current, dragging, selected_zone, ..
            } if options.mode == RecordingPickMode::Zone => {
                *selected_zone = None;
                *anchor = Some((phys_x, phys_y));
                *current = Some((phys_x, phys_y));
                *dragging = true;
            }
            OverlayMode::WindowPick { .. }
            | OverlayMode::Recording { .. }
            | OverlayMode::CaptureHud { .. } => {}
        }
    }

    /// Update the active drag selection or hovered window target at `(phys_x, phys_y)`.
    pub fn on_motion(&mut self, phys_x: f32, phys_y: f32) -> bool {
        match &mut self.mode {
            OverlayMode::Zone { current, dragging, .. } => {
                if !*dragging {
                    return false;
                }
                *current = Some((phys_x, phys_y));
                true
            }
            OverlayMode::WindowPick { targets, hovered } => {
                let next = find_hovered_target(targets, phys_x, phys_y);
                let changed = *hovered != next;
                *hovered = next;
                changed
            }
            OverlayMode::Recording { options, targets, hovered, current, dragging, .. } => {
                match options.mode {
                    RecordingPickMode::Output => false,
                    RecordingPickMode::Zone => {
                        if !*dragging {
                            return false;
                        }
                        *current = Some((phys_x, phys_y));
                        true
                    }
                    RecordingPickMode::Window => {
                        let next = find_hovered_target(targets, phys_x, phys_y);
                        let changed = *hovered != next;
                        *hovered = next;
                        changed
                    }
                }
            }
            OverlayMode::CaptureHud {
                options,
                targets,
                hovered,
                anchor,
                current,
                dragging,
                space_reposition,
                last_drag_pos,
                ..
            } => match options.target {
                CaptureHudTarget::Full => false,
                CaptureHudTarget::Zone => {
                    if !*dragging {
                        return false;
                    }
                    if *space_reposition {
                        if let Some((lx, ly)) = *last_drag_pos {
                            let dx = phys_x - lx;
                            let dy = phys_y - ly;
                            if let (Some((ax, ay)), Some((cx, cy))) = (*anchor, *current) {
                                *anchor = Some((ax + dx, ay + dy));
                                *current = Some((cx + dx, cy + dy));
                            }
                        }
                    } else {
                        *current = Some((phys_x, phys_y));
                    }
                    *last_drag_pos = Some((phys_x, phys_y));
                    true
                }
                CaptureHudTarget::Window => {
                    let next = find_hovered_target(targets, phys_x, phys_y);
                    let changed = *hovered != next;
                    *hovered = next;
                    changed
                }
            },
        }
    }

    /// Finish the drag selection and return `(x, y, width, height)` in physical pixels
    /// if the selected box is at least `4×4 px`, or `None` otherwise.
    pub fn on_release(&mut self) -> Option<(u32, u32, u32, u32)> {
        let rect = self.selection_rect();
        let (anchor, current, dragging) = match &mut self.mode {
            OverlayMode::Zone { anchor, current, dragging } => (anchor, current, dragging),
            OverlayMode::Recording { options, anchor, current, dragging, .. }
                if options.mode == RecordingPickMode::Zone =>
            {
                (anchor, current, dragging)
            }
            OverlayMode::WindowPick { .. }
            | OverlayMode::Recording { .. }
            | OverlayMode::CaptureHud { .. } => return None,
        };
        if !*dragging {
            return None;
        }
        *dragging = false;
        *anchor = None;
        *current = None;

        normalized_selection_u32(rect?)
    }

    /// Return the normalized selection rectangle in physical pixels, if a drag is active.
    pub fn selection_rect(&self) -> Option<RectF> {
        let (anchor, current) = match &self.mode {
            OverlayMode::Zone { anchor, current, .. } => (anchor, current),
            OverlayMode::Recording { options, anchor, current, .. }
                if options.mode == RecordingPickMode::Zone =>
            {
                (anchor, current)
            }
            OverlayMode::CaptureHud { options, anchor, current, .. }
                if options.target == CaptureHudTarget::Zone =>
            {
                (anchor, current)
            }
            OverlayMode::WindowPick { .. }
            | OverlayMode::Recording { .. }
            | OverlayMode::CaptureHud { .. } => return None,
        };
        let (ax, ay) = (*anchor)?;
        let (cx, cy) = (*current)?;
        let x = ax.min(cx);
        let y = ay.min(cy);
        let width = (ax - cx).abs();
        let height = (ay - cy).abs();
        Some(RectF { x, y, width, height })
    }

    /// Render the dimmed overlay scrim, ClearNavy hint/size pill, and active highlight border.
    pub fn render(
        &self,
        config: &ShellConfig,
        phys_w: f32,
        phys_h: f32,
        scale: f32,
        renderer: &mut GlesRenderer,
        text: &mut TextEngine,
    ) {
        if phys_w <= 0.0 || phys_h <= 0.0 {
            return;
        }
        let s = scale.max(0.5);

        match &self.mode {
            OverlayMode::Zone { dragging, .. } => {
                if let Some(raw_sel) = self.selection_rect().filter(|_| *dragging) {
                    let sel = clamp_rect(raw_sel, phys_w, phys_h);
                    let logical_w = (sel.width / s).round().max(0.0) as u32;
                    let logical_h = (sel.height / s).round().max(0.0) as u32;
                    let label = format!("{logical_w} × {logical_h}");
                    render_cutout_highlight(config, phys_w, phys_h, s, sel, &label, renderer, text);
                } else {
                    render_idle_hint(
                        config,
                        phys_w,
                        phys_h,
                        s,
                        "Drag to select region  ·  Esc to cancel",
                        renderer,
                        text,
                    );
                }
            }
            OverlayMode::WindowPick { targets, hovered } => {
                if let Some(target) = hovered.and_then(|idx| targets.get(idx)) {
                    let sel = clamp_rect(target.rect, phys_w, phys_h);
                    let logical_w = (target.rect.width / s).round().max(0.0) as u32;
                    let logical_h = (target.rect.height / s).round().max(0.0) as u32;
                    let label = if target.title.is_empty() {
                        format!("{logical_w} × {logical_h}")
                    } else {
                        format!("{}  ·  {logical_w} × {logical_h}", target.title)
                    };
                    render_cutout_highlight(config, phys_w, phys_h, s, sel, &label, renderer, text);
                } else {
                    render_idle_hint(
                        config,
                        phys_w,
                        phys_h,
                        s,
                        "Click a window to capture  ·  Esc to cancel",
                        renderer,
                        text,
                    );
                }
            }
            OverlayMode::Recording {
                options,
                targets,
                hovered,
                selected_window,
                dragging,
                selected_zone,
                toolbar_hover_t,
                ..
            } => {
                let record_ready = self.is_record_ready();
                match options.mode {
                    RecordingPickMode::Output => {
                        render_idle_hint(
                            config,
                            phys_w,
                            phys_h,
                            s,
                            "Click Record (or Enter) to capture output  ·  Esc to cancel",
                            renderer,
                            text,
                        );
                    }
                    RecordingPickMode::Zone => {
                        let active_sel = if *dragging {
                            self.selection_rect()
                        } else {
                            selected_zone.map(|(x, y, w, h)| RectF {
                                x: x as f32,
                                y: y as f32,
                                width: w as f32,
                                height: h as f32,
                            })
                        };
                        if let Some(raw_sel) = active_sel {
                            let sel = clamp_rect(raw_sel, phys_w, phys_h);
                            let logical_w = (sel.width / s).round().max(0.0) as u32;
                            let logical_h = (sel.height / s).round().max(0.0) as u32;
                            let label = if *dragging {
                                format!("{logical_w} × {logical_h}")
                            } else {
                                format!("{logical_w} × {logical_h}  ·  Click Record or Enter")
                            };
                            render_cutout_highlight(
                                config, phys_w, phys_h, s, sel, &label, renderer, text,
                            );
                        } else {
                            render_idle_hint(
                                config,
                                phys_w,
                                phys_h,
                                s,
                                "Drag to select recording region  ·  Esc to cancel",
                                renderer,
                                text,
                            );
                        }
                    }
                    RecordingPickMode::Window => {
                        let shown = selected_window
                            .and_then(|idx| targets.get(idx).map(|t| (t, true)))
                            .or_else(|| {
                                hovered.and_then(|idx| targets.get(idx).map(|t| (t, false)))
                            });
                        if let Some((target, is_locked)) = shown {
                            let sel = clamp_rect(target.rect, phys_w, phys_h);
                            let logical_w = (target.rect.width / s).round().max(0.0) as u32;
                            let logical_h = (target.rect.height / s).round().max(0.0) as u32;
                            let suffix = if is_locked { "  ·  Click Record or Enter" } else { "" };
                            let label = if target.title.is_empty() {
                                format!("{logical_w} × {logical_h}{suffix}")
                            } else {
                                format!("{}  ·  {logical_w} × {logical_h}{suffix}", target.title)
                            };
                            render_cutout_highlight(
                                config, phys_w, phys_h, s, sel, &label, renderer, text,
                            );
                        } else {
                            render_idle_hint(
                                config,
                                phys_w,
                                phys_h,
                                s,
                                "Click a window to select  ·  Esc to cancel",
                                renderer,
                                text,
                            );
                        }
                    }
                }
                render_recording_toolbar(
                    config,
                    phys_w,
                    phys_h,
                    s,
                    *options,
                    record_ready,
                    toolbar_hover_t,
                    renderer,
                    text,
                );
            }
            OverlayMode::CaptureHud {
                options,
                targets,
                hovered,
                dragging,
                toolbar_hover_t,
                ..
            } => {
                match options.target {
                    CaptureHudTarget::Zone => {
                        if let Some(raw_sel) = self.selection_rect().filter(|_| *dragging) {
                            let sel = clamp_rect(raw_sel, phys_w, phys_h);
                            let logical_w = (sel.width / s).round().max(0.0) as u32;
                            let logical_h = (sel.height / s).round().max(0.0) as u32;
                            let label = format!("{logical_w} × {logical_h}");
                            render_cutout_highlight(
                                config, phys_w, phys_h, s, sel, &label, renderer, text,
                            );
                        } else {
                            render_idle_hint(
                                config,
                                phys_w,
                                phys_h,
                                s,
                                "Drag to select · Hold Space to move",
                                renderer,
                                text,
                            );
                        }
                    }
                    CaptureHudTarget::Window => {
                        if let Some(target) = hovered.and_then(|idx| targets.get(idx)) {
                            let sel = clamp_rect(target.rect, phys_w, phys_h);
                            let logical_w = (target.rect.width / s).round().max(0.0) as u32;
                            let logical_h = (target.rect.height / s).round().max(0.0) as u32;
                            let label = if target.title.is_empty() {
                                format!("{logical_w} × {logical_h}")
                            } else {
                                format!("{}  ·  {logical_w} × {logical_h}", target.title)
                            };
                            render_cutout_highlight(
                                config, phys_w, phys_h, s, sel, &label, renderer, text,
                            );
                        } else {
                            render_idle_hint(
                                config,
                                phys_w,
                                phys_h,
                                s,
                                "Click a window to capture  ·  Esc to cancel",
                                renderer,
                                text,
                            );
                        }
                    }
                    CaptureHudTarget::Full => {
                        render_idle_hint(
                            config,
                            phys_w,
                            phys_h,
                            s,
                            "Click anywhere or press Enter to capture",
                            renderer,
                            text,
                        );
                        let border_w = (2.0 * s).max(2.0);
                        renderer.draw_rounded_rect(
                            RectF { x: 0.0, y: 0.0, width: phys_w, height: phys_h },
                            RoundedRectStyle {
                                fill: Rgba::new(0, 0, 0, 0),
                                radius: 0.0,
                                border_width: border_w,
                                border_color: config.theme.highlight,
                                shadow_radius: 0.0,
                                shadow_offset_y: 0.0,
                                shadow_color: Rgba::new(0, 0, 0, 0),
                            },
                        );
                    }
                }
                if !*dragging {
                    render_capture_hud_toolbar(
                        config,
                        phys_w,
                        phys_h,
                        s,
                        *options,
                        toolbar_hover_t,
                        renderer,
                        text,
                    );
                }
            }
        }
    }
}

fn normalized_selection_u32(rect: RectF) -> Option<(u32, u32, u32, u32)> {
    let x0 = rect.x.max(0.0);
    let y0 = rect.y.max(0.0);
    let x1 = (rect.x + rect.width).max(x0);
    let y1 = (rect.y + rect.height).max(y0);
    let x = x0.round() as u32;
    let y = y0.round() as u32;
    let width = (x1 - x0).round() as u32;
    let height = (y1 - y0).round() as u32;
    if width >= MIN_SELECTION_PX && height >= MIN_SELECTION_PX {
        Some((x, y, width, height))
    } else {
        None
    }
}

fn tick_toolbar_hover_array<const N: usize>(
    active_idx: Option<usize>,
    toolbar_hover_t: &mut [f32; N],
    toolbar_anim_last: &mut Option<Instant>,
    now: Instant,
) -> bool {
    let dt = toolbar_anim_last
        .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
        .unwrap_or(0.0);
    *toolbar_anim_last = Some(now);
    let step = (dt / TOOLBAR_HOVER_ANIM_SECS).clamp(0.0, 1.0);
    let mut animating = false;
    for (idx, t) in toolbar_hover_t.iter_mut().enumerate() {
        let target = if active_idx == Some(idx) { 1.0 } else { 0.0 };
        if (*t - target).abs() <= 1e-4 {
            *t = target;
        } else {
            if *t < target {
                *t = (*t + step).min(target);
            } else {
                *t = (*t - step).max(target);
            }
            if (*t - target).abs() > 1e-4 {
                animating = true;
            } else {
                *t = target;
            }
        }
    }
    if !animating {
        *toolbar_anim_last = None;
    }
    animating
}

fn is_toolbar_hover_animating(active_idx: Option<usize>, toolbar_hover_t: &[f32]) -> bool {
    toolbar_hover_t.iter().enumerate().any(|(idx, &t)| {
        let target = if active_idx == Some(idx) { 1.0 } else { 0.0 };
        (t - target).abs() > 1e-4
    })
}

struct CaptureHudToolbarRects {
    bar: RectF,
    div1: RectF,
    div2: RectF,
    div3: RectF,
    zone: RectF,
    window: RectF,
    full: RectF,
    photo: RectF,
    record: RectF,
    delay: Option<RectF>,
    sys_audio: Option<RectF>,
    mic: Option<RectF>,
    cursor: RectF,
    primary: RectF,
    close: RectF,
}

fn capture_hud_toolbar_rects(
    phys_w: f32,
    phys_h: f32,
    scale: f32,
    media: CaptureHudMedia,
) -> CaptureHudToolbarRects {
    let s = scale.max(0.5);
    let pad_x = 10.0 * s;
    let pad_y = 6.0 * s;
    let btn_h = 30.0 * s;
    let gap = 5.0 * s;
    let div_w = (1.0 * s).max(1.0);
    let div_pad = 7.0 * s;
    let div_slot = div_pad * 2.0 + div_w;
    let div_h = 18.0 * s;

    let w_zone = 68.0 * s;
    let w_window = 82.0 * s;
    let w_full = 62.0 * s;
    let w_photo = 74.0 * s;
    let w_record = 80.0 * s;
    let w_delay = 58.0 * s;
    let w_sys = 62.0 * s;
    let w_mic = 62.0 * s;
    let w_cursor = 72.0 * s;
    let w_primary = 82.0 * s;
    let w_close = 32.0 * s;

    let options_w = match media {
        CaptureHudMedia::Photo => w_delay + gap + w_cursor,
        CaptureHudMedia::Record => w_sys + gap + w_mic + gap + w_cursor,
    };

    let content_w = w_zone
        + gap
        + w_window
        + gap
        + w_full
        + div_slot
        + w_photo
        + gap
        + w_record
        + div_slot
        + options_w
        + div_slot
        + w_primary
        + gap
        + w_close;

    let bar_w = content_w + 2.0 * pad_x;
    let bar_h = btn_h + 2.0 * pad_y;
    let bar_x = (phys_w - bar_w) * 0.5;
    let bar_y = (phys_h - bar_h - 32.0 * s).max(8.0 * s);
    let y = bar_y + pad_y;
    let div_y = y + (btn_h - div_h) * 0.5;

    let mut x = bar_x + pad_x;
    let zone = RectF { x, y, width: w_zone, height: btn_h };
    x += w_zone + gap;
    let window = RectF { x, y, width: w_window, height: btn_h };
    x += w_window + gap;
    let full = RectF { x, y, width: w_full, height: btn_h };
    x += w_full;

    let div1 = RectF { x: x + div_pad, y: div_y, width: div_w, height: div_h };
    x += div_slot;

    let photo = RectF { x, y, width: w_photo, height: btn_h };
    x += w_photo + gap;
    let record = RectF { x, y, width: w_record, height: btn_h };
    x += w_record;

    let div2 = RectF { x: x + div_pad, y: div_y, width: div_w, height: div_h };
    x += div_slot;

    let (delay, sys_audio, mic) = match media {
        CaptureHudMedia::Photo => {
            let d = RectF { x, y, width: w_delay, height: btn_h };
            x += w_delay + gap;
            (Some(d), None, None)
        }
        CaptureHudMedia::Record => {
            let sys = RectF { x, y, width: w_sys, height: btn_h };
            x += w_sys + gap;
            let m = RectF { x, y, width: w_mic, height: btn_h };
            x += w_mic + gap;
            (None, Some(sys), Some(m))
        }
    };
    let cursor = RectF { x, y, width: w_cursor, height: btn_h };
    x += w_cursor;

    let div3 = RectF { x: x + div_pad, y: div_y, width: div_w, height: div_h };
    x += div_slot;

    let primary = RectF { x, y, width: w_primary, height: btn_h };
    x += w_primary + gap;
    let close = RectF { x, y, width: w_close, height: btn_h };

    CaptureHudToolbarRects {
        bar: RectF { x: bar_x, y: bar_y, width: bar_w, height: bar_h },
        div1,
        div2,
        div3,
        zone,
        window,
        full,
        photo,
        record,
        delay,
        sys_audio,
        mic,
        cursor,
        primary,
        close,
    }
}

fn hit_test_capture_hud_button(
    rects: &CaptureHudToolbarRects,
    phys_x: f32,
    phys_y: f32,
) -> Option<CaptureHudButton> {
    if rect_contains(rects.zone, phys_x, phys_y) {
        Some(CaptureHudButton::Zone)
    } else if rect_contains(rects.window, phys_x, phys_y) {
        Some(CaptureHudButton::Window)
    } else if rect_contains(rects.full, phys_x, phys_y) {
        Some(CaptureHudButton::Full)
    } else if rect_contains(rects.photo, phys_x, phys_y) {
        Some(CaptureHudButton::Photo)
    } else if rect_contains(rects.record, phys_x, phys_y) {
        Some(CaptureHudButton::Record)
    } else if rects
        .delay
        .is_some_and(|r| rect_contains(r, phys_x, phys_y))
    {
        Some(CaptureHudButton::Delay)
    } else if rects
        .sys_audio
        .is_some_and(|r| rect_contains(r, phys_x, phys_y))
    {
        Some(CaptureHudButton::SysAudio)
    } else if rects.mic.is_some_and(|r| rect_contains(r, phys_x, phys_y)) {
        Some(CaptureHudButton::Mic)
    } else if rect_contains(rects.cursor, phys_x, phys_y) {
        Some(CaptureHudButton::Cursor)
    } else if rect_contains(rects.primary, phys_x, phys_y) {
        Some(CaptureHudButton::Primary)
    } else if rect_contains(rects.close, phys_x, phys_y) {
        Some(CaptureHudButton::Close)
    } else {
        None
    }
}

struct RecordingToolbarRects {
    bar: RectF,
    output: RectF,
    zone: RectF,
    window: RectF,
    sys_audio: RectF,
    mic: RectF,
    cursor: RectF,
    record: RectF,
}

fn recording_toolbar_rects(phys_w: f32, phys_h: f32, scale: f32) -> RecordingToolbarRects {
    let s = scale.max(0.5);
    let pad_x = 12.0 * s;
    let pad_y = 7.0 * s;
    let btn_h = 30.0 * s;
    let gap = 6.0 * s;
    let group_gap = 12.0 * s;

    let w_output = 68.0 * s;
    let w_zone = 56.0 * s;
    let w_window = 68.0 * s;
    let w_sys_audio = 88.0 * s;
    let w_mic = 48.0 * s;
    let w_cursor = 68.0 * s;
    let w_record = 74.0 * s;

    let content_w = w_output
        + gap
        + w_zone
        + gap
        + w_window
        + group_gap
        + w_sys_audio
        + gap
        + w_mic
        + gap
        + w_cursor
        + group_gap
        + w_record;

    let bar_w = content_w + 2.0 * pad_x;
    let bar_h = btn_h + 2.0 * pad_y;
    let bar_x = (phys_w - bar_w) * 0.5;
    let bar_y = (phys_h - bar_h - 32.0 * s).max(8.0 * s);
    let y = bar_y + pad_y;

    let mut x = bar_x + pad_x;
    let output = RectF { x, y, width: w_output, height: btn_h };
    x += w_output + gap;
    let zone = RectF { x, y, width: w_zone, height: btn_h };
    x += w_zone + gap;
    let window = RectF { x, y, width: w_window, height: btn_h };
    x += w_window + group_gap;
    let sys_audio = RectF { x, y, width: w_sys_audio, height: btn_h };
    x += w_sys_audio + gap;
    let mic = RectF { x, y, width: w_mic, height: btn_h };
    x += w_mic + gap;
    let cursor = RectF { x, y, width: w_cursor, height: btn_h };
    x += w_cursor + group_gap;
    let record = RectF { x, y, width: w_record, height: btn_h };

    RecordingToolbarRects {
        bar: RectF { x: bar_x, y: bar_y, width: bar_w, height: bar_h },
        output,
        zone,
        window,
        sys_audio,
        mic,
        cursor,
        record,
    }
}

fn find_hovered_target(targets: &[WindowPickTarget], phys_x: f32, phys_y: f32) -> Option<usize> {
    targets
        .iter()
        .enumerate()
        .rev()
        .find(|(_, target)| target.floating && rect_contains(target.rect, phys_x, phys_y))
        .or_else(|| {
            targets
                .iter()
                .enumerate()
                .rev()
                .find(|(_, target)| !target.floating && rect_contains(target.rect, phys_x, phys_y))
        })
        .map(|(idx, _)| idx)
}

fn hit_test_toolbar_button(
    rects: &RecordingToolbarRects,
    phys_x: f32,
    phys_y: f32,
) -> Option<RecordingToolbarButton> {
    if rect_contains(rects.output, phys_x, phys_y) {
        Some(RecordingToolbarButton::Output)
    } else if rect_contains(rects.zone, phys_x, phys_y) {
        Some(RecordingToolbarButton::Zone)
    } else if rect_contains(rects.window, phys_x, phys_y) {
        Some(RecordingToolbarButton::Window)
    } else if rect_contains(rects.sys_audio, phys_x, phys_y) {
        Some(RecordingToolbarButton::SysAudio)
    } else if rect_contains(rects.mic, phys_x, phys_y) {
        Some(RecordingToolbarButton::Mic)
    } else if rect_contains(rects.cursor, phys_x, phys_y) {
        Some(RecordingToolbarButton::Cursor)
    } else if rect_contains(rects.record, phys_x, phys_y) {
        Some(RecordingToolbarButton::Record)
    } else {
        None
    }
}

fn lerp_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let mix = |ca: u8, cb: u8| -> u8 {
        (f32::from(ca) + (f32::from(cb) - f32::from(ca)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgba::new(mix(a.r, b.r), mix(a.g, b.g), mix(a.b, b.b), mix(a.a, b.a))
}

#[allow(clippy::too_many_arguments)]
fn render_recording_toolbar(
    config: &ShellConfig,
    phys_w: f32,
    phys_h: f32,
    s: f32,
    options: RecordingOverlayOptions,
    record_ready: bool,
    hover_t: &[f32; TOOLBAR_BUTTON_COUNT],
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
) {
    let theme = &config.theme;
    let rects = recording_toolbar_rects(phys_w, phys_h, s);
    let white = Rgba::new(255, 255, 255, 255);

    let toggle_colors = |active: bool, t: f32| {
        let ease = 1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(2);
        if active {
            let fill = lerp_rgba(theme.highlight, white, 0.16 * ease);
            let border = lerp_rgba(theme.highlight, white, 0.38 * ease);
            (fill, border, theme.background, true, ease)
        } else {
            let fill = lerp_rgba(theme.surface, theme.accent, 0.55 * ease);
            let border = lerp_rgba(theme.accent, theme.highlight, 0.85 * ease);
            let fg = lerp_rgba(theme.secondary_text, theme.text, ease);
            (fill, border, fg, false, ease)
        }
    };

    let record_colors = if record_ready {
        let t = hover_t[RecordingToolbarButton::Record.index()].clamp(0.0, 1.0);
        let ease = 1.0 - (1.0 - t).powi(2);
        let fill = lerp_rgba(theme.danger, white, 0.18 * ease);
        let border = lerp_rgba(theme.danger, white, 0.48 * ease);
        (fill, border, theme.background, true, ease)
    } else {
        (fade_rgba(theme.danger, 0.25), fade_rgba(theme.danger, 0.42), theme.muted, false, 0.0)
    };

    let buttons = vec![
        (
            rects.output,
            "Output",
            toggle_colors(
                options.mode == RecordingPickMode::Output,
                hover_t[RecordingToolbarButton::Output.index()],
            ),
        ),
        (
            rects.zone,
            "Zone",
            toggle_colors(
                options.mode == RecordingPickMode::Zone,
                hover_t[RecordingToolbarButton::Zone.index()],
            ),
        ),
        (
            rects.window,
            "Window",
            toggle_colors(
                options.mode == RecordingPickMode::Window,
                hover_t[RecordingToolbarButton::Window.index()],
            ),
        ),
        (
            rects.sys_audio,
            "Sys Audio",
            toggle_colors(options.system_audio, hover_t[RecordingToolbarButton::SysAudio.index()]),
        ),
        (
            rects.mic,
            "Mic",
            toggle_colors(options.mic_audio, hover_t[RecordingToolbarButton::Mic.index()]),
        ),
        (
            rects.cursor,
            "Cursor",
            toggle_colors(options.paint_cursors, hover_t[RecordingToolbarButton::Cursor.index()]),
        ),
        (rects.record, "Record", record_colors),
    ];

    let mut shaped_buttons = Vec::new();
    for _attempt in 0..4 {
        let gen_before = text.atlas().generation();
        shaped_buttons = buttons
            .iter()
            .map(|&(mut rect, label, (fill, border, fg, bold, ease))| {
                rect.y -= 1.5 * s * ease;
                let shaped = text.shape_line(label, &theme.font, 12.0 * s, bold, None);
                (rect, shaped, fill, border, fg)
            })
            .collect();
        if text.atlas().generation() == gen_before {
            break;
        }
    }

    renderer.sync_text_atlas(text);
    renderer.draw_rounded_rect(
        rects.bar,
        pill_style(fade_rgba(theme.background, 0.96), theme.accent, 12.0 * s, s),
    );
    let border_w = (1.0 * s).max(1.0);
    for (rect, shaped, fill, border, fg) in &shaped_buttons {
        renderer.draw_rounded_rect(
            *rect,
            RoundedRectStyle {
                fill: *fill,
                radius: 7.0 * s,
                border_width: border_w,
                border_color: *border,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            },
        );
        let tx = rect.x + (rect.width - shaped.width) * 0.5;
        let ty = rect.y + (rect.height - shaped.height) * 0.5;
        renderer.draw_text(tx, ty, shaped, *fg);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_capture_hud_toolbar(
    config: &ShellConfig,
    phys_w: f32,
    phys_h: f32,
    s: f32,
    options: CaptureHudOptions,
    hover_t: &[f32; CAPTURE_HUD_BUTTON_COUNT],
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
) {
    let theme = &config.theme;
    let rects = capture_hud_toolbar_rects(phys_w, phys_h, s, options.media);
    let white = Rgba::new(255, 255, 255, 255);

    let toggle_colors = |active: bool, t: f32| {
        let ease = 1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(2);
        if active {
            let fill = lerp_rgba(theme.highlight, white, 0.16 * ease);
            let border = lerp_rgba(theme.highlight, white, 0.38 * ease);
            (fill, border, theme.background, true, ease)
        } else {
            let fill = lerp_rgba(theme.surface, theme.accent, 0.55 * ease);
            let border = lerp_rgba(theme.accent, theme.highlight, 0.85 * ease);
            let fg = lerp_rgba(theme.secondary_text, theme.text, ease);
            (fill, border, fg, false, ease)
        }
    };

    let primary_colors = {
        let t = hover_t[CaptureHudButton::Primary.index()].clamp(0.0, 1.0);
        let ease = 1.0 - (1.0 - t).powi(2);
        let base = match options.media {
            CaptureHudMedia::Photo => theme.highlight,
            CaptureHudMedia::Record => theme.danger,
        };
        let fill = lerp_rgba(base, white, 0.18 * ease);
        let border = lerp_rgba(base, white, 0.48 * ease);
        (fill, border, theme.background, true, ease)
    };

    let close_colors = {
        let t = hover_t[CaptureHudButton::Close.index()].clamp(0.0, 1.0);
        let ease = 1.0 - (1.0 - t).powi(2);
        let fill = lerp_rgba(theme.surface, theme.danger, 0.35 * ease);
        let border = lerp_rgba(theme.accent, theme.danger, 0.75 * ease);
        let fg = lerp_rgba(theme.secondary_text, theme.text, ease);
        (fill, border, fg, false, ease)
    };

    let delay_label = format!("\u{f017} {}s", options.delay_secs);
    let primary_label = match options.media {
        CaptureHudMedia::Photo => "Capture",
        CaptureHudMedia::Record => "Record",
    };

    let mut buttons = vec![
        (
            rects.zone,
            "\u{f0565} Zone".to_string(),
            toggle_colors(
                options.target == CaptureHudTarget::Zone,
                hover_t[CaptureHudButton::Zone.index()],
            ),
        ),
        (
            rects.window,
            "\u{f2d0} Window".to_string(),
            toggle_colors(
                options.target == CaptureHudTarget::Window,
                hover_t[CaptureHudButton::Window.index()],
            ),
        ),
        (
            rects.full,
            "\u{f108} Full".to_string(),
            toggle_colors(
                options.target == CaptureHudTarget::Full,
                hover_t[CaptureHudButton::Full.index()],
            ),
        ),
        (
            rects.photo,
            "\u{f030} Photo".to_string(),
            toggle_colors(
                options.media == CaptureHudMedia::Photo,
                hover_t[CaptureHudButton::Photo.index()],
            ),
        ),
        (
            rects.record,
            "\u{f111} Record".to_string(),
            toggle_colors(
                options.media == CaptureHudMedia::Record,
                hover_t[CaptureHudButton::Record.index()],
            ),
        ),
    ];

    if let Some(delay_rect) = rects.delay {
        buttons.push((
            delay_rect,
            delay_label,
            toggle_colors(options.delay_secs > 0, hover_t[CaptureHudButton::Delay.index()]),
        ));
    }
    if let Some(sys_rect) = rects.sys_audio {
        buttons.push((
            sys_rect,
            "\u{f028} Sys".to_string(),
            toggle_colors(options.system_audio, hover_t[CaptureHudButton::SysAudio.index()]),
        ));
    }
    if let Some(mic_rect) = rects.mic {
        buttons.push((
            mic_rect,
            "\u{f036c} Mic".to_string(),
            toggle_colors(options.mic_audio, hover_t[CaptureHudButton::Mic.index()]),
        ));
    }

    buttons.push((
        rects.cursor,
        "Cursor".to_string(),
        toggle_colors(options.paint_cursors, hover_t[CaptureHudButton::Cursor.index()]),
    ));
    buttons.push((rects.primary, primary_label.to_string(), primary_colors));
    buttons.push((rects.close, "✕".to_string(), close_colors));

    let mut shaped_buttons = Vec::new();
    for _attempt in 0..4 {
        let gen_before = text.atlas().generation();
        shaped_buttons = buttons
            .iter()
            .map(|(rect, label, (fill, border, fg, bold, ease))| {
                let mut rect = *rect;
                rect.y -= 1.5 * s * *ease;
                let shaped = text.shape_line(label, &theme.font, 12.0 * s, *bold, None);
                (rect, shaped, *fill, *border, *fg)
            })
            .collect();
        if text.atlas().generation() == gen_before {
            break;
        }
    }

    renderer.sync_text_atlas(text);
    renderer.draw_rounded_rect(
        rects.bar,
        pill_style(fade_rgba(theme.background, 0.92), fade_rgba(theme.accent, 0.85), 14.0 * s, s),
    );
    let div_style = flat_style(fade_rgba(theme.accent, 0.55));
    for div in [rects.div1, rects.div2, rects.div3] {
        renderer.draw_rounded_rect(div, div_style);
    }

    let border_w = (1.0 * s).max(1.0);
    for (rect, shaped, fill, border, fg) in &shaped_buttons {
        renderer.draw_rounded_rect(
            *rect,
            RoundedRectStyle {
                fill: *fill,
                radius: 8.0 * s,
                border_width: border_w,
                border_color: *border,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            },
        );
        let tx = rect.x + (rect.width - shaped.width) * 0.5;
        let ty = rect.y + (rect.height - shaped.height) * 0.5;
        renderer.draw_text(tx, ty, shaped, *fg);
    }
}

fn rect_contains(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

fn clamp_rect(raw: RectF, phys_w: f32, phys_h: f32) -> RectF {
    let x0 = raw.x.clamp(0.0, phys_w);
    let y0 = raw.y.clamp(0.0, phys_h);
    let x1 = (raw.x + raw.width).clamp(x0, phys_w);
    let y1 = (raw.y + raw.height).clamp(y0, phys_h);
    RectF { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }
}

#[allow(clippy::too_many_arguments)]
fn render_cutout_highlight(
    config: &ShellConfig,
    phys_w: f32,
    phys_h: f32,
    s: f32,
    sel: RectF,
    label: &str,
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
) {
    let theme = &config.theme;

    // 4 surrounding dim scrims so the selected region/window stays 100% clear and undimmed.
    let scrims = [
        RectF { x: 0.0, y: 0.0, width: phys_w, height: sel.y },
        RectF {
            x: 0.0,
            y: sel.y + sel.height,
            width: phys_w,
            height: (phys_h - (sel.y + sel.height)).max(0.0),
        },
        RectF { x: 0.0, y: sel.y, width: sel.x, height: sel.height },
        RectF {
            x: sel.x + sel.width,
            y: sel.y,
            width: (phys_w - (sel.x + sel.width)).max(0.0),
            height: sel.height,
        },
    ];
    for rect in scrims {
        renderer.draw_rounded_rect(rect, flat_style(SCRIM_COLOR));
    }

    let border_w = (2.0 * s).max(2.0);
    if sel.width > 0.0 || sel.height > 0.0 {
        renderer.draw_rounded_rect(
            RectF {
                x: sel.x - border_w,
                y: sel.y - border_w,
                width: sel.width + 2.0 * border_w,
                height: sel.height + 2.0 * border_w,
            },
            RoundedRectStyle {
                fill: Rgba::new(0, 0, 0, 0),
                radius: 0.0,
                border_width: border_w,
                border_color: theme.highlight,
                shadow_radius: 0.0,
                shadow_offset_y: 0.0,
                shadow_color: Rgba::new(0, 0, 0, 0),
            },
        );
    }

    let shaped = text.shape_line(label, &theme.font, 12.0 * s, true, None);
    let pad_x = 10.0 * s;
    let pad_y = 5.0 * s;
    let pill_w = shaped.width + 2.0 * pad_x;
    let pill_h = shaped.height + 2.0 * pad_y;
    let gap = 8.0 * s;
    let margin = 4.0 * s;

    let pill_x = sel.x.clamp(margin, (phys_w - pill_w - margin).max(margin));
    let pill_y = if sel.y >= pill_h + gap + margin {
        sel.y - pill_h - gap
    } else if sel.y + sel.height + pill_h + gap + margin <= phys_h {
        sel.y + sel.height + gap
    } else {
        (sel.y + gap).clamp(margin, (phys_h - pill_h - margin).max(margin))
    };

    renderer.sync_text_atlas(text);
    renderer.draw_rounded_rect(
        RectF { x: pill_x, y: pill_y, width: pill_w, height: pill_h },
        pill_style(theme.background, theme.accent, 6.0 * s, s),
    );
    renderer.draw_text(pill_x + pad_x, pill_y + pad_y, &shaped, theme.text);
}

fn render_idle_hint(
    config: &ShellConfig,
    phys_w: f32,
    phys_h: f32,
    s: f32,
    hint: &str,
    renderer: &mut GlesRenderer,
    text: &mut TextEngine,
) {
    let theme = &config.theme;
    renderer.draw_rounded_rect(
        RectF { x: 0.0, y: 0.0, width: phys_w, height: phys_h },
        flat_style(SCRIM_COLOR),
    );

    let shaped = text.shape_line(hint, &theme.font, 13.0 * s, false, None);
    let pad_x = 18.0 * s;
    let pad_y = 10.0 * s;
    let pill_w = shaped.width + 2.0 * pad_x;
    let pill_h = shaped.height + 2.0 * pad_y;
    let pill_x = (phys_w - pill_w) * 0.5;
    let pill_y = (phys_h - pill_h) * 0.5;

    renderer.sync_text_atlas(text);
    renderer.draw_rounded_rect(
        RectF { x: pill_x, y: pill_y, width: pill_w, height: pill_h },
        pill_style(theme.background, theme.accent, 10.0 * s, s),
    );
    renderer.draw_text(pill_x + pad_x, pill_y + pad_y, &shaped, theme.text);
}

fn flat_style(fill: Rgba) -> RoundedRectStyle {
    RoundedRectStyle {
        fill,
        radius: 0.0,
        border_width: 0.0,
        border_color: Rgba::new(0, 0, 0, 0),
        shadow_radius: 0.0,
        shadow_offset_y: 0.0,
        shadow_color: Rgba::new(0, 0, 0, 0),
    }
}

fn pill_style(fill: Rgba, border_color: Rgba, radius: f32, scale: f32) -> RoundedRectStyle {
    RoundedRectStyle {
        fill,
        radius,
        border_width: (1.0 * scale).max(1.0),
        border_color,
        shadow_radius: 12.0 * scale,
        shadow_offset_y: 4.0 * scale,
        shadow_color: Rgba::new(0, 0, 0, 90),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_overlay_tracks_drag_selection_in_any_direction() {
        let mut view = ScreenshotOverlayView::new();
        assert!(!view.is_window_pick());
        assert!(view.hovered_window_target().is_none());
        assert!(view.selection_rect().is_none());
        assert!(!view.on_motion(50.0, 50.0));
        assert_eq!(view.on_release(), None);

        // Drag bottom-right to top-left.
        view.on_press(320.0, 240.0);
        assert!(view.on_motion(120.0, 90.0));
        let rect = view.selection_rect().expect("selection rect during drag");
        assert_eq!(rect.x, 120.0);
        assert_eq!(rect.y, 90.0);
        assert_eq!(rect.width, 200.0);
        assert_eq!(rect.height, 150.0);

        assert_eq!(view.on_release(), Some((120, 90, 200, 150)));
        assert!(view.selection_rect().is_none());

        // Drag top-right to bottom-left.
        view.on_press(400.0, 100.0);
        assert!(view.on_motion(250.0, 220.0));
        let rect = view
            .selection_rect()
            .expect("selection rect during second drag");
        assert_eq!(rect.x, 250.0);
        assert_eq!(rect.y, 100.0);
        assert_eq!(rect.width, 150.0);
        assert_eq!(rect.height, 120.0);
        assert_eq!(view.on_release(), Some((250, 100, 150, 120)));

        // Too-small (< 4x4) click returns None and resets drag state.
        view.on_press(100.0, 100.0);
        assert!(view.on_motion(103.0, 102.0));
        assert_eq!(view.on_release(), None);
        assert!(view.selection_rect().is_none());
    }

    #[test]
    fn window_pick_prefers_floating_over_tiled_and_topmost_wins() {
        let targets = vec![
            WindowPickTarget {
                window_id: 1,
                title: "Tiled Left".to_string(),
                foreign_toplevel_id: Some("tl-1".to_string()),
                rect: RectF { x: 0.0, y: 0.0, width: 640.0, height: 720.0 },
                floating: false,
            },
            WindowPickTarget {
                window_id: 2,
                title: "Floating Lower".to_string(),
                foreign_toplevel_id: Some("tl-2".to_string()),
                rect: RectF { x: 200.0, y: 150.0, width: 300.0, height: 240.0 },
                floating: true,
            },
            WindowPickTarget {
                window_id: 3,
                title: "Floating Top".to_string(),
                foreign_toplevel_id: Some("tl-3".to_string()),
                rect: RectF { x: 280.0, y: 200.0, width: 260.0, height: 200.0 },
                floating: true,
            },
            WindowPickTarget {
                window_id: 4,
                title: "Tiled Right".to_string(),
                foreign_toplevel_id: Some("tl-4".to_string()),
                rect: RectF { x: 640.0, y: 0.0, width: 640.0, height: 720.0 },
                floating: false,
            },
        ];

        let mut view = ScreenshotOverlayView::new_window_pick(targets);
        assert!(view.is_window_pick());
        assert!(view.hovered_window_target().is_none());

        // Inside Tiled Left only.
        assert!(view.on_motion(50.0, 50.0));
        assert_eq!(view.hovered_window_target().map(|t| t.window_id), Some(1));
        // Same target -> no change.
        assert!(!view.on_motion(60.0, 60.0));

        // Inside overlap of Floating Lower, Floating Top, and Tiled Left -> topmost floating wins.
        assert!(view.on_motion(320.0, 240.0));
        assert_eq!(view.hovered_window_target().map(|t| t.window_id), Some(3));

        // Inside Floating Lower only (over Tiled Left) -> Floating Lower wins over tiled even
        // though Tiled Right comes later in the list.
        assert!(view.on_motion(220.0, 180.0));
        assert_eq!(view.hovered_window_target().map(|t| t.window_id), Some(2));

        // Inside Tiled Right.
        assert!(view.on_motion(800.0, 100.0));
        assert_eq!(view.hovered_window_target().map(|t| t.window_id), Some(4));

        // Outside all windows.
        assert!(view.on_motion(2000.0, 2000.0));
        assert!(view.hovered_window_target().is_none());
        assert!(!view.on_motion(2001.0, 2001.0));
    }

    #[test]
    fn recording_overlay_toolbar_toggles_modes_audio_and_starts_output() {
        let mut cfg = RecordingUserConfig::default();
        cfg.audio = AudioCaptureMode::SystemMonitor;
        cfg.paint_cursors = true;

        let initial_opts = RecordingOverlayOptions::from_config(&cfg);
        assert_eq!(initial_opts.mode, RecordingPickMode::Output);
        assert!(initial_opts.system_audio);
        assert!(!initial_opts.mic_audio);
        assert!(initial_opts.paint_cursors);
        assert_eq!(initial_opts.audio_mode(), AudioCaptureMode::SystemMonitor);

        let targets = vec![WindowPickTarget {
            window_id: 7,
            title: "Editor".to_string(),
            foreign_toplevel_id: Some("tl-7".to_string()),
            rect: RectF { x: 40.0, y: 50.0, width: 300.0, height: 200.0 },
            floating: false,
        }];
        let mut view = ScreenshotOverlayView::new_recording(targets, initial_opts);
        assert!(view.is_recording());
        assert!(!view.is_window_pick());
        assert!(view.hovered_window_target().is_none());

        let (phys_w, phys_h, scale) = (1280.0, 720.0, 1.0);
        let center_of = |r: RectF| (r.x + r.width * 0.5, r.y + r.height * 0.5);

        let rects = recording_toolbar_rects(phys_w, phys_h, scale);

        // Toggle Sys Audio off -> None.
        let (x, y) = center_of(rects.sys_audio);
        assert_eq!(
            view.on_press_recording(x, y, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::ToolbarUpdated
        );
        assert_eq!(view.recording_options().unwrap().audio_mode(), AudioCaptureMode::None);

        // Toggle Mic on -> Microphone; Sys Audio back on -> Both.
        let (x, y) = center_of(rects.mic);
        assert_eq!(
            view.on_press_recording(x, y, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::ToolbarUpdated
        );
        assert_eq!(view.recording_options().unwrap().audio_mode(), AudioCaptureMode::Microphone);

        let (x, y) = center_of(rects.sys_audio);
        assert_eq!(
            view.on_press_recording(x, y, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::ToolbarUpdated
        );
        assert_eq!(view.recording_options().unwrap().audio_mode(), AudioCaptureMode::Both);

        // Toggle Cursor off.
        let (x, y) = center_of(rects.cursor);
        assert_eq!(
            view.on_press_recording(x, y, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::ToolbarUpdated
        );
        assert!(!view.recording_options().unwrap().paint_cursors);

        // Click Record button in Output mode (always ready).
        assert!(view.is_record_ready());
        let (x, y) = center_of(rects.record);
        assert_eq!(
            view.on_press_recording(x, y, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::StartRecording
        );

        // Switch to Zone mode: bar keeps the same width, Record starts disabled until dragged.
        let (x, y) = center_of(rects.zone);
        assert_eq!(
            view.on_press_recording(x, y, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::ToolbarUpdated
        );
        assert_eq!(view.recording_options().unwrap().mode, RecordingPickMode::Zone);
        assert!(!view.is_window_pick());
        assert!(!view.is_record_ready());
        let (rx, ry) = center_of(rects.record);
        assert_eq!(
            view.on_press_recording(rx, ry, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::ToolbarUpdated
        );

        // Canvas press falls through, then dragging and finishing locks the zone and enables Record.
        assert_eq!(
            view.on_press_recording(100.0, 100.0, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::CanvasPress
        );
        assert!(view.selection_rect().is_none());
        view.on_press(100.0, 100.0);
        assert!(view.on_motion(260.0, 220.0));
        assert!(view.selection_rect().is_some());
        assert!(view.finish_recording_zone_drag());
        assert_eq!(view.selected_recording_zone(), Some((100, 100, 160, 120)));
        assert!(view.is_record_ready());
        assert_eq!(
            view.on_press_recording(rx, ry, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::StartRecording
        );

        // Switching to Window mode clears any Zone selection and disables Record until a window is picked.
        let (x, y) = center_of(rects.window);
        assert_eq!(
            view.on_press_recording(x, y, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::ToolbarUpdated
        );
        assert_eq!(view.recording_options().unwrap().mode, RecordingPickMode::Window);
        assert!(view.is_window_pick());
        assert!(view.selected_recording_zone().is_none());
        assert!(!view.is_record_ready());

        // Rescale targets, select window -> enables Record.
        view.rescale_targets(2.0);
        assert!(view.on_motion(100.0, 120.0));
        assert_eq!(view.hovered_window_target().map(|t| t.window_id), Some(7));
        assert!(view.select_recording_window(100.0, 120.0));
        assert_eq!(view.selected_recording_window().map(|t| t.window_id), Some(7));
        assert!(view.is_record_ready());
        assert_eq!(
            view.on_press_recording(rx, ry, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::StartRecording
        );

        // Switching back to Output clears hovered/selected window target.
        let (x, y) = center_of(rects.output);
        assert_eq!(
            view.on_press_recording(x, y, phys_w, phys_h, scale),
            RecordingOverlayPressOutcome::ToolbarUpdated
        );
        assert!(view.hovered_window_target().is_none());
        assert!(view.selected_recording_window().is_none());
        assert!(view.is_record_ready());
    }

    #[test]
    fn capture_hud_instant_drag_and_space_reposition() {
        let cfg = RecordingUserConfig::default();
        let opts = CaptureHudOptions::for_photo(CaptureHudTarget::Zone, 0, &cfg);
        let mut view = ScreenshotOverlayView::new_capture_hud(Vec::new(), opts);
        assert!(view.is_capture_hud());
        assert!(!view.is_dragging_zone());
        assert!(!view.is_window_pick());
        assert!(!view.is_record_ready());

        let (phys_w, phys_h, scale) = (1280.0, 720.0, 1.0);
        assert!(matches!(
            view.on_press_capture_hud(100.0, 100.0, phys_w, phys_h, scale),
            CaptureHudPressOutcome::StartZoneDrag
        ));
        assert!(view.is_dragging_zone());
        assert_eq!(
            view.cursor_target_at(100.0, 100.0, phys_w, phys_h, scale),
            OverlayCursorTarget::CanvasCrosshair
        );
        // Toolbar hit-testing and hover are suppressed during active drag.
        let rects = capture_hud_toolbar_rects(phys_w, phys_h, scale, CaptureHudMedia::Photo);
        let (cx, cy) =
            (rects.close.x + rects.close.width * 0.5, rects.close.y + rects.close.height * 0.5);
        assert_eq!(
            view.cursor_target_at(cx, cy, phys_w, phys_h, scale),
            OverlayCursorTarget::CanvasCrosshair
        );
        assert!(!view.on_toolbar_motion(cx, cy, phys_w, phys_h, scale, Instant::now()));

        assert!(view.on_motion(300.0, 250.0));
        let rect = view.selection_rect().expect("selection rect during drag");
        assert_eq!((rect.x, rect.y, rect.width, rect.height), (100.0, 100.0, 200.0, 150.0));

        // Hold Space and slide selection box smoothly.
        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_space, true),
            CaptureHudKeyOutcome::Handled { delay_changed: false }
        );
        assert!(view.on_motion(350.0, 280.0));
        let rect = view
            .selection_rect()
            .expect("selection rect after Space slide");
        assert_eq!((rect.x, rect.y, rect.width, rect.height), (150.0, 130.0, 200.0, 150.0));

        // Release Space -> normal corner resizing resumes.
        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_space, false),
            CaptureHudKeyOutcome::Handled { delay_changed: false }
        );
        assert_eq!(view.on_release_capture_hud(), Some((150, 130, 200, 150)));
        assert!(!view.is_dragging_zone());
        assert!(view.selection_rect().is_none());

        // Tiny < 4x4 drag returns None and restores toolbar cleanly.
        assert!(matches!(
            view.on_press_capture_hud(50.0, 50.0, phys_w, phys_h, scale),
            CaptureHudPressOutcome::StartZoneDrag
        ));
        assert!(view.on_motion(52.0, 52.0));
        assert_eq!(view.on_release_capture_hud(), None);
        assert!(!view.is_dragging_zone());
    }

    #[test]
    fn capture_hud_toolbar_hit_tests_modes_delay_cursor_and_cancel() {
        let mut cfg = RecordingUserConfig::default();
        cfg.audio = AudioCaptureMode::SystemMonitor;
        cfg.paint_cursors = true;
        let opts = CaptureHudOptions::for_photo(CaptureHudTarget::Zone, 0, &cfg);
        let mut view = ScreenshotOverlayView::new_capture_hud(Vec::new(), opts);

        let (phys_w, phys_h, scale) = (1280.0, 720.0, 1.0);
        let center_of = |r: RectF| (r.x + r.width * 0.5, r.y + r.height * 0.5);

        let photo_rects = capture_hud_toolbar_rects(phys_w, phys_h, scale, CaptureHudMedia::Photo);

        // Switch target modes via toolbar.
        let (x, y) = center_of(photo_rects.window);
        assert!(matches!(
            view.on_press_capture_hud(x, y, phys_w, phys_h, scale),
            CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
        ));
        assert_eq!(view.capture_hud_options().unwrap().target, CaptureHudTarget::Window);
        assert!(view.is_window_pick());

        let (x, y) = center_of(photo_rects.full);
        assert!(matches!(
            view.on_press_capture_hud(x, y, phys_w, phys_h, scale),
            CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
        ));
        assert_eq!(view.capture_hud_options().unwrap().target, CaptureHudTarget::Full);

        let (x, y) = center_of(photo_rects.zone);
        assert!(matches!(
            view.on_press_capture_hud(x, y, phys_w, phys_h, scale),
            CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
        ));
        assert_eq!(view.capture_hud_options().unwrap().target, CaptureHudTarget::Zone);

        // Cycle delay 0 -> 3 -> 5 -> 10 -> 0.
        let (dx, dy) = center_of(photo_rects.delay.unwrap());
        for expected in [3u8, 5, 10, 0] {
            assert!(matches!(
                view.on_press_capture_hud(dx, dy, phys_w, phys_h, scale),
                CaptureHudPressOutcome::ToolbarUpdated { delay_changed: true }
            ));
            assert_eq!(view.capture_hud_options().unwrap().delay_secs, expected);
        }

        // Toggle cursor off & back on.
        let (cx, cy) = center_of(photo_rects.cursor);
        assert!(matches!(
            view.on_press_capture_hud(cx, cy, phys_w, phys_h, scale),
            CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
        ));
        assert!(!view.capture_hud_options().unwrap().paint_cursors);

        // Switch Photo -> Record, check audio toggles & StartRecording primary button.
        let (rx, ry) = center_of(photo_rects.record);
        assert!(matches!(
            view.on_press_capture_hud(rx, ry, phys_w, phys_h, scale),
            CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
        ));
        assert_eq!(view.capture_hud_options().unwrap().media, CaptureHudMedia::Record);
        assert!(view.is_record_ready());

        let rec_rects = capture_hud_toolbar_rects(phys_w, phys_h, scale, CaptureHudMedia::Record);
        let (mx, my) = center_of(rec_rects.mic.unwrap());
        assert!(matches!(
            view.on_press_capture_hud(mx, my, phys_w, phys_h, scale),
            CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
        ));
        assert_eq!(view.capture_hud_options().unwrap().audio_mode(), AudioCaptureMode::Both);

        let (sx, sy) = center_of(rec_rects.sys_audio.unwrap());
        assert!(matches!(
            view.on_press_capture_hud(sx, sy, phys_w, phys_h, scale),
            CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
        ));
        assert_eq!(view.capture_hud_options().unwrap().audio_mode(), AudioCaptureMode::Microphone);

        let (px, py) = center_of(rec_rects.primary);
        assert!(matches!(
            view.on_press_capture_hud(px, py, phys_w, phys_h, scale),
            CaptureHudPressOutcome::StartRecording
        ));

        // Switch back to Photo -> primary button returns CaptureFull, close returns Cancel.
        let (phx, phy) = center_of(rec_rects.photo);
        assert!(matches!(
            view.on_press_capture_hud(phx, phy, phys_w, phys_h, scale),
            CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
        ));
        let (px, py) = center_of(photo_rects.primary);
        assert!(matches!(
            view.on_press_capture_hud(px, py, phys_w, phys_h, scale),
            CaptureHudPressOutcome::CaptureFull
        ));
        let (clx, cly) = center_of(photo_rects.close);
        assert!(matches!(
            view.on_press_capture_hud(clx, cly, phys_w, phys_h, scale),
            CaptureHudPressOutcome::Cancel
        ));
    }

    #[test]
    fn capture_hud_window_and_full_instant_click() {
        let cfg = RecordingUserConfig::default();
        let targets = vec![WindowPickTarget {
            window_id: 42,
            title: "Browser".to_string(),
            foreign_toplevel_id: Some("tl-42".to_string()),
            rect: RectF { x: 100.0, y: 100.0, width: 400.0, height: 300.0 },
            floating: false,
        }];
        let (phys_w, phys_h, scale) = (1280.0, 720.0, 1.0);

        let opts = CaptureHudOptions::for_photo(CaptureHudTarget::Window, 0, &cfg);
        let mut view = ScreenshotOverlayView::new_capture_hud(targets, opts);
        assert!(view.is_window_pick());
        assert_eq!(
            view.cursor_target_at(200.0, 200.0, phys_w, phys_h, scale),
            OverlayCursorTarget::CanvasPointer
        );
        assert!(view.on_motion(200.0, 200.0));
        assert_eq!(view.hovered_window_target().map(|t| t.window_id), Some(42));

        // Clicking empty canvas misses and keeps overlay open.
        assert!(matches!(
            view.on_press_capture_hud(20.0, 20.0, phys_w, phys_h, scale),
            CaptureHudPressOutcome::ToolbarUpdated { delay_changed: false }
        ));
        assert!(view.hovered_window_target().is_none());

        // Clicking window target triggers CaptureWindow immediately.
        match view.on_press_capture_hud(250.0, 250.0, phys_w, phys_h, scale) {
            CaptureHudPressOutcome::CaptureWindow(target) => assert_eq!(target.window_id, 42),
            other => panic!("expected CaptureWindow, got {other:?}"),
        }

        // Full mode returns CaptureFull in Photo and StartRecording in Record.
        let mut photo_full = ScreenshotOverlayView::new_capture_hud(
            Vec::new(),
            CaptureHudOptions::for_photo(CaptureHudTarget::Full, 0, &cfg),
        );
        assert!(matches!(
            photo_full.on_press_capture_hud(400.0, 300.0, phys_w, phys_h, scale),
            CaptureHudPressOutcome::CaptureFull
        ));

        let mut record_full = ScreenshotOverlayView::new_capture_hud(
            Vec::new(),
            CaptureHudOptions::for_record(&cfg, 0),
        );
        assert!(matches!(
            record_full.on_press_capture_hud(400.0, 300.0, phys_w, phys_h, scale),
            CaptureHudPressOutcome::StartRecording
        ));
    }

    #[test]
    fn capture_hud_keyboard_shortcuts() {
        let cfg = RecordingUserConfig::default();
        let opts = CaptureHudOptions::for_photo(CaptureHudTarget::Zone, 0, &cfg);
        let mut view = ScreenshotOverlayView::new_capture_hud(Vec::new(), opts);

        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_2, true),
            CaptureHudKeyOutcome::Handled { delay_changed: false }
        );
        assert_eq!(view.capture_hud_options().unwrap().target, CaptureHudTarget::Window);

        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_3, true),
            CaptureHudKeyOutcome::Handled { delay_changed: false }
        );
        assert_eq!(view.capture_hud_options().unwrap().target, CaptureHudTarget::Full);

        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_1, true),
            CaptureHudKeyOutcome::Handled { delay_changed: false }
        );
        assert_eq!(view.capture_hud_options().unwrap().target, CaptureHudTarget::Zone);

        // Cycle delay in Photo mode.
        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_d, true),
            CaptureHudKeyOutcome::Handled { delay_changed: true }
        );
        assert_eq!(view.capture_hud_options().unwrap().delay_secs, 3);

        // Toggle cursor.
        let before_cursor = view.capture_hud_options().unwrap().paint_cursors;
        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_c, true),
            CaptureHudKeyOutcome::Handled { delay_changed: false }
        );
        assert_eq!(view.capture_hud_options().unwrap().paint_cursors, !before_cursor);

        // Toggle Photo <-> Record.
        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_r, true),
            CaptureHudKeyOutcome::Handled { delay_changed: false }
        );
        assert_eq!(view.capture_hud_options().unwrap().media, CaptureHudMedia::Record);

        // Delay shortcut is ignored in Record mode.
        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_d, true),
            CaptureHudKeyOutcome::Ignored
        );

        // Enter triggers capture; Escape cancels.
        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_Return, true),
            CaptureHudKeyOutcome::TriggerCapture
        );
        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_Escape, true),
            CaptureHudKeyOutcome::Cancel
        );

        // Key release of non-Space keys is ignored.
        assert_eq!(
            view.handle_key_capture_hud(keysyms::KEY_Escape, false),
            CaptureHudKeyOutcome::Ignored
        );
    }
}
