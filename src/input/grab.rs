use std::collections::BTreeSet;

use crate::{
    clients::{ClientAction, ClientId, Resolved},
    cursor::CursorSourceRef,
    drm::{
        kick_visual_animation_pump, request_active_output, request_active_output_for_seat,
        request_cursor_outputs_for_points, request_outputs_for_points, request_outputs_for_rects,
    },
    protocol_generated::{xdg_toplevel::ResizeEdge, WlSurfaceId},
    region::RectI,
    root_geometry::WindowTargetGeometry,
    runner::Dispatcher,
    seat::{dispatch_client_action, dispatch_client_event, refresh_pointer_focus, SeatClientEvent},
    state::{State, WorkspaceId},
    tiling::{ExtractedTiledLeaf, SplitDragPair, SplitPair},
    wayland_objects::xdg_surface::xdg_toplevel::{
        InteractiveSizeConstraints, ToplevelDecorationMode,
    },
    window::WindowId,
};

use super::{
    set_keyboard_focus, ActiveGrabState, InteractionIntent, InteractionStartOptions, SurfaceFocus,
    WindowRoleSnapshot, WindowTarget,
};

const POINTER_MOVE_CURSOR_ICON_NAMES: &[&str] = &["grab", "grabbing", "move"];
const POINTER_RESIZE_NW_CURSOR_ICON_NAMES: &[&str] = &["nw-resize", "size_fdiag"];
const POINTER_RESIZE_NE_CURSOR_ICON_NAMES: &[&str] = &["ne-resize", "size_bdiag"];
const POINTER_RESIZE_SW_CURSOR_ICON_NAMES: &[&str] = &["sw-resize", "size_bdiag"];
const POINTER_RESIZE_SE_CURSOR_ICON_NAMES: &[&str] = &["se-resize", "size_fdiag"];
const POINTER_RESIZE_N_CURSOR_ICON_NAMES: &[&str] = &["n-resize", "size_ver"];
const POINTER_RESIZE_S_CURSOR_ICON_NAMES: &[&str] = &["s-resize", "size_ver"];
const POINTER_RESIZE_W_CURSOR_ICON_NAMES: &[&str] = &["w-resize", "size_hor"];
const POINTER_RESIZE_E_CURSOR_ICON_NAMES: &[&str] = &["e-resize", "size_hor"];

/// A tiled window following the pointer as a scaled preview.
///
/// The interactive grab stores one of these. A toplevel drag stores its own and never
/// starts a compositor pointer grab.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TiledDragSession {
    pub window: WindowId,
    pub root_surface: Resolved<WlSurfaceId>,
    pub decoration_mode: ToplevelDecorationMode,
    pub origin_pointer: (f64, f64),
    pub threshold: i32,
    pub picked_up: bool,
    pub grab_pointer: (f64, f64),
    pub grab_geometry: WindowTargetGeometry,
    pub preview_size: (i32, i32),
    pub frame_from_root: (i32, i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TiledDragEnd {
    Drop,
    Cancel,
}

pub(crate) fn apply_interaction_intent(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    intent: InteractionIntent,
    options: InteractionStartOptions,
) -> bool {
    match intent {
        InteractionIntent::FocusSurface(focus) => {
            set_keyboard_focus(state, dispatcher, seat, Some(focus));
            true
        }
        InteractionIntent::StartMove(target) | InteractionIntent::StartResize(target, _) => {
            if let WindowRoleSnapshot::Toplevel { window, .. } = target.role {
                if state.window_is_maximized(window) || state.window_is_in_monocle_tiled(window) {
                    return false;
                }
            }
            let target = if options.prepare_window {
                prepare_window_for_pointer_grab(state, dispatcher, seat, &target)
            } else {
                target
            };
            if options.prepare_window
                && matches!(intent, InteractionIntent::StartMove(_))
                && state.is_tiled_root_surface(target.root_surface)
            {
                if let WindowRoleSnapshot::Toplevel { window, decoration_mode, .. } = target.role {
                    return start_tiled_drag(
                        state,
                        dispatcher,
                        seat,
                        window,
                        target.root_surface,
                        decoration_mode,
                        target.geometry,
                    );
                }
            }
            let target = anchored_grab_target(state, dispatcher, seat, target);
            start_window_grab(state, dispatcher, seat, &target, intent)
        }
        InteractionIntent::StartSplitResize { workspace, splits, cursor_edges, origin } => {
            if options.prepare_window {
                if let Some(target) = origin {
                    prepare_window_for_pointer_grab(state, dispatcher, seat, &target);
                }
            }
            start_interactive_split_resize(
                state,
                dispatcher,
                seat,
                workspace,
                splits,
                cursor_edges,
                origin.and_then(toplevel_window_id),
            )
        }
        InteractionIntent::DismissPopupGrab | InteractionIntent::None => false,
    }
}

pub(crate) fn apply_pointer_interactive_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) -> bool {
    let Some(grab) = state.seats[seat].pointer_interactive_grab else {
        return false;
    };
    match grab {
        ActiveGrabState::ResizeSplit { workspace, drags, .. } => {
            let live = state
                .workspaces
                .try_get(workspace)
                .is_some_and(|workspace| {
                    drags
                        .iter()
                        .any(|drag| workspace.layout.split_drag_resolves(&drag))
                });
            if !live {
                abort_pointer_interactive_grab(state, dispatcher, seat, 0);
                return true;
            }
        }
        ActiveGrabState::Move { window, .. } | ActiveGrabState::Resize { window, .. } => {
            if state.window_root_surface(window).is_none() {
                abort_pointer_interactive_grab(state, dispatcher, seat, 0);
                return true;
            }
        }
        ActiveGrabState::MoveTiled(session) => {
            if state.window_root_surface(session.window).is_none() {
                abort_pointer_interactive_grab(state, dispatcher, seat, 0);
                return true;
            }
        }
    }
    match grab {
        ActiveGrabState::Move { root_surface, initial_pointer_pos, initial_geometry, .. } => {
            move_grabbed_root(
                state,
                dispatcher,
                seat,
                root_surface,
                initial_pointer_pos,
                initial_geometry.root_pos,
            );
        }
        ActiveGrabState::MoveTiled(mut session) => {
            let mut origin = state.seats[seat].tiled_drag_origin.take();
            match tiled_drag_motion(state, dispatcher, seat, &mut session, &mut origin) {
                Ok(()) => {
                    state.seats[seat].tiled_drag_origin = origin;
                    state.seats[seat].pointer_interactive_grab =
                        Some(ActiveGrabState::MoveTiled(session));
                }
                Err(()) => {
                    state.seats[seat].tiled_drag_origin = origin;
                    state.seats[seat].pointer_interactive_grab =
                        Some(ActiveGrabState::MoveTiled(session));
                    abort_pointer_interactive_grab(state, dispatcher, seat, 0);
                }
            }
        }
        ActiveGrabState::Resize {
            window,
            root_surface,
            size_constraints,
            edges,
            initial_pointer_pos,
            initial_geometry,
            mut last_size,
        } => {
            let dx = (state.seats[seat].pointer_pos.0 - initial_pointer_pos.0).round() as i32;
            let dy = (state.seats[seat].pointer_pos.1 - initial_pointer_pos.1).round() as i32;
            let (mut width, mut height) = initial_geometry.resize_size;

            if edges & 4 != 0 {
                width = initial_geometry.resize_size.0 - dx;
            }
            if edges & 8 != 0 {
                width = initial_geometry.resize_size.0 + dx;
            }
            if edges & 1 != 0 {
                height = initial_geometry.resize_size.1 - dy;
            }
            if edges & 2 != 0 {
                height = initial_geometry.resize_size.1 + dy;
            }
            (width, height) = size_constraints.clamp(width, height);
            // Left and top edges move when the client commits the new size.
            // `resize_anchor` keeps the opposite edge fixed until then.
            state.sync_window_geometry_goal(
                window,
                crate::visual_animation::WindowGeometryMotion::Warp,
            );

            if last_size != (width, height) {
                if let Some(toplevel) = state.toplevel(window) {
                    toplevel.interactive_resize(dispatcher, (width, height), true);
                }
                last_size = (width, height);
            }

            state.seats[seat].pointer_interactive_grab = Some(ActiveGrabState::Resize {
                window,
                root_surface,
                size_constraints,
                edges,
                initial_pointer_pos,
                initial_geometry,
                last_size,
            });
        }
        ActiveGrabState::ResizeSplit {
            workspace,
            drags,
            cursor_edges,
            initial_pointer_pos,
            origin_window,
        } => {
            let dx = (state.seats[seat].pointer_pos.0 - initial_pointer_pos.0).round() as i32;
            let dy = (state.seats[seat].pointer_pos.1 - initial_pointer_pos.1).round() as i32;
            let changed = state.apply_split_drags(workspace, &drags, dx, dy);
            state.seats[seat].pointer_interactive_grab = Some(ActiveGrabState::ResizeSplit {
                workspace,
                drags,
                cursor_edges,
                initial_pointer_pos,
                origin_window,
            });
            if changed {
                let roots = tiled_resize_active_root_surfaces(state);
                state.schedule_tiled_resize_step(dispatcher, roots);
                request_active_output_for_seat(state, seat, dispatcher);
            }
        }
    }
    true
}

pub(crate) fn finish_pointer_interactive_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: u32,
) {
    let _ = settle_pointer_interactive_grab(state, dispatcher, seat, time, false);
}

pub(crate) fn abort_pointer_interactive_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: u32,
) -> bool {
    settle_pointer_interactive_grab(state, dispatcher, seat, time, true)
}

fn settle_pointer_interactive_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: u32,
    cancel: bool,
) -> bool {
    let Some(grab) = state.seats[seat].pointer_interactive_grab else {
        return false;
    };
    if !cancel {
        if let ActiveGrabState::Resize { window, last_size, .. } = grab {
            if let Some(toplevel) = state.toplevel(window) {
                toplevel.interactive_resize(dispatcher, last_size, false);
            }
        }
    }
    let origin = state.seats[seat].tiled_drag_origin.take();
    let was_tiled_resize = matches!(grab, ActiveGrabState::ResizeSplit { .. });
    if cancel {
        if let ActiveGrabState::Resize { window, .. } = grab {
            state.clear_resize_anchor(window);
        }
    }
    if was_tiled_resize && crate::tiling::SNAP_TILED_RESIZE {
        state.seats[seat].tiled_resize_snap_windows =
            crate::tiling::active_split_resize_windows(state);
    }
    state.seats[seat].clear_pointer_interactive_grab();
    crate::session::note_window_changed(state, dispatcher);
    if let ActiveGrabState::MoveTiled(session) = grab {
        let end = if cancel { TiledDragEnd::Cancel } else { TiledDragEnd::Drop };
        tiled_drag_settle(state, dispatcher, seat, session, origin, end);
    }
    if was_tiled_resize {
        state.schedule_workspace_reconcile(dispatcher);
    }
    end_compositor_pointer_grab(state, dispatcher, seat, time);
    true
}

/// Insert the preview or put the window back. Does not touch the compositor pointer grab.
pub(crate) fn tiled_drag_settle(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    session: TiledDragSession,
    origin: Option<ExtractedTiledLeaf>,
    end: TiledDragEnd,
) {
    if !session.picked_up {
        return;
    }
    let root_surface = session.root_surface;
    let old_bounds = interactive_damage_rect(state, root_surface);
    let mapped = root_surface
        .try_ref(state)
        .is_some_and(|surface| surface.has_committed_buffer());
    let cancel = matches!(end, TiledDragEnd::Cancel);
    if mapped && !cancel {
        let placed = place_dragged_window(state, seat, root_surface);
        if !placed {
            restore_tiled_drag_origin(state, root_surface, origin);
        }
    } else if mapped {
        restore_tiled_drag_origin(state, root_surface, origin);
    }
    let retiled = state.retile_root_surface_after_drag(root_surface);
    if cancel && mapped && retiled {
        // Cancel, session lock, and session pause put the window back on its tile immediately.
        // A normal drop leaves the windows animation that retile just recorded.
        if let Some(window) = state.window_for_root(root_surface) {
            state.sync_window_geometry_goal(
                window,
                crate::visual_animation::WindowGeometryMotion::Warp,
            );
        }
    }
    if retiled {
        state.schedule_workspace_reconcile(dispatcher);
        kick_visual_animation_pump(dispatcher);
        let new_bounds = interactive_damage_rect(state, root_surface);
        if let Some(new_bounds) = new_bounds {
            request_outputs_for_rects(
                state,
                old_bounds.into_iter().chain(std::iter::once(new_bounds)),
                dispatcher,
            );
        } else {
            request_active_output_for_seat(state, seat, dispatcher);
        }
    }
}

fn place_dragged_window(
    state: &mut State,
    seat: crate::seats::SeatId,
    surface: Resolved<WlSurfaceId>,
) -> bool {
    let (pointer_x, pointer_y) = state.seats[seat].pointer_pos;
    let precise_mouse_move = state.config.tiling.drag.precise_mouse_move;
    let split_ratio = state.config.tiling.drag.split_ratio.get();
    let Some(window) = state.window_for_root(surface) else {
        return false;
    };
    let Some(workspace_id) = state.root_surface_workspace(surface) else {
        return false;
    };
    let Some(workspace) = state.workspaces.try_get_mut(workspace_id) else {
        return false;
    };
    workspace.layout.place_dragged_tiled_leaf(
        window,
        pointer_x,
        pointer_y,
        precise_mouse_move,
        split_ratio,
    )
}

fn restore_tiled_drag_origin(
    state: &mut State,
    surface: Resolved<WlSurfaceId>,
    origin: Option<ExtractedTiledLeaf>,
) {
    let Some(origin) = origin else {
        return;
    };
    let Some(workspace_id) = state.root_surface_workspace(surface) else {
        return;
    };
    if let Some(workspace) = state.workspaces.try_get_mut(workspace_id) {
        workspace.layout.restore_extracted_tiled_leaf(origin);
    }
}

pub(crate) fn tiled_drag_tracks_surface(state: &State, surface: Resolved<WlSurfaceId>) -> bool {
    state.seats.ids().into_iter().any(|seat| {
        let interactive = matches!(
            state.seats[seat].pointer_interactive_grab,
            Some(ActiveGrabState::MoveTiled(session)) if session.root_surface == surface
        );
        if interactive {
            return true;
        }
        state.seats[seat]
            .toplevel_drag
            .as_ref()
            .and_then(|drag| drag.attached.as_ref())
            .is_some_and(|attached| {
                attached
                    .tiled
                    .is_some_and(|session| session.root_surface == surface)
            })
    })
}

pub(crate) fn tiled_resize_active_root_surfaces(state: &State) -> BTreeSet<Resolved<WlSurfaceId>> {
    crate::tiling::active_split_resize_windows(state)
        .into_iter()
        .filter_map(|window| state.window_root_surface(window))
        .collect()
}

pub(crate) fn recover_pointer_after_interactive_grab_loss(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: u32,
) {
    end_compositor_pointer_grab(state, dispatcher, seat, time);
}

pub(crate) fn resize_cursor_icon_names(edges: u32) -> &'static [&'static str] {
    match edges {
        e if e == ResizeEdge::Top as u32 => POINTER_RESIZE_N_CURSOR_ICON_NAMES,
        e if e == ResizeEdge::Bottom as u32 => POINTER_RESIZE_S_CURSOR_ICON_NAMES,
        e if e == ResizeEdge::Left as u32 => POINTER_RESIZE_W_CURSOR_ICON_NAMES,
        e if e == ResizeEdge::Right as u32 => POINTER_RESIZE_E_CURSOR_ICON_NAMES,
        e if e == ResizeEdge::TopLeft as u32 => POINTER_RESIZE_NW_CURSOR_ICON_NAMES,
        e if e == ResizeEdge::TopRight as u32 => POINTER_RESIZE_NE_CURSOR_ICON_NAMES,
        e if e == ResizeEdge::BottomLeft as u32 => POINTER_RESIZE_SW_CURSOR_ICON_NAMES,
        e if e == ResizeEdge::BottomRight as u32 => POINTER_RESIZE_SE_CURSOR_ICON_NAMES,
        _ => POINTER_RESIZE_SE_CURSOR_ICON_NAMES,
    }
}

/// Place the logical window so the point under the cursor stays put, then snap the animation.
fn anchored_grab_target(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    mut target: WindowTarget,
) -> WindowTarget {
    if state.is_tiled_root_surface(target.root_surface) {
        return target;
    }
    let pointer = state.seats[seat].pointer_position();
    let tx = state.workspace_translation_x_for_root(target.root_surface, Some(pointer));
    let pointer = (pointer.0 - f64::from(tx), pointer.1);
    let Some(frame) = state
        .window_render_mapping_with_logical_fallback(
            target.root_surface,
            Some(target.geometry.target_rect),
        )
        .frame
    else {
        return target;
    };
    let logical = frame.logical;
    let logical_point = frame.unmap_point(pointer);
    let dx = (pointer.0 - logical_point.0).round() as i32;
    let dy = (pointer.1 - logical_point.1).round() as i32;
    if dx != 0 || dy != 0 {
        if !state.translate_root_surface(target.root_surface, dx, dy) {
            return target;
        }
        note_root_position(state, dispatcher, target.root_surface);
        target.geometry.root_pos.0 += dx;
        target.geometry.root_pos.1 += dy;
        target.geometry.target_rect.x += dx;
        target.geometry.target_rect.y += dy;
        target.geometry.binding_rect.x += dx;
        target.geometry.binding_rect.y += dy;
    }
    let Some(goal) = RectI::new(logical.x + dx, logical.y + dy, logical.width, logical.height)
    else {
        return target;
    };
    if let Some(managed) = state.managed_window_mut(target.root_surface) {
        managed
            .geometry_animation
            .set_goal(goal, crate::visual_animation::WindowGeometryMotion::Warp);
    }
    target
}

fn prepare_window_for_pointer_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    target: &WindowTarget,
) -> WindowTarget {
    let target = *target;
    state.raise_root_surface(target.root_surface);
    request_outputs_for_rects(
        state,
        [interactive_damage_rect(state, target.root_surface)
            .unwrap_or(target.geometry.target_rect)],
        dispatcher,
    );
    let accepts_focus = match target.role {
        WindowRoleSnapshot::Toplevel { window, .. } => state
            .toplevel(window)
            .is_none_or(|toplevel| toplevel.accepts_keyboard_focus()),
        WindowRoleSnapshot::Unsupported => true,
    };
    if accepts_focus {
        set_keyboard_focus(state, dispatcher, seat, Some(SurfaceFocus::new(target.root_surface)));
    }
    target
}

fn start_window_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    target: &WindowTarget,
    intent: InteractionIntent,
) -> bool {
    match (intent, target.role) {
        (InteractionIntent::StartMove(_), _) => start_interactive_move(
            state,
            dispatcher,
            seat,
            target.client_id(),
            target.root_surface,
            target.geometry,
        ),
        (
            InteractionIntent::StartResize(_, edges),
            WindowRoleSnapshot::Toplevel { window, size_constraints, .. },
        ) => {
            if state.window_is_tiled(window) {
                start_interactive_tiled_resize(state, dispatcher, seat, window, edges)
            } else {
                start_interactive_resize(
                    state,
                    dispatcher,
                    seat,
                    target.client_id(),
                    window,
                    target.root_surface,
                    size_constraints,
                    edges,
                    target.geometry,
                )
            }
        }
        _ => false,
    }
}

pub(crate) fn tiled_drag_session_new(
    state: &State,
    seat: crate::seats::SeatId,
    window: WindowId,
    root_surface: Resolved<WlSurfaceId>,
    decoration_mode: ToplevelDecorationMode,
    grab_geometry: WindowTargetGeometry,
    threshold: i32,
) -> TiledDragSession {
    let pointer = state.seats[seat].pointer_pos;
    TiledDragSession {
        window,
        root_surface,
        decoration_mode,
        origin_pointer: pointer,
        threshold,
        picked_up: false,
        grab_pointer: pointer,
        grab_geometry,
        preview_size: (0, 0),
        frame_from_root: (0, 0),
    }
}

fn start_tiled_drag(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    window: WindowId,
    root_surface: Resolved<WlSurfaceId>,
    decoration_mode: ToplevelDecorationMode,
    initial_geometry: WindowTargetGeometry,
) -> bool {
    begin_compositor_pointer_grab(state, dispatcher, seat, POINTER_MOVE_CURSOR_ICON_NAMES);
    let threshold = state.config.tiling.drag.threshold;
    let mut session = tiled_drag_session_new(
        state,
        seat,
        window,
        root_surface,
        decoration_mode,
        initial_geometry,
        threshold,
    );
    state.seats[seat].pointer_interactive_grab = Some(ActiveGrabState::MoveTiled(session));
    if threshold <= 0 {
        match tiled_drag_pickup(state, dispatcher, seat, &mut session) {
            Ok(origin) => {
                state.seats[seat].tiled_drag_origin = origin;
                state.seats[seat].pointer_interactive_grab =
                    Some(ActiveGrabState::MoveTiled(session));
            }
            Err(()) => {
                state.seats[seat].pointer_interactive_grab =
                    Some(ActiveGrabState::MoveTiled(session));
                abort_pointer_interactive_grab(state, dispatcher, seat, 0);
            }
        }
    }
    true
}

fn tiled_drag_threshold_reached(origin: (f64, f64), pointer: (f64, f64), threshold: i32) -> bool {
    let threshold = threshold.max(0) as f64;
    let dx = pointer.0 - origin.0;
    let dy = pointer.1 - origin.1;
    dx * dx + dy * dy > threshold * threshold
}

/// Ok(origin) after the window is a preview. `Err(())` means the caller must abort.
///
/// A failure after the window has left the tree puts it back here, so a toplevel drag can
/// drop the attempt without aborting a pointer grab. The session is then not picked up.
pub(crate) fn tiled_drag_pickup(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    session: &mut TiledDragSession,
) -> Result<Option<ExtractedTiledLeaf>, ()> {
    if session.picked_up {
        return Ok(None);
    }
    let root_surface = session.root_surface;
    let window = session.window;
    let Some(geometry) = state.committed_root_geometry(root_surface) else {
        return Err(());
    };
    let pointer = state.seats[seat].pointer_pos;
    let scale = f64::from(state.config.tiling.drag.preview_scale.get());
    let frame = scaled_tiled_preview_frame(geometry.layout_rect_global, pointer, scale);
    let frame_from_root = (
        geometry.layout_rect_global.x - geometry.root_pos.0,
        geometry.layout_rect_global.y - geometry.root_pos.1,
    );
    let preview_size = (frame.width, frame.height);
    let root_pos = preview_root_for_pointer(pointer, preview_size, frame_from_root);
    let origin = state
        .root_surface_workspace(root_surface)
        .and_then(|workspace_id| state.workspaces.try_get(workspace_id))
        .and_then(|workspace| workspace.layout.capture_tiled_drag_origin(window));
    if !state.float_window_for_drag(window, frame) {
        return Err(());
    }
    session.grab_geometry.root_pos = root_pos;
    session.origin_pointer = pointer;
    session.threshold = state.config.tiling.drag.threshold;
    session.picked_up = true;
    session.grab_pointer = pointer;
    session.preview_size = preview_size;
    session.frame_from_root = frame_from_root;
    let old_bounds = interactive_damage_rect(state, root_surface);
    if !state.set_root_surface_position(root_surface, root_pos) {
        tiled_drag_settle(state, dispatcher, seat, *session, origin, TiledDragEnd::Cancel);
        session.picked_up = false;
        return Err(());
    }
    note_root_position(state, dispatcher, root_surface);
    // Tile to preview uses the windows animation. Hyprland does the same by assigning
    // m_realPosition and m_realSize when the tiled window becomes floating.
    state.set_window_drag_preview_frame(
        window,
        frame,
        crate::visual_animation::WindowGeometryMotion::Layout,
    );
    state.schedule_workspace_reconcile(dispatcher);
    kick_visual_animation_pump(dispatcher);
    let new_bounds = interactive_damage_rect(state, root_surface);
    if let Some(new_bounds) = new_bounds {
        request_outputs_for_rects(
            state,
            old_bounds.into_iter().chain(std::iter::once(new_bounds)),
            dispatcher,
        );
    } else {
        request_active_output_for_seat(state, seat, dispatcher);
    }
    Ok(origin)
}

/// Threshold check, pickup, or preview placement. `Err(())` means the caller must abort.
pub(crate) fn tiled_drag_motion(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    session: &mut TiledDragSession,
    origin: &mut Option<ExtractedTiledLeaf>,
) -> Result<(), ()> {
    if !session.picked_up {
        if !tiled_drag_threshold_reached(
            session.origin_pointer,
            state.seats[seat].pointer_pos,
            session.threshold,
        ) {
            return Ok(());
        }
        return match tiled_drag_pickup(state, dispatcher, seat, session) {
            Ok(picked) => {
                *origin = picked;
                Ok(())
            }
            Err(()) => Err(()),
        };
    }
    // Follow the cursor smoothly while the pickup animation is still running,
    // then track 1:1 once it settles.
    let pointer = state.seats[seat].pointer_pos;
    let preview_frame = preview_frame_for_pointer(pointer, session.preview_size);
    let root_pos = preview_root_for_pointer(pointer, session.preview_size, session.frame_from_root);
    if place_root(
        state,
        dispatcher,
        Some(seat),
        session.root_surface,
        root_pos,
        RootPlacementMotion::FollowPreview(preview_frame),
    ) {
        Ok(())
    } else {
        Err(())
    }
}

fn preview_frame_for_pointer(
    pointer: (f64, f64),
    preview_size: (i32, i32),
) -> crate::region::RectI {
    crate::region::RectI {
        x: (pointer.0 - preview_size.0 as f64 / 2.0).round() as i32,
        y: (pointer.1 - preview_size.1 as f64 / 2.0).round() as i32,
        width: preview_size.0.max(1),
        height: preview_size.1.max(1),
    }
}

/// Places the preview so its center is the pointer. The frame may extend past the
/// source output. Pointer motion is already limited to the output layout.
fn preview_root_for_pointer(
    pointer: (f64, f64),
    preview_size: (i32, i32),
    frame_from_root: (i32, i32),
) -> (i32, i32) {
    let frame = preview_frame_for_pointer(pointer, preview_size);
    (frame.x.saturating_sub(frame_from_root.0), frame.y.saturating_sub(frame_from_root.1))
}

fn scaled_tiled_preview_frame(
    tile: crate::region::RectI,
    pointer: (f64, f64),
    scale: f64,
) -> crate::region::RectI {
    let width = ((tile.width.max(0) as f64) * scale).floor().max(1.0) as i32;
    let height = ((tile.height.max(0) as f64) * scale).floor().max(1.0) as i32;
    preview_frame_for_pointer(pointer, (width, height))
}

fn move_grabbed_root(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    root_surface: Resolved<WlSurfaceId>,
    initial_pointer_pos: (f64, f64),
    initial_root_pos: (i32, i32),
) {
    let dx = (state.seats[seat].pointer_pos.0 - initial_pointer_pos.0).round() as i32;
    let dy = (state.seats[seat].pointer_pos.1 - initial_pointer_pos.1).round() as i32;
    if !place_grabbed_root_for_seat(
        state,
        dispatcher,
        seat,
        root_surface,
        (initial_root_pos.0 + dx, initial_root_pos.1 + dy),
    ) {
        abort_pointer_interactive_grab(state, dispatcher, seat, 0);
    }
}

#[derive(Clone, Copy)]
enum RootPlacementMotion {
    Warp,
    FollowPreview(RectI),
}

/// Move `root_surface` to `root_pos`.
///
/// Returns false when the root is already grabbed. Callers that own an interactive grab abort
/// it. A toplevel drag does not: the drag-and-drop keeps running.
pub(crate) fn place_grabbed_root(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    root_surface: Resolved<WlSurfaceId>,
    root_pos: (i32, i32),
) -> bool {
    place_root(state, dispatcher, None, root_surface, root_pos, RootPlacementMotion::Warp)
}

/// Like `place_grabbed_root`, redrawing `seat`'s output when the root has no
/// bounds to damage.
pub(crate) fn place_grabbed_root_for_seat(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    root_surface: Resolved<WlSurfaceId>,
    root_pos: (i32, i32),
) -> bool {
    place_root(state, dispatcher, Some(seat), root_surface, root_pos, RootPlacementMotion::Warp)
}

fn place_root(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: Option<crate::seats::SeatId>,
    root_surface: Resolved<WlSurfaceId>,
    root_pos: (i32, i32),
    motion: RootPlacementMotion,
) -> bool {
    let old_bounds = interactive_damage_rect(state, root_surface);
    if !state.set_root_surface_position(root_surface, root_pos) {
        return false;
    }
    note_root_position(state, dispatcher, root_surface);
    if let Some(window) = state.window_for_root(root_surface) {
        match motion {
            RootPlacementMotion::Warp => state.sync_window_geometry_goal(
                window,
                crate::visual_animation::WindowGeometryMotion::Warp,
            ),
            RootPlacementMotion::FollowPreview(frame) => {
                state.follow_window_drag_preview_frame(window, frame);
            }
        }
    }
    let new_bounds = interactive_damage_rect(state, root_surface);
    dispatch_client_action(
        dispatcher,
        root_surface.client_id(),
        ClientAction::RefreshSurfaceTreeOutputs { root: root_surface },
    );
    if let Some(new_bounds) = new_bounds {
        let rects = old_bounds.into_iter().chain(std::iter::once(new_bounds));
        request_outputs_for_rects(state, rects, dispatcher);
    } else {
        match seat {
            Some(seat) => request_active_output_for_seat(state, seat, dispatcher),
            None => request_active_output(state, dispatcher),
        }
    }
    true
}

fn note_root_position(state: &State, dispatcher: &mut Dispatcher, root: Resolved<WlSurfaceId>) {
    if let Some(toplevel) = state
        .window_for_root(root)
        .and_then(|window| state.toplevel(window))
    {
        toplevel.position_changed(dispatcher);
    }
}

fn start_interactive_move(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    client_id: ClientId,
    root_surface: Resolved<WlSurfaceId>,
    initial_geometry: WindowTargetGeometry,
) -> bool {
    let Some(window) = state.window_for_root(root_surface) else {
        return false;
    };
    begin_compositor_pointer_grab(state, dispatcher, seat, POINTER_MOVE_CURSOR_ICON_NAMES);
    state.seats[seat].start_toplevel_move(client_id, window, root_surface, initial_geometry);
    state.clear_resize_anchor(window);
    true
}

fn start_interactive_resize(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    client_id: ClientId,
    window: WindowId,
    root_surface: Resolved<WlSurfaceId>,
    size_constraints: InteractiveSizeConstraints,
    edges: u32,
    initial_geometry: WindowTargetGeometry,
) -> bool {
    begin_compositor_pointer_grab(state, dispatcher, seat, resize_cursor_icon_names(edges));
    state.seats[seat].start_toplevel_resize(
        client_id,
        window,
        root_surface,
        size_constraints,
        edges,
        initial_geometry,
    );
    state.note_floating_resize_anchor(window, edges);
    true
}

fn resolved_resize_edges(requested: u32, drags: &SplitDragPair) -> u32 {
    let horizontal = ResizeEdge::Left as u32 | ResizeEdge::Right as u32;
    let vertical = ResizeEdge::Top as u32 | ResizeEdge::Bottom as u32;
    let mut edges = 0;
    if drags.horizontal.is_some() {
        edges |= requested & horizontal;
    }
    if drags.vertical.is_some() {
        edges |= requested & vertical;
    }
    edges
}

fn toplevel_window_id(target: WindowTarget) -> Option<WindowId> {
    match target.role {
        WindowRoleSnapshot::Toplevel { window, .. } => Some(window),
        WindowRoleSnapshot::Unsupported => None,
    }
}

fn start_interactive_split_resize(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    workspace: WorkspaceId,
    splits: SplitPair,
    cursor_edges: u32,
    origin: Option<WindowId>,
) -> bool {
    let Some(drags) = state.begin_split_drags(workspace, splits) else {
        return false;
    };
    begin_compositor_pointer_grab(state, dispatcher, seat, resize_cursor_icon_names(cursor_edges));
    state.seats[seat].start_toplevel_tiled_resize(workspace, drags, cursor_edges, origin);
    true
}

fn start_interactive_tiled_resize(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    window: WindowId,
    edges: u32,
) -> bool {
    let Some((workspace, drags)) = state.begin_window_edge_drags(window, edges) else {
        return false;
    };
    let cursor_edges = resolved_resize_edges(edges, &drags);
    begin_compositor_pointer_grab(state, dispatcher, seat, resize_cursor_icon_names(cursor_edges));
    state.seats[seat].start_toplevel_tiled_resize(workspace, drags, cursor_edges, Some(window));
    true
}

fn clear_pointer_focus_for_compositor_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    crate::input::gesture::cancel_pointer_gesture(
        state,
        dispatcher,
        seat,
        crate::seat::monotonic_time_msec(),
    );
    crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
    let Some(old_focus) = state.seats[seat].pointer_focus.take() else {
        state.seats[seat].clear_pointer_enter();
        return;
    };
    let serial = state.seats[seat].next_serial();
    dispatch_client_event(
        dispatcher,
        seat,
        old_focus.target.client_id(),
        SeatClientEvent::PointerLeave { serial, surface: old_focus.target.surface },
    );
    dispatch_client_event(
        dispatcher,
        seat,
        old_focus.target.client_id(),
        SeatClientEvent::PointerFrame,
    );
    state.seats[seat].clear_pointer_enter();
}

fn update_visible_cursor_for_grab_change(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    update: impl FnOnce(&mut crate::seat::SeatState) -> bool,
) {
    let previous_cursor_owner = visible_cursor_owner_client(state, seat);
    if !update(&mut state.seats[seat]) {
        return;
    }
    if let Some(client_id) = previous_cursor_owner {
        dispatch_client_action(dispatcher, client_id, ClientAction::RefreshSurfaceOutputs);
    }
    refresh_visible_cursor_surface_outputs(state, dispatcher, seat);
    let pos = state.seats[seat].pointer_position();
    if seat == crate::seats::SeatId::SEAT0 {
        request_cursor_outputs_for_points(state, [pos], dispatcher);
    } else {
        request_outputs_for_points(state, [pos], dispatcher);
    }
}

fn begin_compositor_pointer_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    cursor_icons: &[&'static str],
) {
    clear_pointer_focus_for_compositor_grab(state, dispatcher, seat);
    update_visible_cursor_for_grab_change(state, dispatcher, seat, |seat| {
        seat.set_compositor_named_cursor(cursor_icons)
    });
}

fn end_compositor_pointer_grab(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
    time: u32,
) {
    update_visible_cursor_for_grab_change(
        state,
        dispatcher,
        seat,
        crate::seat::SeatState::clear_cursor,
    );
    refresh_pointer_focus(state, dispatcher, seat, time, false);
    update_visible_cursor_for_grab_change(
        state,
        dispatcher,
        seat,
        crate::seat::SeatState::set_default_cursor,
    );
}

fn visible_cursor_owner_client(state: &State, seat: crate::seats::SeatId) -> Option<ClientId> {
    match state.seats[seat].visible_cursor_source()? {
        CursorSourceRef::Named { owner_client_id, .. } => owner_client_id,
        CursorSourceRef::Surface { cursor } => Some(cursor.surface.client_id()),
    }
}

fn refresh_visible_cursor_surface_outputs(
    state: &State,
    dispatcher: &mut Dispatcher,
    seat: crate::seats::SeatId,
) {
    if let Some(CursorSourceRef::Surface { cursor }) = state.seats[seat].visible_cursor_source() {
        dispatch_client_action(
            dispatcher,
            cursor.surface.client_id(),
            ClientAction::RefreshSurfaceTreeOutputs { root: cursor.surface },
        );
    }
}

fn interactive_damage_rect(
    state: &State,
    root_surface: Resolved<WlSurfaceId>,
) -> Option<crate::region::RectI> {
    state
        .root_surface_surface_bounds_global(root_surface)
        .or_else(|| state.root_surface_content_rect_global(root_surface))
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{ClientId, Resolved},
        config::DecorationInsets,
        protocol_generated::WlSurfaceId,
        region::RectI,
        root_geometry::CommittedRootGeometry,
        test_support::state_for_tests,
        wayland_objects::wl_surface::WlSurface,
    };

    use super::interactive_damage_rect;

    #[test]
    fn placing_a_root_without_bounds_redraws_the_acting_seats_output() {
        use crate::{
            scheduler::{output_scheduler_id, OutputSchedulerAction, RequestFrameReason},
            state::{BackendOutputRef, DrmId},
            test_support::test_output_with_crtc_name,
        };
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let left = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let right = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let seat1 = state.seats.insert_test_seat("seat1");
        state.seats[seat1].pointer_pos = (150.0, 10.0);
        let root_surface_id = WlSurfaceId::from(71u32);
        let root_object_id =
            state.insert_object(WlSurface::new(root_surface_id, ClientId::from_raw(7), 6));
        let root = Resolved::new(ClientId::from_raw(7), root_surface_id, root_object_id);
        state.register_root_surface(root);
        crate::test_support::insert_window(&mut state, root);
        let mut dispatcher = crate::runner::Dispatcher::default();

        assert!(super::place_grabbed_root_for_seat(
            &mut state,
            &mut dispatcher,
            seat1,
            root,
            (5, 5)
        ));

        let damage = |output| {
            dispatcher.test_has_queued_action_for::<OutputSchedulerAction, _>(
                output_scheduler_id(output),
                |action| {
                    matches!(
                        action,
                        OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage }
                    )
                },
            )
        };
        assert!(damage(right));
        assert!(!damage(left));
    }

    #[test]
    fn interactive_damage_rect_prefers_visual_outer_rect() {
        let mut state = state_for_tests();
        let root_surface_id = WlSurfaceId::from(71u32);
        let root_object_id =
            state.insert_object(WlSurface::new(root_surface_id, ClientId::from_raw(7), 6));
        let root_surface = Resolved::new(ClientId::from_raw(7), root_surface_id, root_object_id);
        state.register_root_surface(root_surface);
        state.root_geometry_cache.insert(
            root_surface,
            std::cell::Cell::new(crate::state::RootGeometryCacheEntry {
                geometry: Some(CommittedRootGeometry {
                    layout_rect_global: RectI { x: 20, y: 30, width: 120, height: 90 },
                    root_pos: (20, 30),
                    surface_bounds_local: Some(RectI { x: -5, y: -5, width: 130, height: 100 }),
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

        assert_eq!(
            interactive_damage_rect(&state, root_surface),
            Some(RectI { x: 15, y: 25, width: 130, height: 100 })
        );
    }

    #[test]
    fn tiled_drag_preview_is_hyprland_scale_centered_on_the_pointer() {
        let frame = super::scaled_tiled_preview_frame(
            RectI { x: 10, y: 20, width: 200, height: 100 },
            (80.0, 70.0),
            0.85,
        );
        assert_eq!(frame.width, 170);
        assert_eq!(frame.height, 85);
        assert_eq!(frame.x, (80.0_f64 - 170.0 / 2.0).round() as i32);
        assert_eq!(frame.y, (70.0_f64 - 85.0 / 2.0).round() as i32);

        let full = super::scaled_tiled_preview_frame(
            RectI { x: 10, y: 20, width: 200, height: 100 },
            (80.0, 70.0),
            1.0,
        );
        assert_eq!(full.width, 200);
        assert_eq!(full.height, 100);
        assert_eq!(full.x, (80.0_f64 - 200.0 / 2.0).round() as i32);
        assert_eq!(full.y, (70.0_f64 - 100.0 / 2.0).round() as i32);
    }

    #[test]
    fn tiled_drag_threshold_uses_euclidean_distance() {
        assert!(!super::tiled_drag_threshold_reached((0.0, 0.0), (3.0, 4.0), 5));
        assert!(super::tiled_drag_threshold_reached((0.0, 0.0), (3.0, 4.0), 4));
        assert!(super::tiled_drag_threshold_reached((10.0, 10.0), (10.0, 21.0), 10));
    }

    #[test]
    fn interactive_grab_ends_when_its_window_is_destroyed() {
        let mut state = state_for_tests();
        let (_client, mut dispatcher) = crate::test_support::test_client_and_dispatcher(1);
        let root_object = crate::test_support::insert_root_surface(&mut state, 71);
        let root = crate::test_support::resolved_wl_surface(&state, root_object);
        let window = crate::test_support::insert_window(&mut state, root);
        let geometry = crate::root_geometry::WindowTargetGeometry {
            root_pos: (0, 0),
            resize_size: (10, 10),
            target_rect: RectI { x: 0, y: 0, width: 10, height: 10 },
            binding_rect: RectI { x: 0, y: 0, width: 10, height: 10 },
        };
        state.seats.seat0.pointer_interactive_grab = Some(super::ActiveGrabState::Move {
            window,
            root_surface: root,
            initial_pointer_pos: (0.0, 0.0),
            initial_geometry: geometry,
        });
        state.destroy_window(window);

        assert!(super::apply_pointer_interactive_grab(
            &mut state,
            &mut dispatcher,
            crate::seats::SeatId::SEAT0
        ));
        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
    }

    #[test]
    fn tiled_drag_preview_follows_the_pointer_past_the_output() {
        let size = (40, 20);
        assert_eq!(super::preview_root_for_pointer((1000.0, 1000.0), size, (0, 0)), (980, 990));
        assert_eq!(super::preview_root_for_pointer((0.0, 0.0), size, (0, 0)), (-20, -10));
        assert_eq!(super::preview_root_for_pointer((1000.0, 1000.0), size, (2, 3)), (978, 987));
        assert_eq!(super::preview_root_for_pointer((50.0, 50.0), (200, 200), (0, 0)), (-50, -50));
    }

    #[test]
    fn maximized_window_blocks_move_and_resize_grabs() {
        use crate::{
            input::{
                InteractionIntent, WindowRoleSnapshot, WindowSnapshot,
                POINTER_INTERACTION_START_OPTIONS,
            },
            protocol_generated::{
                xdg_toplevel::ResizeEdge, XdgSurfaceId, XdgToplevelId, XdgWmBaseId,
            },
            root_geometry::WindowTargetGeometry,
            state::{BackendOutputRef, DrmId, ObjectId},
            test_support::test_output_with_crtc_name,
            wayland_objects::{
                wl_surface::Role,
                xdg_surface::{
                    xdg_toplevel::{
                        InteractiveSizeConstraints, ToplevelDecorationMode, XdgToplevel,
                    },
                    XdgSurface,
                },
            },
        };

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 800, 600));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let (mut client, mut dispatcher) = crate::test_support::test_client_and_dispatcher(32);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (root, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(210), client.client_id(), 6),
        );
        let root_oid = root.object_id();
        {
            let wl = state
                .objects
                .try_ref_object_mut::<WlSurface>(root_oid)
                .unwrap();
            assert!(wl
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .is_ok());
            wl.test_map(ObjectId::from(1usize), 0, 0, 800, 600);
        }
        state.register_root_surface(root);
        let (xdg, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(211),
                Resolved::new(client.client_id(), XdgWmBaseId::from(1u32), ObjectId::from(1usize)),
                root,
                7,
            ),
        );
        state
            .objects
            .try_ref_object_mut::<WlSurface>(root_oid)
            .unwrap()
            .set_xdg_surface_impl(xdg);
        let window = state.allocate_window_id();
        let (toplevel, _) = client
            .insert_object(&mut state, XdgToplevel::new(XdgToplevelId::from(212), xdg, 7, window));
        state.insert_window(window, root, toplevel.object_id());
        state.assign_root_surface_to_workspace(root, workspace_id);
        state.confirm_window_mapped(window);
        state.relayout_dirty_workspaces();
        assert!(state.set_window_maximized(window, true));

        let seat = crate::seats::SeatId::SEAT0;
        let target = WindowSnapshot {
            root_surface: root,
            role: WindowRoleSnapshot::Toplevel {
                window,
                size_constraints: InteractiveSizeConstraints::default(),
                is_maximized: true,
                is_fullscreen: false,
                decoration_mode: ToplevelDecorationMode::ServerSide,
            },
            geometry: WindowTargetGeometry {
                root_pos: (0, 0),
                resize_size: (800, 600),
                target_rect: RectI { x: 0, y: 0, width: 800, height: 600 },
                binding_rect: RectI { x: 0, y: 0, width: 800, height: 600 },
            },
        };

        assert!(!super::apply_interaction_intent(
            &mut state,
            &mut dispatcher,
            seat,
            InteractionIntent::StartMove(target),
            POINTER_INTERACTION_START_OPTIONS,
        ));
        assert!(state.seats[seat].pointer_interactive_grab.is_none());

        assert!(!super::apply_interaction_intent(
            &mut state,
            &mut dispatcher,
            seat,
            InteractionIntent::StartResize(target, ResizeEdge::BottomRight as u32),
            POINTER_INTERACTION_START_OPTIONS,
        ));
        assert!(state.seats[seat].pointer_interactive_grab.is_none());
    }

    #[test]
    fn monocle_blocks_tiled_move_and_resize_but_allows_floating_move() {
        use crate::{
            input::{
                InteractionIntent, WindowRoleSnapshot, WindowSnapshot,
                POINTER_INTERACTION_START_OPTIONS,
            },
            protocol_generated::{
                xdg_toplevel::ResizeEdge, XdgSurfaceId, XdgToplevelId, XdgWmBaseId,
            },
            root_geometry::WindowTargetGeometry,
            state::{BackendOutputRef, DrmId, ObjectId},
            test_support::test_output_with_crtc_name,
            wayland_objects::{
                wl_surface::Role,
                xdg_surface::{
                    xdg_toplevel::{
                        InteractiveSizeConstraints, ToplevelDecorationMode, XdgToplevel,
                    },
                    XdgSurface,
                },
            },
        };

        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let output_id = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 800, 600));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let (mut client, mut dispatcher) = crate::test_support::test_client_and_dispatcher(32);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let mut insert_mapped = |base_id: u32| {
            let (root, _) = client.insert_object(
                &mut state,
                WlSurface::new(WlSurfaceId::from(base_id), client.client_id(), 6),
            );
            let root_oid = root.object_id();
            {
                let wl = state
                    .objects
                    .try_ref_object_mut::<WlSurface>(root_oid)
                    .unwrap();
                assert!(wl
                    .set_role(Role::XdgSurface, &mut client_dispatcher)
                    .is_ok());
                wl.test_map(ObjectId::from(1usize), 0, 0, 400, 300);
            }
            state.register_root_surface(root);
            let (xdg, _) = client.insert_object(
                &mut state,
                XdgSurface::new(
                    XdgSurfaceId::from(base_id + 1),
                    Resolved::new(
                        client.client_id(),
                        XdgWmBaseId::from(1u32),
                        ObjectId::from(1usize),
                    ),
                    root,
                    7,
                ),
            );
            state
                .objects
                .try_ref_object_mut::<WlSurface>(root_oid)
                .unwrap()
                .set_xdg_surface_impl(xdg);
            let window = state.allocate_window_id();
            let (toplevel, _) = client.insert_object(
                &mut state,
                XdgToplevel::new(XdgToplevelId::from(base_id + 2), xdg, 7, window),
            );
            state.insert_window(window, root, toplevel.object_id());
            state.assign_root_surface_to_workspace(root, workspace_id);
            state.confirm_window_mapped(window);
            state.relayout_dirty_workspaces();
            (root, window)
        };

        let (root_tiled, win_tiled) = insert_mapped(210);
        let (root_float, win_float) = insert_mapped(220);
        assert!(state.set_window_floating(win_float, true));
        state.relayout_dirty_workspaces();

        {
            let layout = &mut state.workspaces.try_get_mut(workspace_id).unwrap().layout;
            assert!(layout.set_monocle(true));
            assert!(layout.set_monocle_window(Some(win_tiled)));
        }

        let seat = crate::seats::SeatId::SEAT0;
        let geometry = WindowTargetGeometry {
            root_pos: (0, 0),
            resize_size: (800, 600),
            target_rect: RectI { x: 0, y: 0, width: 800, height: 600 },
            binding_rect: RectI { x: 0, y: 0, width: 800, height: 600 },
        };
        let tiled_target = WindowSnapshot {
            root_surface: root_tiled,
            role: WindowRoleSnapshot::Toplevel {
                window: win_tiled,
                size_constraints: InteractiveSizeConstraints::default(),
                is_maximized: false,
                is_fullscreen: false,
                decoration_mode: ToplevelDecorationMode::ServerSide,
            },
            geometry,
        };
        let float_target = WindowSnapshot {
            root_surface: root_float,
            role: WindowRoleSnapshot::Toplevel {
                window: win_float,
                size_constraints: InteractiveSizeConstraints::default(),
                is_maximized: false,
                is_fullscreen: false,
                decoration_mode: ToplevelDecorationMode::ServerSide,
            },
            geometry,
        };

        assert!(!super::apply_interaction_intent(
            &mut state,
            &mut dispatcher,
            seat,
            InteractionIntent::StartMove(tiled_target),
            POINTER_INTERACTION_START_OPTIONS,
        ));
        assert!(state.seats[seat].pointer_interactive_grab.is_none());

        assert!(!super::apply_interaction_intent(
            &mut state,
            &mut dispatcher,
            seat,
            InteractionIntent::StartResize(tiled_target, ResizeEdge::BottomRight as u32),
            POINTER_INTERACTION_START_OPTIONS,
        ));
        assert!(state.seats[seat].pointer_interactive_grab.is_none());

        assert!(super::apply_interaction_intent(
            &mut state,
            &mut dispatcher,
            seat,
            InteractionIntent::StartMove(float_target),
            POINTER_INTERACTION_START_OPTIONS,
        ));
        assert!(state.seats[seat].pointer_interactive_grab.is_some());
    }
}
