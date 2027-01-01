//! wlr-output-management: what a head reports and, from Phase 2, how a client
//! configuration is checked and applied. Objects live in
//! `wayland_objects::zwlr_output_*`.

use crate::{
    runner::Dispatcher,
    state::{snap_scale, FractionalScale, Output, OutputId, OutputMode, State},
};

/// Value of `zwlr_output_head_v1.adaptive_sync`: VRR may be used on this output.
pub(crate) fn adaptive_sync_reported(state: &State, output_id: OutputId) -> bool {
    let Some(output) = state.outputs.try_get(output_id) else {
        return false;
    };
    output.vrr_capable
        && output.vrr_range.is_some()
        && match output.management.adaptive_sync {
            Some(enabled) => enabled,
            None => state.config.output_vrr(&output.name) != crate::config::VrrMode::Off,
        }
}

/// Accepted distance between a custom refresh and an advertised one.
const CUSTOM_REFRESH_TOLERANCE_MHZ: i32 = 500;
const MIN_SCALE: f64 = 0.25;
const MAX_SCALE: f64 = 10.0;
/// Largest accepted position magnitude; keeps every layout sum far from i32 overflow.
const MAX_COORD: i32 = 1 << 24;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ModeRequest {
    /// `set_mode` with one of the head's mode objects.
    Advertised(OutputMode),
    /// `set_custom_mode`; `refresh_millihz == 0` means unspecified.
    Custom { width: i32, height: i32, refresh_millihz: i32 },
}

/// One `zwlr_output_configuration_head_v1`'s properties. `None` = not set.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HeadSettings {
    pub mode: Option<ModeRequest>,
    pub position: Option<(i32, i32)>,
    pub transform: Option<i32>,
    pub scale: Option<f64>,
    pub adaptive_sync: Option<bool>,
}

/// One head of a configuration, as `apply`/`test` sees it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HeadRequest {
    pub output_id: OutputId,
    pub enabled: bool,
    pub settings: HeadSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApplyKind {
    Test,
    Apply,
}

/// Why a configuration got `failed`. Logged at info level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConfigFailure {
    SessionInactive,
    OutputGone,
    NoEnabledOutput,
    UnsupportedTransform(i32),
    UnknownMode,
    ScaleOutOfRange,
    ScaleDoesNotFit,
    PositionOverflow,
    AdaptiveSyncUnsupported,
    Drm(String),
}

/// What one output becomes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HeadTarget {
    pub output_id: OutputId,
    pub enabled: bool,
    pub mode: OutputMode,
    pub x: i32,
    pub y: i32,
    /// Scale the output will have (requested and snapped, or kept).
    pub scale: FractionalScale,
    /// `Some` when the client set the scale; stored as the runtime override.
    pub scale_override: Option<FractionalScale>,
    pub adaptive_sync: Option<bool>,
}

fn resolve_mode(output: &Output, request: &ModeRequest) -> Result<OutputMode, ConfigFailure> {
    let modes = &output.management.modes;
    if output.backend.is_virtual() {
        return match request {
            ModeRequest::Advertised(mode) => modes
                .contains(mode)
                .then(|| mode.clone())
                .ok_or(ConfigFailure::UnknownMode),
            ModeRequest::Custom { width, height, refresh_millihz } => {
                if !(1..=16_384).contains(width)
                    || !(1..=16_384).contains(height)
                    || *refresh_millihz < 0
                {
                    return Err(ConfigFailure::UnknownMode);
                }
                let resolved_refresh = if *refresh_millihz == 0 {
                    output.current_mode.refresh_millihz.max(60_000)
                } else {
                    *refresh_millihz
                };
                Ok(OutputMode {
                    width: *width,
                    height: *height,
                    refresh_millihz: resolved_refresh,
                })
            }
        };
    }
    match request {
        ModeRequest::Advertised(mode) => modes
            .contains(mode)
            .then(|| mode.clone())
            .ok_or(ConfigFailure::UnknownMode),
        ModeRequest::Custom { width, height, refresh_millihz } => {
            if *refresh_millihz < 0 || *width <= 0 || *height <= 0 {
                return Err(ConfigFailure::UnknownMode);
            }
            let same_size = modes
                .iter()
                .filter(|mode| mode.width == *width && mode.height == *height);
            if *refresh_millihz == 0 {
                if output.current_mode.width == *width && output.current_mode.height == *height {
                    return Ok(output.current_mode.clone());
                }
                return same_size
                    .max_by_key(|mode| mode.refresh_millihz)
                    .cloned()
                    .ok_or(ConfigFailure::UnknownMode);
            }
            same_size
                .min_by_key(|mode| {
                    (i64::from(mode.refresh_millihz) - i64::from(*refresh_millihz)).abs()
                })
                .filter(|mode| {
                    (i64::from(mode.refresh_millihz) - i64::from(*refresh_millihz)).abs()
                        <= i64::from(CUSTOM_REFRESH_TOLERANCE_MHZ)
                })
                .cloned()
                .ok_or(ConfigFailure::UnknownMode)
        }
    }
}

fn checked_scale(requested: f64, mode: &OutputMode) -> Result<FractionalScale, ConfigFailure> {
    if !(MIN_SCALE..=MAX_SCALE).contains(&requested) {
        return Err(ConfigFailure::ScaleOutOfRange);
    }
    let wanted = FractionalScale::try_from_f64(requested).ok_or(ConfigFailure::ScaleOutOfRange)?;
    snap_scale(mode.width, mode.height, wanted).ok_or(ConfigFailure::ScaleDoesNotFit)
}

/// Check every head and compute what it becomes. Pure: `State` is not changed.
pub(crate) fn plan_configuration(
    state: &State,
    requests: &[HeadRequest],
) -> Result<Vec<HeadTarget>, ConfigFailure> {
    if !state.session_active {
        return Err(ConfigFailure::SessionInactive);
    }
    let mut targets = Vec::with_capacity(requests.len());
    for request in requests {
        let output = state
            .outputs
            .try_get(request.output_id)
            .ok_or(ConfigFailure::OutputGone)?;
        let settings = &request.settings;
        if !request.enabled {
            targets.push(HeadTarget {
                output_id: request.output_id,
                enabled: false,
                mode: output.current_mode.clone(),
                x: output.x,
                y: output.y,
                scale: output.scale,
                scale_override: None,
                adaptive_sync: None,
            });
            continue;
        }
        if let Some(transform) = settings.transform.filter(|transform| *transform != 0) {
            return Err(ConfigFailure::UnsupportedTransform(transform));
        }
        let mode = match &settings.mode {
            Some(request) => resolve_mode(output, request)?,
            None => output.current_mode.clone(),
        };
        let scale_override = settings
            .scale
            .map(|scale| checked_scale(scale, &mode))
            .transpose()?;
        let scale = match scale_override {
            Some(scale) => scale,
            None if mode == output.current_mode => output.scale,
            None => {
                snap_scale(mode.width, mode.height, output.scale).unwrap_or(FractionalScale::ONE)
            }
        };
        let (x, y) = settings.position.unwrap_or((output.x, output.y));
        if x.unsigned_abs() > MAX_COORD as u32 || y.unsigned_abs() > MAX_COORD as u32 {
            return Err(ConfigFailure::PositionOverflow);
        }
        let width = scale.logical_length(mode.width);
        let height = scale.logical_length(mode.height);
        if width <= 0
            || height <= 0
            || x.checked_add(width).is_none()
            || y.checked_add(height).is_none()
        {
            return Err(ConfigFailure::PositionOverflow);
        }
        if settings.adaptive_sync == Some(true)
            && !(output.vrr_capable && output.vrr_range.is_some())
        {
            return Err(ConfigFailure::AdaptiveSyncUnsupported);
        }
        targets.push(HeadTarget {
            output_id: request.output_id,
            enabled: true,
            mode,
            x,
            y,
            scale,
            scale_override,
            adaptive_sync: settings.adaptive_sync,
        });
    }
    let enabled_after = state
        .outputs
        .iter()
        .filter(|(output_id, output)| {
            match targets.iter().find(|target| target.output_id == *output_id) {
                Some(target) => target.enabled,
                None => output.enabled,
            }
        })
        .count();
    if enabled_after == 0 {
        return Err(ConfigFailure::NoEnabledOutput);
    }
    Ok(targets)
}

/// Move/scale enabled targets. Returns the outputs whose layout changed.
pub(crate) fn commit_layout(state: &mut State, targets: &[HeadTarget]) -> Vec<OutputId> {
    // Pass 1: store every new position and scale, so the floating-window pass
    // of pass 2 sees the final layout.
    let mut changed = Vec::new();
    let mut moved: Vec<(OutputId, i32, i32)> = Vec::new();
    for target in targets.iter().filter(|target| target.enabled) {
        let Some((old_x, old_y, old_scale, configured)) =
            state.outputs.try_get(target.output_id).map(|output| {
                (output.x, output.y, output.scale, output.configured_scale(&state.config))
            })
        else {
            continue;
        };
        let (dx, dy) = (target.x - old_x, target.y - old_y);
        let Some(output) = state.outputs.try_get_mut(target.output_id) else {
            continue;
        };
        output.x = target.x;
        output.y = target.y;
        if let Some(scale) = target.scale_override {
            // The config's own value is not pinned: the output follows the config again.
            output.management.scale_override = (scale != configured).then_some(scale);
            output.scale = scale;
        }
        let mut vrr_changed = false;
        if let Some(enabled) = target.adaptive_sync {
            if output.management.adaptive_sync != Some(enabled) {
                output.management.adaptive_sync = Some(enabled);
                vrr_changed = true;
            }
        }
        if dx != 0 || dy != 0 || output.scale != old_scale || vrr_changed {
            changed.push(target.output_id);
        }
        if dx != 0 || dy != 0 {
            moved.push((target.output_id, dx, dy));
        }
    }
    // Pass 2: move the floating windows of each moved output's workspaces.
    for (output_id, dx, dy) in moved {
        let workspaces = state
            .workspace_group_for_output(output_id)
            .and_then(|group_id| state.workspace_groups.try_get(group_id))
            .map(|group| group.workspaces.clone())
            .unwrap_or_default();
        for workspace_id in workspaces {
            state.translate_workspace_floating_windows(workspace_id, dx, dy);
        }
    }
    changed
}

/// Tell the rest of tema that these outputs changed (the config-reload scale path,
/// plus a relayout and a pointer clamp).
pub(crate) fn publish_output_changes(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    changed: &[OutputId],
) {
    if changed.is_empty() {
        return;
    }
    for output_id in changed {
        state.force_output_redraw(*output_id);
    }
    state.mark_all_workspaces_dirty();
    for seat in state.seats.ids() {
        crate::seat::clamp_pointer_to_outputs(state, seat);
    }
    let all: Vec<OutputId> = state
        .outputs
        .iter()
        .map(|(output_id, _)| output_id)
        .collect();
    state.schedule_workspace_publish(dispatcher, all);
    for output_id in changed {
        if state
            .outputs
            .try_get(*output_id)
            .is_some_and(|output| output.enabled)
        {
            dispatcher.dispatch_to(
                crate::scheduler::output_scheduler_id(*output_id),
                crate::scheduler::OutputSchedulerAction::ModeUpdated,
            );
            dispatcher.dispatch(crate::clients::ClientManagerAction::OutputStateChanged {
                output_id: *output_id,
            });
        }
    }
}

/// Config reload (`state.config` is already the new config): drop the client's scale
/// where the `[output.scales]` entry changed and its adaptive sync where the
/// `[output.vrr]` entry changed, so the config applies again. Outputs whose VRR
/// override was dropped get `ModeUpdated` and a frame; they are returned.
pub(crate) fn forget_config_overrides(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    previous: &crate::config::RuntimeConfig,
) -> Vec<OutputId> {
    let mut vrr_cleared = Vec::new();
    let output_ids: Vec<OutputId> = state
        .outputs
        .iter()
        .map(|(output_id, _)| output_id)
        .collect();
    for output_id in output_ids {
        let Some(name) = state
            .outputs
            .try_get(output_id)
            .map(|output| output.name.clone())
        else {
            continue;
        };
        let scale_changed = previous.output_scale(&name) != state.config.output_scale(&name);
        let vrr_changed = previous.output_vrr_entry(&name) != state.config.output_vrr_entry(&name);
        let Some(output) = state.outputs.try_get_mut(output_id) else {
            continue;
        };
        if scale_changed {
            output.management.scale_override = None;
        }
        if vrr_changed && output.management.adaptive_sync.take().is_some() {
            vrr_cleared.push(output_id);
        }
    }
    for output_id in &vrr_cleared {
        dispatcher.dispatch_to(
            crate::scheduler::output_scheduler_id(*output_id),
            crate::scheduler::OutputSchedulerAction::ModeUpdated,
        );
        crate::drm::request_output(state, *output_id, dispatcher);
    }
    vrr_cleared
}

/// State side of a disable. Runs while the output is still enabled.
pub(crate) fn disable_in_layout(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    output_id: OutputId,
) {
    state.detach_output_from_layout(output_id, dispatcher);
    if let Some(output) = state.outputs.try_get_mut(output_id) {
        output.management.disabled = true;
        output.enabled = false;
        // Exception to "only set_output_power writes powered" (it refuses disabled
        // outputs): a re-enabled output must come back powered on.
        output.powered = true;
    }
    crate::udev::withdraw_output_global(state, dispatcher, output_id);
    // Also fails the output's power controls (handle_output_removed).
    if let Some(control) = state.gamma_control_owner(output_id) {
        dispatcher
            .dispatch(crate::clients::ClientManagerAction::InvalidateGammaControl { control });
    }
    dispatcher.dispatch(crate::clients::ClientManagerAction::OutputRemoved { output_id });
    for mirror_id in state.output_mirrors_of(output_id) {
        crate::drm::request_output(state, mirror_id, dispatcher);
    }
}

/// State side of an enable.
fn enable_in_layout(state: &mut State, dispatcher: &mut Dispatcher, output_id: OutputId) {
    if let Some(output) = state.outputs.try_get_mut(output_id) {
        output.management.disabled = false;
        output.enabled = true;
    }
    // auto_scale returns 1 while disabled; recompute now that it is enabled.
    state.refresh_output_from_backend(output_id);
    if let Some(scale) = state
        .outputs
        .try_get(output_id)
        .map(|output| output.effective_scale(&state.config))
    {
        if let Some(output) = state.outputs.try_get_mut(output_id) {
            output.scale = scale;
        }
    }
    let is_mirror = state
        .outputs
        .try_get(output_id)
        .is_some_and(|output| output.mirror_of.is_some());
    if !is_mirror {
        state.create_workspace_group_for_output(output_id);
        state.active_output.get_or_insert(output_id);
    } else if let Some(src_id) = state.output_mirror_source(output_id) {
        state.force_output_redraw(src_id);
        crate::drm::request_output(state, src_id, dispatcher);
    }
    crate::udev::publish_output_global(state, dispatcher, output_id);
}

fn discard_all(state: &State, tested: &[(OutputId, u64)]) {
    for (output_id, blob) in tested {
        crate::drm::discard_reactivation(state, *output_id, *blob);
    }
}

/// Relayout and pointer clamp after outputs left the layout (they are not in the
/// `changed` list given to `publish_output_changes`).
pub(crate) fn publish_layout_after_disable(state: &mut State, dispatcher: &mut Dispatcher) {
    state.mark_all_workspaces_dirty();
    for seat in state.seats.ids() {
        crate::seat::clamp_pointer_to_outputs(state, seat);
    }
    let all: Vec<OutputId> = state
        .outputs
        .iter()
        .map(|(output_id, _)| output_id)
        .collect();
    state.schedule_workspace_publish(dispatcher, all);
}

fn was_enabled(state: &State, output_id: OutputId) -> bool {
    state
        .outputs
        .try_get(output_id)
        .is_some_and(|output| output.enabled)
}

/// `discard`-style helper: drops prepared mode buffers the apply did not use.
fn discard_modes(state: &mut State, prepared: Vec<(OutputId, crate::drm::PreparedOutputMode)>) {
    for (output_id, ready) in prepared {
        crate::drm::discard_output_mode(state, output_id, ready);
    }
}

fn is_virtual_output(state: &State, output_id: OutputId) -> bool {
    state
        .outputs
        .try_get(output_id)
        .is_some_and(|output| output.backend.is_virtual())
}

/// `apply` or `test` one configuration: all heads or none.
pub(crate) fn apply_configuration(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    requests: &[HeadRequest],
    kind: ApplyKind,
) -> Result<(), ConfigFailure> {
    // (1) Plan.
    let targets = plan_configuration(state, requests)?;
    // Only an output the client disabled can be enabled again. Any other disabled
    // output has no connector in use (it was never connected, or hot-unplugged).
    let mut enabling: Vec<OutputId> = Vec::new();
    for target in targets
        .iter()
        .filter(|target| target.enabled && !was_enabled(state, target.output_id))
    {
        let client_disabled = state
            .outputs
            .try_get(target.output_id)
            .is_some_and(|output| output.management.disabled);
        if !client_disabled {
            return Err(ConfigFailure::Drm("output is not connected".into()));
        }
        enabling.push(target.output_id);
    }
    let disabling: Vec<OutputId> = targets
        .iter()
        .filter(|target| !target.enabled && was_enabled(state, target.output_id))
        .map(|target| target.output_id)
        .collect();
    let mode_changes: Vec<(OutputId, OutputMode)> = targets
        .iter()
        .filter(|target| {
            target.enabled
                && state
                    .outputs
                    .try_get(target.output_id)
                    .is_some_and(|output| output.current_mode != target.mode)
        })
        .map(|target| (target.output_id, target.mode.clone()))
        .collect();
    let changes_mode =
        |output_id: &OutputId| mode_changes.iter().any(|(changed, _)| changed == output_id);

    // (2) TEST_ONLY every mode change and every re-enable without a mode change.
    let mut prepared: Vec<(OutputId, crate::drm::PreparedOutputMode)> = Vec::new();
    for (output_id, mode) in &mode_changes {
        if is_virtual_output(state, *output_id) {
            continue;
        }
        match crate::drm::prepare_output_mode(state, *output_id, mode) {
            Ok(ready) => prepared.push((*output_id, ready)),
            Err(error) => {
                discard_modes(state, prepared);
                return Err(ConfigFailure::Drm(error));
            }
        }
    }
    let mut tested: Vec<(OutputId, u64)> = Vec::new();
    for output_id in enabling.iter().filter(|output_id| !changes_mode(output_id)) {
        if is_virtual_output(state, *output_id) {
            continue;
        }
        match crate::drm::test_output_reactivation(state, *output_id) {
            Ok(blob) => tested.push((*output_id, blob)),
            Err(error) => {
                discard_all(state, &tested);
                discard_modes(state, prepared);
                return Err(ConfigFailure::Drm(error));
            }
        }
    }
    if kind == ApplyKind::Test {
        discard_all(state, &tested);
        for (output_id, ready) in prepared {
            crate::drm::keep_tested_mode(state, output_id, ready);
        }
        return Ok(());
    }

    // (3) Real disables.
    let mut turned_off: Vec<OutputId> = Vec::new();
    for output_id in &disabling {
        if is_virtual_output(state, *output_id) {
            dispatcher.dispatch_to(
                crate::scheduler::output_scheduler_id(*output_id),
                crate::scheduler::OutputSchedulerAction::Disarm,
            );
            state.drain_pending_buffer_releases(dispatcher);
            turned_off.push(*output_id);
            continue;
        }
        let result = crate::drm::deactivate_output(state, dispatcher, *output_id);
        // Even a failed disable quiesced and disarmed the output.
        turned_off.push(*output_id);
        if let Err(error) = result {
            for back in &turned_off {
                crate::drm::relight_output(state, dispatcher, *back);
            }
            discard_all(state, &tested);
            discard_modes(state, prepared);
            return Err(ConfigFailure::Drm(error));
        }
    }

    // (4) Arm the re-enables without a mode change; then stage modes.
    let mut armed: Vec<OutputId> = Vec::new();
    for output_id in enabling
        .iter()
        .filter(|output_id| !changes_mode(output_id) && is_virtual_output(state, **output_id))
    {
        if state.output_powered(*output_id) {
            dispatcher.dispatch_to(
                crate::scheduler::output_scheduler_id(*output_id),
                crate::scheduler::OutputSchedulerAction::Restored,
            );
            armed.push(*output_id);
        }
    }
    let mut pending = tested.into_iter();
    while let Some((output_id, blob)) = pending.next() {
        if let Err(error) = crate::drm::reactivate_output(state, dispatcher, output_id, blob) {
            let rest: Vec<(OutputId, u64)> = pending.collect();
            discard_all(state, &rest);
            for back in &armed {
                if is_virtual_output(state, *back) {
                    dispatcher.dispatch_to(
                        crate::scheduler::output_scheduler_id(*back),
                        crate::scheduler::OutputSchedulerAction::Disarm,
                    );
                } else if let Err(error) = crate::drm::deactivate_output(state, dispatcher, *back) {
                    log::warn!("output {back:?}: undo re-enable: {error}");
                }
            }
            for back in &turned_off {
                crate::drm::relight_output(state, dispatcher, *back);
            }
            discard_modes(state, prepared);
            return Err(ConfigFailure::Drm(error));
        }
        armed.push(output_id);
    }
    for (output_id, ready) in prepared {
        crate::drm::stage_output_mode(state, output_id, ready);
        crate::capture::output_removed(state, dispatcher, output_id);
    }
    for output_id in enabling.iter().filter(|output_id| changes_mode(output_id)) {
        if is_virtual_output(state, *output_id) {
            if state.output_powered(*output_id) {
                dispatcher.dispatch_to(
                    crate::scheduler::output_scheduler_id(*output_id),
                    crate::scheduler::OutputSchedulerAction::Restored,
                );
            }
            continue;
        }
        let result = crate::drm::test_output_reactivation(state, *output_id)
            .and_then(|blob| crate::drm::reactivate_output(state, dispatcher, *output_id, blob));
        if let Err(error) = result {
            log::warn!("output {output_id:?}: re-enable with a new mode: {error}");
            crate::drm::dispatch_output_sync_power(state, *output_id, dispatcher);
        }
    }

    // (5) Infallible state updates. Enables first, so evacuated workspaces find a group.
    for output_id in &enabling {
        enable_in_layout(state, dispatcher, *output_id);
    }
    for output_id in &disabling {
        disable_in_layout(state, dispatcher, *output_id);
    }
    for (output_id, mode) in &mode_changes {
        if is_virtual_output(state, *output_id) {
            if let Some(output) = state.outputs.try_get_mut(*output_id) {
                output.current_mode = mode.clone();
                if !output.management.modes.contains(mode) {
                    output.management.modes.push(mode.clone());
                }
            }
            dispatcher.dispatch_to(
                crate::scheduler::output_scheduler_id(*output_id),
                crate::scheduler::OutputSchedulerAction::ModeUpdated,
            );
            crate::capture::output_removed(state, dispatcher, *output_id);
        } else {
            state.refresh_output_from_backend(*output_id);
        }
    }
    let mut changed = commit_layout(state, &targets);
    changed.extend(enabling.iter().copied());
    changed.extend(mode_changes.iter().map(|(output_id, _)| *output_id));
    changed.sort_unstable();
    changed.dedup();

    // (6) Publish.
    if !enabling.is_empty() || !disabling.is_empty() {
        crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_dmabuf_feedback(
            state, dispatcher,
        );
        crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::reorder_surface_feedback(
            state, dispatcher,
        );
        crate::udev::sync_color_control_globals(state, dispatcher);
    }
    if !disabling.is_empty() {
        publish_layout_after_disable(state, dispatcher);
    }
    publish_output_changes(state, dispatcher, &changed);
    Ok(())
}

fn format_config_failure(failure: ConfigFailure) -> String {
    match failure {
        ConfigFailure::SessionInactive => "session is inactive".to_string(),
        ConfigFailure::OutputGone => "output is no longer available".to_string(),
        ConfigFailure::NoEnabledOutput => "cannot disable the last enabled output".to_string(),
        ConfigFailure::UnsupportedTransform(transform) => {
            format!("unsupported transform {transform}")
        }
        ConfigFailure::UnknownMode => "unknown mode".to_string(),
        ConfigFailure::ScaleOutOfRange => "scale out of range".to_string(),
        ConfigFailure::ScaleDoesNotFit => "scale does not fit mode".to_string(),
        ConfigFailure::PositionOverflow => "position overflow".to_string(),
        ConfigFailure::AdaptiveSyncUnsupported => "adaptive sync is unsupported".to_string(),
        ConfigFailure::Drm(msg) => msg,
    }
}

fn is_internal_connector_name(name: &str) -> bool {
    ["edp-", "lvds-", "dsi-"].iter().any(|prefix| {
        name.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

/// Transiently enable or disable `output_name` via `apply_configuration` without touching `config.kdl`.
pub(crate) fn set_output_enabled_transient(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    output_name: &str,
    enabled: bool,
) -> Result<(), String> {
    let Some((output_id, current_enabled)) = state
        .outputs
        .iter()
        .find(|(_, output)| output.name == output_name)
        .map(|(output_id, output)| (output_id, output.enabled))
    else {
        return Err(format!("unknown output `{output_name}`"));
    };
    if current_enabled == enabled {
        return Ok(());
    }
    let request = HeadRequest { output_id, enabled, settings: HeadSettings::default() };
    match apply_configuration(state, dispatcher, &[request], ApplyKind::Apply) {
        Ok(()) => {
            dispatcher.dispatch(crate::clients::ClientManagerAction::OutputHeadsChanged);
            crate::ipc::mark_dirty_topics(
                state,
                dispatcher,
                crate::ipc::TopicMask::OUTPUTS
                    | crate::ipc::TopicMask::WORKSPACES
                    | crate::ipc::TopicMask::WINDOWS
                    | crate::ipc::TopicMask::FOCUSED_WINDOW,
            );
            Ok(())
        }
        Err(failure) => Err(format_config_failure(failure)),
    }
}

/// If zero outputs are currently enabled and at least one output is transiently disabled
/// (`management.disabled == true`), pick the best fallback (preferring `eDP-`, `LVDS-`, `DSI-`)
/// and re-enable it transiently. Returns `true` if an output was re-enabled.
pub(crate) fn restore_disabled_output_if_none_enabled(
    state: &mut State,
    dispatcher: &mut Dispatcher,
) -> bool {
    if state.outputs.iter().any(|(_, output)| output.enabled) {
        return false;
    }
    let mut disabled: Vec<(OutputId, String)> = state
        .outputs
        .iter()
        .filter(|(_, output)| output.management.disabled)
        .map(|(output_id, output)| (output_id, output.name.clone()))
        .collect();
    if disabled.is_empty() {
        return false;
    }
    disabled.sort_by(|a, b| a.1.cmp(&b.1));
    let (output_id, name) = disabled
        .iter()
        .find(|(_, name)| is_internal_connector_name(name))
        .or_else(|| disabled.first())
        .cloned()
        .expect("non-empty disabled outputs");
    let request = HeadRequest { output_id, enabled: true, settings: HeadSettings::default() };
    match apply_configuration(state, dispatcher, &[request], ApplyKind::Apply) {
        Ok(()) => {
            dispatcher.dispatch(crate::clients::ClientManagerAction::OutputHeadsChanged);
            crate::ipc::mark_dirty_topics(
                state,
                dispatcher,
                crate::ipc::TopicMask::OUTPUTS
                    | crate::ipc::TopicMask::WORKSPACES
                    | crate::ipc::TopicMask::WINDOWS
                    | crate::ipc::TopicMask::FOCUSED_WINDOW,
            );
            log::info!("auto-restored disabled output {name} after last enabled output unplugged");
            true
        }
        Err(err) => {
            log::warn!("failed to auto-restore disabled output {name}: {err:?}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{ClientId, ClientManagerAction},
            protocol_generated::WlSurfaceId,
            runner::Dispatcher,
            state::{BackendOutputRef, DrmId, ManagedWindowMode, ObjectId},
            test_support::{insert_window, resolved_wl_surface, state_for_tests, test_output},
            wayland_objects::wl_surface::WlSurface,
        },
    };

    fn mode(width: i32, height: i32, refresh_millihz: i32) -> OutputMode {
        OutputMode { width, height, refresh_millihz }
    }

    /// `DP-1` 1920x1080 at 0,0 (also 1920x1080@143.855 Hz) and `HDMI-A-1` 2560x1440 at 1920,0.
    fn two_outputs() -> (State, OutputId, OutputId) {
        let mut state = state_for_tests();
        let first = state.outputs.insert(test_output(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            1920,
            1080,
            "DP-1",
        ));
        let second = state.outputs.insert(test_output(
            BackendOutputRef::new(DrmId::from(2usize)),
            2,
            1920,
            0,
            2560,
            1440,
            "HDMI-A-1",
        ));
        let low = mode(1280, 720, 60_000);
        let current = mode(1920, 1080, 60_000);
        state.outputs[first].management.modes =
            vec![current.clone(), low.clone(), mode(1920, 1080, 143_855)];
        state.outputs[second].management.modes = vec![mode(2560, 1440, 60_000), low];
        (state, first, second)
    }

    fn head(output_id: OutputId, enabled: bool) -> HeadRequest {
        HeadRequest { output_id, enabled, settings: HeadSettings::default() }
    }

    fn both_enabled(first: OutputId, second: OutputId) -> Vec<HeadRequest> {
        vec![head(first, true), head(second, true)]
    }

    #[test]
    fn an_unchanged_configuration_plans_the_current_state() {
        let (mut state, first, second) = two_outputs();
        let requests = both_enabled(first, second);
        let targets = plan_configuration(&state, &requests).unwrap();
        assert_eq!(targets.len(), 2);
        for (target, id) in targets.iter().zip([first, second]) {
            let output = &state.outputs[id];
            assert!(target.enabled);
            assert_eq!(target.mode, output.current_mode);
            assert_eq!((target.x, target.y), (output.x, output.y));
            assert_eq!(target.scale, output.scale);
            assert_eq!(target.scale_override, None);
        }
        let mut dispatcher = Dispatcher::default();
        assert_eq!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Test),
            Ok(())
        );
        assert_eq!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Apply),
            Ok(())
        );
    }

    #[test]
    fn a_position_beyond_the_coordinate_bound_fails() {
        let (mut state, first, second) = two_outputs();
        for position in [(i32::MAX - 2000, 0), (i32::MIN, 0)] {
            let mut requests = both_enabled(first, second);
            requests[0].settings.position = Some(position);
            let mut dispatcher = Dispatcher::default();
            assert_eq!(
                apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Apply),
                Err(ConfigFailure::PositionOverflow)
            );
        }
        assert_eq!(state.outputs[first].x, 0);
    }

    #[test]
    fn a_non_normal_transform_fails() {
        let (state, first, second) = two_outputs();
        let mut requests = both_enabled(first, second);
        requests[0].settings.transform = Some(1);
        assert_eq!(
            plan_configuration(&state, &requests),
            Err(ConfigFailure::UnsupportedTransform(1))
        );
    }

    #[test]
    fn custom_mode_matches_the_closest_advertised_refresh() {
        let (state, first, second) = two_outputs();
        let plan = |width, height, refresh| {
            let mut requests = both_enabled(first, second);
            requests[0].settings.mode =
                Some(ModeRequest::Custom { width, height, refresh_millihz: refresh });
            plan_configuration(&state, &requests).map(|targets| targets[0].mode.clone())
        };
        assert_eq!(plan(1920, 1080, 144_000), Ok(mode(1920, 1080, 143_855)));
        assert_eq!(plan(1920, 1080, 120_000), Err(ConfigFailure::UnknownMode));
        assert_eq!(plan(1920, 1080, 0), Ok(mode(1920, 1080, 60_000)));
        assert_eq!(plan(800, 600, 0), Err(ConfigFailure::UnknownMode));
    }

    #[test]
    fn scale_is_bounded_and_snapped() {
        let (state, first, second) = two_outputs();
        let plan = |scale| {
            let mut requests = both_enabled(first, second);
            requests[0].settings.scale = Some(scale);
            plan_configuration(&state, &requests).map(|targets| targets[0].scale)
        };
        assert_eq!(plan(0.1), Err(ConfigFailure::ScaleOutOfRange));
        assert_eq!(plan(1.25), Ok(FractionalScale::from_v120(150)));
        let wanted = FractionalScale::try_from_f64(1.33).unwrap();
        assert_eq!(plan(1.33), Ok(snap_scale(1920, 1080, wanted).unwrap()));
    }

    #[test]
    fn disabling_every_output_fails() {
        let (state, first, second) = two_outputs();
        let requests = vec![head(first, false), head(second, false)];
        assert_eq!(plan_configuration(&state, &requests), Err(ConfigFailure::NoEnabledOutput));
    }

    #[test]
    fn adaptive_sync_on_a_fixed_output_fails() {
        let (state, first, second) = two_outputs();
        let mut requests = both_enabled(first, second);
        requests[1].settings.adaptive_sync = Some(true);
        assert_eq!(
            plan_configuration(&state, &requests),
            Err(ConfigFailure::AdaptiveSyncUnsupported)
        );
    }

    #[test]
    fn an_inactive_session_fails() {
        let (mut state, first, second) = two_outputs();
        state.session_active = false;
        let requests = both_enabled(first, second);
        assert_eq!(plan_configuration(&state, &requests), Err(ConfigFailure::SessionInactive));
    }

    /// Like `two_outputs`, but through `insert_output`, so workspace groups exist.
    fn real_outputs() -> (State, OutputId, OutputId) {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let first = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let second = state.insert_output(test_output(backend, 2, 1920, 0, 2560, 1440, "HDMI-A-1"));
        let low = mode(1280, 720, 60_000);
        state.outputs[first].management.modes = vec![mode(1920, 1080, 60_000), low.clone()];
        state.outputs[second].management.modes = vec![mode(2560, 1440, 60_000), low];
        (state, first, second)
    }

    #[test]
    fn a_position_change_moves_the_output_and_its_floating_windows() {
        let (mut state, first, second) = real_outputs();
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
        let root_surface = resolved_wl_surface(&state, object_id);
        state.register_root_surface(root_surface);
        insert_window(&mut state, root_surface);
        state.managed_window_mut(root_surface).unwrap().mode = ManagedWindowMode::Floating;
        let workspace = state.active_workspace_for_output(first).unwrap();
        state.assign_root_surface_to_workspace(root_surface, workspace);
        let before = root_surface.try_ref(&state).unwrap().root_position();

        let target = HeadTarget {
            output_id: first,
            enabled: true,
            mode: state.outputs[first].current_mode.clone(),
            x: 0,
            y: 1080,
            scale: state.outputs[first].scale,
            scale_override: None,
            adaptive_sync: None,
        };
        assert_eq!(commit_layout(&mut state, &[target]), vec![first]);
        assert_eq!(state.outputs[first].y, 1080);
        assert_eq!(state.outputs[second].y, 0);
        let after = root_surface.try_ref(&state).unwrap().root_position();
        assert_eq!((after.0 - before.0, after.1 - before.1), (0, 1080));
    }

    #[test]
    fn a_scale_change_sets_the_override() {
        let (mut state, first, second) = real_outputs();
        let mut scaled = head(second, true);
        scaled.settings.scale = Some(2.0);
        let requests = vec![head(first, true), scaled];
        let targets = plan_configuration(&state, &requests).unwrap();
        assert_eq!(commit_layout(&mut state, &targets), vec![second]);
        let output = &state.outputs[second];
        assert_eq!(output.scale, FractionalScale::TWO);
        assert_eq!(output.management.scale_override, Some(FractionalScale::TWO));
        assert_eq!(output.scale.logical_length(2560), 1280);
        assert_eq!(output.scale.logical_length(1440), 720);
    }

    #[test]
    fn apply_publishes_output_state_changed() {
        let (mut state, first, second) = real_outputs();
        let mut requests = vec![head(first, true), head(second, true)];
        requests[0].settings.position = Some((100, 0));
        let mut dispatcher = Dispatcher::default();
        assert_eq!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Apply),
            Ok(())
        );
        assert_eq!(state.outputs[first].x, 100);
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::OutputStateChanged { output_id } if *output_id == first)
        }));
        assert!(!dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::OutputStateChanged { output_id } if *output_id == second)
        }));
    }

    #[test]
    fn disable_in_layout_moves_workspaces_and_withdraws_the_global() {
        let (mut state, first, second) = real_outputs();
        let global =
            state.insert_global(crate::wayland_objects::wl_output::WlOutputGlobal::new(first));
        state.outputs[first].global_name = Some(global);
        let group = state.workspace_group_for_output(first).unwrap();
        let moved = state
            .workspace_groups
            .try_get(group)
            .unwrap()
            .workspaces
            .clone();
        let mut dispatcher = Dispatcher::default();

        disable_in_layout(&mut state, &mut dispatcher, first);

        let output = &state.outputs[first];
        assert!(!output.enabled);
        assert!(output.management.disabled);
        assert!(output.powered);
        assert_eq!(output.global_name, None);
        assert!(state.workspace_group_for_output(first).is_none());
        for workspace in moved {
            assert_eq!(state.workspace_output_id(workspace), Some(second));
        }
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::OutputRemoved { output_id } if *output_id == first)
        }));
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::RegistryGlobalRemoved { .. })
        }));
    }

    #[test]
    fn a_powered_off_output_comes_back_powered() {
        let (mut state, first, _second) = real_outputs();
        state.outputs[first].powered = false;
        let mut dispatcher = Dispatcher::default();
        disable_in_layout(&mut state, &mut dispatcher, first);
        assert!(state.outputs[first].powered);
    }

    #[test]
    fn relighting_a_powered_off_output_hands_it_to_the_power_path() {
        let (mut state, first, _second) = real_outputs();
        state.outputs[first].powered = false;
        let mut dispatcher = Dispatcher::default();
        crate::drm::relight_output(&mut state, &mut dispatcher, first);
        assert!(dispatcher.test_has_queued_action(|action: &crate::drm::DrmAction| {
            matches!(action, crate::drm::DrmAction::SyncPower)
        }));
    }

    #[test]
    fn a_disabled_output_ignores_power_requests() {
        let (mut state, first, _second) = real_outputs();
        let mut dispatcher = Dispatcher::default();
        disable_in_layout(&mut state, &mut dispatcher, first);
        assert!(!crate::output_power::set_output_power(&mut state, &mut dispatcher, first, true));
        assert!(!crate::output_power::set_output_power(&mut state, &mut dispatcher, first, false));
        assert!(state.outputs[first].powered);
    }

    #[test]
    fn enabling_clears_the_client_disable_and_takes_the_empty_active_slot() {
        let (mut state, first, _second) = real_outputs();
        let mut dispatcher = Dispatcher::default();
        disable_in_layout(&mut state, &mut dispatcher, first);
        state.active_output = None;

        enable_in_layout(&mut state, &mut dispatcher, first);

        assert!(!state.outputs[first].management.disabled);
        assert!(state.outputs[first].enabled);
        assert_eq!(state.active_output, Some(first));
    }

    #[test]
    fn disabling_the_active_output_moves_the_active_slot() {
        let (mut state, first, second) = real_outputs();
        let mut dispatcher = Dispatcher::default();
        state.active_output = Some(first);

        disable_in_layout(&mut state, &mut dispatcher, first);

        assert_eq!(state.active_output, Some(second));
    }

    #[test]
    fn enable_in_layout_creates_a_group_publishes_a_global_and_rescales() {
        let xkb = crate::xkb::Xkb::new();
        let config =
            crate::config::RuntimeConfig::parse_for_test("output \"DP-1\" { scale 2.0; }\n", &xkb)
                .unwrap();
        let mut state = crate::test_support::state_for_tests_with_config(config);
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let first = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let mut dispatcher = Dispatcher::default();
        disable_in_layout(&mut state, &mut dispatcher, first);
        // A disabled output would have fallen back to scale 1.
        state.outputs[first].scale = FractionalScale::ONE;

        enable_in_layout(&mut state, &mut dispatcher, first);

        let output = &state.outputs[first];
        assert!(output.enabled);
        assert_eq!(output.scale, FractionalScale::TWO);
        assert!(output.global_name.is_some());
        let group = state.workspace_group_for_output(first).unwrap();
        // DEFAULT_WORKSPACES_PER_OUTPUT in config.rs.
        assert_eq!(
            state
                .workspace_groups
                .try_get(group)
                .unwrap()
                .workspaces
                .len(),
            crate::config::DEFAULT_WORKSPACES_PER_OUTPUT
        );
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::RegistryGlobalAdded { .. })
        }));
    }

    #[test]
    fn a_disabled_output_leaves_the_layout() {
        let (mut state, first, _second) = real_outputs();
        let mut dispatcher = Dispatcher::default();
        disable_in_layout(&mut state, &mut dispatcher, first);
        assert_eq!(state.output_bounds(first), None);
    }

    fn vrr_capable(state: &mut State, output_id: OutputId) {
        let output = &mut state.outputs[output_id];
        output.vrr_capable = true;
        output.vrr_range = Some(crate::scheduler::frame_clock::VrrRange {
            min_refresh_millihz: 48_000,
            max_refresh_millihz: 60_000,
        });
    }

    #[test]
    fn adaptive_sync_override_beats_the_config() {
        let xkb = crate::xkb::Xkb::new();
        let config = crate::config::RuntimeConfig::parse_for_test(
            "output \"DP-1\" { vrr \"off\"; }\n",
            &xkb,
        )
        .unwrap();
        let mut state = crate::test_support::state_for_tests_with_config(config);
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let first = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let second = state.insert_output(test_output(backend, 2, 1920, 0, 2560, 1440, "HDMI-A-1"));
        vrr_capable(&mut state, first);
        assert!(!adaptive_sync_reported(&state, first));

        let mut requests = vec![head(first, true), head(second, true)];
        requests[0].settings.adaptive_sync = Some(true);
        let mut dispatcher = Dispatcher::default();
        assert_eq!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Apply),
            Ok(())
        );

        assert_eq!(state.outputs[first].management.adaptive_sync, Some(true));
        assert!(state.output_vrr_allowed(first));
        assert!(adaptive_sync_reported(&state, first));
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::OutputStateChanged { output_id } if *output_id == first)
        }));
    }

    #[test]
    fn disabling_adaptive_sync_wins_over_on() {
        let mut state = state_for_tests();
        state.config.general.vrr = crate::config::VrrMode::On;
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let first = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        let second = state.insert_output(test_output(backend, 2, 1920, 0, 2560, 1440, "HDMI-A-1"));
        vrr_capable(&mut state, first);
        let mut requests = vec![head(first, true), head(second, true)];
        requests[0].settings.adaptive_sync = Some(false);
        let mut dispatcher = Dispatcher::default();
        assert_eq!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Apply),
            Ok(())
        );
        assert!(!state.output_vrr_allowed(first));
        assert!(!adaptive_sync_reported(&state, first));
    }

    #[test]
    fn forget_config_overrides_is_per_table() {
        let xkb = crate::xkb::Xkb::new();
        let scales_1_5 = "output \"DP-1\" { scale 1.5; }\n";
        let mut state = crate::test_support::state_for_tests_with_config(
            crate::config::RuntimeConfig::parse_for_test(scales_1_5, &xkb).unwrap(),
        );
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let first = state.insert_output(test_output(backend, 1, 0, 0, 1920, 1080, "DP-1"));
        state.outputs[first].management.scale_override = Some(FractionalScale::TWO);
        state.outputs[first].management.adaptive_sync = Some(true);
        let mut dispatcher = Dispatcher::default();

        // Only the scale section changed: the scale override goes, adaptive sync stays.
        let previous =
            crate::config::RuntimeConfig::parse_for_test("output \"DP-1\" { scale 1.0; }\n", &xkb)
                .unwrap();
        assert!(forget_config_overrides(&mut state, &mut dispatcher, &previous).is_empty());
        assert_eq!(state.outputs[first].management.scale_override, None);
        assert_eq!(state.outputs[first].management.adaptive_sync, Some(true));

        // Only the vrr entry changed: the adaptive sync override goes.
        let previous = crate::config::RuntimeConfig::parse_for_test(scales_1_5, &xkb).unwrap();
        state.config = crate::config::RuntimeConfig::parse_for_test(
            "output \"DP-1\" { scale 1.5; vrr \"on\"; }\n",
            &xkb,
        )
        .unwrap();
        assert_eq!(forget_config_overrides(&mut state, &mut dispatcher, &previous), vec![first]);
        assert_eq!(state.outputs[first].management.adaptive_sync, None);
        assert!(dispatcher.test_has_queued_action(
            |action: &crate::scheduler::OutputSchedulerAction| {
                matches!(action, crate::scheduler::OutputSchedulerAction::ModeUpdated)
            }
        ));
    }

    #[test]
    fn enabling_an_unconnected_output_fails() {
        let (mut state, first, second) = real_outputs();
        let mut dispatcher = Dispatcher::default();
        // A connector that is not in use: disabled, but not by a client.
        state.outputs[first].enabled = false;
        let requests = both_enabled(first, second);
        assert_eq!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Test),
            Err(ConfigFailure::Drm("output is not connected".into()))
        );
        assert!(!state.outputs[first].management.disabled);
    }

    fn a_disable_without_drm_fails_cleanly() {
        let (mut state, first, second) = real_outputs();
        let requests = vec![head(first, false), head(second, true)];
        let mut dispatcher = Dispatcher::default();
        assert!(matches!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Apply),
            Err(ConfigFailure::Drm(_))
        ));
        assert!(state.outputs[first].enabled);
        assert!(!dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::OutputRemoved { .. })
        }));
    }

    #[test]
    fn a_mode_change_without_drm_fails_cleanly() {
        let (mut state, first, second) = real_outputs();
        let mut requests = both_enabled(first, second);
        requests[0].settings.mode = Some(ModeRequest::Advertised(mode(1280, 720, 60_000)));
        let current = state.outputs[first].current_mode.clone();
        let scale = state.outputs[first].scale;
        let mut dispatcher = Dispatcher::default();
        assert!(matches!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Apply),
            Err(ConfigFailure::Drm(_))
        ));
        assert_eq!(state.outputs[first].current_mode, current);
        assert_eq!(state.outputs[first].scale, scale);
        assert!(!dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::OutputStateChanged { .. })
        }));
    }

    #[test]
    fn a_mode_test_without_drm_fails_cleanly() {
        let (mut state, first, second) = real_outputs();
        let mut requests = both_enabled(first, second);
        requests[0].settings.mode = Some(ModeRequest::Advertised(mode(1280, 720, 60_000)));
        let current = state.outputs[first].current_mode.clone();
        let mut dispatcher = Dispatcher::default();
        assert!(matches!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Test),
            Err(ConfigFailure::Drm(_))
        ));
        assert_eq!(state.outputs[first].current_mode, current);
    }

    #[test]
    fn test_does_not_move_anything() {
        let (mut state, first, second) = real_outputs();
        let mut requests = vec![head(first, true), head(second, true)];
        requests[0].settings.position = Some((100, 0));
        let mut dispatcher = Dispatcher::default();
        assert_eq!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Test),
            Ok(())
        );
        assert_eq!(state.outputs[first].x, 0);
        assert!(!dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::OutputStateChanged { .. })
        }));
    }

    #[test]
    fn restore_disabled_output_if_none_enabled_prefers_internal_and_skips_when_enabled_exists() {
        let mut state = state_for_tests();
        state.ipc_enabled = true;
        let mut dispatcher = Dispatcher::default();

        let (hdmi_id, _) = crate::virtual_output::create_virtual_output(
            &mut state,
            &mut dispatcher,
            Some("HDMI-A-1".to_string()),
            1920,
            1080,
            60_000,
            None,
            None,
        )
        .unwrap();
        let (dp_id, _) = crate::virtual_output::create_virtual_output(
            &mut state,
            &mut dispatcher,
            Some("DP-1".to_string()),
            2560,
            1440,
            60_000,
            None,
            None,
        )
        .unwrap();
        let (edp_id, _) = crate::virtual_output::create_virtual_output(
            &mut state,
            &mut dispatcher,
            Some("eDP-1".to_string()),
            1920,
            1200,
            60_000,
            None,
            None,
        )
        .unwrap();

        // While outputs are enabled, nothing is restored.
        assert!(!restore_disabled_output_if_none_enabled(&mut state, &mut dispatcher));

        // Disable both eDP-1 and HDMI-A-1 while DP-1 remains enabled.
        set_output_enabled_transient(&mut state, &mut dispatcher, "eDP-1", false).unwrap();
        set_output_enabled_transient(&mut state, &mut dispatcher, "HDMI-A-1", false).unwrap();
        assert!(!restore_disabled_output_if_none_enabled(&mut state, &mut dispatcher));

        // Unplug DP-1 via remove_virtual_output: publish_outputs_unplugged triggers auto-restore
        // and prefers internal eDP-1 over HDMI-A-1.
        let _ = dispatcher.test_take_queued_actions::<ClientManagerAction>();
        let _ = dispatcher.test_take_queued_actions::<crate::ipc::IpcServerAction>();
        crate::virtual_output::remove_virtual_output(&mut state, &mut dispatcher, "DP-1").unwrap();
        assert!(state.outputs.try_get(dp_id).is_none());
        assert!(state.outputs[edp_id].enabled);
        assert!(!state.outputs[edp_id].management.disabled);
        assert!(!state.outputs[hdmi_id].enabled);
        assert!(state.outputs[hdmi_id].management.disabled);

        // Now test direct restore when no internal connector exists: add DP-2, disable HDMI-A-1
        // and DP-2, remove eDP-1 directly without publish_outputs_unplugged, and call restore.
        let (dp2_id, _) = crate::virtual_output::create_virtual_output(
            &mut state,
            &mut dispatcher,
            Some("DP-2".to_string()),
            1920,
            1080,
            60_000,
            None,
            None,
        )
        .unwrap();
        set_output_enabled_transient(&mut state, &mut dispatcher, "DP-2", false).unwrap();
        crate::udev::remove_output_node(edp_id, &mut state, &mut dispatcher);
        let _ = dispatcher.test_take_queued_actions::<ClientManagerAction>();
        let _ = dispatcher.test_take_queued_actions::<crate::ipc::IpcServerAction>();
        state.ipc_dirty_topics = crate::ipc::TopicMask::empty();

        assert!(restore_disabled_output_if_none_enabled(&mut state, &mut dispatcher));
        assert!(state.outputs[dp2_id].enabled);
        assert!(!state.outputs[dp2_id].management.disabled);
        assert!(!state.outputs[hdmi_id].enabled);
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::OutputHeadsChanged)
        }));
        assert!(dispatcher.test_has_queued_action(|action: &crate::ipc::IpcServerAction| {
            matches!(action, crate::ipc::IpcServerAction::Refresh)
        }));
        assert!(!restore_disabled_output_if_none_enabled(&mut state, &mut dispatcher));
    }
}
