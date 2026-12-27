use std::collections::BTreeSet;

use crate::{
    clients::Resolved,
    protocol_generated::WlSurfaceId,
    state::{State, WorkspaceId},
};

use super::visibility::{output_workspace_ids, WorkspaceParticipationPolicy};

pub type SceneEntryId = u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum SceneRole {
    WorkspaceRoot,
    UnmanagedRoot,
}

#[derive(Clone, Debug)]
pub struct SceneEntry {
    pub id: SceneEntryId,
    pub root_surface: Resolved<WlSurfaceId>,
    pub role: SceneRole,
    pub workspace_id: Option<WorkspaceId>,
}

#[derive(Clone, Debug, Default)]
pub struct SceneModel {
    pub entries: Vec<SceneEntry>,
}

pub fn build_scene_model(state: &State) -> SceneModel {
    build_scene_model_with_policy(state, WorkspaceParticipationPolicy::Steady)
}

pub fn build_scene_model_with_policy(
    state: &State,
    policy: WorkspaceParticipationPolicy,
) -> SceneModel {
    let mut entries = Vec::new();
    let mut next_id = 1;
    collect_workspace_scene_entries(state, policy, &mut entries, &mut next_id);
    let managed_roots = entries
        .iter()
        .filter(|entry| entry.role == SceneRole::WorkspaceRoot)
        .map(|entry| entry.root_surface)
        .collect::<BTreeSet<_>>();
    collect_unmanaged_scene_entries(state, &managed_roots, &mut entries, &mut next_id);
    SceneModel { entries }
}

fn collect_workspace_scene_entries(
    state: &State,
    policy: WorkspaceParticipationPolicy,
    entries: &mut Vec<SceneEntry>,
    next_id: &mut SceneEntryId,
) {
    let mut seen = BTreeSet::new();
    for output_id in state.outputs.iter().map(|(output_id, _)| output_id) {
        for workspace_id in output_workspace_ids(state, output_id, policy) {
            append_workspace_scene_entries(state, workspace_id, entries, next_id, &mut seen);
        }
    }
}

fn append_workspace_scene_entries(
    state: &State,
    workspace_id: WorkspaceId,
    entries: &mut Vec<SceneEntry>,
    next_id: &mut SceneEntryId,
    seen: &mut BTreeSet<Resolved<WlSurfaceId>>,
) {
    let Some(workspace) = state.workspaces.try_get(workspace_id) else {
        return;
    };
    if let Some(fullscreen) = workspace.layout.fullscreen.as_ref() {
        if let Some(root_surface) = state.window_root_surface(fullscreen.window) {
            if state.root_surface_is_mapped(root_surface) {
                push_workspace_root(entries, next_id, seen, root_surface, workspace_id);
                return;
            }
        }
    }
    if let Some(maximized) = workspace.layout.maximized.as_ref() {
        if let Some(root_surface) = state.window_root_surface(maximized.window) {
            if state.root_surface_is_mapped(root_surface) {
                push_workspace_root(entries, next_id, seen, root_surface, workspace_id);
                for floating_root in crate::tiling::floating_scene_order(state, &workspace.layout) {
                    push_workspace_root(entries, next_id, seen, floating_root, workspace_id);
                }
                return;
            }
        }
    }
    let allows_monocle_root = |root_surface: Resolved<WlSurfaceId>| -> bool {
        !workspace.layout.monocle
            || state
                .window_for_root(root_surface)
                .is_some_and(|w| state.workspace_monocle_allows_window(workspace_id, w))
    };
    for root_surface in crate::tiling::tiled_scene_order(state, &workspace.layout)
        .into_iter()
        .chain(crate::tiling::floating_scene_order(state, &workspace.layout))
    {
        if allows_monocle_root(root_surface) {
            push_workspace_root(entries, next_id, seen, root_surface, workspace_id);
        }
    }
}

fn push_workspace_root(
    entries: &mut Vec<SceneEntry>,
    next_id: &mut SceneEntryId,
    seen: &mut BTreeSet<Resolved<WlSurfaceId>>,
    root_surface: Resolved<WlSurfaceId>,
    workspace_id: WorkspaceId,
) {
    if !seen.insert(root_surface) {
        return;
    }
    entries.push(SceneEntry {
        id: *next_id,
        root_surface,
        role: SceneRole::WorkspaceRoot,
        workspace_id: Some(workspace_id),
    });
    *next_id += 1;
}

fn collect_unmanaged_scene_entries(
    state: &State,
    managed_roots: &BTreeSet<Resolved<WlSurfaceId>>,
    entries: &mut Vec<SceneEntry>,
    next_id: &mut SceneEntryId,
) {
    let mut x_roots = Vec::new();
    for root_surface in state.root_surfaces() {
        if managed_roots.contains(&root_surface) || state.is_popup_root_surface(root_surface) {
            continue;
        }
        let Some(surface) = root_surface.try_ref(state) else {
            continue;
        };
        if matches!(
            surface.role(),
            crate::wayland_objects::wl_surface::Role::None
                | crate::wayland_objects::wl_surface::Role::Subsurface
                | crate::wayland_objects::wl_surface::Role::Cursor
                | crate::wayland_objects::wl_surface::Role::DndIcon
                | crate::wayland_objects::wl_surface::Role::LockSurface
                | crate::wayland_objects::wl_surface::Role::LayerSurface
                | crate::wayland_objects::wl_surface::Role::InputPopup
        ) || surface.is_hidden_xwayland_surface()
            || surface.layer_surface().is_some()
        {
            continue;
        }
        if surface.role() == crate::wayland_objects::wl_surface::Role::XdgSurface
            && !surface
                .xdg_surface()
                .and_then(|xdg| xdg.try_ref(state))
                .is_some_and(crate::wayland_objects::xdg_surface::XdgSurface::is_toplevel_parent)
        {
            continue;
        }
        if surface.has_xwayland_role() {
            x_roots.push((surface.xwayland_shown_order(), root_surface));
            continue;
        }
        push_unmanaged_entry(state, entries, next_id, root_surface);
    }
    x_roots.sort_by_key(|(order, _)| *order);
    for (_, root_surface) in x_roots {
        push_unmanaged_entry(state, entries, next_id, root_surface);
    }
}

fn push_unmanaged_entry(
    state: &State,
    entries: &mut Vec<SceneEntry>,
    next_id: &mut SceneEntryId,
    root_surface: Resolved<WlSurfaceId>,
) {
    entries.push(SceneEntry {
        id: *next_id,
        root_surface,
        role: SceneRole::UnmanagedRoot,
        workspace_id: state.root_surface_workspace(root_surface),
    });
    *next_id += 1;
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::ClientId,
        protocol_generated::{WlSurfaceId, XdgPopupId, XdgSurfaceId, XdgWmBaseId},
        state::{BackendOutputRef, DrmId},
        test_support::{state_for_tests, test_output_with_crtc_name},
        wayland_objects::{
            wl_surface::WlSurface,
            xdg_popup::XdgPopup,
            xdg_positioner::PositionerState,
            xdg_surface::XdgSurface,
            zwlr_layer_surface_v1::{LayerShellLayer, ZwlrLayerSurfaceV1},
        },
    };

    use super::{build_scene_model, SceneRole};

    fn insert_root(
        state: &mut crate::state::State,
        raw: u32,
    ) -> crate::clients::Resolved<WlSurfaceId> {
        let oid =
            state.insert_object(WlSurface::new(WlSurfaceId::from(raw), ClientId::from_raw(1), 6));
        let surface =
            crate::clients::Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(raw), oid);
        state.register_root_surface(surface);
        surface
    }

    fn insert_test_xdg_surface(
        state: &mut crate::state::State,
        raw_surface: u32,
        raw_xdg: u32,
    ) -> (crate::clients::Resolved<WlSurfaceId>, crate::clients::Resolved<XdgSurfaceId>) {
        let wl_surface = insert_root(state, raw_surface);
        let xdg_oid = state.insert_object(XdgSurface::new(
            XdgSurfaceId::from(raw_xdg),
            crate::clients::Resolved::new(
                ClientId::from_raw(1),
                XdgWmBaseId::from(1u32),
                crate::state::ObjectId::from(1usize),
            ),
            wl_surface,
            7,
        ));
        let xdg_surface = crate::clients::Resolved::new(
            ClientId::from_raw(1),
            XdgSurfaceId::from(raw_xdg),
            xdg_oid,
        );
        state
            .objects
            .get_mut(wl_surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(xdg_surface);
        (wl_surface, xdg_surface)
    }

    #[test]
    fn excludes_dnd_roots_from_scene_model() {
        let mut state = state_for_tests();
        let dnd_oid =
            state.insert_object(WlSurface::new(WlSurfaceId::from(2), ClientId::from_raw(1), 6));
        let dnd =
            crate::clients::Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(2), dnd_oid);
        state.register_root_surface(dnd);
        state
            .objects
            .get_mut(dnd_oid)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_dnd_icon_role()
            .unwrap();

        let scene = build_scene_model(&state);
        assert!(scene.entries.is_empty());
        assert!(!scene
            .entries
            .iter()
            .any(|entry| entry.role == SceneRole::UnmanagedRoot));
    }

    #[test]
    fn excludes_roleless_roots_from_scene_model() {
        let mut state = state_for_tests();
        let _surface = insert_root(&mut state, 1);

        let scene = build_scene_model(&state);
        assert!(scene.entries.is_empty());
    }

    #[test]
    fn excludes_bare_xdg_surface_without_toplevel_from_scene_model() {
        let mut state = state_for_tests();
        let (wl_surface, _xdg_surface) = insert_test_xdg_surface(&mut state, 3, 4);
        let client = crate::clients::Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = crate::runner::Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        wl_surface
            .ref_mut(&mut state)
            .set_role(crate::wayland_objects::wl_surface::Role::XdgSurface, &mut client_dispatcher)
            .unwrap();

        let scene = build_scene_model(&state);
        assert!(scene.entries.is_empty());
    }

    #[test]
    fn scene_includes_an_x_root_only_while_it_is_shown() {
        let mut state = state_for_tests();
        let surface = insert_root(&mut state, 30);
        assert!(state
            .objects
            .get_mut(surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .assign_xwayland_role());

        let hidden = build_scene_model(&state);
        assert!(hidden.entries.is_empty());

        state
            .objects
            .get_mut(surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xwayland_shown(true);
        let shown = build_scene_model(&state);
        assert!(shown.entries.iter().any(|entry| {
            entry.root_surface == surface && entry.role == SceneRole::UnmanagedRoot
        }));

        state
            .objects
            .get_mut(surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xwayland_shown(false);
        assert!(build_scene_model(&state).entries.is_empty());
    }

    #[test]
    fn managed_roots_are_deduplicated_when_one_workspace_group_spans_outputs() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let left_group = state.workspace_group_for_output(left).unwrap();
        let right_group = state.workspace_group_for_output(right).unwrap();
        let workspace_id = state.active_workspace_for_output(left).unwrap();

        state.output_workspace_groups.insert(right, left_group);
        state
            .workspace_groups
            .try_get_mut(left_group)
            .unwrap()
            .outputs
            .insert(right);
        state
            .workspace_groups
            .try_get_mut(right_group)
            .unwrap()
            .outputs
            .remove(&right);

        let root_surface = insert_root(&mut state, 10);
        crate::test_support::insert_window(&mut state, root_surface);
        let _ = state.assign_root_surface_to_workspace(root_surface, workspace_id);
        let window = state.window_for_root(root_surface).unwrap();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack
            .push(window);

        let scene = build_scene_model(&state);
        let managed = scene
            .entries
            .iter()
            .filter(|entry| entry.role == SceneRole::WorkspaceRoot)
            .map(|entry| entry.root_surface)
            .collect::<Vec<_>>();
        assert_eq!(managed, vec![root_surface]);
    }

    #[test]
    fn unmanaged_non_layer_roots_follow_managed_prefix() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let managed = insert_root(&mut state, 11);
        let unmanaged = insert_root(&mut state, 12);
        crate::test_support::mark_test_xwayland_shown(&mut state, unmanaged);
        crate::test_support::insert_window(&mut state, managed);
        let _ = state.assign_root_surface_to_workspace(managed, workspace_id);
        let window = state.window_for_root(managed).unwrap();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack
            .push(window);

        let scene = build_scene_model(&state);
        assert_eq!(
            scene
                .entries
                .iter()
                .map(|entry| entry.role)
                .collect::<Vec<_>>(),
            vec![SceneRole::WorkspaceRoot, SceneRole::UnmanagedRoot]
        );
        assert_eq!(scene.entries[0].root_surface, managed);
        assert_eq!(scene.entries[1].root_surface, unmanaged);
    }

    #[test]
    fn layer_roots_do_not_appear_in_scene_model() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let root_surface = insert_root(&mut state, 20);
        let layer = ZwlrLayerSurfaceV1::new(
            crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(21u32),
            crate::clients::Resolved::new(
                ClientId::from_raw(1),
                crate::protocol_generated::ZwlrLayerShellV1Id::from(22u32),
                crate::state::ObjectId::from(22usize),
            ),
            5,
            root_surface,
            Some(output_id),
            LayerShellLayer::Top,
            "test-layer".to_string(),
        );
        let layer_oid = state.insert_object(layer);
        let layer_surface = crate::clients::Resolved::new(
            ClientId::from_raw(1),
            crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(21u32),
            layer_oid,
        );
        state
            .objects
            .get_mut(root_surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_layer_surface_impl(layer_surface);
        state.register_layer_surface_object(layer_surface);

        let scene = build_scene_model(&state);
        assert!(scene.entries.is_empty());
    }

    #[test]
    fn popup_roots_are_excluded_as_top_level_scene_entries() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let (parent_wl, parent_xdg) = insert_test_xdg_surface(&mut state, 30, 31);
        let (popup_wl, popup_xdg) = insert_test_xdg_surface(&mut state, 32, 33);
        let _ = state.assign_root_surface_to_workspace(parent_wl, workspace_id);
        let popup_oid = state.insert_object(XdgPopup::new(
            XdgPopupId::from(34u32),
            popup_xdg,
            Some(parent_xdg),
            PositionerState::default(),
            7,
        ));
        let popup = crate::clients::Resolved::new(
            ClientId::from_raw(1),
            XdgPopupId::from(34u32),
            popup_oid,
        );
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_popup_role(popup);

        let scene = build_scene_model(&state);
        assert!(!scene
            .entries
            .iter()
            .any(|entry| entry.root_surface == popup_wl));
        assert_eq!(state.root_surface_workspace(popup_wl), Some(workspace_id));
    }

    #[test]
    fn transition_policy_collects_outgoing_then_incoming_workspace_roots() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let other = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let incoming = state.active_workspace_for_output(output_id).unwrap();
        let outgoing = state.create_workspace(Some(group_id), Some("2".to_string()));
        let other_workspace = state.active_workspace_for_output(other).unwrap();
        let outgoing_root = insert_root(&mut state, 90);
        let incoming_root = insert_root(&mut state, 91);
        let other_root = insert_root(&mut state, 92);
        crate::test_support::insert_window(&mut state, outgoing_root);
        crate::test_support::insert_window(&mut state, incoming_root);
        crate::test_support::insert_window(&mut state, other_root);
        let _ = state.assign_root_surface_to_workspace(outgoing_root, outgoing);
        let _ = state.assign_root_surface_to_workspace(incoming_root, incoming);
        let _ = state.assign_root_surface_to_workspace(other_root, other_workspace);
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

        let policy = crate::scene::visibility::WorkspaceParticipationPolicy::Transition {
            group_id,
            outgoing,
            incoming,
        };
        let scene = super::build_scene_model_with_policy(&state, policy);
        let managed = scene
            .entries
            .iter()
            .filter(|entry| entry.role == SceneRole::WorkspaceRoot)
            .map(|entry| entry.root_surface)
            .collect::<Vec<_>>();
        assert_eq!(managed, vec![outgoing_root, incoming_root, other_root]);
    }
}
