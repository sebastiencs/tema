//! wlr-output-management: what a head reports and, from Phase 2, how a client
//! configuration is checked and applied. Objects live in
//! `wayland_objects::zwlr_output_*`.

use crate::state::{OutputId, State};

/// Value of `zwlr_output_head_v1.adaptive_sync`: VRR may be used on this output.
pub(crate) fn adaptive_sync_reported(state: &State, output_id: OutputId) -> bool {
    let Some(output) = state.outputs.try_get(output_id) else {
        return false;
    };
    output.vrr_capable
        && output.vrr_range.is_some()
        && state.config.output_vrr(&output.name) != crate::config::VrrMode::Off
}
