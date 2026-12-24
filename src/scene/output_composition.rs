use std::collections::BTreeSet;

use crate::{
    clients::Resolved,
    protocol_generated::WlSurfaceId,
    region::RectI,
    state::{OutputId, State},
    wayland_objects::zwlr_layer_surface_v1::{
        scene_layer_layout, LayerLayoutObjectSnapshot, SceneLayerLayout,
    },
};

use super::{
    model::{SceneEntryId, SceneModel},
    visibility::{
        composition_allows_direct_scanout, input_participates, protocol_visible,
        render_participates, root_bounds_for_output_membership, root_is_globally_visible,
        scene_entry_belongs_to_output_with_policy, CompositionEvalContext, CompositionSource,
        WorkspaceParticipationPolicy,
    },
};

const LAYER_ENTRY_ID_BASE: u64 = 1 << 63;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompositionTier {
    Background,
    Bottom,
    Content,
    Top,
    Overlay,
}

#[derive(Clone, Debug)]
pub struct ComposedEntry {
    pub scene_entry_id: SceneEntryId,
    pub root_surface: Resolved<WlSurfaceId>,
    pub tier: CompositionTier,
    pub output_id: OutputId,
    pub global_bounds: Option<RectI>,
    pub participates_in_input: bool,
    pub participates_in_protocol_visibility: bool,
    pub participates_in_render: bool,
    pub allow_direct_scanout: bool,
}

#[derive(Clone, Debug)]
pub struct OutputCompositionView {
    pub output_id: OutputId,
    pub usable_bounds: RectI,
    pub entries: Vec<ComposedEntry>,
}

pub fn compose_output(
    state: &State,
    scene: &SceneModel,
    output_id: OutputId,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> OutputCompositionView {
    compose_output_with_policy(
        state,
        scene,
        output_id,
        snapshot,
        WorkspaceParticipationPolicy::Steady,
    )
}

pub fn compose_output_with_policy(
    state: &State,
    scene: &SceneModel,
    output_id: OutputId,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
    policy: WorkspaceParticipationPolicy,
) -> OutputCompositionView {
    let layer_layout = scene_layer_layout(state, snapshot);
    let Some(usable_bounds) = layer_layout
        .usable_by_output
        .get(&output_id)
        .copied()
        .or_else(|| state.output_bounds(output_id))
    else {
        return OutputCompositionView {
            output_id,
            usable_bounds: RectI { x: 0, y: 0, width: 0, height: 0 },
            entries: Vec::new(),
        };
    };
    let ctx = CompositionEvalContext { state, output_id, snapshot, policy };
    let mut background_entries = Vec::new();
    let mut bottom_entries = Vec::new();
    let mut content_entries = Vec::new();
    let mut top_entries = Vec::new();
    let mut overlay_entries = Vec::new();

    extend_layer_bucket(
        &mut background_entries,
        &ctx,
        &layer_layout,
        &layer_layout.background_roots,
        CompositionTier::Background,
    );
    extend_layer_bucket(
        &mut bottom_entries,
        &ctx,
        &layer_layout,
        &layer_layout.bottom_roots,
        CompositionTier::Bottom,
    );
    extend_layer_bucket(
        &mut top_entries,
        &ctx,
        &layer_layout,
        &layer_layout.top_roots,
        CompositionTier::Top,
    );
    extend_layer_bucket(
        &mut overlay_entries,
        &ctx,
        &layer_layout,
        &layer_layout.overlay_roots,
        CompositionTier::Overlay,
    );

    for entry in &scene.entries {
        let source = CompositionSource::SceneEntry(entry);
        let belongs = scene_entry_belongs_to_output_with_policy(state, entry, output_id, policy);
        let renders = render_participates(&ctx, source);
        if !belongs && !renders {
            continue;
        }
        content_entries.push(ComposedEntry {
            scene_entry_id: entry.id,
            root_surface: entry.root_surface,
            tier: CompositionTier::Content,
            output_id,
            global_bounds: root_bounds_for_output_membership(state, entry.root_surface),
            participates_in_input: input_participates(&ctx, source),
            participates_in_protocol_visibility: protocol_visible(&ctx, source),
            participates_in_render: renders,
            allow_direct_scanout: belongs && composition_allows_direct_scanout(&ctx, source),
        });
    }

    let mut entries = Vec::new();
    entries.extend(background_entries);
    entries.extend(bottom_entries);
    entries.extend(content_entries);
    entries.extend(top_entries);
    entries.extend(overlay_entries);

    OutputCompositionView { output_id, usable_bounds, entries }
}

pub fn compose_global_root_order(
    state: &State,
    scene: &SceneModel,
    snapshot: Option<LayerLayoutObjectSnapshot<'_>>,
) -> Vec<Resolved<WlSurfaceId>> {
    let layout = scene_layer_layout(state, snapshot);
    let mut ordered = Vec::new();
    let mut seen = BTreeSet::new();

    for root_surface in layout.background_roots {
        if seen.insert(root_surface) {
            ordered.push(root_surface);
        }
    }
    for root_surface in layout.bottom_roots {
        if seen.insert(root_surface) {
            ordered.push(root_surface);
        }
    }
    for entry in &scene.entries {
        if !root_is_globally_visible(state, entry.root_surface) {
            continue;
        }
        if seen.insert(entry.root_surface) {
            ordered.push(entry.root_surface);
        }
    }
    for root_surface in layout.top_roots {
        if seen.insert(root_surface) {
            ordered.push(root_surface);
        }
    }
    for root_surface in layout.overlay_roots {
        if seen.insert(root_surface) {
            ordered.push(root_surface);
        }
    }

    ordered
}

pub fn composed_roots_front_to_back(view: &OutputCompositionView) -> &[ComposedEntry] {
    &view.entries
}

pub fn composed_roots_back_to_front(
    view: &OutputCompositionView,
) -> impl DoubleEndedIterator<Item = &ComposedEntry> {
    view.entries.iter().rev()
}

fn extend_layer_bucket(
    entries: &mut Vec<ComposedEntry>,
    ctx: &CompositionEvalContext<'_>,
    layout: &SceneLayerLayout,
    roots: &[Resolved<WlSurfaceId>],
    tier: CompositionTier,
) {
    for &root_surface in roots {
        let Some(placement) = layout.placements_by_root.get(&root_surface) else {
            continue;
        };
        if placement.output_id != ctx.output_id {
            continue;
        }
        let source = CompositionSource::LayerRoot { root_surface, placement };
        entries.push(ComposedEntry {
            scene_entry_id: layer_scene_entry_id(root_surface),
            root_surface,
            tier,
            output_id: ctx.output_id,
            global_bounds: Some(placement.rect),
            participates_in_input: input_participates(ctx, source),
            participates_in_protocol_visibility: protocol_visible(ctx, source),
            participates_in_render: render_participates(ctx, source),
            allow_direct_scanout: composition_allows_direct_scanout(ctx, source),
        });
    }
}

fn layer_scene_entry_id(root_surface: Resolved<WlSurfaceId>) -> SceneEntryId {
    LAYER_ENTRY_ID_BASE | root_surface.object_id().as_u64()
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

    use super::{compose_global_root_order, compose_output};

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
        crate::test_support::attach_test_xdg_toplevel(state, surface);
        surface
    }

    fn insert_unmanaged_root(
        state: &mut crate::state::State,
        raw: u32,
    ) -> crate::clients::Resolved<WlSurfaceId> {
        let oid =
            state.insert_object(WlSurface::new(WlSurfaceId::from(raw), ClientId::from_raw(1), 6));
        let surface =
            crate::clients::Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(raw), oid);
        state.register_root_surface(surface);
        crate::test_support::mark_test_xwayland_shown(state, surface);
        surface
    }

    #[test]
    fn compose_global_root_order_uses_scene_model_content_order() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let first = insert_root(&mut state, 41);
        let second = insert_root(&mut state, 42);
        let unmanaged = insert_unmanaged_root(&mut state, 43);
        let _ = state.assign_root_surface_to_workspace(first, workspace_id);
        let _ = state.assign_root_surface_to_workspace(second, workspace_id);
        let first_window = state.window_for_root(first).unwrap();
        let second_window = state.window_for_root(second).unwrap();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack = vec![first_window, second_window];

        let scene = crate::scene::build_scene_model(&state);
        let ordered = compose_global_root_order(&state, &scene, None);
        assert_eq!(ordered, vec![first, second, unmanaged]);
    }

    #[test]
    fn unmanaged_root_participates_on_each_intersecting_output() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let unmanaged = insert_unmanaged_root(&mut state, 51);
        state
            .objects
            .get_mut(unmanaged.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(crate::state::ObjectId::from(500usize), 50, 10, 100, 20);

        let scene = crate::scene::build_scene_model(&state);
        let left_view = compose_output(&state, &scene, left, None);
        let right_view = compose_output(&state, &scene, right, None);

        assert!(left_view
            .entries
            .iter()
            .any(|entry| entry.root_surface == unmanaged && entry.participates_in_render));
        assert!(right_view
            .entries
            .iter()
            .any(|entry| entry.root_surface == unmanaged && entry.participates_in_render));
    }

    #[test]
    fn geometryless_unmanaged_root_stays_in_output_views_with_no_global_bounds() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let unmanaged = insert_unmanaged_root(&mut state, 53);

        let scene = crate::scene::build_scene_model(&state);
        let left_view = compose_output(&state, &scene, left, None);
        let right_view = compose_output(&state, &scene, right, None);

        let left_entry = left_view
            .entries
            .iter()
            .find(|entry| entry.root_surface == unmanaged)
            .expect("left output should keep geometry-less unmanaged root");
        let right_entry = right_view
            .entries
            .iter()
            .find(|entry| entry.root_surface == unmanaged)
            .expect("right output should keep geometry-less unmanaged root");

        assert_eq!(left_entry.global_bounds, None);
        assert_eq!(right_entry.global_bounds, None);
        assert!(left_entry.participates_in_protocol_visibility);
        assert!(right_entry.participates_in_protocol_visibility);
    }

    #[test]
    fn fullscreen_suppresses_non_fullscreen_workspace_roots() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let fullscreen = insert_root(&mut state, 61);
        let other = insert_root(&mut state, 62);
        let _ = state.assign_root_surface_to_workspace(fullscreen, workspace_id);
        let _ = state.assign_root_surface_to_workspace(other, workspace_id);
        let fullscreen_window = state.window_for_root(fullscreen).unwrap();
        let other_window = state.window_for_root(other).unwrap();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack = vec![fullscreen_window, other_window];
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .fullscreen = Some(crate::tiling::FullscreenState { window: fullscreen_window });
        state.managed_window_mut(fullscreen).unwrap().mapped = true;
        state.managed_window_mut(other).unwrap().mapped = true;
        state
            .objects
            .get_mut(fullscreen.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(crate::state::ObjectId::from(601usize), 0, 0, 100, 100);
        state
            .objects
            .get_mut(other.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(crate::state::ObjectId::from(602usize), 0, 0, 100, 100);

        let scene = crate::scene::build_scene_model(&state);
        let view = compose_output(&state, &scene, output_id, None);

        assert!(view
            .entries
            .iter()
            .any(|entry| entry.root_surface == fullscreen && entry.participates_in_render));
        assert!(view
            .entries
            .iter()
            .any(|entry| entry.root_surface == other && !entry.participates_in_render));
    }

    #[test]
    fn transition_policy_keeps_outgoing_visible_and_incoming_in_front() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let other = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let incoming = state.active_workspace_for_output(output_id).unwrap();
        let outgoing = state.create_workspace(Some(group_id), Some("2".to_string()));
        let other_workspace = state.active_workspace_for_output(other).unwrap();
        let outgoing_root = insert_root(&mut state, 91);
        let incoming_root = insert_root(&mut state, 92);
        let other_root = insert_root(&mut state, 93);
        let _ = state.assign_root_surface_to_workspace(outgoing_root, outgoing);
        let _ = state.assign_root_surface_to_workspace(incoming_root, incoming);
        let _ = state.assign_root_surface_to_workspace(other_root, other_workspace);
        for root in [outgoing_root, incoming_root, other_root] {
            state.managed_window_mut(root).unwrap().mapped = true;
        }
        let outgoing_window = state.window_for_root(outgoing_root).unwrap();
        let incoming_window = state.window_for_root(incoming_root).unwrap();
        let other_window = state.window_for_root(other_root).unwrap();
        state
            .workspaces
            .try_get_mut(outgoing)
            .unwrap()
            .layout
            .floating
            .stack = vec![outgoing_window];
        state
            .workspaces
            .try_get_mut(incoming)
            .unwrap()
            .layout
            .floating
            .stack = vec![incoming_window];
        state
            .workspaces
            .try_get_mut(other_workspace)
            .unwrap()
            .layout
            .floating
            .stack = vec![other_window];
        let policy =
            crate::scene::WorkspaceParticipationPolicy::Transition { group_id, outgoing, incoming };

        let scene = crate::scene::build_scene_model_with_policy(&state, policy);
        let view = super::compose_output_with_policy(&state, &scene, output_id, None, policy);
        let content = view
            .entries
            .iter()
            .filter(|entry| {
                entry.root_surface == outgoing_root || entry.root_surface == incoming_root
            })
            .collect::<Vec<_>>();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0].root_surface, outgoing_root);
        assert!(!content[0].participates_in_input);
        assert!(content[0].participates_in_protocol_visibility);
        assert!(content[0].participates_in_render);
        assert_eq!(content[1].root_surface, incoming_root);
        assert!(content[1].participates_in_input);
        assert!(content[1].participates_in_protocol_visibility);
        assert!(content[1].participates_in_render);
        assert!(view
            .entries
            .iter()
            .all(|entry| entry.root_surface != other_root));

        let other_view = super::compose_output_with_policy(&state, &scene, other, None, policy);
        let other_entry = other_view
            .entries
            .iter()
            .find(|entry| entry.root_surface == other_root)
            .expect("unaffected workspace stays composed on its output");
        assert!(other_entry.participates_in_input);
        assert!(other_entry.participates_in_protocol_visibility);
        assert!(other_entry.participates_in_render);
        assert!(other_view.entries.iter().all(
            |entry| entry.root_surface != outgoing_root && entry.root_surface != incoming_root
        ));
    }

    #[test]
    fn layer_pointer_participation_ignores_keyboard_none() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let root_surface = insert_root(&mut state, 94);
        let layer = crate::wayland_objects::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1::new(
            crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(95u32),
            crate::clients::Resolved::new(
                ClientId::from_raw(1),
                crate::protocol_generated::ZwlrLayerShellV1Id::from(96u32),
                crate::state::ObjectId::from(96usize),
            ),
            4,
            root_surface,
            Some(output_id),
            crate::wayland_objects::zwlr_layer_surface_v1::LayerShellLayer::Top,
            "panel".to_string(),
        );
        let layer_oid = state.insert_object(layer);
        let layer_surface = crate::clients::Resolved::new(
            ClientId::from_raw(1),
            crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(95u32),
            layer_oid,
        );
        state
            .objects
            .get_mut(root_surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_layer_surface_impl(layer_surface);
        state.register_layer_surface_object(layer_surface);
        state
            .objects
            .get_mut(layer_surface.object_id())
            .downcast_mut::<crate::wayland_objects::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>()
            .unwrap()
            .test_set_mapped(true);

        let scene = crate::scene::build_scene_model(&state);
        let view = compose_output(&state, &scene, output_id, None);
        let entry = view
            .entries
            .iter()
            .find(|entry| entry.root_surface == root_surface)
            .expect("layer root is composed on its output");
        assert!(entry.participates_in_input);
        assert!(entry.participates_in_protocol_visibility);
        assert!(entry.participates_in_render);
        assert_eq!(
            crate::wayland_objects::zwlr_layer_surface_v1::layer_surface_keyboard_focus(
                &state,
                root_surface,
            ),
            Some(crate::wayland_objects::zwlr_layer_surface_v1::LayerKeyboardFocus::None)
        );
    }

    #[test]
    fn compose_output_missing_output_returns_empty_without_panicking() {
        let mut state = state_for_tests();
        let root_surface = insert_root(&mut state, 97);
        state
            .objects
            .get_mut(root_surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(crate::state::ObjectId::from(501usize), 0, 0, 100, 100);
        let scene = crate::scene::build_scene_model(&state);
        let missing_output = crate::state::OutputId::from_parts(999, 0);

        let view = compose_output(&state, &scene, missing_output, None);
        assert_eq!(view.output_id, missing_output);
        assert_eq!(view.usable_bounds, crate::region::RectI { x: 0, y: 0, width: 0, height: 0 });
        assert!(view.entries.is_empty());
    }
}
