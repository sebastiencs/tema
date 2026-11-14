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
        && state.config.output_vrr(&output.name) != crate::config::VrrMode::Off
}

/// Accepted distance between a custom refresh and an advertised one.
const CUSTOM_REFRESH_TOLERANCE_MHZ: i32 = 500;
const MIN_SCALE: f64 = 0.25;
const MAX_SCALE: f64 = 10.0;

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
    /// A change a later phase implements.
    NotSupportedYet(&'static str),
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

/// Changes not implemented yet. Later phases delete one line each; Phase 6 deletes
/// the function and its call.
fn unsupported_change(state: &State, target: &HeadTarget) -> Option<&'static str> {
    let output = state.outputs.try_get(target.output_id)?;
    if target.enabled != output.enabled {
        return Some("enable/disable");
    }
    if !target.enabled {
        return None;
    }
    if target.mode != output.current_mode {
        return Some("mode");
    }
    if (target.x, target.y) != (output.x, output.y) {
        return Some("position");
    }
    if target.scale != output.scale {
        return Some("scale");
    }
    if target
        .adaptive_sync
        .is_some_and(|enabled| enabled != adaptive_sync_reported(state, target.output_id))
    {
        return Some("adaptive sync");
    }
    None
}

/// `apply` or `test` one configuration: all heads or none. Phase 3, 4c, 5b and 6
/// replace this function with the complete listing given there.
pub(crate) fn apply_configuration(
    state: &mut State,
    _dispatcher: &mut Dispatcher,
    requests: &[HeadRequest],
    _kind: ApplyKind,
) -> Result<(), ConfigFailure> {
    let targets = plan_configuration(state, requests)?;
    if let Some(what) = targets
        .iter()
        .find_map(|target| unsupported_change(state, target))
    {
        return Err(ConfigFailure::NotSupportedYet(what));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            runner::Dispatcher,
            state::{BackendOutputRef, DrmId},
            test_support::{state_for_tests, test_output},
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

    #[test]
    fn a_real_change_is_not_supported_yet() {
        let (mut state, first, second) = two_outputs();
        let mut requests = both_enabled(first, second);
        requests[0].settings.position = Some((100, 0));
        let mut dispatcher = Dispatcher::default();
        assert_eq!(
            apply_configuration(&mut state, &mut dispatcher, &requests, ApplyKind::Apply),
            Err(ConfigFailure::NotSupportedYet("position"))
        );
    }
}
