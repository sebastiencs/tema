//! One `zwlr_foreign_toplevel_handle_v1`.
//!
//! The initial burst is title, app id, `output_enter` for each `wl_output` the client has bound,
//! the state array, `parent` on version 3, then one `done`. Later changes send the changed events
//! and one `done`. `closed` is the last event. `set_maximized` and `set_minimized`
//! are ignored. `activate` shows the window's workspace and focuses it. `close`
//! asks the toplevel to quit. `set_fullscreen` fullscreens it on its current workspace.

use crate::{
    capture::ToplevelKey,
    clients::{Client, ClientDispatcher, ClientManagerAction, EventWriter, RawRequest, Resolved},
    drm::{request_active_output, request_outputs, request_outputs_for_rect},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwlr_foreign_toplevel_handle_v1, WaylandId, WlOutputId, WlSurfaceId,
        ZwlrForeignToplevelHandleV1Id, ZwlrForeignToplevelManagerV1Id,
    },
    seat::{resolve_activation_target, set_keyboard_focus_from_surface},
    seats::SeatId,
    state::State,
    wayland_objects::wl_display::WlDisplay,
    window::Toplevel,
};

/// `fullscreen` was added to the state enum in version 2, with `set_fullscreen`.
const FULLSCREEN_STATE_SINCE: u32 = zwlr_foreign_toplevel_handle_v1::SET_FULLSCREEN_SINCE;

#[derive(Debug)]
pub struct ZwlrForeignToplevelHandleV1 {
    id: ZwlrForeignToplevelHandleV1Id,
    key: ToplevelKey,
    version: u32,
    manager: Resolved<ZwlrForeignToplevelManagerV1Id>,
    closed: bool,
}

impl ZwlrForeignToplevelHandleV1 {
    pub(crate) fn new(
        id: ZwlrForeignToplevelHandleV1Id,
        key: ToplevelKey,
        version: u32,
        manager: Resolved<ZwlrForeignToplevelManagerV1Id>,
    ) -> Self {
        Self { id, key, version, manager, closed: false }
    }

    pub(crate) fn key(&self) -> ToplevelKey {
        self.key
    }

    pub(crate) fn version(&self) -> u32 {
        self.version
    }

    pub(crate) fn manager(&self) -> Resolved<ZwlrForeignToplevelManagerV1Id> {
        self.manager
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }

    pub(crate) fn state_values(
        version: u32,
        activated: bool,
        maximized: bool,
        fullscreen: bool,
    ) -> Vec<u32> {
        let mut states = Vec::new();
        if maximized {
            states.push(zwlr_foreign_toplevel_handle_v1::State::Maximized as u32);
        }
        if activated {
            states.push(zwlr_foreign_toplevel_handle_v1::State::Activated as u32);
        }
        if version >= FULLSCREEN_STATE_SINCE && fullscreen {
            states.push(zwlr_foreign_toplevel_handle_v1::State::Fullscreen as u32);
        }
        states
    }

    pub(crate) fn send_title(&self, title: &str, dispatcher: &mut ClientDispatcher) {
        self.send_event(
            zwlr_foreign_toplevel_handle_v1::Event::Title { title: title.to_string() },
            dispatcher,
        );
    }

    pub(crate) fn send_app_id(&self, app_id: &str, dispatcher: &mut ClientDispatcher) {
        self.send_event(
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id: app_id.to_string() },
            dispatcher,
        );
    }

    pub(crate) fn send_output_enter(&self, output: WlOutputId, dispatcher: &mut ClientDispatcher) {
        self.send_event(zwlr_foreign_toplevel_handle_v1::Event::OutputEnter { output }, dispatcher);
    }

    pub(crate) fn send_output_leave(&self, output: WlOutputId, dispatcher: &mut ClientDispatcher) {
        self.send_event(zwlr_foreign_toplevel_handle_v1::Event::OutputLeave { output }, dispatcher);
    }

    pub(crate) fn send_state(&self, state: Vec<u32>, dispatcher: &mut ClientDispatcher) {
        self.send_event(
            zwlr_foreign_toplevel_handle_v1::Event::State {
                state: crate::protocol_generated::Array::from_u32s(&state),
            },
            dispatcher,
        );
    }

    pub(crate) fn send_parent(
        &self,
        parent: ZwlrForeignToplevelHandleV1Id,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(zwlr_foreign_toplevel_handle_v1::Event::Parent { parent }, dispatcher);
    }

    pub(crate) fn send_done(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(zwlr_foreign_toplevel_handle_v1::Event::Done, dispatcher);
    }

    pub(crate) fn send_closed(&mut self, dispatcher: &mut ClientDispatcher) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.send_event(zwlr_foreign_toplevel_handle_v1::Event::Closed, dispatcher);
    }

    fn delete_self(
        id: Resolved<ZwlrForeignToplevelHandleV1Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        state.capture.forget_wlr_handle(id);
        client.delete_id(&WlDisplay::default(), state, dispatcher, id.wayland_id().into());
    }

    fn activate(
        key: ToplevelKey,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: SeatId,
    ) {
        // A dead seat activates nothing.
        if !state.seats.contains(seat) {
            return;
        }
        let Some(root) = crate::capture::root_surface_for_toplevel_key(state, key) else {
            return;
        };
        if let Some(workspace_id) = state.root_surface_workspace(root) {
            if state.activate_workspace(workspace_id) {
                crate::input::pointer_lock::release_pointer_capture(state, dispatcher, seat);
                let opened = state.relayout_dirty_workspaces();
                if !opened.is_empty() {
                    crate::drm::kick_visual_animation_pump(dispatcher);
                }
                let outputs = state.workspace_output_ids(workspace_id);
                state.schedule_workspace_publish(dispatcher, outputs);
            }
        }
        let Some(focus) = resolve_activation_target(state, root) else {
            return;
        };
        let raised = state
            .window_for_root(focus.surface)
            .is_some_and(|window| state.raise_window(window));
        if !raised && !state.raise_root_surface(focus.surface) {
            return;
        }
        set_keyboard_focus_from_surface(state, dispatcher, seat, Some(focus));
        if let Some(bounds) = state
            .root_surface_for_surface(focus.surface)
            .and_then(|root_surface| state.root_surface_surface_bounds_global(root_surface))
        {
            request_outputs_for_rect(state, bounds, dispatcher);
        } else {
            request_active_output(state, dispatcher);
        }
    }

    fn close(key: ToplevelKey, state: &mut State, dispatcher: &mut ClientDispatcher) {
        let Some(root) = crate::capture::root_surface_for_toplevel_key(state, key) else {
            return;
        };
        if let Some(window) = state.window_for_root(root) {
            let _ = state.request_window_close(window, dispatcher);
        }
    }

    fn fullscreen(
        key: ToplevelKey,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        fullscreen: bool,
    ) {
        let Some(root) = crate::capture::root_surface_for_toplevel_key(state, key) else {
            return;
        };
        let Some(window) = state.window_for_root(root) else {
            return;
        };
        if let Some(toplevel) = state.toplevel_mut(window) {
            toplevel.set_requested_fullscreen(fullscreen);
        }
        let affected_outputs = state
            .managed_window_state(window)
            .map(|managed| state.workspace_output_ids(managed.workspace_id))
            .unwrap_or_default();
        if state.set_window_fullscreen(window, fullscreen) {
            if !affected_outputs.is_empty() {
                request_outputs(state, affected_outputs.into_iter(), dispatcher);
            }
            for seat in state.seats.ids() {
                crate::input::focus::refresh_pointer_focus_only(state, dispatcher, seat);
            }
            state.schedule_workspace_reconcile(dispatcher);
            if fullscreen {
                for seat in state.seats.ids() {
                    crate::input::focus::focus_fullscreen_window(state, dispatcher, seat, window);
                }
            }
        }
    }

    fn validate_rectangle(
        id: Resolved<ZwlrForeignToplevelHandleV1Id>,
        client: &mut Client,
        state: &State,
        dispatcher: &mut ClientDispatcher,
        surface: WlSurfaceId,
        width: i32,
        height: i32,
    ) -> bool {
        if width < 0 || height < 0 {
            client.protocol_violation_disconnect(
                dispatcher,
                id.wayland_id().into(),
                zwlr_foreign_toplevel_handle_v1::Error::InvalidRectangle as u32,
                "set_rectangle width and height must be non-negative",
            );
            return false;
        }
        client
            .resolve_or_disconnect(surface, state, dispatcher)
            .is_ok()
    }
}

impl WaylandObject for ZwlrForeignToplevelHandleV1 {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwlr_foreign_toplevel_handle_v1::Request::*;
        let request = client.parse::<Self>(req, dispatcher)?;
        let (closed, key) = {
            let handle = this.rref(state);
            (handle.closed, handle.key)
        };
        if closed && !matches!(request, Destroy) {
            return Ok(());
        }
        match request {
            Destroy => Self::delete_self(this, client, state, dispatcher),
            // Sway ignores foreign maximize. Minimize has no compositor state.
            // set_rectangle is checked and then discarded.
            SetMaximized | UnsetMaximized | SetMinimized | UnsetMinimized => {}
            Activate { seat } => {
                let Ok(seat) = client.resolve_or_disconnect(seat, state, dispatcher) else {
                    return Ok(());
                };
                let seat = seat
                    .try_ref(state)
                    .map(|seat| seat.seat())
                    .unwrap_or(SeatId::TOMBSTONE);
                Self::activate(key, state, dispatcher, seat);
            }
            Close => Self::close(key, state, dispatcher),
            SetRectangle { surface, x: _, y: _, width, height } => {
                if !Self::validate_rectangle(
                    this, client, state, dispatcher, surface, width, height,
                ) {
                    return Ok(());
                }
            }
            SetFullscreen { output } => {
                let output_id: u32 = output.into();
                if output_id != 0
                    && client
                        .resolve_or_disconnect(output, state, dispatcher)
                        .is_err()
                {
                    return Ok(());
                }
                Self::fullscreen(key, state, dispatcher, true);
            }
            UnsetFullscreen => Self::fullscreen(key, state, dispatcher, false),
        }
        Ok(())
    }

    fn on_client_disconnect(
        id: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        state.capture.forget_wlr_handle(id);
    }
}

crate::object::impl_object_for_wayland!(ZwlrForeignToplevelHandleV1);
