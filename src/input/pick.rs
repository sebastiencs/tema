use crate::{
    clients::Resolved,
    protocol_generated::{xdg_toplevel::ResizeEdge, WlSurfaceId, XdgSurfaceId},
    region::RectI,
    scene::{compose_global_root_order, compose_output, CompositionTier},
    state::State,
    wayland_objects::{
        wl_surface::{Role, StackEntry, WlSurface},
        xdg_surface::xdg_toplevel::ToplevelDecorationMode,
    },
};

use super::{
    interaction::window_allows_compositor_interaction,
    resize_zone::{corner_len, floating_resize_edges, FrameZoneParams},
    CompositorZone, ScenePick, SurfaceFocus, SurfaceFocusPick, SurfaceRect, WindowRoleSnapshot,
    WindowSnapshot, WindowTarget,
};

pub(crate) fn scene_pick_at(state: &State, pointer_pos: (f64, f64)) -> ScenePick {
    scene_pick_at_excluding(state, pointer_pos, None)
}

pub(crate) fn scene_pick_at_excluding(
    state: &State,
    pointer_pos: (f64, f64),
    excluded: Option<Resolved<WlSurfaceId>>,
) -> ScenePick {
    if state.session_lock.input_gated() {
        return pick_mapped_lock_surface(state, pointer_pos);
    }
    let scene = state.build_scene_model();
    // Output-less state has no composition view. Keep the global root walk so geometry tests and
    // startup before the first output still resolve hits. Once an output exists, pointer picks
    // come only from that output's interactive participants.
    if state.outputs.iter().next().is_none() {
        let ordered_roots = compose_global_root_order(state, &scene, None);
        let roots = ordered_roots
            .into_iter()
            .rev()
            .filter(move |root| Some(*root) != excluded)
            .map(|root| PickRoot { root, tier: None })
            .collect::<Vec<_>>();
        return pick_roots(state, pointer_pos, &roots, None);
    }
    let Some(output_id) = pointer_output(state, pointer_pos) else {
        return ScenePick { surface_focus: None, window_target: None, zone: None };
    };
    let view = compose_output(state, &scene, output_id, None);
    let roots = view
        .entries
        .iter()
        .rev()
        .filter(|entry| {
            entry.participates_in_input
                || (entry.participates_in_render
                    && state.root_surface_is_mapped(entry.root_surface)
                    && state
                        .root_surface_workspace(entry.root_surface)
                        .is_none_or(|ws| state.workspace_is_active(ws)))
        })
        .filter(|entry| Some(entry.root_surface) != excluded)
        .map(|entry| PickRoot { root: entry.root_surface, tier: Some(entry.tier) })
        .collect::<Vec<_>>();
    let handle_hit = active_split_handle_zone(state, output_id, pointer_pos);
    pick_roots(state, pointer_pos, &roots, handle_hit)
}

struct PickRoot {
    root: Resolved<WlSurfaceId>,
    tier: Option<CompositionTier>,
}

/// Global top-left of `surface`.
///
/// A subsurface adds its current offset to its parent. An xdg popup uses the
/// same origin as scene rendering (`surface_scene_origin`). Anything else uses
/// the surface's layout position.
pub(crate) fn surface_global_origin(
    state: &State,
    surface: Resolved<WlSurfaceId>,
) -> Option<(i32, i32)> {
    surface_global_origin_depth(state, surface, 0)
}

fn surface_global_origin_depth(
    state: &State,
    surface: Resolved<WlSurfaceId>,
    depth: u32,
) -> Option<(i32, i32)> {
    if depth > 32 {
        return None;
    }
    let (parent, dx, dy) = {
        let wl_surface = surface.try_ref(state)?;
        match wl_surface.parent_surface().copied() {
            Some(parent) => {
                let (dx, dy) = wl_surface.current_subsurface_position();
                (Some(parent), dx, dy)
            }
            None => (None, 0, 0),
        }
    };
    if let Some(parent) = parent {
        let (parent_x, parent_y) = surface_global_origin_depth(state, parent, depth + 1)?;
        return Some((parent_x.saturating_add(dx), parent_y.saturating_add(dy)));
    }
    state.surface_scene_origin(surface)
}

fn pick_roots(
    state: &State,
    pointer_pos: (f64, f64),
    roots: &[PickRoot],
    handle_hit: Option<CompositorZone>,
) -> ScenePick {
    let mut passed_handle_layer = false;
    for (index, candidate) in roots.iter().enumerate() {
        // Handles sit under floating windows and Top/Overlay layers, and over tiled windows.
        if !passed_handle_layer && split_handle_layer_starts(state, candidate) {
            passed_handle_layer = true;
            if let Some(zone) = handle_hit {
                return split_resize_pick(state, pointer_pos, &roots[index..], zone);
            }
        }
        if let Some(pick) = try_pick_root(state, pointer_pos, candidate.root) {
            return pick;
        }
    }
    if !passed_handle_layer {
        if let Some(zone) = handle_hit {
            return split_resize_pick(state, pointer_pos, &[], zone);
        }
    }
    ScenePick { surface_focus: None, window_target: None, zone: None }
}

fn split_handle_layer_starts(state: &State, candidate: &PickRoot) -> bool {
    match candidate.tier {
        Some(CompositionTier::Background | CompositionTier::Bottom) => true,
        _ => state
            .window_for_root(candidate.root)
            .is_some_and(|window| state.window_is_tiled(window)),
    }
}

fn active_split_handle_zone(
    state: &State,
    output_id: crate::state::OutputId,
    pointer_pos: (f64, f64),
) -> Option<CompositorZone> {
    let workspace = state.active_workspace_for_output(output_id)?;
    let handles = &state.workspaces.try_get(workspace)?.layout.split_handles;
    let tx = state
        .workspace_motion_for_output(output_id, Some(workspace))
        .translation_x;
    let (splits, cursor_edges) = crate::tiling::split_handles_at(
        handles,
        (pointer_pos.0 - f64::from(tx), pointer_pos.1),
        f64::from(corner_len(
            state.config.decorations.rounding,
            state.config.decorations.border.size,
        )),
    )?;
    Some(CompositorZone::SplitResize { workspace, splits, cursor_edges })
}

fn split_resize_pick(
    state: &State,
    pointer_pos: (f64, f64),
    roots_from_here: &[PickRoot],
    zone: CompositorZone,
) -> ScenePick {
    let window_target = roots_from_here.iter().find_map(|candidate| {
        let target = build_window_target(state, candidate.root)?;
        let WindowRoleSnapshot::Toplevel { window, .. } = target.role else {
            return None;
        };
        if !state.window_is_tiled(window) {
            return None;
        }
        let hit_pos = state.logical_pointer_for_surface(candidate.root, pointer_pos);
        let frame = state
            .committed_root_geometry(candidate.root)?
            .frame_rect_global();
        rect_contains_point(frame, hit_pos).then_some(target)
    });
    ScenePick { surface_focus: None, window_target, zone: Some(zone) }
}

fn try_pick_root(
    state: &State,
    pointer_pos: (f64, f64),
    root_surface: Resolved<WlSurfaceId>,
) -> Option<ScenePick> {
    let surface = root_surface.try_ref(state)?;
    if !surface.is_root()
        || surface.has_cursor_role()
        || surface.has_dnd_icon_role()
        || surface.has_lock_surface_role()
        || surface.is_hidden_xwayland_surface()
        || surface.has_input_popup_role()
    {
        return None;
    }
    let hit_pos = state.logical_pointer_for_surface(root_surface, pointer_pos);
    if let Some(pick) = floating_extent_scene_pick(state, root_surface, hit_pos) {
        return Some(pick);
    }
    let root_hit = hit_test_subtree(state, root_surface, 0, 0, hit_pos.0, hit_pos.1);
    let has_mapped_bounds =
        WlSurface::local_surface_tree_bounds_from_ref(state, &surface).is_some();
    let window_target_for_root = has_mapped_bounds
        .then(|| state.committed_root_geometry(root_surface))
        .flatten()
        .filter(|geometry| rect_contains_point(geometry.window_target_rect(), hit_pos))
        .and_then(|_| build_window_target(state, root_surface))
        .filter(|target| {
            root_hit.is_some() || matches!(target.role, WindowRoleSnapshot::Toplevel { .. })
        });
    if root_hit.is_none() && window_target_for_root.is_none() {
        return None;
    }
    let mut zone = window_target_for_root
        .as_ref()
        .and_then(|target| compositor_zone_for_target(state, target, hit_pos));
    let surface_focus = match (&zone, &root_hit) {
        (Some(_), Some(hit)) if hit_is_popup_of_root(state, hit.target.surface, root_surface) => {
            zone = None;
            root_hit
        }
        (Some(_), _) => None,
        (None, _) => root_hit,
    };
    Some(ScenePick { surface_focus, window_target: window_target_for_root, zone })
}

/// Eligible floating window: the ring outside the frame, the border, or a curved corner.
///
/// A popup of this root keeps pointer focus and suppresses the zone. The extent never
/// becomes a focus target, and `window_target_rect` stays the frame.
fn floating_extent_scene_pick(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
    hit_pos: (f64, f64),
) -> Option<ScenePick> {
    let target = build_window_target(state, root_surface)?;
    let edges = floating_resize_edges_for_target(state, &target, hit_pos)?;
    let popup_hit = hit_test_subtree(state, root_surface, 0, 0, hit_pos.0, hit_pos.1)
        .filter(|hit| hit_is_popup_of_root(state, hit.target.surface, root_surface));
    if popup_hit.is_some() {
        return Some(ScenePick {
            surface_focus: popup_hit,
            window_target: Some(target),
            zone: None,
        });
    }
    Some(ScenePick {
        surface_focus: None,
        window_target: Some(target),
        zone: Some(CompositorZone::WindowResize { target, edges }),
    })
}

/// `Role` has no popup variant. Climb subsurface parents, then `popup_parent_surface`.
fn hit_is_popup_of_root(
    state: &State,
    mut surface: Resolved<WlSurfaceId>,
    root: Resolved<WlSurfaceId>,
) -> bool {
    for _ in 0..32 {
        while let Some(parent) = surface
            .try_ref(state)
            .and_then(|wl_surface| wl_surface.parent_surface().copied())
        {
            surface = parent;
        }
        if surface == root {
            return false;
        }
        let Some(popup_parent) = state.popup_parent_surface(surface) else {
            return false;
        };
        if popup_parent == root {
            return true;
        }
        surface = popup_parent;
    }
    false
}

fn floating_resize_edges_for_target(
    state: &State,
    target: &WindowSnapshot,
    pointer: (f64, f64),
) -> Option<u32> {
    if !window_allows_compositor_interaction(target) {
        return None;
    }
    let WindowRoleSnapshot::Toplevel { window, is_maximized, .. } = target.role else {
        return None;
    };
    if state.window_is_tiled(window) || is_maximized {
        return None;
    }
    let geometry = state.committed_root_geometry(target.root_surface)?;
    floating_resize_edges(
        &FrameZoneParams {
            frame: geometry.frame_rect_global(),
            content: geometry.content_rect_global(),
            extent: state.config.decorations.resize_grab_extent,
            corner_len: corner_len(
                state.config.decorations.rounding,
                state.config.decorations.border.size,
            ),
            content_clip: state
                .root_surface_window_clip(target.root_surface)
                .map(|clip| clip.clip()),
        },
        pointer,
    )
}

/// Floating edges, or the split handles under a tiled window.
///
/// The point is already inside this root's frame. The outward floating ring is handled
/// before the surface test. Output-less picks still resolve a handle that lies on a tile.
fn compositor_zone_for_target(
    state: &State,
    target: &WindowSnapshot,
    pointer: (f64, f64),
) -> Option<CompositorZone> {
    if !window_allows_compositor_interaction(target) {
        return None;
    }
    let WindowRoleSnapshot::Toplevel { window, .. } = target.role else {
        return None;
    };
    if state.window_is_tiled(window) {
        let workspace = state.root_surface_workspace(target.root_surface)?;
        let handles = &state.workspaces.try_get(workspace)?.layout.split_handles;
        let (splits, cursor_edges) = crate::tiling::split_handles_at(
            handles,
            pointer,
            f64::from(corner_len(
                state.config.decorations.rounding,
                state.config.decorations.border.size,
            )),
        )?;
        return Some(CompositorZone::SplitResize { workspace, splits, cursor_edges });
    }
    let edges = floating_resize_edges_for_target(state, target, pointer)?;
    Some(CompositorZone::WindowResize { target: *target, edges })
}

fn pointer_output(state: &State, pointer_pos: (f64, f64)) -> Option<crate::state::OutputId> {
    let x = pointer_pos.0.round() as i32;
    let y = pointer_pos.1.round() as i32;
    state
        .output_at_point(x, y)
        .filter(|output_id| state.output_bounds(*output_id).is_some())
}

pub(crate) fn scene_pick_for_pointer(state: &State, seat: crate::seats::SeatId) -> ScenePick {
    scene_pick_at(state, state.seats[seat].pointer_position())
}

pub(crate) fn surface_focus_pick_at(
    state: &State,
    seat: crate::seats::SeatId,
    pointer_pos: (f64, f64),
) -> Option<SurfaceFocusPick> {
    surface_focus_pick_at_excluding(state, seat, pointer_pos, None)
}

pub(crate) fn surface_focus_pick_at_excluding(
    state: &State,
    seat: crate::seats::SeatId,
    pointer_pos: (f64, f64),
    excluded: Option<Resolved<WlSurfaceId>>,
) -> Option<SurfaceFocusPick> {
    let mut focus = scene_pick_at_excluding(state, pointer_pos, excluded).surface_focus;
    if let Some(grab_client_id) = state.seats[seat].popup_grab_client() {
        if focus.is_some_and(|pick| pick.target.client_id() != grab_client_id) {
            focus = None;
        }
    }
    focus
}

pub(crate) fn resolve_window_target(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
) -> Option<WindowTarget> {
    build_window_target(state, root_surface)
}

pub(crate) fn build_protocol_move_target(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
    role: WindowRoleSnapshot,
) -> Option<WindowTarget> {
    let surface = root_surface.try_ref(state)?;
    let decoration_mode = protocol_decoration_mode(role)?;
    let geometry = crate::root_geometry::resolve_protocol_move_target_geometry(
        state,
        root_surface,
        &surface,
        decoration_mode,
    )?;
    Some(WindowSnapshot { root_surface, role, geometry })
}

pub(crate) fn build_protocol_resize_target(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
    role: WindowRoleSnapshot,
) -> Option<WindowTarget> {
    let surface = root_surface.try_ref(state)?;
    let geometry = crate::root_geometry::resolve_protocol_resize_target_geometry(
        state,
        root_surface,
        &surface,
        protocol_decoration_mode(role)?,
    )?;
    Some(WindowSnapshot { root_surface, role, geometry })
}

pub(crate) fn build_window_target(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
) -> Option<WindowTarget> {
    let surface = root_surface.try_ref(state)?;
    let geometry = state.committed_root_geometry(root_surface)?;
    let role = match surface.role() {
        Role::XdgSurface => surface
            .xdg_surface()
            .map(|xdg_surface_id| {
                resolve_xdg_window_role_snapshot(state, root_surface, xdg_surface_id.wayland_id())
            })
            .unwrap_or(WindowRoleSnapshot::Unsupported),
        Role::XwaylandSurface => resolve_toplevel_snapshot(state, root_surface),
        _ => WindowRoleSnapshot::Unsupported,
    };

    Some(WindowSnapshot {
        root_surface,
        role,
        geometry: crate::root_geometry::project_window_target_geometry(
            geometry,
            surface.logical_size(),
        ),
    })
}

fn protocol_decoration_mode(role: WindowRoleSnapshot) -> Option<ToplevelDecorationMode> {
    match role {
        WindowRoleSnapshot::Toplevel { decoration_mode, .. } => Some(decoration_mode),
        WindowRoleSnapshot::Unsupported => None,
    }
}

pub(crate) fn resolve_xdg_window_role_snapshot(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
    xdg_surface_id: XdgSurfaceId,
) -> WindowRoleSnapshot {
    let Some(_xdg_surface) = root_surface
        .try_ref(state)
        .and_then(|s| s.xdg_surface())
        .filter(|xs| xs.wayland_id() == xdg_surface_id)
    else {
        return WindowRoleSnapshot::Unsupported;
    };
    resolve_toplevel_snapshot(state, root_surface)
}

fn resolve_toplevel_snapshot(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
) -> WindowRoleSnapshot {
    let Some(window) = state.window_for_root(root_surface) else {
        return WindowRoleSnapshot::Unsupported;
    };
    let Some(toplevel) = state.toplevel(window) else {
        return WindowRoleSnapshot::Unsupported;
    };
    WindowRoleSnapshot::Toplevel {
        window,
        size_constraints: toplevel.size_constraints(),
        is_maximized: state.window_is_maximized(window) || toplevel.is_maximized(),
        is_fullscreen: state.window_is_fullscreen(window),
        decoration_mode: toplevel.decoration_mode(),
    }
}

pub(crate) fn rect_contains_point(bounds: RectI, pointer_pos: (f64, f64)) -> bool {
    pointer_pos.0 >= bounds.x as f64
        && pointer_pos.0 < (bounds.x + bounds.width) as f64
        && pointer_pos.1 >= bounds.y as f64
        && pointer_pos.1 < (bounds.y + bounds.height) as f64
}

pub(crate) fn resize_edges_for_pointer(bounds: RectI, pointer_pos: (f64, f64)) -> u32 {
    let left_boundary = bounds.x as f64 + (bounds.width as f64 / 3.0);
    let right_boundary = bounds.x as f64 + ((bounds.width as f64 * 2.0) / 3.0);
    let top_boundary = bounds.y as f64 + (bounds.height as f64 / 3.0);
    let bottom_boundary = bounds.y as f64 + ((bounds.height as f64 * 2.0) / 3.0);

    let horizontal = if pointer_pos.0 < left_boundary {
        Some(ResizeEdge::Left as u32)
    } else if pointer_pos.0 >= right_boundary {
        Some(ResizeEdge::Right as u32)
    } else {
        None
    };
    let vertical = if pointer_pos.1 < top_boundary {
        Some(ResizeEdge::Top as u32)
    } else if pointer_pos.1 >= bottom_boundary {
        Some(ResizeEdge::Bottom as u32)
    } else {
        None
    };

    match (vertical, horizontal) {
        (Some(vertical), Some(horizontal)) => vertical | horizontal,
        (Some(vertical), None) => vertical,
        (None, Some(horizontal)) => horizontal,
        (None, None) => {
            let left_distance = pointer_pos.0 - bounds.x as f64;
            let right_distance = (bounds.x + bounds.width) as f64 - pointer_pos.0;
            let top_distance = pointer_pos.1 - bounds.y as f64;
            let bottom_distance = (bounds.y + bounds.height) as f64 - pointer_pos.1;

            let mut best_edge = ResizeEdge::Left as u32;
            let mut best_distance = left_distance;
            for (distance, edge) in [
                (right_distance, ResizeEdge::Right as u32),
                (top_distance, ResizeEdge::Top as u32),
                (bottom_distance, ResizeEdge::Bottom as u32),
            ] {
                if distance < best_distance {
                    best_distance = distance;
                    best_edge = edge;
                }
            }
            best_edge
        }
    }
}

fn hit_test_subtree(
    state: &State,
    surface_id: Resolved<WlSurfaceId>,
    base_x: i32,
    base_y: i32,
    x: f64,
    y: f64,
) -> Option<SurfaceFocusPick> {
    let surface = surface_id.try_ref(state)?;
    let surface_state = surface.render_state_at(base_x, base_y)?;
    let stack = surface.current_stack().to_vec();
    let popup_children = state.popup_child_surfaces(surface_id);

    for popup_surface in popup_children.into_iter().rev() {
        let Some((popup_x, popup_y)) = state.surface_scene_origin(popup_surface) else {
            continue;
        };
        if let Some(hit) = hit_test_subtree(state, popup_surface, popup_x, popup_y, x, y) {
            return Some(hit);
        }
    }

    for entry in stack.iter().rev() {
        match *entry {
            StackEntry::Parent => {
                let rect = SurfaceRect {
                    x: surface_state.x,
                    y: surface_state.y,
                    width: surface_state.width,
                    height: surface_state.height,
                };
                if surface.accepts_input_at_with_origin(x, y, base_x, base_y) {
                    return Some(SurfaceFocusPick { target: SurfaceFocus::new(surface_id), rect });
                }
            }
            StackEntry::Child(child_surface_id) => {
                let Some(child_surface) = child_surface_id.try_ref(state) else {
                    continue;
                };
                let (child_x, child_y) = child_surface.current_subsurface_position();
                if let Some(hit) = hit_test_subtree(
                    state,
                    child_surface_id,
                    surface_state.x.saturating_add(child_x),
                    surface_state.y.saturating_add(child_y),
                    x,
                    y,
                ) {
                    return Some(hit);
                }
            }
        }
    }

    None
}

fn pick_mapped_lock_surface(state: &State, pointer_pos: (f64, f64)) -> ScenePick {
    let Some(output_id) = pointer_output(state, pointer_pos) else {
        return ScenePick { surface_focus: None, window_target: None, zone: None };
    };
    if !state.session_lock.shows_lock_surface(output_id) {
        return ScenePick { surface_focus: None, window_target: None, zone: None };
    }
    let Some(lock_surface) = state.session_lock.surface_for_output(output_id) else {
        return ScenePick { surface_focus: None, window_target: None, zone: None };
    };
    let Some(surface) = lock_surface
        .try_ref(state)
        .map(|lock_surface| lock_surface.wl_surface())
    else {
        return ScenePick { surface_focus: None, window_target: None, zone: None };
    };
    let Some(bounds) = state.output_bounds(output_id) else {
        return ScenePick { surface_focus: None, window_target: None, zone: None };
    };
    ScenePick {
        surface_focus: hit_test_lock_tree(
            state,
            surface,
            bounds.x,
            bounds.y,
            pointer_pos.0,
            pointer_pos.1,
        ),
        window_target: None,
        zone: None,
    }
}

/// Lock surfaces are not scene roots. Walk the surface and its subsurfaces, and skip popups.
fn hit_test_lock_tree(
    state: &State,
    surface_id: Resolved<WlSurfaceId>,
    base_x: i32,
    base_y: i32,
    x: f64,
    y: f64,
) -> Option<SurfaceFocusPick> {
    let surface = surface_id.try_ref(state)?;
    let surface_state = surface.render_state_at(base_x, base_y)?;
    let stack = surface.current_stack().to_vec();
    for entry in stack.iter().rev() {
        match *entry {
            StackEntry::Parent => {
                let rect = SurfaceRect {
                    x: surface_state.x,
                    y: surface_state.y,
                    width: surface_state.width,
                    height: surface_state.height,
                };
                if surface.accepts_input_at_with_origin(x, y, base_x, base_y) {
                    return Some(SurfaceFocusPick { target: SurfaceFocus::new(surface_id), rect });
                }
            }
            StackEntry::Child(child_surface_id) => {
                let Some(child_surface) = child_surface_id.try_ref(state) else {
                    continue;
                };
                let (child_x, child_y) = child_surface.current_subsurface_position();
                if let Some(hit) = hit_test_lock_tree(
                    state,
                    child_surface_id,
                    surface_state.x.saturating_add(child_x),
                    surface_state.y.saturating_add(child_y),
                    x,
                    y,
                ) {
                    return Some(hit);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{ClientId, Resolved},
        config::DecorationInsets,
        protocol_generated::{
            xdg_toplevel::ResizeEdge, WlSubsurfaceId, WlSurfaceId, XdgPopupId, XdgSurfaceId,
            XdgWmBaseId,
        },
        region::RectI,
        root_geometry::CommittedRootGeometry,
        state::ObjectId,
        test_support::state_for_tests,
        wayland_objects::{
            wl_subsurface::WlSubsurface,
            wl_surface::WlSurface,
            xdg_popup::XdgPopup,
            xdg_positioner::PositionerState,
            xdg_surface::{
                xdg_toplevel::{InteractiveSizeConstraints, ToplevelDecorationMode},
                XdgSurface,
            },
        },
    };

    use super::{
        build_protocol_move_target, build_protocol_resize_target, scene_pick_at,
        scene_pick_at_excluding, WindowRoleSnapshot,
    };

    fn insert_pick_root(state: &mut crate::state::State, raw: u32) -> Resolved<WlSurfaceId> {
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(raw), ClientId::from_raw(1), 6));
        let surface = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(raw), object_id);
        state.register_root_surface(surface);
        crate::test_support::insert_window(state, surface);
        crate::test_support::attach_test_xdg_toplevel(state, surface);
        surface
    }

    fn insert_test_xdg_surface(
        state: &mut crate::state::State,
        client_id: ClientId,
        wl_surface_id: WlSurfaceId,
        xdg_surface_id: XdgSurfaceId,
    ) -> (Resolved<WlSurfaceId>, Resolved<XdgSurfaceId>) {
        let surface_object_id = state.insert_object(WlSurface::new(wl_surface_id, client_id, 6));
        let wl_surface = Resolved::new(client_id, wl_surface_id, surface_object_id);
        state.register_root_surface(wl_surface);
        let client = crate::clients::Client::new_for_tests(client_id);
        let mut dispatcher = crate::runner::Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        state
            .objects
            .get_mut(surface_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_role(crate::wayland_objects::wl_surface::Role::XdgSurface, &mut client_dispatcher)
            .unwrap();
        let xdg_surface_object_id = state.insert_object(XdgSurface::new(
            xdg_surface_id,
            Resolved::new(client_id, XdgWmBaseId::from(1), ObjectId::from(1usize)),
            wl_surface,
            7,
        ));
        let xdg_surface = Resolved::new(client_id, xdg_surface_id, xdg_surface_object_id);
        state
            .objects
            .get_mut(surface_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(xdg_surface);
        (wl_surface, xdg_surface)
    }

    #[test]
    fn protocol_window_target_uses_projected_geometry_root_position() {
        let mut state = state_for_tests();
        let root_surface_id = WlSurfaceId::from(41u32);
        let root_object_id =
            state.insert_object(WlSurface::new(root_surface_id, ClientId::from_raw(7), 6));
        let root_surface = Resolved::new(ClientId::from_raw(7), root_surface_id, root_object_id);
        state.register_root_surface(root_surface);
        {
            let surface = state
                .objects
                .get_mut(root_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.set_root_position(20, 30);
        }
        state.root_geometry_cache.insert(
            root_surface,
            std::cell::Cell::new(crate::state::RootGeometryCacheEntry {
                geometry: Some(CommittedRootGeometry {
                    layout_rect_global: RectI { x: 20, y: 30, width: 120, height: 80 },
                    root_pos: (20, 30),
                    surface_bounds_local: Some(RectI { x: 0, y: 0, width: 120, height: 80 }),
                    logical_window_local: Some(RectI { x: 0, y: 0, width: 120, height: 80 }),
                    decoration_mode: Some(ToplevelDecorationMode::ClientSide),
                    decoration_insets: DecorationInsets::default(),
                    tiled_edges: 0,
                    fullscreen: false,
                }),
                dirty: false,
                revision: 0,
                built_from_revision: 0,
            }),
        );

        let target = build_protocol_move_target(
            &state,
            root_surface,
            WindowRoleSnapshot::Toplevel {
                window: crate::window::WindowId::for_tests(42),
                size_constraints: InteractiveSizeConstraints::default(),
                is_maximized: false,
                is_fullscreen: false,
                decoration_mode: ToplevelDecorationMode::ClientSide,
            },
        )
        .expect("protocol target");

        assert_eq!(target.geometry.root_pos, (20, 30));
        assert_eq!(target.geometry.resize_size, (120, 80));
    }

    #[test]
    fn protocol_resize_target_keeps_live_ssd_anchor_but_uses_configure_size() {
        let mut state = state_for_tests();
        let root_surface_id = WlSurfaceId::from(51u32);
        let root_object_id =
            state.insert_object(WlSurface::new(root_surface_id, ClientId::from_raw(8), 6));
        let root_surface = Resolved::new(ClientId::from_raw(8), root_surface_id, root_object_id);
        state.register_root_surface(root_surface);
        {
            let surface = state
                .objects
                .get_mut(root_object_id)
                .downcast_mut::<WlSurface>()
                .unwrap();
            surface.set_root_position(25, 25);
        }
        state.root_geometry_cache.insert(
            root_surface,
            std::cell::Cell::new(crate::state::RootGeometryCacheEntry {
                geometry: Some(CommittedRootGeometry {
                    layout_rect_global: RectI { x: 20, y: 20, width: 1240, height: 760 },
                    root_pos: (25, 25),
                    surface_bounds_local: Some(RectI { x: -5, y: -5, width: 1240, height: 760 }),
                    logical_window_local: Some(RectI { x: 0, y: 0, width: 1230, height: 750 }),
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

        let target = build_protocol_resize_target(
            &state,
            root_surface,
            WindowRoleSnapshot::Toplevel {
                window: crate::window::WindowId::for_tests(52),
                size_constraints: InteractiveSizeConstraints::default(),
                is_maximized: false,
                is_fullscreen: false,
                decoration_mode: ToplevelDecorationMode::ServerSide,
            },
        )
        .expect("protocol resize target");

        assert_eq!(target.geometry.root_pos, (25, 25));
        assert_eq!(target.geometry.resize_size, (1230, 750));
    }

    #[test]
    fn scene_pick_prefers_popup_child_and_tracks_parent_motion() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(7);
        let (parent_wl, parent_xdg) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(61),
            XdgSurfaceId::from(62),
        );
        let parent_window = crate::test_support::insert_window(&mut state, parent_wl);
        let parent_toplevel_id = crate::protocol_generated::XdgToplevelId::from(66);
        let parent_toplevel_oid = state.insert_object(
            crate::wayland_objects::xdg_surface::xdg_toplevel::XdgToplevel::new(
                parent_toplevel_id,
                parent_xdg,
                7,
                parent_window,
            ),
        );
        let parent_toplevel = Resolved::new(client_id, parent_toplevel_id, parent_toplevel_oid);
        parent_toplevel
            .ref_mut(&mut state)
            .bind_object_id(parent_toplevel_oid);
        parent_xdg
            .ref_mut(&mut state)
            .test_assign_toplevel_role(parent_toplevel);
        let (popup_wl, popup_xdg) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(63),
            XdgSurfaceId::from(64),
        );
        state
            .objects
            .get_mut(parent_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(401usize), 640, 0, 640, 800);
        state
            .objects
            .get_mut(parent_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_root_position(640, 0);
        state
            .objects
            .get_mut(popup_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(402usize), 0, 0, 299, 457);

        let popup_object_id = state.insert_object(XdgPopup::new(
            XdgPopupId::from(65),
            popup_xdg,
            Some(parent_xdg),
            PositionerState::default(),
            7,
        ));
        let popup = Resolved::new(client_id, XdgPopupId::from(65), popup_object_id);
        state
            .objects
            .get_mut(popup_object_id)
            .downcast_mut::<XdgPopup>()
            .unwrap()
            .apply_acked_configure(RectI { x: 387, y: 40, width: 253, height: 411 });
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_current_window_geometry(Some(RectI {
                x: 23,
                y: 21,
                width: 253,
                height: 411,
            }));
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_popup_role(popup);
        state
            .objects
            .get_mut(parent_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .add_popup_child(popup);

        let initial_pick = scene_pick_at(&state, (1010.0, 25.0));
        assert_eq!(initial_pick.surface_focus.map(|focus| focus.target.surface), Some(popup_wl));

        state
            .objects
            .get_mut(parent_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_root_position(700, 10);

        let moved_pick = scene_pick_at(&state, (1070.0, 35.0));
        assert_eq!(moved_pick.surface_focus.map(|focus| focus.target.surface), Some(popup_wl));
        assert_eq!(
            scene_pick_at(&state, (1010.0, 25.0))
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(parent_wl)
        );
    }

    #[test]
    fn scene_pick_prefers_topmost_managed_root_from_scene_order() {
        let mut state = state_for_tests();
        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize));
        let output_id = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 1, 0, 0, 200, 100,
        ));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let lower_object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(71), ClientId::from_raw(1), 6));
        let upper_object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(72), ClientId::from_raw(1), 6));
        let lower = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(71), lower_object_id);
        let upper = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(72), upper_object_id);
        state.register_root_surface(lower);
        state.register_root_surface(upper);
        crate::test_support::insert_window(&mut state, lower);
        crate::test_support::insert_window(&mut state, upper);
        let _ = state.assign_root_surface_to_workspace(lower, workspace_id);
        let _ = state.assign_root_surface_to_workspace(upper, workspace_id);
        let lower_window = state.window_for_root(lower).unwrap();
        let upper_window = state.window_for_root(upper).unwrap();
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack = vec![lower_window, upper_window];
        state
            .objects
            .get_mut(lower.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(501usize), 0, 0, 100, 100);
        state
            .objects
            .get_mut(upper.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(502usize), 0, 0, 100, 100);

        state.managed_window_mut(lower).unwrap().mapped = true;
        state.managed_window_mut(upper).unwrap().mapped = true;

        let pick = scene_pick_at(&state, (10.0, 10.0));
        assert_eq!(pick.surface_focus.map(|focus| focus.target.surface), Some(upper));
        let excluded = scene_pick_at_excluding(&state, (10.0, 10.0), Some(upper));
        assert_eq!(excluded.surface_focus.map(|focus| focus.target.surface), Some(lower));
    }

    #[test]
    fn scene_pick_ignores_unmapped_workspace_roots_and_other_outputs() {
        let mut state = state_for_tests();
        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize));
        let left = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 1, 0, 0, 100, 100,
        ));
        let right = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 2, 100, 0, 100, 100,
        ));
        let left_workspace = state.active_workspace_for_output(left).unwrap();
        let right_workspace = state.active_workspace_for_output(right).unwrap();
        let unmapped = insert_pick_root(&mut state, 81);
        let other_output = insert_pick_root(&mut state, 82);
        let _ = state.assign_root_surface_to_workspace(unmapped, left_workspace);
        let _ = state.assign_root_surface_to_workspace(other_output, right_workspace);
        state.managed_window_mut(other_output).unwrap().mapped = true;
        let unmapped_window = state.window_for_root(unmapped).unwrap();
        let other_output_window = state.window_for_root(other_output).unwrap();
        state
            .workspaces
            .try_get_mut(left_workspace)
            .unwrap()
            .layout
            .floating
            .stack = vec![unmapped_window];
        state
            .workspaces
            .try_get_mut(right_workspace)
            .unwrap()
            .layout
            .floating
            .stack = vec![other_output_window];
        state
            .objects
            .get_mut(unmapped.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(810usize), 0, 0, 40, 40);
        state
            .objects
            .get_mut(other_output.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(820usize), 100, 0, 40, 40);

        assert!(scene_pick_at(&state, (10.0, 10.0)).surface_focus.is_none());
        assert!(scene_pick_at(&state, (10.0, 10.0)).window_target.is_none());
        assert_eq!(
            scene_pick_at(&state, (110.0, 10.0))
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(other_output)
        );
    }

    #[test]
    fn scene_pick_inherits_subsurface_without_making_it_a_scene_root() {
        let mut state = state_for_tests();
        let parent = insert_pick_root(&mut state, 91);
        let child_object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(92), ClientId::from_raw(1), 6));
        let child = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(92), child_object_id);
        state
            .objects
            .get_mut(parent.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(910usize), 0, 0, 20, 20);
        state
            .objects
            .get_mut(parent.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .add_pending_child(child);
        let subsurface_object_id =
            state.insert_object(WlSubsurface::new(WlSubsurfaceId::from(93), child, parent));
        let subsurface =
            Resolved::new(ClientId::from_raw(1), WlSubsurfaceId::from(93), subsurface_object_id);
        {
            let child_surface = state
                .objects
                .get_mut(child.object_id())
                .downcast_mut::<WlSurface>()
                .unwrap();
            child_surface.assign_subsurface(subsurface, parent);
            child_surface.set_subsurface_position(30, 0);
            child_surface.test_map(ObjectId::from(920usize), 0, 0, 10, 10);
        }
        assert!(parent.apply_pending_tree_state(&mut state));

        let scene = state.build_scene_model();
        assert!(scene
            .entries
            .iter()
            .all(|entry| entry.root_surface != child));
        assert_eq!(
            scene_pick_at(&state, (5.0, 5.0))
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(parent)
        );
        assert_eq!(
            scene_pick_at(&state, (35.0, 5.0))
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(child)
        );
    }

    fn floating_visual_root(
        state: &mut crate::state::State,
        output_bounds: RectI,
        logical: RectI,
        visual: RectI,
    ) -> (crate::state::OutputId, Resolved<WlSurfaceId>) {
        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize));
        let output = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend,
            1,
            output_bounds.x,
            output_bounds.y,
            output_bounds.width,
            output_bounds.height,
        ));
        let workspace = state.active_workspace_for_output(output).unwrap();
        let surface = insert_pick_root(state, 91);
        state.assign_root_surface_to_workspace(surface, workspace);
        let window = state.window_for_root(surface).unwrap();
        state
            .workspaces
            .try_get_mut(workspace)
            .unwrap()
            .layout
            .floating
            .stack = vec![window];
        state.managed_window_mut(surface).unwrap().mapped = true;
        state
            .objects
            .get_mut(surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(910usize), 0, 0, logical.width, logical.height);
        state
            .objects
            .get_mut(surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_root_position(logical.x, logical.y);
        state.mark_root_geometry_dirty(surface);
        state
            .managed_window_mut(surface)
            .unwrap()
            .geometry_animation
            .set_goal(visual, crate::visual_animation::WindowGeometryMotion::Layout);
        state.advance_visual_animations(std::time::Instant::now());
        (output, surface)
    }

    #[test]
    fn visual_box_receives_pointer_hits_and_resize_edges() {
        let mut state = state_for_tests();
        let logical = RectI::new(0, 0, 90, 90).unwrap();
        let visual = RectI::new(200, 0, 90, 90).unwrap();
        let (_, surface) =
            floating_visual_root(&mut state, RectI::new(0, 0, 400, 100).unwrap(), logical, visual);

        assert_eq!(
            scene_pick_at(&state, (230.0, 45.0))
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(surface)
        );
        assert!(scene_pick_at(&state, (20.0, 45.0)).surface_focus.is_none());

        let hit = crate::input::window_hit_at(&state, (270.0, 45.0)).unwrap();
        assert!(hit.zone.is_none());
        assert_eq!(hit.binding_resize_edges, ResizeEdge::Right as u32);
    }

    #[test]
    fn visual_box_is_clickable_on_a_neighbor_output() {
        let mut state = state_for_tests();
        let logical = RectI::new(10, 10, 40, 40).unwrap();
        let visual = RectI::new(120, 10, 40, 40).unwrap();
        let (left, surface) =
            floating_visual_root(&mut state, RectI::new(0, 0, 100, 100).unwrap(), logical, visual);
        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize));
        let right = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 2, 100, 0, 100, 100,
        ));

        assert_eq!(
            scene_pick_at(&state, (130.0, 20.0))
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(surface)
        );
        let scene = crate::scene::build_scene_model(&state);
        let right_entry = crate::scene::compose_output(&state, &scene, right, None)
            .entries
            .into_iter()
            .find(|entry| entry.root_surface == surface)
            .expect("neighbor output draws the visual box");
        assert!(!right_entry.participates_in_protocol_visibility);
        assert!(right_entry.participates_in_render);
        let left_entry = crate::scene::compose_output(&state, &scene, left, None)
            .entries
            .into_iter()
            .find(|entry| entry.root_surface == surface)
            .expect("owning output keeps the window");
        assert!(left_entry.participates_in_protocol_visibility);
    }

    #[test]
    fn direct_move_keeps_the_grabbed_point_under_the_cursor() {
        let mut state = state_for_tests();
        let logical = RectI::new(0, 0, 100, 80).unwrap();
        let visual = RectI::new(100, 0, 100, 80).unwrap();
        let (_, surface) =
            floating_visual_root(&mut state, RectI::new(0, 0, 300, 100).unwrap(), logical, visual);
        state.seats.seat0.pointer_pos = (150.0, 40.0);
        let target = super::build_window_target(&state, surface).unwrap();
        let mut dispatcher = crate::runner::Dispatcher::default();
        crate::input::apply_interaction_intent(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0,
            crate::input::InteractionIntent::StartMove(target),
            crate::input::PROTOCOL_INTERACTION_START_OPTIONS,
        );

        let position = state
            .objects
            .get(surface.object_id())
            .downcast_ref::<WlSurface>()
            .unwrap()
            .root_position();
        assert_eq!(position, (100, 0));
        state.advance_visual_animations(std::time::Instant::now());
        let visual_now = state
            .managed_window(surface)
            .unwrap()
            .geometry_animation
            .visual_rect()
            .unwrap();
        assert_eq!(visual_now.x, 100);
        assert_eq!(visual_now.y, 0);
    }

    #[test]
    fn visual_hit_follows_a_move_until_it_settles() {
        use std::time::{Duration, Instant};

        let mut state = state_for_tests();
        let logical = RectI::new(0, 0, 100, 100).unwrap();
        let (_, surface) =
            floating_visual_root(&mut state, RectI::new(0, 0, 400, 120).unwrap(), logical, logical);
        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::Windows, 200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::Windows);
        state
            .config
            .animations
            .set_duration_msec(crate::animation_config::AnimationNode::WindowsMove, 200);
        state
            .config
            .animations
            .set_linear(crate::animation_config::AnimationNode::WindowsMove);
        let goal = RectI::new(200, 0, 100, 100).unwrap();
        state
            .managed_window_mut(surface)
            .unwrap()
            .geometry_animation
            .set_goal(goal, crate::visual_animation::WindowGeometryMotion::Layout);
        let now = Instant::now();
        state.advance_visual_animations(now);
        state.advance_visual_animations(now + Duration::from_millis(100));
        let midway = state
            .managed_window(surface)
            .unwrap()
            .geometry_animation
            .visual_rect()
            .unwrap();
        assert!(midway.x > logical.x && midway.x < goal.x);
        assert_eq!(
            scene_pick_at(&state, (midway.x as f64 + 10.0, 10.0))
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(surface)
        );
        assert!(scene_pick_at(&state, (10.0, 10.0)).surface_focus.is_none());

        state.advance_visual_animations(now + Duration::from_millis(200));
        assert_eq!(
            state
                .managed_window(surface)
                .unwrap()
                .geometry_animation
                .visual_rect(),
            Some(goal)
        );
        assert_eq!(
            scene_pick_at(&state, (210.0, 10.0))
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(surface)
        );
        assert!(scene_pick_at(&state, (10.0, 10.0)).surface_focus.is_none());
    }

    #[test]
    fn popup_hit_follows_the_parent_visual_box() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(7);
        let (parent_wl, parent_xdg) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(161),
            XdgSurfaceId::from(162),
        );
        let (popup_wl, popup_xdg) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(163),
            XdgSurfaceId::from(164),
        );
        state
            .objects
            .get_mut(parent_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(1401usize), 640, 0, 640, 800);
        state
            .objects
            .get_mut(parent_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_root_position(640, 0);
        state
            .objects
            .get_mut(popup_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(1402usize), 0, 0, 299, 457);

        let popup_object_id = state.insert_object(XdgPopup::new(
            XdgPopupId::from(165),
            popup_xdg,
            Some(parent_xdg),
            PositionerState::default(),
            7,
        ));
        let popup = Resolved::new(client_id, XdgPopupId::from(165), popup_object_id);
        state
            .objects
            .get_mut(popup_object_id)
            .downcast_mut::<XdgPopup>()
            .unwrap()
            .apply_acked_configure(RectI { x: 387, y: 40, width: 253, height: 411 });
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_current_window_geometry(Some(RectI {
                x: 23,
                y: 21,
                width: 253,
                height: 411,
            }));
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_popup_role(popup);
        state
            .objects
            .get_mut(parent_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .add_popup_child(popup);

        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize));
        let output = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 1, 0, 0, 2000, 1200,
        ));
        let workspace = state.active_workspace_for_output(output).unwrap();
        state.assign_root_surface_to_workspace(parent_wl, workspace);
        crate::test_support::insert_window(&mut state, parent_wl);
        let parent_window = state.window_for_root(parent_wl).unwrap();
        state
            .workspaces
            .try_get_mut(workspace)
            .unwrap()
            .layout
            .floating
            .stack = vec![parent_window];
        state.managed_window_mut(parent_wl).unwrap().mapped = true;

        let layout = state
            .committed_root_geometry(parent_wl)
            .unwrap()
            .layout_rect_global;
        let shifted = RectI { x: layout.x + 80, ..layout };
        state
            .managed_window_mut(parent_wl)
            .unwrap()
            .geometry_animation
            .set_goal(shifted, crate::visual_animation::WindowGeometryMotion::Layout);
        state.advance_visual_animations(std::time::Instant::now());

        assert_eq!(
            scene_pick_at(&state, (1090.0, 25.0))
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(popup_wl)
        );
        assert_ne!(
            scene_pick_at(&state, (1010.0, 25.0))
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(popup_wl)
        );
    }

    #[test]
    fn pick_finds_a_shown_x_root_with_a_buffer_at_its_x_position() {
        let mut state = state_for_tests();
        let object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(40), ClientId::from_raw(1), 6));
        let surface = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(40), object_id);
        state.register_root_surface(surface);
        {
            let wl_surface = state
                .objects
                .get_mut(surface.object_id())
                .downcast_mut::<WlSurface>()
                .unwrap();
            assert!(wl_surface.assign_xwayland_role());
            wl_surface.test_map(ObjectId::from(900usize), 0, 0, 10, 12);
            wl_surface.set_root_position(30, 40);
            wl_surface.set_xwayland_shown(true);
        }

        assert_eq!(
            scene_pick_at(&state, (30.5, 40.5))
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(surface)
        );
        assert!(scene_pick_at(&state, (0.5, 0.5)).surface_focus.is_none());

        state
            .objects
            .get_mut(surface.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_clear_committed_buffer();
        assert!(scene_pick_at(&state, (30.5, 40.5)).surface_focus.is_none());
    }

    #[test]
    fn workspace_transition_picks_incoming_workspace_at_visual_offset_and_ignores_outgoing() {
        let mut state = state_for_tests();
        state.config.animations.set_workspace_duration_msec(200);
        state.config.animations.set_workspace_style(
            crate::animation_config::AnimationStyle::SlideFade { percent: 100 },
        );
        for node in [
            crate::animation_config::AnimationNode::Workspaces,
            crate::animation_config::AnimationNode::WorkspacesIn,
            crate::animation_config::AnimationNode::WorkspacesOut,
        ] {
            state.config.animations.set_linear(node);
        }

        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize));
        let output = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 1, 0, 0, 800, 600,
        ));
        let group_id = state.workspace_group_for_output(output).unwrap();
        let ws_a = state.active_workspace_for_output(output).unwrap();
        let ws_b = state.create_workspace(Some(group_id), Some("B".to_string()));

        // Outgoing workspace A has a floating window whose visual rect at -480px lies at (40..160).
        let surface_a = insert_pick_root(&mut state, 201);
        state.assign_root_surface_to_workspace(surface_a, ws_a);
        let win_a = state.window_for_root(surface_a).unwrap();
        state
            .workspaces
            .try_get_mut(ws_a)
            .unwrap()
            .layout
            .floating
            .stack = vec![win_a];
        state.managed_window_mut(surface_a).unwrap().mapped = true;
        {
            let wl = state
                .objects
                .get_mut(surface_a.object_id())
                .downcast_mut::<WlSurface>()
                .unwrap();
            wl.test_map(ObjectId::from(2010usize), 0, 0, 120, 120);
            wl.set_root_position(520, 40);
        }
        state.mark_root_geometry_dirty(surface_a);

        // Incoming workspace B has two tiled windows side-by-side (split handle at x ~ 400).
        let client = crate::clients::Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = crate::Dispatcher::default();
        let mut insert_tiled_window = |raw: u32, buf_id: usize| {
            let client_id = ClientId::from_raw(1);
            let (wl_surface, xdg_surface) = insert_test_xdg_surface(
                &mut state,
                client_id,
                WlSurfaceId::from(raw),
                XdgSurfaceId::from(raw),
            );
            let window = state.allocate_window_id();
            let toplevel_object = state.insert_object(
                crate::wayland_objects::xdg_surface::xdg_toplevel::XdgToplevel::new(
                    crate::protocol_generated::XdgToplevelId::from(raw),
                    xdg_surface,
                    7,
                    window,
                ),
            );
            state.insert_window(window, wl_surface, toplevel_object);
            state.assign_root_surface_to_workspace(wl_surface, ws_b);
            state.managed_window_mut(wl_surface).unwrap().mapped = true;
            state.managed_window_mut(wl_surface).unwrap().mode =
                crate::state::ManagedWindowMode::Tiled;
            let wl = state
                .objects
                .get_mut(wl_surface.object_id())
                .downcast_mut::<WlSurface>()
                .unwrap();
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            wl.set_role(
                crate::wayland_objects::wl_surface::Role::XdgSurface,
                &mut client_dispatcher,
            )
            .unwrap();
            wl.test_map(ObjectId::from(buf_id), 0, 0, 390, 580);
            state.mark_root_geometry_dirty(wl_surface);
            wl_surface
        };
        let surface_b1 = insert_tiled_window(202, 2020);
        let surface_b2 = insert_tiled_window(203, 2030);

        assert!(state.activate_workspace(ws_b));
        crate::tiling::relayout_dirty_workspaces_with_motion(
            &mut state,
            crate::visual_animation::WindowGeometryMotion::Warp,
        );
        for surface in [surface_b1, surface_b2] {
            if let Some(geom) = state.committed_root_geometry(surface) {
                let wl = state
                    .objects
                    .get_mut(surface.object_id())
                    .downcast_mut::<WlSurface>()
                    .unwrap();
                wl.test_map(
                    ObjectId::from(2100usize + usize::from(surface == surface_b2)),
                    0,
                    0,
                    geom.layout_rect_global.width,
                    geom.layout_rect_global.height,
                );
                wl.set_root_position(geom.layout_rect_global.x, geom.layout_rect_global.y);
            }
            state.mark_root_geometry_dirty(surface);
            if let Some(managed) = state.managed_window_mut(surface) {
                managed.lifecycle_animation.settle_idle();
            }
        }
        state
            .managed_window_mut(surface_a)
            .unwrap()
            .lifecycle_animation
            .settle_idle();

        let now = std::time::Instant::now();
        state.advance_visual_animations(now);
        // 120ms / 200ms = 60% -> outgoing tx = -480, incoming tx = +320.
        state.advance_visual_animations(now + std::time::Duration::from_millis(120));
        let tx_a = state
            .workspace_motion_for_output(output, Some(ws_a))
            .translation_x;
        let tx_b = state
            .workspace_motion_for_output(output, Some(ws_b))
            .translation_x;
        assert!(tx_a < 0, "expected outgoing tx < 0, got {tx_a}");
        assert!(tx_b > 0, "expected incoming tx > 0, got {tx_b}");

        // Outgoing A's window (visually at 520 + tx_a = 40..160) is ignored (Option B1).
        let outgoing_visual_pt = (520.0 + f64::from(tx_a) + 40.0, 80.0);
        let outgoing_pick = scene_pick_at(&state, outgoing_visual_pt);
        assert!(
            outgoing_pick.surface_focus.is_none(),
            "outgoing workspace should be non-interactive, got {outgoing_pick:?}"
        );

        // Incoming B's window b1 is hit at its visually translated position, and logical/visual round-trip.
        let b1_geom = state
            .committed_root_geometry(surface_b1)
            .unwrap()
            .layout_rect_global;
        let b1_logical_pt = (f64::from(b1_geom.x) + 40.0, f64::from(b1_geom.y) + 80.0);
        let b1_visual_pt = state.visual_pointer_for_surface(surface_b1, b1_logical_pt);
        assert_eq!(b1_visual_pt, (b1_logical_pt.0 + f64::from(tx_b), b1_logical_pt.1));
        assert_eq!(state.logical_pointer_for_surface(surface_b1, b1_visual_pt), b1_logical_pt);
        let incoming_pick = scene_pick_at(&state, b1_visual_pt);
        assert_eq!(
            incoming_pick
                .surface_focus
                .map(|focus| focus.target.surface),
            Some(surface_b1)
        );

        // Split handle on B is hit at its visually translated position, not its untranslated logical one.
        let handle = state.workspaces.try_get(ws_b).unwrap().layout.split_handles[0];
        let handle_logical_pt = (handle.center, f64::from(handle.rect.y + handle.rect.height / 2));
        let handle_visual_pt = (handle_logical_pt.0 + f64::from(tx_b), handle_logical_pt.1);
        assert!(
            matches!(
                super::active_split_handle_zone(&state, output, handle_visual_pt),
                Some(super::CompositorZone::SplitResize { workspace, .. }) if workspace == ws_b
            ),
            "expected split handle hit at visual position {handle_visual_pt:?}"
        );
        assert!(
            super::active_split_handle_zone(&state, output, handle_logical_pt).is_none(),
            "untranslated logical split handle position should not hit during transition"
        );
    }

    #[test]
    fn layer_surface_passes_hits_outside_input_region_to_window_below() {
        let mut state = state_for_tests();
        let backend = crate::state::BackendOutputRef::new(crate::state::DrmId::from(0usize));
        let output = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 1, 0, 0, 2880, 1620,
        ));
        let ws = state.active_workspace_for_output(output).unwrap();

        let window_obj =
            state.insert_object(WlSurface::new(WlSurfaceId::from(10u32), ClientId::from_raw(1), 6));
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(window_obj)
                .unwrap();
            wl.test_map(ObjectId::from(100usize), 0, 38, 1440, 1582);
        }
        let window_surface =
            Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(10u32), window_obj);
        state.register_root_surface(window_surface);
        crate::test_support::insert_window(&mut state, window_surface);
        crate::test_support::attach_test_xdg_toplevel(&mut state, window_surface);
        state.assign_root_surface_to_workspace(window_surface, ws);

        let layer_obj =
            state.insert_object(WlSurface::new(WlSurfaceId::from(52u32), ClientId::from_raw(2), 6));
        let layer_surface =
            Resolved::new(ClientId::from_raw(2), WlSurfaceId::from(52u32), layer_obj);
        let manager = Resolved::new(
            ClientId::from_raw(2),
            crate::protocol_generated::ZwlrLayerShellV1Id::from(40u32),
            ObjectId::from(0usize),
        );
        let mut layer = crate::wayland_objects::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1::new(
            crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(55u32),
            manager,
            4,
            layer_surface,
            Some(output),
            crate::wayland_objects::zwlr_layer_surface_v1::LayerShellLayer::Top,
            "pill".to_string(),
        );
        layer.test_set_mapped(true);
        let layer_impl_obj = state.insert_object(layer);
        let layer_impl = Resolved::new(
            ClientId::from_raw(2),
            crate::protocol_generated::ZwlrLayerSurfaceV1Id::from(55u32),
            layer_impl_obj,
        );
        {
            let client = crate::clients::Client::new_for_tests(ClientId::from_raw(2));
            let mut root_dispatcher = crate::Dispatcher::default();
            let mut dispatcher = client.test_dispatcher(&mut root_dispatcher);
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(layer_obj)
                .unwrap();
            wl.set_role(crate::wayland_objects::wl_surface::Role::LayerSurface, &mut dispatcher)
                .unwrap();
            wl.set_layer_surface_impl(layer_impl);
            wl.test_map(ObjectId::from(101usize), 0, 0, 2880, 409);
            let mut spec = crate::region::RegionSpec::default();
            spec.add_rect(RectI::new(1350, 8, 180, 30).unwrap());
            wl.test_set_input_region(crate::region::RegionValue::from_spec(spec));
        }
        state.register_root_surface(layer_surface);
        state.register_layer_surface_object(layer_impl);

        // Inside the pill's input_region (1350..1530, 8..38): hits the layer surface.
        let pill_pick = scene_pick_at(&state, (1400.0, 20.0));
        assert_eq!(pill_pick.surface_focus.map(|focus| focus.target.surface), Some(layer_surface));

        // Inside the layer surface's 2880x409 bounds, outside its input_region:
        // must fall through to the window underneath instead of returning None.
        let below_pick = scene_pick_at(&state, (500.0, 200.0));
        assert_eq!(
            below_pick.surface_focus.map(|focus| focus.target.surface),
            Some(window_surface)
        );
    }
}
