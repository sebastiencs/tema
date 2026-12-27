//! Workspace participation for scene composition.
//!
//! `ComposedEntry` keeps three consumer-facing axes: input, protocol visibility, and render
//! participation. `WorkspaceParticipationPolicy::Steady` follows the active workspace, and also
//! follows a live group transition stored on `WorkspaceGroup`: both workspaces render and stay
//! protocol-visible, while input follows the logical active workspace. The explicit `Transition`
//! policy remains available for tests that inject one pair without storing it.
//!
//! # Child surfaces and layer-shell
//!
//! Subsurfaces and xdg popups are not independent scene participants. Hit testing, output
//! membership refresh, and render snapshot collection walk their parent tree, so they inherit all
//! three axes from their top-level root. Layer-shell surfaces stay output-scoped and do not join
//! workspace transitions.
//!
//! # Roots without a workspace
//!
//! A root whose workspace is `None` stays eligible under its role and output rules. That covers
//! unmanaged roots, roots seen during teardown, and roots that have not been assigned yet. Narrow
//! that fallback only with a separate, tested policy change.
//!
//! # Frame callbacks and presentation
//!
//! Render participation also follows the union of a window's logical influence and its sampled
//! visual influence, including the shadow. A window crossing onto another output is drawn there
//! while pointer hits and protocol output membership stay on the workspace that owns it.
//!
//! `wl_surface.frame` and `wp_presentation` follow surfaces that were actually submitted in the
//! render item list. They do not follow interactive participation or logical workspace activity.
//! A live workspace transition keeps the outgoing workspace in that submitted set through its
//! final frame, so frame callbacks and presentation feedback follow the pixels that were rendered.
//! This module does not add another callback, timer, or presentation path.

use crate::{
    clients::Resolved,
    protocol_generated::WlSurfaceId,
    region::RectI,
    state::{OutputId, State, WorkspaceGroupId, WorkspaceId},
    wayland_objects::zwlr_layer_surface_v1::{
        LayerLayoutObjectSnapshot, LayerShellLayer, SceneLayerPlacement,
    },
};

use super::{
    compose_output,
    model::{SceneEntry, SceneRole},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WorkspaceParticipationPolicy {
    #[default]
    Steady,
    Transition {
        group_id: WorkspaceGroupId,
        outgoing: WorkspaceId,
        incoming: WorkspaceId,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ParticipationAxis {
    Input,
    Protocol,
    Render,
}

pub struct CompositionEvalContext<'a> {
    pub state: &'a State,
    pub output_id: OutputId,
    pub snapshot: Option<LayerLayoutObjectSnapshot<'a>>,
    pub policy: WorkspaceParticipationPolicy,
}

#[derive(Clone, Copy)]
pub enum CompositionSource<'a> {
    SceneEntry(&'a SceneEntry),
    LayerRoot { root_surface: Resolved<WlSurfaceId>, placement: &'a SceneLayerPlacement },
}

pub fn render_participates(
    ctx: &CompositionEvalContext<'_>,
    source: CompositionSource<'_>,
) -> bool {
    match source {
        CompositionSource::SceneEntry(entry) => {
            if !workspace_axis_allows(ctx, entry.root_surface, ParticipationAxis::Render) {
                return false;
            }
            let belongs = scene_entry_belongs_to_output_with_policy(
                ctx.state,
                entry,
                ctx.output_id,
                ctx.policy,
            );
            let Some(output) = output_bounds(ctx.state, ctx.output_id) else {
                return false;
            };
            let motion_hits = ctx
                .state
                .root_surface_motion_bounds(entry.root_surface)
                .is_some_and(|bounds| bounds.intersects(output));
            match entry.role {
                SceneRole::WorkspaceRoot => {
                    if belongs {
                        root_bounds_for_output_membership(ctx.state, entry.root_surface)
                            .map(|bounds| bounds.intersects(output))
                            .unwrap_or(true)
                            || motion_hits
                    } else {
                        motion_hits
                    }
                }
                SceneRole::UnmanagedRoot => {
                    if !belongs {
                        return false;
                    }
                    root_bounds_for_output_membership(ctx.state, entry.root_surface)
                        .map(|bounds| bounds.intersects(output))
                        .unwrap_or(true)
                }
            }
        }
        CompositionSource::LayerRoot { placement, .. } => {
            placement.output_id == ctx.output_id && !layer_suppressed_by_fullscreen(ctx, placement)
        }
    }
}

pub fn protocol_visible(ctx: &CompositionEvalContext<'_>, source: CompositionSource<'_>) -> bool {
    match source {
        CompositionSource::SceneEntry(entry) => {
            workspace_axis_allows(ctx, entry.root_surface, ParticipationAxis::Protocol)
                && scene_entry_belongs_to_output_with_policy(
                    ctx.state,
                    entry,
                    ctx.output_id,
                    ctx.policy,
                )
        }
        CompositionSource::LayerRoot { placement, .. } => placement.output_id == ctx.output_id,
    }
}

pub fn input_participates(ctx: &CompositionEvalContext<'_>, source: CompositionSource<'_>) -> bool {
    match source {
        CompositionSource::SceneEntry(entry) => {
            if !workspace_axis_allows(ctx, entry.root_surface, ParticipationAxis::Input) {
                return false;
            }
            if !scene_entry_belongs_to_output_with_policy(
                ctx.state,
                entry,
                ctx.output_id,
                ctx.policy,
            ) {
                return false;
            }
            match entry.role {
                SceneRole::WorkspaceRoot => ctx.state.root_surface_is_mapped(entry.root_surface),
                SceneRole::UnmanagedRoot => true,
            }
        }
        CompositionSource::LayerRoot { placement, .. } => {
            placement.output_id == ctx.output_id && !layer_suppressed_by_fullscreen(ctx, placement)
        }
    }
}

pub fn composition_allows_direct_scanout(
    ctx: &CompositionEvalContext<'_>,
    source: CompositionSource<'_>,
) -> bool {
    match source {
        CompositionSource::SceneEntry(_) => render_participates(ctx, source),
        CompositionSource::LayerRoot { .. } => false,
    }
}

pub fn root_is_globally_visible(state: &State, root_surface: Resolved<WlSurfaceId>) -> bool {
    workspace_axis_allows(&steady_context(state), root_surface, ParticipationAxis::Protocol)
}

pub fn root_has_protocol_visibility(state: &State, root_surface: Resolved<WlSurfaceId>) -> bool {
    root_has_participation(state, root_surface, |entry| entry.participates_in_protocol_visibility)
}

pub fn root_participates_in_input(state: &State, root_surface: Resolved<WlSurfaceId>) -> bool {
    root_has_participation(state, root_surface, |entry| entry.participates_in_input)
}

pub fn output_workspace_ids(
    state: &State,
    output_id: OutputId,
    policy: WorkspaceParticipationPolicy,
) -> Vec<WorkspaceId> {
    let Some(active_workspace_id) = state.active_workspace_for_output(output_id) else {
        return Vec::new();
    };
    if let WorkspaceParticipationPolicy::Transition { group_id, outgoing, incoming } =
        normalize_participation_policy(state, policy)
    {
        if state.workspace_group_for_output(output_id) == Some(group_id) {
            return transition_workspace_ids(outgoing, incoming);
        }
    }
    if let Some(group_id) = state.workspace_group_for_output(output_id) {
        if let Some(transition) = state
            .workspace_groups
            .try_get(group_id)
            .and_then(|group| group.transition)
        {
            return transition_workspace_ids(
                transition.from_workspace(),
                transition.to_workspace(),
            );
        }
    }
    vec![active_workspace_id]
}

fn transition_workspace_ids(outgoing: WorkspaceId, incoming: WorkspaceId) -> Vec<WorkspaceId> {
    let mut workspace_ids = Vec::new();
    if outgoing != incoming {
        workspace_ids.push(outgoing);
    }
    workspace_ids.push(incoming);
    workspace_ids
}

pub fn root_bounds_for_output_membership(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
) -> Option<RectI> {
    state.root_surface_surface_bounds_global(root_surface)
}

pub fn scene_entry_belongs_to_output(
    state: &State,
    entry: &SceneEntry,
    output_id: OutputId,
) -> bool {
    scene_entry_belongs_to_output_with_policy(
        state,
        entry,
        output_id,
        WorkspaceParticipationPolicy::Steady,
    )
}

pub fn scene_entry_belongs_to_output_with_policy(
    state: &State,
    entry: &SceneEntry,
    output_id: OutputId,
    policy: WorkspaceParticipationPolicy,
) -> bool {
    match entry.role {
        SceneRole::WorkspaceRoot => entry.workspace_id.is_some_and(|workspace_id| {
            output_workspace_ids(state, output_id, policy).contains(&workspace_id)
        }),
        SceneRole::UnmanagedRoot => output_bounds(state, output_id).is_some_and(|output| {
            root_bounds_for_output_membership(state, entry.root_surface)
                .map(|bounds| bounds.intersects(output))
                .unwrap_or(true)
        }),
    }
}

fn root_has_participation(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
    mut matches_entry: impl FnMut(&super::ComposedEntry) -> bool,
) -> bool {
    let scene = super::build_scene_model(state);
    state
        .outputs
        .iter()
        .map(|(output_id, _)| output_id)
        .filter(|output_id| state.output_bounds(*output_id).is_some())
        .map(|output_id| compose_output(state, &scene, output_id, None))
        .any(|view| {
            view.entries
                .iter()
                .any(|entry| entry.root_surface == root_surface && matches_entry(entry))
        })
}

fn steady_context(state: &State) -> CompositionEvalContext<'_> {
    CompositionEvalContext {
        state,
        output_id: OutputId::from_parts(0, 0),
        snapshot: None,
        policy: WorkspaceParticipationPolicy::Steady,
    }
}

fn workspace_axis_allows(
    ctx: &CompositionEvalContext<'_>,
    root_surface: Resolved<WlSurfaceId>,
    axis: ParticipationAxis,
) -> bool {
    let Some(workspace_id) = ctx.state.root_surface_workspace(root_surface) else {
        return true;
    };
    if !workspace_eligible_for_axis(ctx.state, workspace_id, ctx.policy, axis) {
        return false;
    }
    fullscreen_allows_root(ctx.state, workspace_id, root_surface)
}

fn workspace_eligible_for_axis(
    state: &State,
    workspace_id: WorkspaceId,
    policy: WorkspaceParticipationPolicy,
    axis: ParticipationAxis,
) -> bool {
    if let WorkspaceParticipationPolicy::Transition { outgoing, incoming, .. } =
        normalize_participation_policy(state, policy)
    {
        if workspace_id == incoming {
            return true;
        }
        if workspace_id == outgoing {
            return axis != ParticipationAxis::Input;
        }
    }
    if stored_transition_contains(state, workspace_id) {
        return match axis {
            ParticipationAxis::Input => state.workspace_is_active(workspace_id),
            ParticipationAxis::Protocol | ParticipationAxis::Render => true,
        };
    }
    state.workspace_is_active(workspace_id)
}

fn stored_transition_contains(state: &State, workspace_id: WorkspaceId) -> bool {
    state
        .workspaces
        .try_get(workspace_id)
        .and_then(|workspace| workspace.group)
        .and_then(|group_id| state.workspace_groups.try_get(group_id))
        .and_then(|group| group.transition)
        .is_some_and(|transition| transition.involves(workspace_id))
}

pub(crate) fn fullscreen_allows_root(
    state: &State,
    workspace_id: WorkspaceId,
    root_surface: Resolved<WlSurfaceId>,
) -> bool {
    let Some(workspace) = state.workspaces.try_get(workspace_id) else {
        return false;
    };
    if let Some(fullscreen) = workspace.layout.fullscreen.as_ref() {
        if let Some(fullscreen_root) = state.window_root_surface(fullscreen.window) {
            if state.root_surface_is_mapped(fullscreen_root) {
                return fullscreen_root == root_surface;
            }
        }
    }
    if let Some(maximized) = workspace.layout.maximized.as_ref() {
        if let Some(maximized_root) = state.window_root_surface(maximized.window) {
            if state.root_surface_is_mapped(maximized_root) {
                return maximized_root == root_surface
                    || state
                        .window_for_root(root_surface)
                        .is_some_and(|window| workspace.layout.is_floating_window(window));
            }
        }
    }
    if workspace.layout.monocle {
        return state
            .window_for_root(root_surface)
            .is_some_and(|window| state.workspace_monocle_allows_window(workspace_id, window));
    }
    true
}

pub(crate) fn output_has_mapped_fullscreen(state: &State, output_id: OutputId) -> bool {
    let Some(workspace_id) = state.active_workspace_for_output(output_id) else {
        return false;
    };
    let Some(workspace) = state.workspaces.try_get(workspace_id) else {
        return false;
    };
    let Some(fullscreen) = workspace.layout.fullscreen.as_ref() else {
        return false;
    };
    let Some(fullscreen_root) = state.window_root_surface(fullscreen.window) else {
        return false;
    };
    state.root_surface_is_mapped(fullscreen_root)
}

fn layer_suppressed_by_fullscreen(
    ctx: &CompositionEvalContext<'_>,
    placement: &SceneLayerPlacement,
) -> bool {
    placement.layer == LayerShellLayer::Top
        && ctx.state.config.general.fullscreen_hides_top_layer
        && output_has_mapped_fullscreen(ctx.state, ctx.output_id)
}

pub(crate) fn layer_root_suppressed_by_fullscreen_with_snapshot(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> bool {
    if !state.config.general.fullscreen_hides_top_layer {
        return false;
    }
    let layer_layout =
        crate::wayland_objects::zwlr_layer_surface_v1::scene_layer_layout(state, snapshot);
    let Some(placement) = layer_layout.placements_by_root.get(&root_surface) else {
        return false;
    };
    placement.layer == LayerShellLayer::Top
        && output_has_mapped_fullscreen(state, placement.output_id)
}

pub(crate) fn workspace_participates_in_render(state: &State, workspace_id: WorkspaceId) -> bool {
    workspace_eligible_for_axis(
        state,
        workspace_id,
        WorkspaceParticipationPolicy::Steady,
        ParticipationAxis::Render,
    )
}

pub(crate) fn workspace_root_visible_for_closing(
    state: &State,
    workspace_id: WorkspaceId,
    root_surface: Resolved<WlSurfaceId>,
) -> bool {
    workspace_participates_in_render(state, workspace_id)
        && fullscreen_allows_root(state, workspace_id, root_surface)
}

fn normalize_participation_policy(
    state: &State,
    policy: WorkspaceParticipationPolicy,
) -> WorkspaceParticipationPolicy {
    let WorkspaceParticipationPolicy::Transition { group_id, outgoing, incoming } = policy else {
        return WorkspaceParticipationPolicy::Steady;
    };
    let valid = state
        .workspace_groups
        .try_get(group_id)
        .is_some_and(|group| {
            group.workspaces.contains(&outgoing) && group.workspaces.contains(&incoming)
        });
    if valid {
        policy
    } else {
        WorkspaceParticipationPolicy::Steady
    }
}

fn output_bounds(state: &State, output_id: OutputId) -> Option<RectI> {
    state.output_bounds(output_id)
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::ClientId,
        protocol_generated::WlSurfaceId,
        state::{BackendOutputRef, DrmId},
        test_support::{state_for_tests, test_output_with_crtc_name},
        wayland_objects::wl_surface::WlSurface,
    };

    use super::{
        input_participates, protocol_visible, render_participates, root_has_protocol_visibility,
        root_is_globally_visible, root_participates_in_input, scene_entry_belongs_to_output,
        scene_entry_belongs_to_output_with_policy, CompositionEvalContext, CompositionSource,
        WorkspaceParticipationPolicy,
    };

    fn insert_root(
        state: &mut crate::state::State,
        raw: u32,
    ) -> crate::clients::Resolved<WlSurfaceId> {
        let oid =
            state.insert_object(WlSurface::new(WlSurfaceId::from(raw), ClientId::from_raw(1), 6));
        let surface =
            crate::clients::Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(raw), oid);
        state.register_root_surface(surface);
        crate::test_support::insert_window(state, surface);
        surface
    }

    fn workspace_entry(
        root_surface: crate::clients::Resolved<WlSurfaceId>,
        workspace_id: crate::state::WorkspaceId,
    ) -> crate::scene::SceneEntry {
        crate::scene::SceneEntry {
            id: 1,
            root_surface,
            role: crate::scene::SceneRole::WorkspaceRoot,
            workspace_id: Some(workspace_id),
        }
    }

    #[test]
    fn root_without_workspace_stays_globally_visible() {
        let mut state = state_for_tests();
        let root = insert_root(&mut state, 71);
        assert!(root_is_globally_visible(&state, root));
    }

    #[test]
    fn workspace_root_visibility_tracks_active_workspace() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let inactive_workspace = state.create_workspace(Some(group_id), Some("2".to_string()));
        let root = insert_root(&mut state, 72);
        assert!(state.assign_root_surface_to_workspace(root, inactive_workspace));

        assert!(!root_is_globally_visible(&state, root));
        assert!(state.activate_workspace(inactive_workspace));
        assert!(root_is_globally_visible(&state, root));
    }

    #[test]
    fn geometryless_unmanaged_root_participates_without_single_output_ownership() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let root = insert_root(&mut state, 73);
        let entry = crate::scene::SceneEntry {
            id: 1,
            root_surface: root,
            role: crate::scene::SceneRole::UnmanagedRoot,
            workspace_id: None,
        };

        assert!(scene_entry_belongs_to_output(&state, &entry, left));
        assert!(scene_entry_belongs_to_output(&state, &entry, right));
    }

    #[test]
    fn protocol_visibility_helper_tracks_workspace_activation() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let inactive_workspace = state.create_workspace(Some(group_id), Some("2".to_string()));
        let root = insert_root(&mut state, 74);
        crate::test_support::attach_test_xdg_toplevel(&mut state, root);
        assert!(state.assign_root_surface_to_workspace(root, inactive_workspace));

        assert!(!root_has_protocol_visibility(&state, root));
        assert!(state.activate_workspace(inactive_workspace));
        assert!(root_has_protocol_visibility(&state, root));
    }

    #[test]
    fn transition_policy_splits_outgoing_participation_by_axis() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let incoming = state.active_workspace_for_output(output_id).unwrap();
        let outgoing = state.create_workspace(Some(group_id), Some("2".to_string()));
        let outgoing_root = insert_root(&mut state, 81);
        let incoming_root = insert_root(&mut state, 82);
        assert!(state.assign_root_surface_to_workspace(outgoing_root, outgoing));
        let _ = state.assign_root_surface_to_workspace(incoming_root, incoming);
        state.managed_window_mut(outgoing_root).unwrap().mapped = true;
        state.managed_window_mut(incoming_root).unwrap().mapped = true;
        let policy = WorkspaceParticipationPolicy::Transition { group_id, outgoing, incoming };
        let ctx = CompositionEvalContext { state: &state, output_id, snapshot: None, policy };
        let outgoing_entry = workspace_entry(outgoing_root, outgoing);
        let incoming_entry = workspace_entry(incoming_root, incoming);
        let outgoing_source = CompositionSource::SceneEntry(&outgoing_entry);
        let incoming_source = CompositionSource::SceneEntry(&incoming_entry);

        assert!(!input_participates(&ctx, outgoing_source));
        assert!(protocol_visible(&ctx, outgoing_source));
        assert!(render_participates(&ctx, outgoing_source));
        assert!(input_participates(&ctx, incoming_source));
        assert!(protocol_visible(&ctx, incoming_source));
        assert!(render_participates(&ctx, incoming_source));
    }

    #[test]
    fn steady_policy_keeps_unmapped_workspace_roots_out_of_input() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let root = insert_root(&mut state, 83);
        let _ = state.assign_root_surface_to_workspace(root, workspace_id);
        let window = state.window_for_root(root).unwrap();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack = vec![window];

        assert!(root_has_protocol_visibility(&state, root));
        assert!(!root_participates_in_input(&state, root));
        state.managed_window_mut(root).unwrap().mapped = true;
        assert!(root_participates_in_input(&state, root));
    }

    #[test]
    fn transition_fullscreen_suppression_stays_inside_each_workspace() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let incoming = state.active_workspace_for_output(output_id).unwrap();
        let outgoing = state.create_workspace(Some(group_id), Some("2".to_string()));
        let fullscreen = insert_root(&mut state, 84);
        let covered = insert_root(&mut state, 85);
        assert!(state.assign_root_surface_to_workspace(fullscreen, outgoing));
        assert!(state.assign_root_surface_to_workspace(covered, outgoing));
        state.managed_window_mut(fullscreen).unwrap().mapped = true;
        state.managed_window_mut(covered).unwrap().mapped = true;
        let fullscreen_window = state.window_for_root(fullscreen).unwrap();
        state
            .workspaces
            .try_get_mut(outgoing)
            .unwrap()
            .layout
            .fullscreen = Some(crate::tiling::FullscreenState { window: fullscreen_window });
        let policy = WorkspaceParticipationPolicy::Transition { group_id, outgoing, incoming };
        let ctx = CompositionEvalContext { state: &state, output_id, snapshot: None, policy };
        let fullscreen_entry = workspace_entry(fullscreen, outgoing);
        let covered_entry = workspace_entry(covered, outgoing);

        assert!(protocol_visible(&ctx, CompositionSource::SceneEntry(&fullscreen_entry)));
        assert!(render_participates(&ctx, CompositionSource::SceneEntry(&fullscreen_entry)));
        assert!(!input_participates(&ctx, CompositionSource::SceneEntry(&fullscreen_entry)));
        assert!(!protocol_visible(&ctx, CompositionSource::SceneEntry(&covered_entry)));
        assert!(!render_participates(&ctx, CompositionSource::SceneEntry(&covered_entry)));
    }

    #[test]
    fn unrelated_workspace_stays_on_steady_rules_during_transition() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let transitioning =
            state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let other = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let group_id = state.workspace_group_for_output(transitioning).unwrap();
        let incoming = state.active_workspace_for_output(transitioning).unwrap();
        let outgoing = state.create_workspace(Some(group_id), Some("2".to_string()));
        let other_workspace = state.active_workspace_for_output(other).unwrap();
        let unrelated = insert_root(&mut state, 86);
        assert!(state.assign_root_surface_to_workspace(unrelated, other_workspace));
        state.managed_window_mut(unrelated).unwrap().mapped = true;
        let policy = WorkspaceParticipationPolicy::Transition { group_id, outgoing, incoming };
        let ctx =
            CompositionEvalContext { state: &state, output_id: other, snapshot: None, policy };
        let entry = workspace_entry(unrelated, other_workspace);
        let source = CompositionSource::SceneEntry(&entry);

        assert!(input_participates(&ctx, source));
        assert!(protocol_visible(&ctx, source));
        assert!(render_participates(&ctx, source));
        assert!(!scene_entry_belongs_to_output_with_policy(&state, &entry, transitioning, policy));
    }

    fn stored_pair(
        state: &mut crate::state::State,
    ) -> (crate::state::OutputId, crate::state::WorkspaceId, crate::state::WorkspaceId) {
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 800, 600));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let outgoing = state.active_workspace_for_output(output_id).unwrap();
        let incoming = state.create_workspace(Some(group_id), Some("2".to_string()));
        state.config.animations.set_workspace_duration_msec(200);
        assert!(state.activate_workspace(incoming));
        (output_id, outgoing, incoming)
    }

    #[test]
    fn stored_transition_keeps_outgoing_protocol_visible_and_input_on_the_active_workspace() {
        let mut state = state_for_tests();
        let (output_id, outgoing, incoming) = stored_pair(&mut state);
        let outgoing_root = insert_root(&mut state, 91);
        let incoming_root = insert_root(&mut state, 92);
        assert!(state.assign_root_surface_to_workspace(outgoing_root, outgoing));
        assert_eq!(state.root_surface_workspace(incoming_root), Some(incoming));
        state.managed_window_mut(outgoing_root).unwrap().mapped = true;
        state.managed_window_mut(incoming_root).unwrap().mapped = true;
        let ctx = CompositionEvalContext {
            state: &state,
            output_id,
            snapshot: None,
            policy: WorkspaceParticipationPolicy::Steady,
        };
        let outgoing_entry = workspace_entry(outgoing_root, outgoing);
        let incoming_entry = workspace_entry(incoming_root, incoming);

        assert!(!input_participates(&ctx, CompositionSource::SceneEntry(&outgoing_entry)));
        assert!(protocol_visible(&ctx, CompositionSource::SceneEntry(&outgoing_entry)));
        assert!(render_participates(&ctx, CompositionSource::SceneEntry(&outgoing_entry)));
        assert!(input_participates(&ctx, CompositionSource::SceneEntry(&incoming_entry)));
        assert!(protocol_visible(&ctx, CompositionSource::SceneEntry(&incoming_entry)));
        assert!(render_participates(&ctx, CompositionSource::SceneEntry(&incoming_entry)));
        assert_eq!(
            super::output_workspace_ids(&state, output_id, WorkspaceParticipationPolicy::Steady),
            vec![outgoing, incoming]
        );
    }

    #[test]
    fn stored_transition_fullscreen_stays_inside_the_outgoing_workspace() {
        let mut state = state_for_tests();
        let (output_id, outgoing, incoming) = stored_pair(&mut state);
        let fullscreen = insert_root(&mut state, 93);
        let covered = insert_root(&mut state, 94);
        let incoming_root = insert_root(&mut state, 95);
        assert!(state.assign_root_surface_to_workspace(fullscreen, outgoing));
        assert!(state.assign_root_surface_to_workspace(covered, outgoing));
        assert_eq!(state.root_surface_workspace(incoming_root), Some(incoming));
        state.managed_window_mut(fullscreen).unwrap().mapped = true;
        let fullscreen_window = state.window_for_root(fullscreen).unwrap();
        state
            .workspaces
            .try_get_mut(outgoing)
            .unwrap()
            .layout
            .fullscreen = Some(crate::tiling::FullscreenState { window: fullscreen_window });
        let ctx = CompositionEvalContext {
            state: &state,
            output_id,
            snapshot: None,
            policy: WorkspaceParticipationPolicy::Steady,
        };

        assert!(protocol_visible(
            &ctx,
            CompositionSource::SceneEntry(&workspace_entry(fullscreen, outgoing))
        ));
        assert!(!protocol_visible(
            &ctx,
            CompositionSource::SceneEntry(&workspace_entry(covered, outgoing))
        ));
        assert!(protocol_visible(
            &ctx,
            CompositionSource::SceneEntry(&workspace_entry(incoming_root, incoming))
        ));
        assert!(!input_participates(
            &ctx,
            CompositionSource::SceneEntry(&workspace_entry(incoming_root, incoming))
        ));
        state.managed_window_mut(incoming_root).unwrap().mapped = true;
        let ctx = CompositionEvalContext {
            state: &state,
            output_id,
            snapshot: None,
            policy: WorkspaceParticipationPolicy::Steady,
        };
        assert!(input_participates(
            &ctx,
            CompositionSource::SceneEntry(&workspace_entry(incoming_root, incoming))
        ));
    }

    #[test]
    fn stored_transitions_are_independent_per_group() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let left_group = state.workspace_group_for_output(left).unwrap();
        let right_group = state.workspace_group_for_output(right).unwrap();
        let left_from = state.active_workspace_for_output(left).unwrap();
        let right_from = state.active_workspace_for_output(right).unwrap();
        let left_to = state.create_workspace(Some(left_group), Some("L".to_string()));
        let right_to = state.create_workspace(Some(right_group), Some("R".to_string()));
        state.config.animations.set_workspace_duration_msec(200);
        assert!(state.activate_workspace(left_to));
        assert!(state.activate_workspace(right_to));

        assert_eq!(
            super::output_workspace_ids(&state, left, WorkspaceParticipationPolicy::Steady),
            vec![left_from, left_to]
        );
        assert_eq!(
            super::output_workspace_ids(&state, right, WorkspaceParticipationPolicy::Steady),
            vec![right_from, right_to]
        );
    }

    #[test]
    fn layer_shell_participation_ignores_a_stored_workspace_transition() {
        let mut state = state_for_tests();
        let (output_id, _, _) = stored_pair(&mut state);
        let layer_root = insert_root(&mut state, 96);
        let placement = crate::wayland_objects::zwlr_layer_surface_v1::SceneLayerPlacement {
            output_id,
            rect: crate::region::RectI::new(0, 0, 800, 24).unwrap(),
            layer: crate::wayland_objects::zwlr_layer_surface_v1::LayerShellLayer::Top,
        };
        let ctx = CompositionEvalContext {
            state: &state,
            output_id,
            snapshot: None,
            policy: WorkspaceParticipationPolicy::Steady,
        };
        let source =
            CompositionSource::LayerRoot { root_surface: layer_root, placement: &placement };

        assert!(input_participates(&ctx, source));
        assert!(protocol_visible(&ctx, source));
        assert!(render_participates(&ctx, source));
        assert!(state
            .workspace_motion_for_output(output_id, None)
            .is_identity());
    }

    #[test]
    fn visibility_missing_output_returns_false_without_panicking() {
        let mut state = state_for_tests();
        let root_surface = insert_root(&mut state, 98);
        let missing_output = crate::state::OutputId::from_parts(999, 0);
        let entry = crate::scene::SceneEntry {
            id: 1,
            root_surface,
            role: crate::scene::SceneRole::UnmanagedRoot,
            workspace_id: None,
        };
        assert!(!scene_entry_belongs_to_output(&state, &entry, missing_output));

        let ctx = CompositionEvalContext {
            state: &state,
            output_id: missing_output,
            snapshot: None,
            policy: WorkspaceParticipationPolicy::Steady,
        };
        assert!(!render_participates(&ctx, CompositionSource::SceneEntry(&entry)));
    }

    #[test]
    fn fullscreen_suppresses_top_layer_when_enabled_but_keeps_overlay_and_protocol_visibility() {
        use crate::wayland_objects::zwlr_layer_surface_v1::{LayerShellLayer, ZwlrLayerSurfaceV1};

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let fullscreen = insert_root(&mut state, 99);
        let _ = state.assign_root_surface_to_workspace(fullscreen, workspace_id);
        assert_eq!(state.root_surface_workspace(fullscreen), Some(workspace_id));
        state.managed_window_mut(fullscreen).unwrap().mapped = true;
        let fullscreen_window = state.window_for_root(fullscreen).unwrap();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .fullscreen = Some(crate::tiling::FullscreenState { window: fullscreen_window });

        let insert_layer = |state: &mut crate::state::State,
                            surface_raw: u32,
                            layer_raw: u32,
                            layer: LayerShellLayer| {
            let oid = state.insert_object(WlSurface::new(
                WlSurfaceId::from(surface_raw),
                ClientId::from_raw(1),
                6,
            ));
            let root = crate::clients::Resolved::new(
                ClientId::from_raw(1),
                WlSurfaceId::from(surface_raw),
                oid,
            );
            state.register_root_surface(root);
            let mut layer_obj = ZwlrLayerSurfaceV1::new(
                crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(layer_raw),
                crate::clients::Resolved::new(
                    ClientId::from_raw(1),
                    crate::protocol_generated::ZwlrLayerShellV1Id::from(96u32),
                    crate::state::ObjectId::from(96usize),
                ),
                4,
                root,
                Some(output_id),
                layer,
                "panel".to_string(),
            );
            layer_obj.test_set_mapped(true);
            let layer_oid = state.insert_object(layer_obj);
            let layer_resolved = crate::clients::Resolved::new(
                ClientId::from_raw(1),
                crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(layer_raw),
                layer_oid,
            );
            state
                .objects
                .get_mut(root.object_id())
                .downcast_mut::<WlSurface>()
                .unwrap()
                .set_layer_surface_impl(layer_resolved);
            state.register_layer_surface_object(layer_resolved);
            root
        };

        let top_root = insert_layer(&mut state, 100, 200, LayerShellLayer::Top);
        let overlay_root = insert_layer(&mut state, 101, 201, LayerShellLayer::Overlay);

        let entry_for = |state: &crate::state::State, root| {
            let scene = crate::scene::build_scene_model(state);
            super::compose_output(state, &scene, output_id, None)
                .entries
                .into_iter()
                .find(|entry| entry.root_surface == root)
                .expect("layer entry composed")
        };

        let top_entry = entry_for(&state, top_root);
        assert!(!top_entry.participates_in_render);
        assert!(!top_entry.participates_in_input);
        assert!(top_entry.participates_in_protocol_visibility);

        let overlay_entry = entry_for(&state, overlay_root);
        assert!(overlay_entry.participates_in_render);
        assert!(overlay_entry.participates_in_input);
        assert!(overlay_entry.participates_in_protocol_visibility);

        state.managed_window_mut(fullscreen).unwrap().mapped = false;
        let top_entry = entry_for(&state, top_root);
        assert!(top_entry.participates_in_render);
        assert!(top_entry.participates_in_input);
        assert!(top_entry.participates_in_protocol_visibility);

        state.managed_window_mut(fullscreen).unwrap().mapped = true;
        state.config.general.fullscreen_hides_top_layer = false;
        let top_entry = entry_for(&state, top_root);
        assert!(top_entry.participates_in_render);
        assert!(top_entry.participates_in_input);
        assert!(top_entry.participates_in_protocol_visibility);
    }

    #[test]
    fn maximized_hides_sibling_tiled_but_keeps_floating_and_top_layer() {
        use crate::{
            protocol_generated::{XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            state::ObjectId,
            wayland_objects::{
                wl_surface::Role,
                xdg_surface::{xdg_toplevel::XdgToplevel, XdgSurface},
                zwlr_layer_surface_v1::{LayerShellLayer, ZwlrLayerSurfaceV1},
            },
        };

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 800, 600));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();

        let (mut client, mut dispatcher) = crate::test_support::test_client_and_dispatcher(31);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let insert_mapped_toplevel =
            |state: &mut crate::state::State,
             client: &mut crate::clients::Client,
             client_dispatcher: &mut crate::clients::ClientDispatcher<'_>,
             base_id: u32|
             -> (crate::clients::Resolved<WlSurfaceId>, crate::window::WindowId) {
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
                    wl.test_map(ObjectId::from(1usize), 0, 0, 200, 150);
                }
                state.register_root_surface(surface);
                let (xdg, _) = client.insert_object(
                    state,
                    XdgSurface::new(
                        XdgSurfaceId::from(base_id + 1),
                        crate::clients::Resolved::new(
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
                state.assign_root_surface_to_workspace(surface, workspace_id);
                state.confirm_window_mapped(window);
                state.relayout_dirty_workspaces();
                (surface, window)
            };

        let (root_a, win_a) =
            insert_mapped_toplevel(&mut state, &mut client, &mut client_dispatcher, 110);
        let (root_b, _win_b) =
            insert_mapped_toplevel(&mut state, &mut client, &mut client_dispatcher, 120);
        let (root_f, win_f) =
            insert_mapped_toplevel(&mut state, &mut client, &mut client_dispatcher, 130);
        assert!(state.set_window_floating(win_f, true));

        let top_root = {
            let oid = state.insert_object(WlSurface::new(
                WlSurfaceId::from(140),
                ClientId::from_raw(1),
                6,
            ));
            let root =
                crate::clients::Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(140), oid);
            state.register_root_surface(root);
            let mut layer_obj = ZwlrLayerSurfaceV1::new(
                crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(240u32),
                crate::clients::Resolved::new(
                    ClientId::from_raw(1),
                    crate::protocol_generated::ZwlrLayerShellV1Id::from(96u32),
                    ObjectId::from(96usize),
                ),
                4,
                root,
                Some(output_id),
                LayerShellLayer::Top,
                "panel".to_string(),
            );
            layer_obj.test_set_mapped(true);
            let layer_oid = state.insert_object(layer_obj);
            let layer_resolved = crate::clients::Resolved::new(
                ClientId::from_raw(1),
                crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(240u32),
                layer_oid,
            );
            state
                .objects
                .get_mut(root.object_id())
                .downcast_mut::<WlSurface>()
                .unwrap()
                .set_layer_surface_impl(layer_resolved);
            state.register_layer_surface_object(layer_resolved);
            root
        };

        assert!(state.set_window_maximized(win_a, true));

        assert!(super::fullscreen_allows_root(&state, workspace_id, root_a));
        assert!(super::fullscreen_allows_root(&state, workspace_id, root_f));
        assert!(!super::fullscreen_allows_root(&state, workspace_id, root_b));
        assert!(!super::output_has_mapped_fullscreen(&state, output_id));

        let scene = crate::scene::build_scene_model(&state);
        let workspace_roots = scene
            .entries
            .iter()
            .filter(|entry| entry.role == crate::scene::SceneRole::WorkspaceRoot)
            .map(|entry| entry.root_surface)
            .collect::<Vec<_>>();
        assert_eq!(workspace_roots, vec![root_a, root_f]);

        let composed = super::compose_output(&state, &scene, output_id, None);
        let top_entry = composed
            .entries
            .iter()
            .find(|entry| entry.root_surface == top_root)
            .expect("top layer entry composed");
        assert!(top_entry.participates_in_render);
        assert!(top_entry.participates_in_input);
        assert!(top_entry.participates_in_protocol_visibility);
    }

    fn insert_mapped_toplevel_on_workspace(
        state: &mut crate::state::State,
        client: &mut crate::clients::Client,
        client_dispatcher: &mut crate::clients::ClientDispatcher<'_>,
        workspace_id: crate::state::WorkspaceId,
        base_id: u32,
    ) -> (
        crate::clients::Resolved<WlSurfaceId>,
        crate::window::WindowId,
        crate::clients::Resolved<crate::protocol_generated::XdgToplevelId>,
    ) {
        use crate::{
            protocol_generated::{XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
            state::ObjectId,
            wayland_objects::{
                wl_surface::Role,
                xdg_surface::{xdg_toplevel::XdgToplevel, XdgSurface},
            },
        };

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
            wl.test_map(ObjectId::from(1usize), 0, 0, 200, 150);
        }
        state.register_root_surface(surface);
        let (xdg, _) = client.insert_object(
            state,
            XdgSurface::new(
                XdgSurfaceId::from(base_id + 1),
                crate::clients::Resolved::new(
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
        state.assign_root_surface_to_workspace(surface, workspace_id);
        state.confirm_window_mapped(window);
        state.relayout_dirty_workspaces();
        (surface, window, toplevel)
    }

    #[test]
    fn monocle_hides_unfocused_tiled_and_unrelated_floating_but_keeps_transient_child_and_top_layer(
    ) {
        use crate::{
            protocol_generated::ZxdgImportedV1Id,
            state::ObjectId,
            wayland_objects::{
                xdg_foreign::ImportedRef,
                zwlr_layer_surface_v1::{LayerShellLayer, ZwlrLayerSurfaceV1},
            },
        };

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 800, 600));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();

        let (mut client, mut dispatcher) = crate::test_support::test_client_and_dispatcher(32);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (root_a, win_a, toplevel_a) = insert_mapped_toplevel_on_workspace(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            workspace_id,
            210,
        );
        let (root_b, _win_b, _toplevel_b) = insert_mapped_toplevel_on_workspace(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            workspace_id,
            220,
        );
        let (root_f, win_f, _toplevel_f) = insert_mapped_toplevel_on_workspace(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            workspace_id,
            230,
        );
        assert!(state.set_window_floating(win_f, true));
        let (root_d, win_d, toplevel_d) = insert_mapped_toplevel_on_workspace(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            workspace_id,
            240,
        );
        assert!(state.set_window_floating(win_d, true));
        toplevel_d.ref_mut(&mut state).set_foreign_parent(
            toplevel_a,
            win_a,
            ImportedRef::V1(crate::clients::Resolved::new(
                client.client_id(),
                ZxdgImportedV1Id::from(901u32),
                ObjectId::from(901usize),
            )),
        );

        let top_root = {
            let oid = state.insert_object(WlSurface::new(
                WlSurfaceId::from(250),
                ClientId::from_raw(1),
                6,
            ));
            let root =
                crate::clients::Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(250), oid);
            state.register_root_surface(root);
            let mut layer_obj = ZwlrLayerSurfaceV1::new(
                crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(350u32),
                crate::clients::Resolved::new(
                    ClientId::from_raw(1),
                    crate::protocol_generated::ZwlrLayerShellV1Id::from(96u32),
                    ObjectId::from(96usize),
                ),
                4,
                root,
                Some(output_id),
                LayerShellLayer::Top,
                "panel".to_string(),
            );
            layer_obj.test_set_mapped(true);
            let layer_oid = state.insert_object(layer_obj);
            let layer_resolved = crate::clients::Resolved::new(
                ClientId::from_raw(1),
                crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(350u32),
                layer_oid,
            );
            state
                .objects
                .get_mut(root.object_id())
                .downcast_mut::<WlSurface>()
                .unwrap()
                .set_layer_surface_impl(layer_resolved);
            state.register_layer_surface_object(layer_resolved);
            root
        };

        {
            let layout = &mut state.workspaces.try_get_mut(workspace_id).unwrap().layout;
            assert!(layout.set_monocle(true));
            assert!(layout.set_monocle_window(Some(win_a)));
        }

        assert!(super::fullscreen_allows_root(&state, workspace_id, root_a));
        assert!(super::fullscreen_allows_root(&state, workspace_id, root_d));
        assert!(!super::fullscreen_allows_root(&state, workspace_id, root_b));
        assert!(!super::fullscreen_allows_root(&state, workspace_id, root_f));

        let scene = crate::scene::build_scene_model(&state);
        let workspace_roots = scene
            .entries
            .iter()
            .filter(|entry| entry.role == crate::scene::SceneRole::WorkspaceRoot)
            .map(|entry| entry.root_surface)
            .collect::<Vec<_>>();
        assert_eq!(workspace_roots, vec![root_a, root_d]);

        let composed = super::compose_output(&state, &scene, output_id, None);
        let top_entry = composed
            .entries
            .iter()
            .find(|entry| entry.root_surface == top_root)
            .expect("top layer entry composed");
        assert!(top_entry.participates_in_render);
        assert!(top_entry.participates_in_input);
        assert!(top_entry.participates_in_protocol_visibility);

        assert!(state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .set_monocle_window(Some(win_f)));

        assert!(super::fullscreen_allows_root(&state, workspace_id, root_f));
        assert!(!super::fullscreen_allows_root(&state, workspace_id, root_a));
        assert!(!super::fullscreen_allows_root(&state, workspace_id, root_b));
        assert!(!super::fullscreen_allows_root(&state, workspace_id, root_d));

        let scene = crate::scene::build_scene_model(&state);
        let workspace_roots = scene
            .entries
            .iter()
            .filter(|entry| entry.role == crate::scene::SceneRole::WorkspaceRoot)
            .map(|entry| entry.root_surface)
            .collect::<Vec<_>>();
        assert_eq!(workspace_roots, vec![root_f]);
    }

    #[test]
    fn monocle_ring_is_stable_across_floating_stack_raises() {
        use crate::{
            protocol_generated::ZxdgImportedV1Id, state::ObjectId,
            wayland_objects::xdg_foreign::ImportedRef,
        };

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 800, 600));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();

        let (mut client, mut dispatcher) = crate::test_support::test_client_and_dispatcher(33);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (_root_t1, win_t1, toplevel_t1) = insert_mapped_toplevel_on_workspace(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            workspace_id,
            310,
        );
        let (_root_f1, win_f1, _toplevel_f1) = insert_mapped_toplevel_on_workspace(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            workspace_id,
            320,
        );
        assert!(state.set_window_floating(win_f1, true));
        let (_root_f2, win_f2, _toplevel_f2) = insert_mapped_toplevel_on_workspace(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            workspace_id,
            330,
        );
        assert!(state.set_window_floating(win_f2, true));
        let (_root_d, win_d, toplevel_d) = insert_mapped_toplevel_on_workspace(
            &mut state,
            &mut client,
            &mut client_dispatcher,
            workspace_id,
            340,
        );
        assert!(state.set_window_floating(win_d, true));
        toplevel_d.ref_mut(&mut state).set_foreign_parent(
            toplevel_t1,
            win_t1,
            ImportedRef::V1(crate::clients::Resolved::new(
                client.client_id(),
                ZxdgImportedV1Id::from(902u32),
                ObjectId::from(902usize),
            )),
        );

        assert!(win_f1 < win_f2);
        assert_eq!(state.workspace_monocle_ring(workspace_id), vec![win_t1, win_f1, win_f2]);

        assert!(state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .raise_floating_window(win_f1));
        assert_eq!(state.workspace_monocle_ring(workspace_id), vec![win_t1, win_f1, win_f2]);
    }
}
