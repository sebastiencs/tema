use std::time::Instant;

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
        let OverlayMode::Recording { hovered_toolbar_btn, toolbar_anim_last, .. } = &mut self.mode
        else {
            return false;
        };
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

    /// Clear toolbar button hover state (e.g. on `PointerLeave`), easing any active button back down.
    pub fn clear_toolbar_hover(&mut self, now: Instant) -> bool {
        let OverlayMode::Recording { hovered_toolbar_btn, toolbar_anim_last, .. } = &mut self.mode
        else {
            return false;
        };
        if hovered_toolbar_btn.take().is_some() {
            *toolbar_anim_last = Some(now);
            true
        } else {
            false
        }
    }

    /// Advance the 120 ms per-button hover animations to `now`, returning `true` if any button is still animating.
    pub fn tick_toolbar_animation(&mut self, now: Instant) -> bool {
        let OverlayMode::Recording {
            hovered_toolbar_btn, toolbar_hover_t, toolbar_anim_last, ..
        } = &mut self.mode
        else {
            return false;
        };
        let dt = toolbar_anim_last
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(0.0);
        *toolbar_anim_last = Some(now);
        let step = (dt / TOOLBAR_HOVER_ANIM_SECS).clamp(0.0, 1.0);
        let active_idx = hovered_toolbar_btn.map(RecordingToolbarButton::index);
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

    /// Return `true` while any recording toolbar button hover animation is still in progress.
    pub fn is_toolbar_animating(&self) -> bool {
        let OverlayMode::Recording { hovered_toolbar_btn, toolbar_hover_t, .. } = &self.mode else {
            return false;
        };
        let active_idx = hovered_toolbar_btn.map(RecordingToolbarButton::index);
        toolbar_hover_t.iter().enumerate().any(|(idx, &t)| {
            let target = if active_idx == Some(idx) { 1.0 } else { 0.0 };
            (t - target).abs() > 1e-4
        })
    }

    /// Whether this overlay is in interactive Recording mode.
    pub fn is_recording(&self) -> bool {
        matches!(self.mode, OverlayMode::Recording { .. })
    }

    /// Return the current recording overlay options when in Recording mode.
    pub fn recording_options(&self) -> Option<RecordingOverlayOptions> {
        match &self.mode {
            OverlayMode::Recording { options, .. } => Some(*options),
            OverlayMode::Zone { .. } | OverlayMode::WindowPick { .. } => None,
        }
    }

    /// Whether this overlay is in interactive Window click-to-select mode.
    pub fn is_window_pick(&self) -> bool {
        matches!(self.mode, OverlayMode::WindowPick { .. })
            || matches!(
                &self.mode,
                OverlayMode::Recording { options, .. } if options.mode == RecordingPickMode::Window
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
            OverlayMode::Zone { .. } | OverlayMode::Recording { .. } => None,
        }
    }

    /// Rescale WindowPick target rectangles when the overlay fractional scale changes.
    pub fn rescale_targets(&mut self, factor: f32) {
        let targets = match &mut self.mode {
            OverlayMode::WindowPick { targets, .. } | OverlayMode::Recording { targets, .. } => {
                targets
            }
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
            OverlayMode::WindowPick { .. } | OverlayMode::Recording { .. } => {}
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
            OverlayMode::WindowPick { .. } | OverlayMode::Recording { .. } => return None,
        };
        if !*dragging {
            return None;
        }
        *dragging = false;
        *anchor = None;
        *current = None;

        let rect = rect?;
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

    /// Return the normalized selection rectangle in physical pixels, if a drag is active.
    pub fn selection_rect(&self) -> Option<RectF> {
        let (anchor, current) = match &self.mode {
            OverlayMode::Zone { anchor, current, .. } => (anchor, current),
            OverlayMode::Recording { options, anchor, current, .. }
                if options.mode == RecordingPickMode::Zone =>
            {
                (anchor, current)
            }
            OverlayMode::WindowPick { .. } | OverlayMode::Recording { .. } => return None,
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
        }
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

    let shaped_buttons: Vec<_> = buttons
        .into_iter()
        .map(|(mut rect, label, (fill, border, fg, bold, ease))| {
            rect.y -= 1.5 * s * ease;
            let shaped = text.shape_line(label, &theme.font, 12.0 * s, bold, None);
            (rect, shaped, fill, border, fg)
        })
        .collect();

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
}
