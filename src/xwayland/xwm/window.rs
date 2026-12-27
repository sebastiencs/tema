//! One X window and the events that create, map, move, and destroy it.
//!
//! A window stays unmapped until `MapNotify`. Until tema manages it, a
//! `ConfigureRequest` is forwarded to X as asked and kept in `pending`, which
//! `MapRequest` applies again. Every other request is answered with a
//! synthetic `ConfigureNotify` or a resize of the floating window.
//!
//! A paired, mapped window becomes a tema window once its first property batch
//! has arrived. The layout owns that window's root position. An
//! override-redirect window stays unmanaged: its geometry stays in X pixels,
//! and the surface position and damage are the logical conversion.

use std::time::{Duration, Instant};

use crate::{
    clients::Resolved,
    drm::request_outputs_for_rect,
    protocol_generated::WlSurfaceId,
    region::RectI,
    runner::{Dispatcher, Redispatcher},
    state::ObjectId,
    window::{Toplevel, WindowId},
    x11::{
        change_property_atoms, change_property_u32s, event_bytes, Alarm, Atom, Atoms,
        ChangeWindowAttributes, ChangeWindowAttributesAux, ClientIdMask, ClientIdSpec,
        ClientMessage, ClientMessageData, ConfigWindow, ConfigureNotify, ConfigureRequest,
        ConfigureWindow, ConfigureWindowAux, Counter, CreateNotify, DestroyNotify, Event,
        EventMask, Int64, KillClient, MapNotify, MapRequest, MapWindow, ResQueryClientIds,
        ResQueryClientIdsReply, SendEvent, StackMode, SyncAlarmNotify, SyncChangeAlarm,
        SyncChangeAlarmAux, SyncCreateAlarm, SyncCreateAlarmAux, SyncDestroyAlarm, Testtype,
        UnmapNotify, Valuetype, Window, XReplyError,
    },
    State,
};

use super::{
    super::{surfaces::SurfaceSerials, SurfaceEvent},
    props, timer,
    toplevel::XToplevel,
    Wm, WmCtx, WmEvent, WmFailure, WmPhase, Xwayland, XwaylandAction,
};

impl PartialOrd for Window {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Window {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

pub(super) const NORMAL: u32 = 1;
const ICONIC: u32 = 3;
const WITHDRAWN: u32 = 0;
const NET_WM_STATE_REMOVE: u32 = 0;
const NET_WM_STATE_ADD: u32 = 1;
const NET_WM_STATE_TOGGLE: u32 = 2;
pub(super) const XWAYLAND_RESIZE_CONFIGURE_TIMEOUT: Duration = Duration::from_millis(50);
pub(super) const XWAYLAND_POST_SYNC_COMMIT_TIMEOUT: Duration = Duration::from_millis(8);

/// ICCCM `WM_NORMAL_HINTS` flags & indices used to snap floating X11 resizes to size increments.
const HINT_FLAGS: usize = 0;
const P_MIN_SIZE: u32 = 1 << 4;
const P_MAX_SIZE: u32 = 1 << 5;
const P_RESIZE_INC: u32 = 1 << 6;
const P_BASE_SIZE: u32 = 1 << 8;
const HINT_MIN_WIDTH: usize = 5;
const HINT_MIN_HEIGHT: usize = 6;
const HINT_MAX_WIDTH: usize = 7;
const HINT_MAX_HEIGHT: usize = 8;
const HINT_WIDTH_INC: usize = 9;
const HINT_HEIGHT_INC: usize = 10;
const HINT_BASE_WIDTH: usize = 15;
const HINT_BASE_HEIGHT: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResizeWait {
    /// Non-XSync interactive resize throttle (50 ms fallback).
    Throttle(Instant),
    /// Waiting for Xwayland's `BlockHandler` to commit after `_XWAYLAND_ALLOW_COMMITS = 1` (8 ms fallback).
    PostSyncCommit(Instant),
}

impl ResizeWait {
    fn is_active(self, now: Instant) -> bool {
        match self {
            Self::Throttle(sent_at) => {
                now.saturating_duration_since(sent_at) < XWAYLAND_RESIZE_CONFIGURE_TIMEOUT
            }
            Self::PostSyncCommit(at) => {
                now.saturating_duration_since(at) < XWAYLAND_POST_SYNC_COMMIT_TIMEOUT
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Rect {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl Rect {
    fn from_event(x: i16, y: i16, width: u16, height: u16) -> Self {
        Self {
            x: i32::from(x),
            y: i32::from(y),
            width: u32::from(width),
            height: u32::from(height),
        }
    }

    fn has_size(self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// Tema window created for one managed X window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Managed {
    pub(super) window: WindowId,
    pub(super) object: ObjectId,
    /// Last `ConfigureWindow` rectangle sent to X, in X pixels.
    pub(super) configured: Option<Rect>,
    /// Content size in logical pixels, not X pixels. `None` until placement
    /// clamps the size into the workspace, or an interactive resize stores one.
    pub(super) floating_size: Option<(u32, u32)>,
    pub(super) resize_wait: Option<ResizeWait>,
    pub(super) resize_deferred: bool,
    pub(super) sync_alarm: Option<Alarm>,
    pub(super) sync_value: u64,
    pub(super) sync_pending: Option<u64>,
    pub(super) commits_blocked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presence {
    Hidden,
    Unmanaged,
    Managed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct XWindow {
    pub(super) id: Window,
    pub(super) override_redirect: bool,
    /// Last known geometry, in X pixels.
    pub(super) geometry: Rect,
    /// Geometry the client last asked for while not shown, in X pixels.
    pub(super) pending: Rect,
    pub(super) mapped: bool,
    pub(super) serial: Option<u64>,
    pub(super) surface: Option<Resolved<WlSurfaceId>>,
    pub(super) shown: bool,
    pub(super) props: props::WindowProps,
    pub(super) managed: Option<Managed>,
    pub(super) props_outstanding: usize,
    pub(super) initial_props_requested: bool,
    pub(super) props_loaded: bool,
    /// Client pid from X-Resource. `None` until a reply names one.
    pub(super) pid: Option<u32>,
}

impl Wm {
    pub(super) fn on_core_event(
        &mut self,
        event: Event,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let (check, atoms) = {
            let WmPhase::Ready(ready) = &self.phase else { return Ok(()) };
            (ready.check_window, ready.atoms)
        };
        match event {
            Event::CreateNotify(event) => self.on_create(event, check),
            Event::DestroyNotify(event) => self.forget(event, ctx),
            Event::MapRequest(event) => self.on_map_request(event, atoms),
            Event::MapNotify(event) => self.on_map(event, ctx),
            Event::UnmapNotify(event) => self.on_unmap(event, atoms, ctx),
            Event::ConfigureRequest(event) => self.on_configure_request(event, ctx),
            Event::ConfigureNotify(event) => {
                self.on_configure(event, ctx);
                Ok(())
            }
            Event::ClientMessage(event) => self.on_client_message(event, atoms, ctx),
            Event::PropertyNotify(event) => self.on_property_notify(event, ctx),
            Event::FocusIn(event) => self.on_focus_in(event, ctx),
            Event::XFixesSelectionNotify(event) => self.on_selection_owner(event, ctx),
            Event::SelectionNotify(event) => self.on_selection_notify(event, ctx),
            Event::SelectionClear(event) => self.on_selection_clear(event, ctx),
            Event::SelectionRequest(event) => self.on_selection_request(event, ctx),
            Event::SyncAlarmNotify(event) => self.on_sync_alarm_notify(event, ctx),
            _ => Ok(()),
        }
    }

    pub(in crate::xwayland) fn on_surface_event(
        &mut self,
        event: &SurfaceEvent,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let outcome = match *event {
            SurfaceEvent::SerialAssigned { serial, surface } => {
                if let Some(&window) = self.by_serial.get(&serial) {
                    self.pair(window, surface, serial, ctx)
                } else {
                    Ok(())
                }
            }
            SurfaceEvent::Committed { surface } => {
                let id = self
                    .windows
                    .iter()
                    .find_map(|(&id, window)| (window.surface == Some(surface)).then_some(id));
                if let Some(id) = id {
                    let should_reconfigure = self
                        .windows
                        .get_mut(&id)
                        .and_then(|window| window.managed.as_mut())
                        .is_some_and(|managed| {
                            if managed.sync_pending.is_some() {
                                false
                            } else if managed.resize_wait.is_some() {
                                managed.resize_wait = None;
                                std::mem::take(&mut managed.resize_deferred)
                            } else {
                                false
                            }
                        });
                    if should_reconfigure {
                        self.reconfigure_window(id, ctx)?;
                    }
                }
                Ok(())
            }
            SurfaceEvent::Destroyed { serial, surface } => {
                if let Some(&window) = self.by_serial.get(&serial) {
                    let paired = self
                        .windows
                        .get(&window)
                        .is_some_and(|window| window.surface == Some(surface));
                    if paired {
                        self.unpair(window, ctx);
                    }
                }
                Ok(())
            }
        };
        self.io.flush(&mut self.conn, ctx.dispatcher);
        outcome
    }

    fn on_create(&mut self, event: CreateNotify, check: Window) -> Result<(), WmFailure> {
        if event.window == check
            || self.selection_window(event.window)
            || self.windows.contains_key(&event.window)
        {
            return Ok(());
        }
        let rect = Rect::from_event(event.x, event.y, event.width, event.height);
        self.windows.insert(
            event.window,
            XWindow {
                id: event.window,
                override_redirect: event.override_redirect != 0,
                geometry: rect,
                pending: rect,
                mapped: false,
                serial: None,
                surface: None,
                shown: false,
                props: props::WindowProps::default(),
                managed: None,
                props_outstanding: 0,
                initial_props_requested: false,
                props_loaded: false,
                pid: None,
            },
        );
        self.send_request(&ChangeWindowAttributes {
            window: event.window,
            value_list: ChangeWindowAttributesAux::default()
                .event_mask(EventMask::PropertyChange.union(EventMask::FocusChange)),
        })
    }

    fn forget(&mut self, event: DestroyNotify, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure> {
        self.drop_outgoing_requestor(event.window, ctx)?;
        let dropped_map = remove_window(&mut self.map_order, event.window);
        let dropped_stack = remove_window(&mut self.stack, event.window);
        let focused = self.focus == Some(event.window);
        let _ = self.reset_sync_state(event.window, false, ctx.dispatcher);
        let Some(window) = self.windows.remove(&event.window) else { return Ok(()) };
        if focused {
            self.focus = None;
        }
        if let Some(serial) = window.serial {
            if self.by_serial.get(&serial) == Some(&event.window) {
                self.by_serial.remove(&serial);
            }
        }
        let managed = window.managed;
        let close = window
            .surface
            .and_then(|root| crate::input::focus::focused_window_close(ctx.state, root));
        if let Some(managed) = managed {
            crate::capture::unmap_window(ctx.state, ctx.dispatcher, managed.window);
            ctx.state.destroy_window(managed.window);
            ctx.state.remove_object(managed.object);
        }
        if let Some(close) = close {
            crate::input::focus::refocus_after_focused_window_unmap(
                ctx.state,
                ctx.dispatcher,
                close,
            );
        } else if window.shown && managed.is_none() {
            release_unmanaged_keyboard_focus(window.surface, ctx);
        }
        if window.shown || managed.is_some() {
            hide(window.surface, window.geometry, ctx);
        }
        let atoms = self.ready_atoms();
        if dropped_map {
            if let Some(atoms) = atoms {
                self.write_client_list(atoms)?;
            }
        }
        if dropped_stack {
            if let Some(atoms) = atoms {
                self.write_stacking_list(atoms)?;
            }
        }
        if focused {
            self.release_x_focus()?;
        }
        Ok(())
    }

    fn on_client_message(
        &mut self,
        event: ClientMessage,
        atoms: Atoms,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        if event.format != 32 {
            return Ok(());
        }
        let root = match &self.phase {
            WmPhase::Ready(ready) => ready.root,
            _ => return Ok(()),
        };
        if event.window == root && event.r#type == atoms.WM_PROTOCOLS {
            let data32 = event.data.data32();
            if data32[0] == atoms._NET_WM_PING.0 {
                if let Some(window_id) = self.managed_window(Some(Window(data32[2]))) {
                    crate::anr::on_xwayland_pong(ctx.state, window_id, data32[1], ctx.dispatcher);
                }
            }
            return Ok(());
        }
        if !self.windows.contains_key(&event.window) {
            return Ok(());
        }
        if event.r#type == atoms.WL_SURFACE_SERIAL {
            self.on_serial(event, atoms.WL_SURFACE_SERIAL, ctx)
        } else if event.r#type == atoms._NET_WM_STATE {
            self.on_net_wm_state(event, atoms, ctx)
        } else if event.r#type == atoms.WM_CHANGE_STATE {
            self.on_wm_change_state(event, atoms, ctx)
        } else if event.r#type == atoms._NET_ACTIVE_WINDOW {
            self.on_net_active_window(event.window, ctx)
        } else {
            Ok(())
        }
    }

    fn on_net_wm_state(
        &mut self,
        event: ClientMessage,
        atoms: Atoms,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let words = event.data.data32();
        if !matches!(words[0], NET_WM_STATE_REMOVE | NET_WM_STATE_ADD | NET_WM_STATE_TOGGLE) {
            return Ok(());
        }
        let Some(mut props) = self
            .windows
            .get(&event.window)
            .map(|window| window.props.clone())
        else {
            return Ok(());
        };
        let was_fullscreen = props.fullscreen;
        let was_hidden = props.hidden;
        let mut changed = false;
        for word in [words[1], words[2]] {
            if apply_net_state(&mut props, &atoms, Atom(word), words[0]) {
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        let fullscreen = props.fullscreen;
        let rising = !was_hidden && props.hidden;
        if rising {
            props.hidden = was_hidden;
        }
        if let Some(window) = self.windows.get_mut(&event.window) {
            window.props = props;
        }
        if fullscreen != was_fullscreen {
            if let Some(window_id) = self.managed_window(Some(event.window)) {
                ctx.state.set_window_fullscreen(window_id, fullscreen);
                ctx.state.schedule_workspace_reconcile(ctx.dispatcher);
            }
        }
        if rising {
            self.request_iconify(event.window, atoms, ctx)?;
        }
        self.refresh_managed(event.window, ctx);
        self.write_net_wm_state(event.window, atoms)
    }

    fn on_wm_change_state(
        &mut self,
        event: ClientMessage,
        atoms: Atoms,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        match event.data.data32()[0] {
            ICONIC => self.request_iconify(event.window, atoms, ctx),
            NORMAL => {
                if let Some(window) = self.windows.get_mut(&event.window) {
                    window.props.hidden = false;
                }
                self.write_state(event.window, atoms.WM_STATE, NORMAL)?;
                self.write_net_wm_state(event.window, atoms)
            }
            _ => Ok(()),
        }
    }

    fn request_iconify(
        &mut self,
        id: Window,
        atoms: Atoms,
        ctx: &WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let iconic = !self.focus_is_root(id, ctx);
        if let Some(window) = self.windows.get_mut(&id) {
            window.props.hidden = iconic;
        }
        self.write_state(id, atoms.WM_STATE, if iconic { ICONIC } else { NORMAL })?;
        self.write_net_wm_state(id, atoms)
    }

    fn focus_is_root(&self, id: Window, ctx: &WmCtx<'_>) -> bool {
        let Some(root) = self.windows.get(&id).and_then(|window| window.surface) else {
            return false;
        };
        let Some(focus) = ctx.state.seats.seat0.keyboard_focus.as_ref() else { return false };
        ctx.state.root_surface_for_surface(focus.surface) == Some(root)
    }

    pub(super) fn write_net_wm_state(&mut self, id: Window, atoms: Atoms) -> Result<(), WmFailure> {
        let Some(props) = self.windows.get(&id).map(|window| window.props.clone()) else {
            return Ok(());
        };
        let mut state = props::net_wm_state(&props, &atoms);
        if self.focus == Some(id) {
            state.push(atoms._NET_WM_STATE_FOCUSED);
        }
        let change = change_property_atoms(id, atoms._NET_WM_STATE, atoms.ATOM, &state);
        self.send_request(&change.request())
    }

    fn on_serial(
        &mut self,
        event: ClientMessage,
        serial_atom: Atom,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        if event.format != 32 || event.r#type != serial_atom {
            return Ok(());
        }
        if !self.windows.contains_key(&event.window) {
            return Ok(());
        }
        let words = event.data.data32();
        let serial = u64::from(words[0]) | (u64::from(words[1]) << 32);
        if serial <= self.last_serial {
            log::debug!("ignoring WL_SURFACE_SERIAL {serial} on {:?}", event.window);
            return Ok(());
        }
        self.last_serial = serial;
        if let Some(previous) = self
            .windows
            .get(&event.window)
            .and_then(|window| window.serial)
        {
            self.by_serial.remove(&previous);
        }
        self.unpair(event.window, ctx);
        if let Some(window) = self.windows.get_mut(&event.window) {
            window.serial = Some(serial);
        }
        self.by_serial.insert(serial, event.window);
        if let Some(surface) = ctx.surfaces.get(serial) {
            self.pair(event.window, surface, serial, ctx)?;
        }
        Ok(())
    }

    fn pair(
        &mut self,
        id: Window,
        surface: Resolved<WlSurfaceId>,
        serial: u64,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let matches = surface.try_ref(ctx.state).is_some_and(|wl_surface| {
            wl_surface.has_xwayland_role() && wl_surface.xwayland_serial() == Some(serial)
        });
        if !matches {
            return Ok(());
        }
        let geometry = {
            let Some(window) = self.windows.get_mut(&id) else { return Ok(()) };
            window.surface = Some(surface);
            window.geometry
        };
        log::debug!("X window {id:?} paired with {surface:?}");
        self.sync_presence(id, geometry, None, ctx);
        self.load_properties(id, ctx)?;
        self.query_pid(id, ctx)
    }

    /// Asks X-Resource for this window's client pid. A missing extension sends nothing.
    fn query_pid(&mut self, id: Window, ctx: &WmCtx<'_>) -> Result<(), WmFailure> {
        let WmPhase::Ready(ready) = &self.phase else { return Ok(()) };
        if ready.extensions.res.is_none() {
            return Ok(());
        }
        let run = ctx.run;
        let redispatch = Redispatcher::to::<Xwayland>(move |result| XwaylandAction::Wm {
            run,
            event: WmEvent::ClientPid { window: id, result },
        });
        let spec = ClientIdSpec { client: id.0, mask: ClientIdMask::LocalClientPID };
        match self
            .conn
            .send(&ResQueryClientIds { specs: &[spec] }, redispatch)
        {
            Ok(_) => Ok(()),
            Err(error) => {
                self.phase = WmPhase::Failed;
                Err(WmFailure { reason: error.to_string() })
            }
        }
    }

    pub(super) fn on_client_pid(
        &mut self,
        window: Window,
        result: Result<ResQueryClientIdsReply, XReplyError>,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let Some(tracked) = self.windows.get_mut(&window) else { return Ok(()) };
        tracked.pid = match result {
            Err(_) => None,
            Ok(reply) => reply.ids.into_iter().find_map(|id| {
                if id.spec.mask.contains(ClientIdMask::LocalClientPID) {
                    id.value.first().copied()
                } else {
                    None
                }
            }),
        };
        let pid = tracked.pid;
        if let Some(managed) = tracked.managed {
            if let Some(toplevel) = ctx
                .state
                .objects
                .try_get_mut(managed.object)
                .and_then(|object| object.downcast_mut::<XToplevel>())
            {
                toplevel.set_pid(pid);
            }
        }
        Ok(())
    }

    fn unpair(&mut self, id: Window, ctx: &mut WmCtx<'_>) {
        let Some(geometry) = self.windows.get(&id).map(|window| window.geometry) else { return };
        let detached = self
            .windows
            .get_mut(&id)
            .and_then(|window| window.surface.take());
        self.sync_presence(id, geometry, detached, ctx);
    }

    fn on_map_request(&mut self, event: MapRequest, atoms: Atoms) -> Result<(), WmFailure> {
        let Some(window) = self.windows.get(&event.window) else { return Ok(()) };
        let pending = window.pending;
        let state = props::net_wm_state(&window.props, &atoms);
        let net_wm_state =
            change_property_atoms(event.window, atoms._NET_WM_STATE, atoms.ATOM, &state);
        self.write_state(event.window, atoms.WM_STATE, NORMAL)?;
        // `pending` is the X geometry from CreateNotify or ConfigureRequest.
        // Placement does not rewrite it before map, so these values stay unscaled.
        if pending.has_size() {
            self.send_request(&ConfigureWindow {
                window: event.window,
                value_list: ConfigureWindowAux::default().x(0).y(0).width(1).height(1),
            })?;
            self.send_request(&ConfigureWindow {
                window: event.window,
                value_list: ConfigureWindowAux::default()
                    .x(pending.x)
                    .y(pending.y)
                    .width(pending.width)
                    .height(pending.height),
            })?;
        }
        self.send_request(&net_wm_state.request())?;
        self.track_map_request(event.window, atoms)?;
        self.send_request(&MapWindow { window: event.window })
    }

    fn on_map(&mut self, event: MapNotify, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure> {
        let geometry = {
            let Some(window) = self.windows.get_mut(&event.window) else { return Ok(()) };
            window.mapped = true;
            window.override_redirect = event.override_redirect != 0;
            window.geometry
        };
        self.sync_presence(event.window, geometry, None, ctx);
        let Some(atoms) = self.ready_atoms() else { return Ok(()) };
        self.restack(event.window, atoms)
    }

    fn on_unmap(
        &mut self,
        event: UnmapNotify,
        atoms: Atoms,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let geometry = {
            let Some(window) = self.windows.get_mut(&event.window) else { return Ok(()) };
            window.mapped = false;
            window.geometry
        };
        self.write_state(event.window, atoms.WM_STATE, WITHDRAWN)?;
        if remove_window(&mut self.map_order, event.window) {
            self.write_client_list(atoms)?;
        }
        self.sync_presence(event.window, geometry, None, ctx);
        Ok(())
    }

    /// Answers a redirected `ConfigureRequest`.
    ///
    /// A window tema does not manage gets what it asked for. A floating
    /// managed window gets the size it asked for, clamped; the compositor
    /// keeps its position. A tiled or fullscreen window keeps its geometry.
    /// ICCCM 4.1.5: a request that leaves the window as it is must still be
    /// answered, with a synthetic `ConfigureNotify`.
    fn on_configure_request(
        &mut self,
        event: ConfigureRequest,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let Some(window) = self.windows.get(&event.window) else { return Ok(()) };
        // X rejects a zero size, so such a value is not part of the request.
        let width = (event.value_mask.contains(ConfigWindow::Width) && event.width > 0)
            .then(|| u32::from(event.width));
        let height = (event.value_mask.contains(ConfigWindow::Height) && event.height > 0)
            .then(|| u32::from(event.height));
        let Some(managed) = window.managed else {
            let before = if window.shown { window.geometry } else { window.pending };
            let mut wanted = before;
            if event.value_mask.contains(ConfigWindow::X) {
                wanted.x = i32::from(event.x);
            }
            if event.value_mask.contains(ConfigWindow::Y) {
                wanted.y = i32::from(event.y);
            }
            wanted.width = width.unwrap_or(wanted.width);
            wanted.height = height.unwrap_or(wanted.height);
            if wanted == before || !wanted.has_size() {
                return self.send_configure_notify(event.window, before);
            }
            if let Some(window) = self.windows.get_mut(&event.window) {
                if !window.shown {
                    window.pending = wanted;
                }
            }
            // The server reports this change with its own ConfigureNotify.
            return self.send_request(&ConfigureWindow {
                window: event.window,
                value_list: ConfigureWindowAux::default()
                    .x(wanted.x)
                    .y(wanted.y)
                    .width(wanted.width)
                    .height(wanted.height),
            });
        };
        let geometry = window.geometry;
        let before = managed.configured;
        let floating = !ctx.state.window_is_tiled(managed.window)
            && !ctx.state.window_is_fullscreen(managed.window)
            && !ctx.state.window_is_maximized(managed.window);
        if floating && (width.is_some() || height.is_some()) {
            if let Some((width, height)) =
                self.requested_floating_size(event.window, width, height, ctx)
            {
                self.resize(event.window, width, height, false, ctx)?;
            }
        }
        let after = self
            .windows
            .get(&event.window)
            .and_then(|window| window.managed)
            .and_then(|managed| managed.configured);
        // A ConfigureWindow that changes the window makes the server send the
        // real notify. Anything else leaves the client waiting for an answer.
        if after != before && after != Some(geometry) {
            return Ok(());
        }
        self.send_configure_notify(event.window, after.unwrap_or(geometry))
    }

    /// Logical content size for a floating window that asked for `width` and
    /// `height` X pixels. A missing value keeps the current one. The result
    /// obeys the window's size hints and fits the usable area of its output,
    /// like the size placement picks.
    fn requested_floating_size(
        &self,
        id: Window,
        width: Option<u32>,
        height: Option<u32>,
        ctx: &WmCtx<'_>,
    ) -> Option<(i32, i32)> {
        let window = self.windows.get(&id)?;
        let managed = window.managed?;
        let surface = window.surface?;
        let scale = ctx.wire_scale();
        let logical = |size: u32| scale.size_to_logical(i32::try_from(size).unwrap_or(i32::MAX));
        let (current_width, current_height) = match managed.floating_size {
            Some((width, height)) => (
                i32::try_from(width).unwrap_or(i32::MAX),
                i32::try_from(height).unwrap_or(i32::MAX),
            ),
            None => (logical(window.geometry.width), logical(window.geometry.height)),
        };
        let width = width.map_or(current_width, logical);
        let height = height.map_or(current_height, logical);
        let (mut width, mut height) = ctx
            .state
            .objects
            .try_get(managed.object)
            .and_then(|object| object.as_toplevel())
            .map_or((width, height), |toplevel| toplevel.size_constraints().clamp(width, height));
        let bounds = ctx
            .state
            .managed_window_state(managed.window)
            .and_then(|managed| usable_bounds(ctx.state, managed.workspace_id));
        if let Some(bounds) = bounds {
            let insets = crate::root_geometry::effective_decoration_insets(ctx.state, surface);
            width = width.min(
                bounds
                    .width
                    .saturating_sub(insets.left)
                    .saturating_sub(insets.right),
            );
            height = height.min(
                bounds
                    .height
                    .saturating_sub(insets.top)
                    .saturating_sub(insets.bottom),
            );
        }
        Some((width.max(1), height.max(1)))
    }

    /// Synthetic `ConfigureNotify` carrying `rect`, the window's geometry in
    /// root coordinates. X windows are children of the root here.
    fn send_configure_notify(&mut self, id: Window, rect: Rect) -> Result<(), WmFailure> {
        let notify = ConfigureNotify {
            send_event: true,
            sequence: 0,
            event: id,
            window: id,
            above_sibling: Window::None,
            x: i16::try_from(rect.x).unwrap_or(if rect.x < 0 { i16::MIN } else { i16::MAX }),
            y: i16::try_from(rect.y).unwrap_or(if rect.y < 0 { i16::MIN } else { i16::MAX }),
            width: u16::try_from(rect.width).unwrap_or(u16::MAX),
            height: u16::try_from(rect.height).unwrap_or(u16::MAX),
            border_width: 0,
            override_redirect: 0,
        };
        let event = event_bytes(|writer| notify.serialize(writer));
        self.send_request(&SendEvent {
            propagate: 0,
            destination: id,
            event_mask: EventMask::StructureNotify,
            event: &event,
        })
    }

    fn on_configure(&mut self, event: ConfigureNotify, ctx: &mut WmCtx<'_>) {
        let previous = {
            let Some(window) = self.windows.get_mut(&event.window) else { return };
            let previous = window.geometry;
            window.override_redirect = event.override_redirect != 0;
            window.geometry = Rect::from_event(event.x, event.y, event.width, event.height);
            if !window.shown {
                window.pending = window.geometry;
            }
            previous
        };
        self.sync_presence(event.window, previous, None, ctx);
    }

    /// The first property batch finished, or one property of a managed window changed.
    pub(super) fn note_property_batch(&mut self, id: Window, finished: bool, ctx: &mut WmCtx<'_>) {
        if finished {
            if let Some(window) = self.windows.get_mut(&id) {
                window.props_loaded = true;
            }
            if let Some(geometry) = self.windows.get(&id).map(|window| window.geometry) {
                self.sync_presence(id, geometry, None, ctx);
            }
        }
        self.refresh_managed(id, ctx);
    }

    /// Drops every tema window this WM created.
    pub(super) fn release_managed(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        let surfaces = SurfaceSerials::default();
        let mut ctx = WmCtx { run: 0, state, dispatcher, surfaces: &surfaces, client: None };
        let leaving = self
            .windows
            .values_mut()
            .filter_map(|window| {
                let managed = window.managed.take()?;
                window.shown = false;
                Some((managed, window.surface, window.geometry))
            })
            .collect::<Vec<_>>();
        let mut workspaces = Vec::new();
        for (managed, surface, geometry) in leaving {
            if let Some(workspace_id) = ctx
                .state
                .managed_window_state(managed.window)
                .map(|managed_window| managed_window.workspace_id)
            {
                if !workspaces.contains(&workspace_id) {
                    workspaces.push(workspace_id);
                }
            }
            let close =
                surface.and_then(|root| crate::input::focus::focused_window_close(ctx.state, root));
            crate::capture::unmap_window(ctx.state, ctx.dispatcher, managed.window);
            ctx.state.destroy_window(managed.window);
            ctx.state.remove_object(managed.object);
            if let Some(close) = close {
                crate::input::focus::refocus_after_focused_window_unmap(
                    ctx.state,
                    ctx.dispatcher,
                    close,
                );
            }
            hide(surface, geometry, &mut ctx);
        }
        for workspace_id in workspaces {
            publish_layout(Some(workspace_id), &mut ctx);
        }
    }

    fn sync_presence(
        &mut self,
        id: Window,
        previous: Rect,
        detached: Option<Resolved<WlSurfaceId>>,
        ctx: &mut WmCtx<'_>,
    ) {
        let Some(window) = self.windows.get(&id) else { return };
        let surface = window.surface.or(detached);
        let geometry = window.geometry;
        let want = wanted(window);
        let have = if window.managed.is_some() {
            Presence::Managed
        } else if window.shown {
            Presence::Unmanaged
        } else {
            Presence::Hidden
        };
        if have == want {
            if have == Presence::Unmanaged && previous != geometry {
                place(surface, geometry, ctx);
                damage(previous, ctx);
                damage(geometry, ctx);
            }
            return;
        }
        if have == Presence::Managed {
            self.leave_managed(id, surface, geometry, ctx);
        } else if have == Presence::Unmanaged {
            release_unmanaged_keyboard_focus(surface, ctx);
            hide(surface, geometry, ctx);
            if let Some(window) = self.windows.get_mut(&id) {
                window.shown = false;
            }
        }
        if previous != geometry && have != Presence::Hidden {
            damage(previous, ctx);
        }
        match want {
            Presence::Managed => self.enter_managed(id, ctx),
            Presence::Unmanaged => self.show_unmanaged(id, surface, geometry, ctx),
            Presence::Hidden => {}
        }
    }

    fn enter_managed(&mut self, id: Window, ctx: &mut WmCtx<'_>) {
        let Some((surface, props, transient, pid)) = self.windows.get(&id).and_then(|window| {
            Some((window.surface?, window.props.clone(), window.props.transient_for, window.pid))
        }) else {
            return;
        };
        let parent = self.managed_window(transient);
        let atoms = self.ready_atoms();
        let window_id = ctx.state.allocate_window_id();
        let mut toplevel = XToplevel::new(window_id, id, ctx.run);
        toplevel.set_pid(pid);
        if let Some(atoms) = atoms {
            toplevel.refresh(&props, parent, &atoms, ctx.wire_scale());
        }
        let app_id = toplevel.app_id().to_string();
        let title = toplevel.title().to_string();
        let object = ctx.state.insert_object(toplevel);
        ctx.state.insert_window(window_id, surface, object);
        reveal(Some(surface), ctx);
        let rule = crate::window_rules::resolve_window_rules(
            &ctx.state.config.window_rules,
            &app_id,
            &title,
        );
        let mut followed_workspace = false;
        if let Some(ws) = rule.workspace {
            let current_ws = ctx
                .state
                .managed_window_state(window_id)
                .map(|m| m.workspace_id);
            if let Some(target_ws) = current_ws.and_then(|cur| {
                crate::window_rules::workspace_id_for_rule_index(ctx.state, cur, ws.index)
            }) {
                ctx.state.assign_window_to_workspace(window_id, target_ws);
                if ws.follow {
                    followed_workspace = crate::window_rules::follow_workspace_for_rule(
                        ctx.state,
                        ctx.dispatcher,
                        target_ws,
                    );
                }
            } else {
                log::debug!("window-rule workspace {} out of bounds for `{app_id}`", ws.index);
            }
        }
        if let Some(layout) = rule.workspace_layout {
            crate::window_rules::apply_workspace_layout_rule(
                ctx.state,
                ctx.dispatcher,
                window_id,
                layout,
            );
        }
        let default_floating = match &self.phase {
            WmPhase::Ready(ready) => props::wants_floating(&props, &ready.atoms),
            _ => false,
        };
        let fullscreen = props.fullscreen;
        if let Some(window) = self.windows.get_mut(&id) {
            window.shown = true;
            window.managed = Some(Managed {
                window: window_id,
                object,
                configured: None,
                floating_size: None,
                resize_wait: None,
                resize_deferred: false,
                sync_alarm: None,
                sync_value: 0,
                sync_pending: None,
                commits_blocked: false,
            });
        }
        match rule.mode {
            Some(crate::window_rules::WindowRuleMode::Fullscreen) => {
                ctx.state.set_window_fullscreen(window_id, true);
            }
            Some(crate::window_rules::WindowRuleMode::Maximized) => {
                if !fullscreen {
                    ctx.state.set_window_maximized(window_id, true);
                } else {
                    ctx.state.set_window_fullscreen(window_id, true);
                }
            }
            Some(crate::window_rules::WindowRuleMode::Floating) => {
                if !fullscreen {
                    ctx.state.set_window_floating(window_id, true);
                    self.place_floating(id, ctx, rule.size, rule.center.unwrap_or(true));
                } else {
                    ctx.state.set_window_fullscreen(window_id, true);
                }
            }
            Some(crate::window_rules::WindowRuleMode::Tiled) => {
                if fullscreen {
                    ctx.state.set_window_fullscreen(window_id, true);
                }
            }
            None => {
                if fullscreen {
                    ctx.state.set_window_fullscreen(window_id, true);
                } else if default_floating {
                    ctx.state.set_window_floating(window_id, true);
                    self.place_floating(id, ctx, rule.size, rule.center.unwrap_or(true));
                }
            }
        }
        self.publish_layout_for(window_id, ctx);
        if surface
            .try_ref(ctx.state)
            .is_some_and(|surface| surface.has_committed_buffer())
        {
            crate::capture::map_window(ctx.state, ctx.dispatcher, window_id);
            crate::capture::sync_layout_shell_state(ctx.state, ctx.dispatcher, window_id);
            crate::capture::sync_activated_from_keyboard_focus(ctx.state, ctx.dispatcher);
        }
        if ctx.state.window_is_mapped(window_id)
            && (followed_workspace
                || crate::wayland_objects::wl_surface::should_focus_new_toplevel_on_map(
                    ctx.state,
                    crate::seats::SeatId::SEAT0,
                    surface,
                ))
        {
            crate::input::set_keyboard_focus(
                ctx.state,
                ctx.dispatcher,
                crate::seats::SeatId::SEAT0,
                Some(crate::input::SurfaceFocus::new(surface)),
            );
        }
        self.refresh_transient_children(id, ctx);
    }

    fn place_floating(
        &mut self,
        id: Window,
        ctx: &mut WmCtx<'_>,
        size_override: Option<(i32, i32)>,
        center: bool,
    ) {
        let Some((surface, geometry, tema_window, transient)) =
            self.windows.get(&id).and_then(|window| {
                Some((
                    window.surface?,
                    window.geometry,
                    window.managed?.window,
                    window.props.transient_for,
                ))
            })
        else {
            return;
        };
        let insets = crate::root_geometry::effective_decoration_insets(ctx.state, surface);
        let scale = ctx.wire_scale();
        let (content_width, content_height) = if let Some((w, h)) = size_override {
            (w, h)
        } else {
            (
                scale.size_to_logical(i32::try_from(geometry.width).unwrap_or(i32::MAX)),
                scale.size_to_logical(i32::try_from(geometry.height).unwrap_or(i32::MAX)),
            )
        };
        let mut frame_width = content_width
            .saturating_add(insets.left)
            .saturating_add(insets.right);
        let mut frame_height = content_height
            .saturating_add(insets.top)
            .saturating_add(insets.bottom);
        let workspace_id = ctx
            .state
            .managed_window_state(tema_window)
            .map(|managed| managed.workspace_id);
        let Some(bounds) =
            workspace_id.and_then(|workspace_id| usable_bounds(ctx.state, workspace_id))
        else {
            return;
        };
        let parent = self
            .managed_window(transient)
            .filter(|parent| parent_shares_workspace(ctx.state, *parent, workspace_id));
        let anchor = parent
            .and_then(|parent| parent_frame(ctx.state, parent))
            .unwrap_or(bounds);
        if frame_width > bounds.width {
            frame_width = bounds.width;
        }
        if frame_height > bounds.height {
            frame_height = bounds.height;
        }
        let (frame_x, frame_y) = if center {
            (
                clamp_origin(
                    anchor.x + (anchor.width - frame_width) / 2,
                    frame_width,
                    bounds.x,
                    bounds.width,
                ),
                clamp_origin(
                    anchor.y + (anchor.height - frame_height) / 2,
                    frame_height,
                    bounds.y,
                    bounds.height,
                ),
            )
        } else {
            (
                clamp_origin(
                    scale.pos_to_logical(geometry.x).saturating_sub(insets.left),
                    frame_width,
                    bounds.x,
                    bounds.width,
                ),
                clamp_origin(
                    scale.pos_to_logical(geometry.y).saturating_sub(insets.top),
                    frame_height,
                    bounds.y,
                    bounds.height,
                ),
            )
        };
        if let Some(wl_surface) = surface.try_ref_mut(ctx.state) {
            wl_surface.set_root_position(
                frame_x.saturating_add(insets.left),
                frame_y.saturating_add(insets.top),
            );
        }
        ctx.state.mark_root_geometry_dirty(surface);
        let placed_width = frame_width
            .saturating_sub(insets.left)
            .saturating_sub(insets.right);
        let placed_height = frame_height
            .saturating_sub(insets.top)
            .saturating_sub(insets.bottom);
        if size_override.is_some()
            || placed_width != content_width
            || placed_height != content_height
        {
            if let Some(managed) = self
                .windows
                .get_mut(&id)
                .and_then(|window| window.managed.as_mut())
            {
                managed.floating_size = Some((
                    u32::try_from(placed_width.max(1)).unwrap_or(u32::MAX),
                    u32::try_from(placed_height.max(1)).unwrap_or(u32::MAX),
                ));
            }
        }
        ctx.state.schedule_workspace_reconcile(ctx.dispatcher);
    }

    fn leave_managed(
        &mut self,
        id: Window,
        surface: Option<Resolved<WlSurfaceId>>,
        geometry: Rect,
        ctx: &mut WmCtx<'_>,
    ) {
        let Some(managed) = self.windows.get(&id).and_then(|window| window.managed) else {
            return;
        };
        let workspace_id = ctx
            .state
            .managed_window_state(managed.window)
            .map(|managed_window| managed_window.workspace_id);
        let _ = self.reset_sync_state(id, true, ctx.dispatcher);
        let Some(managed) = self.windows.get_mut(&id).and_then(|window| {
            window.shown = false;
            window.managed.take()
        }) else {
            return;
        };
        let close =
            surface.and_then(|root| crate::input::focus::focused_window_close(ctx.state, root));
        crate::capture::unmap_window(ctx.state, ctx.dispatcher, managed.window);
        ctx.state.destroy_window(managed.window);
        ctx.state.remove_object(managed.object);
        if let Some(close) = close {
            crate::input::focus::refocus_after_focused_window_unmap(
                ctx.state,
                ctx.dispatcher,
                close,
            );
        }
        hide(surface, geometry, ctx);
        publish_layout(workspace_id, ctx);
        self.refresh_transient_children(id, ctx);
    }

    fn show_unmanaged(
        &mut self,
        id: Window,
        surface: Option<Resolved<WlSurfaceId>>,
        geometry: Rect,
        ctx: &mut WmCtx<'_>,
    ) {
        place(surface, geometry, ctx);
        damage(geometry, ctx);
        self.shown_order = self.shown_order.saturating_add(1);
        let order = self.shown_order;
        if let Some(surface) = surface {
            if let Some(wl_surface) = surface.try_ref_mut(ctx.state) {
                wl_surface.set_xwayland_shown_order(order);
            }
        }
        if let Some(window) = self.windows.get_mut(&id) {
            window.shown = true;
        }
    }

    fn refresh_managed(&mut self, id: Window, ctx: &mut WmCtx<'_>) {
        let Some((object, window_id, props, transient)) =
            self.windows.get(&id).and_then(|window| {
                Some((
                    window.managed?.object,
                    window.managed?.window,
                    window.props.clone(),
                    window.props.transient_for,
                ))
            })
        else {
            return;
        };
        let parent = self.managed_window(transient);
        let atoms = self.ready_atoms();
        let scale = ctx.wire_scale();
        let (minimum_changed, title, app_id, parent_window) = {
            let Some(atoms) = atoms else { return };
            let Some(toplevel) = ctx
                .state
                .objects
                .try_get_mut(object)
                .and_then(|object| object.downcast_mut::<XToplevel>())
            else {
                return;
            };
            let minimum_changed = toplevel.refresh(&props, parent, &atoms, scale);
            (
                minimum_changed,
                toplevel.title().to_string(),
                toplevel.app_id().to_string(),
                toplevel.parent_window(),
            )
        };
        crate::capture::retitle_window(ctx.state, ctx.dispatcher, window_id, title);
        crate::capture::reapp_window(ctx.state, ctx.dispatcher, window_id, app_id);
        crate::capture::note_window_parent(ctx.state, ctx.dispatcher, window_id, parent_window);
        if minimum_changed
            && (ctx.state.window_is_tiled(window_id)
                || ctx.state.window_is_fullscreen(window_id)
                || ctx.state.window_is_maximized(window_id))
        {
            let workspace_id = ctx
                .state
                .managed_window_state(window_id)
                .map(|managed_window| managed_window.workspace_id);
            if let Some(workspace_id) = workspace_id {
                crate::tiling::mark_workspace_dirty(ctx.state, workspace_id);
            }
            ctx.state.schedule_workspace_reconcile(ctx.dispatcher);
        }
    }

    /// Refresh every managed window that names `parent` in `WM_TRANSIENT_FOR`.
    fn refresh_transient_children(&mut self, parent: Window, ctx: &mut WmCtx<'_>) {
        let children = self
            .windows
            .iter()
            .filter(|(_, window)| {
                window.props.transient_for == Some(parent) && window.managed.is_some()
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for child in children {
            self.refresh_managed(child, ctx);
        }
    }

    fn publish_layout_for(&mut self, window: WindowId, ctx: &mut WmCtx<'_>) {
        let workspace_id = ctx
            .state
            .managed_window_state(window)
            .map(|managed_window| managed_window.workspace_id);
        publish_layout(workspace_id, ctx);
    }

    fn managed_window(&self, x_window: Option<Window>) -> Option<WindowId> {
        self.windows
            .get(&x_window?)?
            .managed
            .map(|managed| managed.window)
    }

    pub(super) fn reconfigure(&mut self, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure> {
        // `state.xwayland_wire_scale` may already be the new S while Xwayland
        // still has the previous output layout. Converting with that S can be
        // briefly stale; this pass is what converges it.
        let ids = self.windows.keys().copied().collect::<Vec<_>>();
        for id in &ids {
            self.refresh_managed(*id, ctx);
        }
        for id in ids {
            self.reconfigure_window(id, ctx)?;
            self.reposition_unmanaged(id, ctx);
        }
        let managed = self
            .windows
            .values()
            .filter_map(|window| window.managed.map(|managed| managed.window))
            .collect::<Vec<_>>();
        for window in managed {
            crate::capture::sync_layout_shell_state(ctx.state, ctx.dispatcher, window);
        }
        Ok(())
    }

    /// Move a shown override-redirect window to the logical position of its
    /// unchanged X geometry, and damage that rect.
    fn reposition_unmanaged(&mut self, id: Window, ctx: &mut WmCtx<'_>) {
        let Some(window) = self.windows.get(&id) else { return };
        if window.managed.is_some() || !window.shown {
            return;
        }
        let surface = window.surface;
        let geometry = window.geometry;
        place(surface, geometry, ctx);
        damage(geometry, ctx);
    }

    pub(super) fn resize(
        &mut self,
        id: Window,
        width: i32,
        height: i32,
        resizing: bool,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let Some(managed) = self
            .windows
            .get_mut(&id)
            .and_then(|window| window.managed.as_mut())
        else {
            return Ok(());
        };
        // Logical content size. `reconfigure_window` multiplies it into the X ConfigureWindow.
        managed.floating_size = Some((at_least_one(width), at_least_one(height)));
        if resizing {
            ctx.dispatcher.dispatch(XwaylandAction::Reconfigure);
            return Ok(());
        }
        managed.resize_wait = None;
        managed.resize_deferred = false;
        self.reconfigure_window_at(id, ctx, false, Instant::now())
    }

    fn reconfigure_window(&mut self, id: Window, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure> {
        let Some((tema_window, surface)) = self.windows.get(&id).and_then(|window| {
            window
                .managed
                .map(|managed| (managed.window, window.surface))
        }) else {
            return Ok(());
        };
        let interactive_resize = window_is_interactively_resizing(ctx.state, tema_window, surface);
        self.reconfigure_window_at(id, ctx, interactive_resize, Instant::now())
    }

    pub(super) fn reconfigure_window_at(
        &mut self,
        id: Window,
        ctx: &mut WmCtx<'_>,
        interactive_resize: bool,
        now: Instant,
    ) -> Result<(), WmFailure> {
        let Some(managed) = self
            .windows
            .get_mut(&id)
            .and_then(|window| window.managed.as_mut())
        else {
            return Ok(());
        };
        if interactive_resize
            && (managed.sync_pending.is_some()
                || managed.resize_wait.is_some_and(|wait| wait.is_active(now)))
        {
            managed.resize_deferred = true;
            return Ok(());
        }
        let configured = managed.configured;
        let Some(target) = self.configure_target(id, ctx) else { return Ok(()) };
        if configured == Some(target) {
            if let Some(managed) = self
                .windows
                .get_mut(&id)
                .and_then(|window| window.managed.as_mut())
            {
                managed.resize_deferred = false;
            }
            return Ok(());
        }
        let sync_counter = self.windows.get(&id).and_then(|window| {
            let baseline = configured
                .map_or((window.geometry.width, window.geometry.height), |c| (c.width, c.height));
            let size_changed = (target.width, target.height) != baseline;
            size_changed
                .then(|| self.window_supports_sync_request(window))
                .flatten()
        });
        if let Some(counter) = sync_counter {
            self.send_synced_configure(id, target, counter, now, ctx)?;
        } else {
            self.send_configure_window(id, target)?;
            if let Some(managed) = self
                .windows
                .get_mut(&id)
                .and_then(|window| window.managed.as_mut())
            {
                managed.configured = Some(target);
                managed.resize_wait = interactive_resize.then_some(ResizeWait::Throttle(now));
                managed.resize_deferred = false;
            }
        }
        Ok(())
    }

    fn send_configure_window(&mut self, id: Window, target: Rect) -> Result<(), WmFailure> {
        self.send_request(&ConfigureWindow {
            window: id,
            value_list: ConfigureWindowAux::default()
                .x(target.x)
                .y(target.y)
                .width(target.width)
                .height(target.height)
                .border_width(0),
        })
    }

    fn send_synced_configure(
        &mut self,
        id: Window,
        target: Rect,
        counter: Counter,
        now: Instant,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let Some((value, existing_alarm, commits_blocked)) = self
            .windows
            .get_mut(&id)
            .and_then(|window| window.managed.as_mut())
            .map(|managed| {
                managed.sync_value = managed.sync_value.wrapping_add(1);
                if managed.sync_value == 0 {
                    managed.sync_value = 1;
                }
                (managed.sync_value, managed.sync_alarm, managed.commits_blocked)
            })
        else {
            return Ok(());
        };
        let int64 = Int64 { hi: (value >> 32) as i32, lo: value as u32 };
        let delta = Int64 { hi: 0, lo: 0 };
        if let Some(alarm) = existing_alarm {
            self.send_request(&SyncChangeAlarm {
                id: alarm,
                value_list: SyncChangeAlarmAux::default()
                    .counter(counter)
                    .value_type(Valuetype::Absolute)
                    .value(int64)
                    .test_type(Testtype::PositiveComparison)
                    .delta(delta)
                    .events(1),
            })?;
        } else {
            let alarm = Alarm(self.fresh_id()?);
            self.send_request(&SyncCreateAlarm {
                id: alarm,
                value_list: SyncCreateAlarmAux::default()
                    .counter(counter)
                    .value_type(Valuetype::Absolute)
                    .value(int64)
                    .test_type(Testtype::PositiveComparison)
                    .delta(delta)
                    .events(1),
            })?;
            if let Some(managed) = self
                .windows
                .get_mut(&id)
                .and_then(|window| window.managed.as_mut())
            {
                managed.sync_alarm = Some(alarm);
            }
        }
        if !commits_blocked {
            self.set_allow_commits(id, false)?;
            if let Some(managed) = self
                .windows
                .get_mut(&id)
                .and_then(|window| window.managed.as_mut())
            {
                managed.commits_blocked = true;
            }
        }
        self.send_sync_request(id, value)?;
        self.send_configure_window(id, target)?;
        if let Some(managed) = self
            .windows
            .get_mut(&id)
            .and_then(|window| window.managed.as_mut())
        {
            managed.configured = Some(target);
            managed.sync_pending = Some(value);
            managed.resize_wait = Some(ResizeWait::Throttle(now));
            managed.resize_deferred = false;
        }
        self.sync_timer
            .arm_window(id, now + timer::SYNC_TIMEOUT, ctx.dispatcher);
        Ok(())
    }

    fn window_supports_sync_request(&self, window: &XWindow) -> Option<Counter> {
        let WmPhase::Ready(ready) = &self.phase else { return None };
        ready.extensions.sync?;
        let counter = window.props.sync_counter?;
        window
            .props
            .protocols
            .contains(&ready.atoms._NET_WM_SYNC_REQUEST)
            .then_some(counter)
    }

    fn set_allow_commits(&mut self, id: Window, allow: bool) -> Result<(), WmFailure> {
        let Some(atoms) = self.ready_atoms() else { return Ok(()) };
        let change = change_property_u32s(
            id,
            atoms._XWAYLAND_ALLOW_COMMITS,
            atoms.CARDINAL,
            &[u32::from(allow)],
        );
        self.send_request(&change.request())
    }

    fn send_sync_request(&mut self, id: Window, value: u64) -> Result<(), WmFailure> {
        let Some(atoms) = self.ready_atoms() else { return Ok(()) };
        self.send_protocol_client_message(
            id,
            [atoms._NET_WM_SYNC_REQUEST.0, 0, value as u32, (value >> 32) as u32, 0],
        )
    }

    fn on_sync_alarm_notify(
        &mut self,
        event: SyncAlarmNotify,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let Some((id, pending)) = self.windows.iter().find_map(|(&id, window)| {
            let managed = window.managed?;
            (managed.sync_alarm == Some(event.alarm)).then_some((id, managed.sync_pending))
        }) else {
            return Ok(());
        };
        let Some(pending) = pending else { return Ok(()) };
        if event.counter_value.hi < 0 {
            return Ok(());
        }
        let counter_value =
            (u64::from(event.counter_value.hi as u32) << 32) | u64::from(event.counter_value.lo);
        if counter_value < pending {
            return Ok(());
        }
        self.sync_timer.remove(id, ctx.dispatcher);
        self.finish_sync_request(id, Instant::now(), ctx)
    }

    pub(super) fn on_resize_sync_timer(&mut self, ctx: &mut WmCtx<'_>) -> Result<(), WmFailure> {
        self.sync_timer.read_finished();
        self.expire_resize_sync(Instant::now(), ctx)
    }

    pub(super) fn expire_resize_sync(
        &mut self,
        now: Instant,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let expired = self.sync_timer.expire(now);
        self.sync_timer.arm(ctx.dispatcher);
        for id in expired {
            self.finish_sync_request(id, now, ctx)?;
        }
        Ok(())
    }

    fn finish_sync_request(
        &mut self,
        id: Window,
        now: Instant,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let Some(commits_blocked) = self
            .windows
            .get_mut(&id)
            .and_then(|window| window.managed.as_mut())
            .map(|managed| {
                managed.sync_pending = None;
                managed.commits_blocked
            })
        else {
            return Ok(());
        };
        if commits_blocked {
            self.set_allow_commits(id, true)?;
            if let Some(managed) = self
                .windows
                .get_mut(&id)
                .and_then(|window| window.managed.as_mut())
            {
                managed.commits_blocked = false;
                managed.resize_wait = Some(ResizeWait::PostSyncCommit(now));
            }
            return Ok(());
        }
        let should_reconfigure = self
            .windows
            .get_mut(&id)
            .and_then(|window| window.managed.as_mut())
            .is_some_and(|managed| {
                managed.resize_wait = None;
                std::mem::take(&mut managed.resize_deferred)
            });
        if should_reconfigure {
            let interactive_resize = self
                .windows
                .get(&id)
                .and_then(|window| window.managed.map(|m| (m.window, window.surface)))
                .is_some_and(|(w, s)| window_is_interactively_resizing(ctx.state, w, s));
            self.reconfigure_window_at(id, ctx, interactive_resize, now)?;
        }
        Ok(())
    }

    pub(super) fn reset_sync_state(
        &mut self,
        id: Window,
        restore_commits: bool,
        dispatcher: &mut Dispatcher,
    ) -> Result<(), WmFailure> {
        self.sync_timer.remove(id, dispatcher);
        let Some(managed) = self
            .windows
            .get_mut(&id)
            .and_then(|window| window.managed.as_mut())
        else {
            return Ok(());
        };
        let alarm = managed.sync_alarm.take();
        managed.sync_pending = None;
        let commits_blocked = std::mem::take(&mut managed.commits_blocked);
        managed.resize_wait = None;
        managed.resize_deferred = false;
        if let Some(alarm) = alarm {
            let _ = self.send_request(&SyncDestroyAlarm { alarm });
        }
        if restore_commits && commits_blocked {
            self.set_allow_commits(id, true)?;
        }
        Ok(())
    }

    fn configure_target(&mut self, id: Window, ctx: &mut WmCtx<'_>) -> Option<Rect> {
        let window = self.windows.get(&id)?;
        let managed = window.managed?;
        let surface = window.surface?;
        let geometry = window.geometry;
        let floating_size = managed.floating_size;
        let tema_window = managed.window;
        let has_buffer = surface.try_ref(ctx.state)?.has_committed_buffer();
        if !has_buffer
            || !crate::scene::visibility::root_has_protocol_visibility(ctx.state, surface)
            || ctx.state.window_has_drag_preview(tema_window)
        {
            return None;
        }
        let scale = ctx.wire_scale();
        if let Some(layout) = ctx.state.tiled_window_geometry(tema_window) {
            let content = scale.rect_to_wire(layout.content_rect_global());
            return Some(Rect {
                x: content.x,
                y: content.y,
                width: at_least_one(content.width),
                height: at_least_one(content.height),
            });
        }
        let (x, y) = surface.try_ref(ctx.state)?.root_position();
        let (width, height) = if let Some(remembered) =
            ctx.state.take_window_floating_restore(tema_window)
        {
            (at_least_one(remembered.configure_size.0), at_least_one(remembered.configure_size.1))
        } else if let Some((width, height)) = floating_size {
            (width.max(1), height.max(1))
        } else {
            (
                at_least_one(
                    scale.size_to_logical(i32::try_from(geometry.width).unwrap_or(i32::MAX)),
                ),
                at_least_one(
                    scale.size_to_logical(i32::try_from(geometry.height).unwrap_or(i32::MAX)),
                ),
            )
        };
        let (wire_width, wire_height) = snap_floating_size_to_hints(
            scale.size_to_wire(width),
            scale.size_to_wire(height),
            &window.props.normal_hints,
        );
        Some(Rect {
            x: scale.to_wire(x),
            y: scale.to_wire(y),
            width: wire_width,
            height: wire_height,
        })
    }

    pub(super) fn close(&mut self, id: Window) -> Result<(), WmFailure> {
        let Some(protocols) = self
            .windows
            .get(&id)
            .map(|window| window.props.protocols.clone())
        else {
            return Ok(());
        };
        let delete_window = {
            let WmPhase::Ready(ready) = &self.phase else { return Ok(()) };
            ready.atoms.WM_DELETE_WINDOW
        };
        if protocols.contains(&delete_window) {
            self.send_protocol_message(id, delete_window)
        } else {
            self.send_request(&KillClient { resource: id.0 })
        }
    }

    pub(super) fn ping(
        &mut self,
        id: Window,
        serial: u32,
        ctx: &mut WmCtx<'_>,
    ) -> Result<(), WmFailure> {
        let Some(atoms) = self.ready_atoms() else {
            return Ok(());
        };
        let Some(win) = self.windows.get(&id) else {
            return Ok(());
        };
        if win.props.protocols.contains(&atoms._NET_WM_PING) {
            self.send_protocol_client_message(id, [atoms._NET_WM_PING.0, serial, id.0, 0, 0])
        } else {
            if let Some(window_id) = win.managed.map(|managed| managed.window) {
                crate::anr::on_xwayland_pong(ctx.state, window_id, serial, ctx.dispatcher);
            }
            Ok(())
        }
    }

    pub(super) fn kill(&mut self, id: Window) -> Result<(), WmFailure> {
        self.send_request(&KillClient { resource: id.0 })
    }

    /// `WM_PROTOCOLS` `ClientMessage` delivered with `SendEvent`. The time word is `CurrentTime`.
    pub(super) fn send_protocol_message(
        &mut self,
        id: Window,
        atom: Atom,
    ) -> Result<(), WmFailure> {
        self.send_protocol_client_message(id, [atom.0, 0, 0, 0, 0])
    }

    fn send_protocol_client_message(
        &mut self,
        id: Window,
        data32: [u32; 5],
    ) -> Result<(), WmFailure> {
        let wm_protocols = {
            let WmPhase::Ready(ready) = &self.phase else { return Ok(()) };
            ready.atoms.WM_PROTOCOLS
        };
        let mut data = ClientMessageData::default();
        data.set_data32(data32);
        let message = ClientMessage {
            send_event: true,
            sequence: 0,
            format: 32,
            window: id,
            r#type: wm_protocols,
            data,
        };
        let event = event_bytes(|writer| message.serialize(writer));
        self.send_request(&SendEvent {
            propagate: 0,
            destination: id,
            event_mask: EventMask::NoEvent,
            event: &event,
        })
    }

    /// Moves a normal window to the top of the stack. Activation calls this.
    pub(super) fn move_to_top(&mut self, id: Window) {
        let normal = self
            .windows
            .get(&id)
            .is_some_and(|window| !window.override_redirect);
        if !normal {
            return;
        }
        self.stack.retain(|window| *window != id);
        self.stack.push(id);
    }

    fn track_map_request(&mut self, id: Window, atoms: Atoms) -> Result<(), WmFailure> {
        let normal = self
            .windows
            .get(&id)
            .is_some_and(|window| !window.override_redirect);
        if !normal {
            return Ok(());
        }
        self.move_to_top(id);
        if !self.map_order.contains(&id) {
            self.map_order.push(id);
        }
        self.write_client_list(atoms)
    }

    pub(super) fn restack(&mut self, id: Window, atoms: Atoms) -> Result<(), WmFailure> {
        let Some(index) = self.stack.iter().position(|window| *window == id) else {
            return Ok(());
        };
        let below = index.checked_sub(1).map(|below| self.stack[below]);
        let above = self.stack.get(index + 1).copied();
        let value_list = if let Some(sibling) = below {
            ConfigureWindowAux::default()
                .sibling(sibling)
                .stack_mode(StackMode::Above)
        } else if let Some(sibling) = above {
            ConfigureWindowAux::default()
                .sibling(sibling)
                .stack_mode(StackMode::Below)
        } else {
            ConfigureWindowAux::default().stack_mode(StackMode::Above)
        };
        self.send_request(&ConfigureWindow { window: id, value_list })?;
        self.write_stacking_list(atoms)
    }

    pub(super) fn ready_atoms(&self) -> Option<Atoms> {
        match &self.phase {
            WmPhase::Ready(ready) => Some(ready.atoms),
            _ => None,
        }
    }

    fn write_client_list(&mut self, atoms: Atoms) -> Result<(), WmFailure> {
        let ids: Vec<u32> = self.map_order.iter().map(|window| window.0).collect();
        self.write_window_list(atoms._NET_CLIENT_LIST, &ids, atoms)
    }

    fn write_stacking_list(&mut self, atoms: Atoms) -> Result<(), WmFailure> {
        let ids: Vec<u32> = self.stack.iter().map(|window| window.0).collect();
        self.write_window_list(atoms._NET_CLIENT_LIST_STACKING, &ids, atoms)
    }

    fn write_window_list(
        &mut self,
        property: Atom,
        ids: &[u32],
        atoms: Atoms,
    ) -> Result<(), WmFailure> {
        let root = {
            let WmPhase::Ready(ready) = &self.phase else { return Ok(()) };
            ready.root
        };
        let change = change_property_u32s(root, property, atoms.WINDOW, ids);
        self.send_request(&change.request())
    }

    pub(super) fn write_state(
        &mut self,
        window: Window,
        wm_state: Atom,
        state: u32,
    ) -> Result<(), WmFailure> {
        let change = change_property_u32s(window, wm_state, wm_state, &[state, 0]);
        self.send_request(&change.request())
    }

    pub(super) fn send_request(
        &mut self,
        request: &impl crate::x11::Request<Reply = crate::x11::NoReply>,
    ) -> Result<(), WmFailure> {
        self.send_request_sequence(request).map(|_| ())
    }

    /// Sends a void request and returns its sequence. A send error fails the WM.
    pub(super) fn send_request_sequence(
        &mut self,
        request: &impl crate::x11::Request<Reply = crate::x11::NoReply>,
    ) -> Result<u64, WmFailure> {
        match self.conn.send_void(request) {
            Ok(sequence) => Ok(sequence),
            Err(error) => {
                self.phase = WmPhase::Failed;
                Err(WmFailure { reason: error.to_string() })
            }
        }
    }
}

fn remove_window(windows: &mut Vec<Window>, id: Window) -> bool {
    let before = windows.len();
    windows.retain(|window| *window != id);
    windows.len() != before
}

fn apply_net_state(props: &mut props::WindowProps, atoms: &Atoms, atom: Atom, action: u32) -> bool {
    let slot = if atom == atoms._NET_WM_STATE_MODAL {
        &mut props.modal
    } else if atom == atoms._NET_WM_STATE_FULLSCREEN {
        &mut props.fullscreen
    } else if atom == atoms._NET_WM_STATE_MAXIMIZED_VERT {
        &mut props.maximized_vert
    } else if atom == atoms._NET_WM_STATE_MAXIMIZED_HORZ {
        &mut props.maximized_horz
    } else if atom == atoms._NET_WM_STATE_HIDDEN {
        &mut props.hidden
    } else {
        return false;
    };
    let new = match action {
        NET_WM_STATE_REMOVE => false,
        NET_WM_STATE_ADD => true,
        NET_WM_STATE_TOGGLE => !*slot,
        _ => return false,
    };
    let changed = *slot != new;
    *slot = new;
    changed
}

fn usable_bounds(state: &State, workspace_id: crate::state::WorkspaceId) -> Option<RectI> {
    let output_id = state.workspace_output_id(workspace_id)?;
    crate::wayland_objects::zwlr_layer_surface_v1::output_usable_bounds(state, output_id)
        .or_else(|| state.output_bounds(output_id))
}

fn parent_shares_workspace(
    state: &State,
    parent: WindowId,
    workspace_id: Option<crate::state::WorkspaceId>,
) -> bool {
    state.window_is_mapped(parent)
        && state
            .managed_window_state(parent)
            .is_some_and(|managed| Some(managed.workspace_id) == workspace_id)
}

fn parent_frame(state: &State, parent: WindowId) -> Option<RectI> {
    let surface = state.window_root_surface(parent)?;
    state
        .committed_root_geometry(surface)
        .map(|geometry| geometry.layout_rect_global)
}

fn clamp_origin(origin: i32, size: i32, bounds_origin: i32, bounds_size: i32) -> i32 {
    if bounds_size <= size {
        return bounds_origin;
    }
    origin.clamp(bounds_origin, bounds_origin + bounds_size - size)
}

fn at_least_one(value: i32) -> u32 {
    u32::try_from(value).unwrap_or(0).max(1)
}

pub(super) fn window_is_interactively_resizing(
    state: &State,
    window: WindowId,
    surface: Option<Resolved<WlSurfaceId>>,
) -> bool {
    state
        .seats
        .ids()
        .into_iter()
        .any(|seat| state.seats[seat].resize_grab_window() == Some(window))
        || surface.is_some_and(|surface| {
            crate::seat::tiled_resize_active_root_surfaces(state).contains(&surface)
        })
}

fn wanted(window: &XWindow) -> Presence {
    if window.surface.is_none() || !window.mapped {
        return Presence::Hidden;
    }
    if window.override_redirect {
        return Presence::Unmanaged;
    }
    if window.props_loaded {
        return Presence::Managed;
    }
    Presence::Hidden
}

fn reveal(surface: Option<Resolved<WlSurfaceId>>, ctx: &mut WmCtx<'_>) {
    let Some(surface) = surface else { return };
    if let Some(wl_surface) = surface.try_ref_mut(ctx.state) {
        wl_surface.set_xwayland_shown(true);
    }
    ctx.state.mark_root_geometry_dirty(surface);
}

fn place(surface: Option<Resolved<WlSurfaceId>>, geometry: Rect, ctx: &mut WmCtx<'_>) {
    reveal(surface, ctx);
    let Some(surface) = surface else { return };
    let scale = ctx.wire_scale();
    if let Some(wl_surface) = surface.try_ref_mut(ctx.state) {
        wl_surface
            .set_root_position(scale.pos_to_logical(geometry.x), scale.pos_to_logical(geometry.y));
    }
}

fn publish_layout(workspace_id: Option<crate::state::WorkspaceId>, ctx: &mut WmCtx<'_>) {
    if let Some(workspace_id) = workspace_id {
        crate::tiling::mark_workspace_dirty(ctx.state, workspace_id);
    }
    let opened = ctx.state.relayout_dirty_workspaces();
    if !opened.is_empty() {
        crate::drm::kick_visual_animation_pump(ctx.dispatcher);
    }
    if workspace_id.is_some() {
        ctx.state.schedule_workspace_reconcile(ctx.dispatcher);
    }
}

fn release_unmanaged_keyboard_focus(surface: Option<Resolved<WlSurfaceId>>, ctx: &mut WmCtx<'_>) {
    let Some(surface) = surface else { return };
    let Some(focus) = ctx.state.seats.seat0.keyboard_focus else { return };
    let root = ctx
        .state
        .root_surface_for_surface(focus.surface)
        .unwrap_or(focus.surface);
    if root != surface {
        return;
    }
    crate::input::set_keyboard_focus(ctx.state, ctx.dispatcher, crate::seats::SeatId::SEAT0, None);
    crate::input::focus::focus_after_client_disconnect(
        ctx.state,
        ctx.dispatcher,
        crate::seats::SeatId::SEAT0,
    );
}

fn hide(surface: Option<Resolved<WlSurfaceId>>, geometry: Rect, ctx: &mut WmCtx<'_>) {
    if let Some(surface) = surface {
        if let Some(wl_surface) = surface.try_ref_mut(ctx.state) {
            wl_surface.set_xwayland_shown(false);
        }
    }
    damage(geometry, ctx);
}

fn damage(rect: Rect, ctx: &mut WmCtx<'_>) {
    let Ok(width) = i32::try_from(rect.width) else { return };
    let Ok(height) = i32::try_from(rect.height) else { return };
    let Some(rect) = RectI::new(rect.x, rect.y, width, height) else { return };
    let rect = ctx.wire_scale().rect_to_logical_outward(rect);
    request_outputs_for_rect(ctx.state, rect, ctx.dispatcher);
}

/// Snap a floating X11 window's wire size to its ICCCM `WM_NORMAL_HINTS` `PResizeInc` grid.
fn snap_floating_size_to_hints(width: u32, height: u32, hints: &[u32]) -> (u32, u32) {
    let flags = hints.get(HINT_FLAGS).copied().unwrap_or(0);
    if flags & P_RESIZE_INC == 0 {
        return (width.max(1), height.max(1));
    }
    let width_inc = hints.get(HINT_WIDTH_INC).copied().unwrap_or(0);
    let height_inc = hints.get(HINT_HEIGHT_INC).copied().unwrap_or(0);
    let min_w = (flags & P_MIN_SIZE != 0)
        .then(|| hints.get(HINT_MIN_WIDTH).copied().filter(|&v| v > 0))
        .flatten();
    let min_h = (flags & P_MIN_SIZE != 0)
        .then(|| hints.get(HINT_MIN_HEIGHT).copied().filter(|&v| v > 0))
        .flatten();
    let max_w = (flags & P_MAX_SIZE != 0)
        .then(|| hints.get(HINT_MAX_WIDTH).copied().filter(|&v| v > 0))
        .flatten();
    let max_h = (flags & P_MAX_SIZE != 0)
        .then(|| hints.get(HINT_MAX_HEIGHT).copied().filter(|&v| v > 0))
        .flatten();
    let base_w = if flags & P_BASE_SIZE != 0 {
        hints.get(HINT_BASE_WIDTH).copied().unwrap_or(0)
    } else {
        min_w.unwrap_or(0)
    };
    let base_h = if flags & P_BASE_SIZE != 0 {
        hints.get(HINT_BASE_HEIGHT).copied().unwrap_or(0)
    } else {
        min_h.unwrap_or(0)
    };
    let snapped_w = if width_inc > 1 {
        snap_axis_to_increment(width, base_w, width_inc, min_w, max_w)
    } else {
        width.max(1)
    };
    let snapped_h = if height_inc > 1 {
        snap_axis_to_increment(height, base_h, height_inc, min_h, max_h)
    } else {
        height.max(1)
    };
    (snapped_w, snapped_h)
}

fn snap_axis_to_increment(
    value: u32,
    base: u32,
    inc: u32,
    min: Option<u32>,
    max: Option<u32>,
) -> u32 {
    let mut snapped = if value <= base {
        base
    } else {
        let steps = (value - base + inc / 2) / inc;
        base.saturating_add(steps.saturating_mul(inc))
    };
    if let Some(min) = min {
        if snapped < min {
            let steps = min.saturating_sub(base).div_ceil(inc);
            snapped = base.saturating_add(steps.saturating_mul(inc));
        }
    }
    if let Some(max) = max {
        if snapped > max && max >= base {
            let steps = (max - base) / inc;
            snapped = base.saturating_add(steps.saturating_mul(inc));
        }
    }
    snapped.max(1)
}
