use std::{
    collections::{BTreeSet, VecDeque},
    time::{Duration, Instant},
};

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        xdg_surface, xdg_wm_base, WaylandId, WlSurfaceId, XdgPopupId, XdgSurfaceId, XdgToplevelId,
        XdgWmBaseId,
    },
    region::RectI,
    state::State,
    transform::SizeI,
    wayland_objects::{
        wl_display::WlDisplay, wl_surface::WlSurface, xdg_popup::XdgPopup,
        xdg_positioner::XdgPositioner, xdg_wm_base::XdgWmBase,
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RoleKind {
    Toplevel,
    Popup,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RoleObject {
    None,
    Toplevel(Resolved<XdgToplevelId>),
    Popup(Resolved<XdgPopupId>),
}

#[derive(Clone, Debug)]
enum ConfigureState {
    Toplevel(ToplevelConfigureState),
    Popup(PopupConfigureState),
}

#[derive(Clone, Debug, PartialEq)]
struct ToplevelConfigureState {
    width: i32,
    height: i32,
    states: Vec<u32>,
    decoration_mode: xdg_toplevel::ToplevelDecorationMode,
}

#[derive(Clone, Debug)]
struct PopupConfigureState {
    geometry: RectI,
}

#[derive(Clone, Debug)]
struct PendingConfigure {
    serial: u32,
    state: ConfigureState,
}

/// Toplevel configure size, when it is a real size request.
///
/// `0x0` means the client chooses its size.
fn toplevel_size_request(state: &ConfigureState) -> Option<(i32, i32)> {
    let ConfigureState::Toplevel(configure) = state else {
        return None;
    };
    let size = (configure.width, configure.height);
    (size != (0, 0)).then_some(size)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CommitRoleChanges {
    pub apply_window_geometry: bool,
    pub initial_commit_complete: bool,
    pub reset_on_unmap: bool,
}

/// The xdg part of one content update.
#[derive(Clone, Debug, Default)]
pub(crate) struct XdgCommitCapture {
    pub(crate) initial: bool,
    pub(crate) window_geometry: Option<RectI>,
    /// Serial of `last_acked` at commit time.
    pub(crate) acked_serial: Option<u32>,
    pub(crate) reset_on_unmap: bool,
    pub(crate) icon: Option<Option<std::rc::Rc<crate::toplevel_icon::ToplevelIcon>>>,
    pub(crate) min_size: Option<Option<(i32, i32)>>,
    pub(crate) max_size: Option<Option<(i32, i32)>>,
}

/// Result of the read-only check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum XdgCommitKind {
    Initial,
    Map,
    Unmap,
    Other,
}

/// How long a window may sit on a resize configure it has not committed
/// before the next one is sent anyway. Same as jay's configure timeout.
pub(crate) const RESIZE_CONFIGURE_TIMEOUT: Duration = Duration::from_millis(50);

/// The last throttled resize configure sent and not yet committed.
#[derive(Clone, Copy, Debug)]
struct ResizeThrottle {
    serial: u32,
    sent_at: Instant,
}

#[derive(Debug)]
pub struct XdgSurface {
    id: XdgSurfaceId,
    wm_base: Resolved<XdgWmBaseId>,
    wl_surface: Resolved<WlSurfaceId>,
    /// Negotiated `xdg_wm_base` version for this shell (from the factory that created us).
    wm_base_version: u32,
    role_kind: Option<RoleKind>,
    role_object: RoleObject,
    /// Set when the initial commit is captured (request time). Read by
    /// request-time checks; `initial_commit_complete` is the applied flag.
    initial_commit_requested: bool,
    initial_commit_complete: bool,
    next_configure_serial: u32,
    pending_configures: VecDeque<PendingConfigure>,
    last_acked: Option<PendingConfigure>,
    /// False from an ack until the next commit. Layout configures do not set
    /// `resize_throttle`, so this is what keeps a size request pending across
    /// that gap. Jay's configure timeout only covers the throttled resize path.
    last_acked_committed: bool,
    pending_window_geometry: Option<RectI>,
    current_window_geometry: Option<RectI>,
    popup_children: Vec<Resolved<XdgPopupId>>,
    /// Set while a throttled resize configure waits for its commit.
    resize_throttle: Option<ResizeThrottle>,
    /// A throttled resize configure was skipped while waiting; send the
    /// newest size once the window commits.
    deferred_resize_configure: bool,
}

impl XdgSurface {
    pub fn new(
        id: XdgSurfaceId,
        wm_base: Resolved<XdgWmBaseId>,
        wl_surface: Resolved<WlSurfaceId>,
        wm_base_version: u32,
    ) -> Self {
        Self {
            id,
            wm_base,
            wl_surface,
            wm_base_version,
            role_kind: None,
            role_object: RoleObject::None,
            initial_commit_requested: false,
            initial_commit_complete: false,
            next_configure_serial: 1,
            pending_configures: VecDeque::new(),
            last_acked: None,
            last_acked_committed: true,
            pending_window_geometry: None,
            current_window_geometry: None,
            popup_children: Vec::new(),
            resize_throttle: None,
            deferred_resize_configure: false,
        }
    }

    pub(crate) fn xdg_wm_base(&self) -> Resolved<XdgWmBaseId> {
        self.wm_base
    }

    pub(crate) fn wl_surface(&self) -> Resolved<WlSurfaceId> {
        self.wl_surface
    }

    pub(crate) fn current_window_geometry(&self) -> Option<RectI> {
        self.current_window_geometry
    }

    pub(crate) fn initial_commit_complete(&self) -> bool {
        self.initial_commit_complete
    }

    pub(crate) fn initial_commit_requested(&self) -> bool {
        self.initial_commit_requested
    }

    pub(crate) fn popup_role(&self) -> Option<Resolved<XdgPopupId>> {
        match self.role_object {
            RoleObject::Popup(id) => Some(id),
            _ => None,
        }
    }

    /// The `wl_surface` was destroyed before this object. The object and its
    /// role object are inert from then on: only `destroy` still does anything.
    pub(crate) fn surface_gone(&self, state: &State) -> bool {
        self.wl_surface.try_ref(state).is_none()
    }

    pub(crate) fn has_live_role_object(&self) -> bool {
        !matches!(self.role_object, RoleObject::None)
    }

    pub(crate) fn is_popup_parent(&self) -> bool {
        matches!(self.role_object, RoleObject::Popup(_))
    }

    pub(crate) fn popup_has_explicit_grab(&self, client: &Client, state: &State) -> bool {
        let Some(popup) = self.popup_role() else {
            return false;
        };
        popup
            .try_ref(state)
            .is_some_and(XdgPopup::has_explicit_grab)
    }

    pub(crate) fn is_toplevel_parent(&self) -> bool {
        matches!(self.role_object, RoleObject::Toplevel(_))
    }

    pub(crate) fn toplevel_role(&self) -> Option<Resolved<XdgToplevelId>> {
        match self.role_object {
            RoleObject::Toplevel(toplevel) => Some(toplevel),
            RoleObject::None | RoleObject::Popup(_) => None,
        }
    }

    pub(crate) fn parent_geometry(&self, _client: &Client, state: &State) -> RectI {
        self.effective_window_geometry(self.wl_surface, state)
    }

    /// Surface-local geometry for the whole interactive window (see `set_window_geometry`),
    /// falling back to the committed `wl_surface` extents — same basis as [`Self::parent_geometry`]
    /// but without needing a [`Client`] handle.
    pub(crate) fn window_geometry_rect_for_surface(
        &self,
        surface: Resolved<WlSurfaceId>,
        state: &State,
    ) -> RectI {
        self.effective_window_geometry(surface, state)
    }

    #[cfg(test)]
    pub(crate) fn test_set_current_window_geometry(&mut self, geometry: Option<RectI>) {
        self.current_window_geometry = geometry;
    }

    #[cfg(test)]
    pub(crate) fn test_assign_toplevel_role(&mut self, toplevel: Resolved<XdgToplevelId>) {
        self.role_object = RoleObject::Toplevel(toplevel);
    }

    #[cfg(test)]
    pub(crate) fn test_latest_toplevel_configure_states(&self) -> Option<Vec<u32>> {
        self.latest_toplevel_configure()
            .map(|configure| configure.states.clone())
    }

    #[cfg(test)]
    pub(crate) fn test_latest_toplevel_configure_size(&self) -> Option<(i32, i32)> {
        self.pending_configures
            .back()
            .and_then(|pending| match &pending.state {
                ConfigureState::Toplevel(configure) => Some((configure.width, configure.height)),
                ConfigureState::Popup(_) => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn test_set_pending_window_geometry(&mut self, geometry: Option<RectI>) {
        self.pending_window_geometry = geometry;
    }

    #[cfg(test)]
    pub(crate) fn test_pending_configure_count(&self) -> usize {
        self.pending_configures.len()
    }

    #[cfg(test)]
    pub(crate) fn test_latest_pending_serial(&self) -> Option<u32> {
        self.pending_configures
            .back()
            .map(|configure| configure.serial)
    }

    /// Pretend a throttled resize configure with `serial` is in flight and a
    /// later one was skipped. Tests use this to drive the commit release.
    #[cfg(test)]
    pub(crate) fn test_arm_deferred_resize(&mut self, serial: u32) {
        self.resize_throttle = Some(ResizeThrottle { serial, sent_at: Instant::now() });
        self.deferred_resize_configure = true;
    }

    #[cfg(test)]
    pub(crate) fn test_latest_pending_decoration_mode(
        &self,
    ) -> Option<crate::wayland_objects::xdg_surface::xdg_toplevel::ToplevelDecorationMode> {
        self.pending_configures
            .iter()
            .rev()
            .find_map(|pending| match &pending.state {
                ConfigureState::Toplevel(configure) => Some(configure.decoration_mode),
                ConfigureState::Popup(_) => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn test_latest_pending_toplevel_states(&self) -> Option<Vec<u32>> {
        self.pending_configures
            .iter()
            .rev()
            .find_map(|pending| match &pending.state {
                ConfigureState::Toplevel(configure) => Some(configure.states.clone()),
                ConfigureState::Popup(_) => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn test_set_initial_commit_complete(&mut self, complete: bool) {
        self.initial_commit_complete = complete;
        self.initial_commit_requested = complete;
    }

    #[cfg(test)]
    pub(crate) fn test_set_popup_role(&mut self, popup: Resolved<XdgPopupId>) {
        self.role_kind = Some(RoleKind::Popup);
        self.role_object = RoleObject::Popup(popup);
    }

    fn send_wm_base_error(
        &self,
        client: &Client,
        dispatcher: &mut ClientDispatcher,
        code: xdg_wm_base::Error,
        message: impl AsRef<str>,
    ) {
        client.send_protocol_error(
            dispatcher,
            self.wm_base.wayland_id().into(),
            code as u32,
            message,
        );
    }

    fn send_surface_error(
        &self,
        client: &Client,
        dispatcher: &mut ClientDispatcher,
        code: xdg_surface::Error,
        message: impl AsRef<str>,
    ) {
        client.send_protocol_error(dispatcher, self.id.into(), code as u32, message);
    }

    fn set_role_kind(
        &mut self,
        new_role: RoleKind,
        client: &Client,
        dispatcher: &mut ClientDispatcher,
    ) -> Result<(), ()> {
        if self.role_kind.is_some() {
            self.send_surface_error(
                client,
                dispatcher,
                xdg_surface::Error::AlreadyConstructed,
                "xdg_surface already has a role object",
            );
            return Err(());
        }
        self.role_kind = Some(new_role);
        Ok(())
    }

    fn next_serial(&mut self) -> u32 {
        let serial = self.next_configure_serial;
        self.next_configure_serial = self.next_configure_serial.saturating_add(1);
        serial
    }

    /// Pretend the client acked the newest configure and committed.
    ///
    /// Clears the size-request flags the real commit path clears, without a
    /// buffer. Tests resize the buffer separately.
    #[cfg(test)]
    pub(crate) fn test_commit_answered_configure(&mut self) {
        if let Some(newest) = self.pending_configures.pop_back() {
            self.last_acked = Some(newest);
        }
        self.pending_configures.clear();
        self.last_acked_committed = true;
        self.resize_throttle = None;
        self.deferred_resize_configure = false;
    }

    /// The toplevel configure most recently sent: the newest unacked one, or
    /// the last acked one. `None` before the first configure, after a reset,
    /// or when the newest configure is not a toplevel configure.
    fn latest_toplevel_configure(&self) -> Option<&ToplevelConfigureState> {
        let latest = self
            .pending_configures
            .back()
            .or(self.last_acked.as_ref())?;
        match &latest.state {
            ConfigureState::Toplevel(toplevel) => Some(toplevel),
            _ => None,
        }
    }

    pub(crate) fn latest_toplevel_configure_size(&self) -> Option<(i32, i32)> {
        let latest = self.latest_toplevel_configure()?;
        (latest.width > 0 && latest.height > 0).then_some((latest.width, latest.height))
    }

    pub(crate) fn queue_toplevel_configure(
        &mut self,
        width: i32,
        height: i32,
        states: Vec<u32>,
        decoration_mode: xdg_toplevel::ToplevelDecorationMode,
        dispatcher: &mut ClientDispatcher,
    ) -> u32 {
        let serial = self.next_serial();
        self.pending_configures.push_back(PendingConfigure {
            serial,
            state: ConfigureState::Toplevel(ToplevelConfigureState {
                width,
                height,
                states,
                decoration_mode,
            }),
        });
        self.send_event(xdg_surface::Event::Configure { serial }, dispatcher);
        serial
    }

    pub(crate) fn queue_popup_configure(
        &mut self,
        geometry: RectI,
        dispatcher: &mut ClientDispatcher,
    ) -> u32 {
        let serial = self.next_serial();
        self.pending_configures.push_back(PendingConfigure {
            serial,
            state: ConfigureState::Popup(PopupConfigureState { geometry }),
        });
        self.send_event(xdg_surface::Event::Configure { serial }, dispatcher);
        serial
    }

    /// Apply-time reset. The request-time state (`pending_configures`,
    /// `last_acked`, `pending_window_geometry`) is reset at capture or when the
    /// role object is destroyed.
    fn reset_configure_state(&mut self) {
        self.initial_commit_complete = false;
        self.last_acked_committed = true;
        self.current_window_geometry = None;
        self.resize_throttle = None;
        self.deferred_resize_configure = false;
    }

    /// Request-time reset when the role object is destroyed.
    fn clear_request_state(&mut self) {
        self.last_acked = None;
        self.pending_configures.clear();
        self.pending_window_geometry = None;
        self.initial_commit_requested = false;
    }

    /// A resize configure is in flight or was deferred until the next commit.
    pub(crate) fn resize_configure_outstanding(&self) -> bool {
        self.resize_throttle.is_some() || self.deferred_resize_configure
    }

    /// True while a size configure has been sent and the client has not
    /// committed after it.
    ///
    /// `committed_size` is the current window-geometry size. A `0x0` configure
    /// lets the client choose and is not a request. Hyprland keeps the same
    /// gap as a pending size ack; this is that check for a tiled window.
    pub(crate) fn size_request_pending(&self, committed_size: (i32, i32)) -> bool {
        if self.resize_configure_outstanding() {
            return true;
        }
        if self.pending_configures.iter().any(|pending| {
            toplevel_size_request(&pending.state).is_some_and(|size| size != committed_size)
        }) {
            return true;
        }
        !self.last_acked_committed
            && self
                .last_acked
                .as_ref()
                .and_then(|acked| toplevel_size_request(&acked.state))
                .is_some_and(|size| size != committed_size)
    }

    /// Whether a throttled resize configure may go out at `now`. When it
    /// may not, remembers that one was skipped.
    pub(crate) fn resize_configure_allowed(&mut self, now: Instant) -> bool {
        match self.resize_throttle {
            Some(throttle)
                if now.saturating_duration_since(throttle.sent_at) < RESIZE_CONFIGURE_TIMEOUT =>
            {
                self.deferred_resize_configure = true;
                false
            }
            _ => true,
        }
    }

    /// Record that a throttled resize configure was just queued.
    /// Call right after the configure was queued.
    pub(crate) fn note_resize_configure_sent(&mut self, now: Instant) {
        let Some(serial) = self
            .pending_configures
            .back()
            .map(|configure| configure.serial)
        else {
            return;
        };
        self.resize_throttle = Some(ResizeThrottle { serial, sent_at: now });
        self.deferred_resize_configure = false;
    }

    /// Called on each commit. Ends the wait once the client has acked the
    /// throttled configure (or a newer one) and committed. Returns true when
    /// a skipped resize configure should now be sent.
    fn release_resize_throttle_on_commit(&mut self, acked: Option<u32>) -> bool {
        let Some(throttle) = self.resize_throttle else {
            return false;
        };
        if !acked.is_some_and(|serial| serial >= throttle.serial) {
            return false;
        }
        self.resize_throttle = None;
        std::mem::take(&mut self.deferred_resize_configure)
    }

    fn validate_committed_state(
        &self,
        client: &Client,
        dispatcher: &mut ClientDispatcher,
        has_pending_buffer_attach: bool,
    ) -> bool {
        if has_pending_buffer_attach && self.last_acked.is_none() {
            self.send_surface_error(
                client,
                dispatcher,
                xdg_surface::Error::UnconfiguredBuffer,
                "xdg_surface must ack the initial configure before attaching a buffer",
            );
            return false;
        }
        true
    }

    fn geometry_after_this_commit(&self, capture: &XdgCommitCapture) -> Option<RectI> {
        capture.window_geometry.or(self.current_window_geometry)
    }

    /// Serial of the newest acked configure, if any.
    fn acked_serial(&self) -> Option<u32> {
        self.last_acked.as_ref().map(|configure| configure.serial)
    }

    pub(crate) fn effective_window_geometry(
        &self,
        surface: Resolved<WlSurfaceId>,
        state: &State,
    ) -> RectI {
        let Some(surface_ref) = surface.try_ref(state) else {
            return self.current_window_geometry.unwrap_or(RectI {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            });
        };
        crate::root_geometry::effective_window_geometry_for_surface(
            state,
            &surface_ref,
            self.current_window_geometry,
        )
        .unwrap_or(RectI { x: 0, y: 0, width: 0, height: 0 })
    }

    /// Request-time check of the xdg part of a commit. Read-only apart from the
    /// protocol errors it sends; `None` means the commit is rejected.
    pub(crate) fn check_commit(
        &self,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
        has_pending_buffer_attach: bool,
        is_null_buffer_commit: bool,
    ) -> Option<XdgCommitKind> {
        if !self.initial_commit_requested {
            match self.role_object {
                RoleObject::None => {
                    log::debug!(
                        "xdg_surface {:?}: commit before role object; sending xdg_surface.not_constructed",
                        self.id
                    );
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        xdg_surface::Error::NotConstructed as u32,
                        "xdg_surface committed before get_toplevel or get_popup",
                    );
                    return None;
                }
                RoleObject::Toplevel(_) => {
                    if has_pending_buffer_attach {
                        self.send_surface_error(
                            client,
                            dispatcher,
                            xdg_surface::Error::UnconfiguredBuffer,
                            "initial xdg_toplevel commit must not attach a buffer",
                        );
                        return None;
                    }
                }
                RoleObject::Popup(_) => {
                    if has_pending_buffer_attach {
                        self.send_surface_error(
                            client,
                            dispatcher,
                            xdg_surface::Error::UnconfiguredBuffer,
                            "initial xdg_popup commit must not attach a buffer",
                        );
                        return None;
                    }
                }
            }
            return Some(XdgCommitKind::Initial);
        }

        if !self.validate_committed_state(client, dispatcher, has_pending_buffer_attach) {
            return None;
        }
        if is_null_buffer_commit {
            Some(XdgCommitKind::Unmap)
        } else if has_pending_buffer_attach && matches!(self.role_object, RoleObject::Popup(_)) {
            Some(XdgCommitKind::Map)
        } else {
            Some(XdgCommitKind::Other)
        }
    }

    pub(crate) fn add_popup_child(&mut self, popup: Resolved<XdgPopupId>) {
        self.popup_children.push(popup);
    }

    pub(crate) fn remove_popup_child(&mut self, popup: Resolved<XdgPopupId>) {
        self.popup_children.retain(|candidate| *candidate != popup);
    }

    pub(crate) fn has_popup_child(&self, popup: Resolved<XdgPopupId>) -> bool {
        self.popup_children.contains(&popup)
    }

    pub(crate) fn is_topmost_popup(&self, popup: Resolved<XdgPopupId>) -> bool {
        self.popup_children.last().copied() == Some(popup)
    }

    pub(crate) fn popup_children(&self) -> &[Resolved<XdgPopupId>] {
        &self.popup_children
    }
}

impl Resolved<XdgSurfaceId> {
    fn delete_self(
        self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let (wl_surface, wm_base, popups) = {
            let xdg = self.rref(state);
            // Popups of this surface lose their parent now and are dismissed once
            // this object is gone.
            let popups: Vec<_> = xdg
                .popup_children
                .iter()
                .copied()
                .filter(|popup| popup.exists(state))
                .collect();
            (xdg.wl_surface, xdg.wm_base, popups)
        };
        for popup in &popups {
            popup.ref_mut(state).parent_destroyed();
        }
        if let Some(mut wl_surface) = wl_surface.try_ref_mut(state) {
            wl_surface.clear_xdg_surface_role(self);
        }
        if let Some(mut wm_base) = wm_base.try_ref_mut(state) {
            wm_base.unregister_surface(self);
        }
        client.delete_id(&WlDisplay::default(), state, dispatcher, self.wayland_id().into());
        if !popups.is_empty() {
            client.dismiss_popup_ids(state, dispatcher, popups, None);
        }
    }

    pub(crate) fn apply_commit_role_changes(
        self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        role_changes: CommitRoleChanges,
        capture: &XdgCommitCapture,
    ) {
        let (role_object, current_window_geometry) = {
            let xdg = self.ref_mut(state);
            // Committed unless an ack arrived after this commit was captured.
            xdg.last_acked_committed = xdg.acked_serial() == capture.acked_serial;
            if role_changes.apply_window_geometry {
                if let Some(geometry) = capture.window_geometry {
                    xdg.current_window_geometry = Some(geometry);
                }
            }
            (xdg.role_object, xdg.current_window_geometry)
        };
        if role_changes.apply_window_geometry {
            if let RoleObject::Toplevel(id) = role_object {
                if let Some(toplevel) = id.try_ref_mut(state) {
                    toplevel.set_window_geometry(current_window_geometry);
                }
            }
        }
        if let (RoleObject::Toplevel(id), Some(icon)) = (role_object, capture.icon.clone()) {
            let applied = id.try_ref_mut(state).map(|toplevel| {
                toplevel.set_icon(icon);
                let window = toplevel.window();
                let metadata = toplevel.metadata();
                (window, metadata)
            });
            if let Some((window, (tag, description, icon))) = applied {
                crate::capture::note_window_metadata(
                    state,
                    dispatcher,
                    window,
                    tag,
                    description,
                    icon,
                );
            }
        }
        if role_changes.initial_commit_complete {
            self.ref_mut(state).initial_commit_complete = true;
        }
        if role_changes.reset_on_unmap {
            let popups: Vec<_> = self
                .rref(state)
                .popup_children()
                .iter()
                .copied()
                .filter(|popup| popup.exists(state))
                .collect();
            if !popups.is_empty() {
                client.dismiss_popup_ids(state, dispatcher, popups, None);
            }
            if let RoleObject::Toplevel(id) = role_object {
                id.ref_mut(state).reset_on_unmap();
            }
            self.ref_mut(state).reset_configure_state();
        }
        let release = self
            .ref_mut(state)
            .release_resize_throttle_on_commit(capture.acked_serial);
        if release {
            if let RoleObject::Toplevel(xdg_toplevel) = role_object {
                dispatcher.dispatch_to(
                    client.client_id(),
                    crate::clients::ClientAction::FlushDeferredResizeConfigure { xdg_toplevel },
                );
            }
        }
    }

    /// Request-time capture of the xdg part of a commit. Runs only after every
    /// check of the commit passed.
    pub(crate) fn take_commit_capture(
        self,
        state: &mut State,
        kind: XdgCommitKind,
    ) -> XdgCommitCapture {
        let (acked_serial, role_object, window_geometry) = {
            let xdg = self.ref_mut(state);
            let acked_serial = xdg.acked_serial();
            match kind {
                XdgCommitKind::Initial => xdg.initial_commit_requested = true,
                XdgCommitKind::Unmap => {
                    xdg.initial_commit_requested = false;
                    xdg.last_acked = None;
                    xdg.pending_configures.clear();
                }
                XdgCommitKind::Map | XdgCommitKind::Other => {}
            }
            (acked_serial, xdg.role_object, xdg.pending_window_geometry.take())
        };
        if let RoleObject::Popup(id) = role_object {
            match kind {
                XdgCommitKind::Map => {
                    if let Some(mut popup) = id.try_ref_mut(state) {
                        popup.set_map_requested(true);
                    }
                }
                XdgCommitKind::Unmap => {
                    if let Some(mut popup) = id.try_ref_mut(state) {
                        popup.set_map_requested(false);
                    }
                }
                XdgCommitKind::Initial | XdgCommitKind::Other => {}
            }
        }
        let (icon, min_size, max_size) = match role_object {
            RoleObject::Toplevel(id) => id
                .try_ref_mut(state)
                .map(|toplevel| {
                    let icon = toplevel.take_pending_icon();
                    let (min_size, max_size) = toplevel.take_pending_size_constraints();
                    (icon, min_size, max_size)
                })
                .unwrap_or((None, None, None)),
            RoleObject::None | RoleObject::Popup(_) => (None, None, None),
        };
        XdgCommitCapture {
            initial: kind == XdgCommitKind::Initial,
            window_geometry,
            acked_serial,
            reset_on_unmap: kind == XdgCommitKind::Unmap,
            icon,
            min_size,
            max_size,
        }
    }

    /// Apply half of the xdg part of a commit, from its check and capture.
    pub(crate) fn apply_commit(
        self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        capture: &XdgCommitCapture,
        configure_bounds: Option<(i32, i32)>,
    ) -> CommitRoleChanges {
        let (surface_id, role_object, committed_window_geometry) = {
            let xdg = self.rref(state);
            (xdg.wl_surface, xdg.role_object, xdg.geometry_after_this_commit(capture))
        };
        let mut role_changes = CommitRoleChanges {
            apply_window_geometry: capture.window_geometry.is_some(),
            reset_on_unmap: capture.reset_on_unmap,
            ..Default::default()
        };

        let mut size_constraints_changed = None;
        if let RoleObject::Toplevel(id) = role_object {
            if capture.min_size.is_some() || capture.max_size.is_some() {
                if let Some(toplevel) = id.try_ref_mut(state) {
                    if toplevel.apply_committed_size_constraints(capture.min_size, capture.max_size)
                    {
                        size_constraints_changed = Some(toplevel.window());
                    }
                }
            }
        }

        if capture.initial {
            match role_object {
                RoleObject::None => {
                    unreachable!("check_commit rejects an initial commit without a role object")
                }
                RoleObject::Toplevel(id) => {
                    let desired_decoration_mode = id.try_ref(state).map(|toplevel| {
                        state.xdg_decoration_mode_for_surface(toplevel.has_decoration_object())
                    });
                    if let Some(mode) = desired_decoration_mode {
                        if let Some(mut toplevel) = id.try_ref_mut(state) {
                            toplevel.schedule_decoration_mode(mode);
                        }
                    }
                    let fallback_decoration_insets = state.frame_insets();
                    let target_min_size = id
                        .try_ref(state)
                        .and_then(|toplevel| toplevel.minimum_size());
                    let surface_decoration_insets = fallback_decoration_insets;
                    let restore = id.try_ref_mut(state).and_then(|mut toplevel| {
                        toplevel
                            .take_pending_session_restore()
                            .map(|(session_id, record)| {
                                (
                                    toplevel.window(),
                                    toplevel.has_parent(),
                                    toplevel.session(),
                                    session_id,
                                    record,
                                )
                            })
                    });
                    let mut session_restored = false;
                    let restored =
                        restore.and_then(|(window, has_parent, session, session_id, record)| {
                            session_restored = crate::session::apply_restore(
                                state,
                                window,
                                has_parent,
                                &session_id,
                                &record,
                            );
                            session_restored.then_some(session).flatten()
                        });
                    if let Some(toplevel) = id.try_ref_mut(state) {
                        toplevel.set_session_restored_on_initial_commit(session_restored);
                    }
                    // xdg-dialog & window-rule: apply initial workspace, floating, center, and size
                    // only on the first map when neither session restore nor toplevel drag already
                    // placed the window.
                    let mut rule_floating_size = None;
                    if !session_restored
                        && !crate::input::toplevel_drag::tracks_root(state, surface_id)
                    {
                        if let Some((window, app_id, title, floats_as_dialog, is_fullscreen)) = id
                            .try_ref(state)
                            .filter(|toplevel| !toplevel.has_mapped_once())
                            .map(|toplevel| {
                                (
                                    toplevel.window(),
                                    toplevel.app_id().to_string(),
                                    toplevel.title().to_string(),
                                    toplevel.floats_as_dialog(),
                                    toplevel.is_fullscreen(),
                                )
                            })
                        {
                            let rule = crate::window_rules::resolve_window_rules(
                                &state.config.window_rules,
                                &app_id,
                                &title,
                            );
                            if let Some(ws) = rule.workspace {
                                let current_ws =
                                    state.managed_window_state(window).map(|m| m.workspace_id);
                                if let Some(target_ws) = current_ws.and_then(|cur| {
                                    crate::window_rules::workspace_id_for_rule_index(
                                        state, cur, ws.index,
                                    )
                                }) {
                                    state.assign_window_to_workspace(window, target_ws);
                                    if ws.follow {
                                        crate::window_rules::follow_workspace_for_rule(
                                            state, dispatcher, target_ws,
                                        );
                                    }
                                } else {
                                    log::debug!(
                                        "window-rule workspace {} out of bounds for `{app_id}`",
                                        ws.index
                                    );
                                }
                            }
                            match rule.mode {
                                Some(crate::window_rules::WindowRuleMode::Fullscreen) => {
                                    state.set_window_fullscreen(window, true);
                                    if let Some(toplevel) = id.try_ref_mut(state) {
                                        toplevel.set_requested_fullscreen(true);
                                    }
                                }
                                Some(crate::window_rules::WindowRuleMode::Maximized) => {
                                    if !is_fullscreen {
                                        state.set_window_maximized(window, true);
                                    }
                                }
                                Some(crate::window_rules::WindowRuleMode::Floating) => {
                                    if !is_fullscreen {
                                        let can_float = state
                                            .managed_window_state(window)
                                            .is_some_and(|managed| {
                                                managed.mode
                                                    == crate::state::ManagedWindowMode::Tiled
                                                    && !managed.fullscreen
                                            });
                                        if can_float {
                                            state.set_window_floating(window, true);
                                            if rule.center.unwrap_or(true) {
                                                if let Some(toplevel) = id.try_ref_mut(state) {
                                                    toplevel.set_center_on_map(true);
                                                }
                                            }
                                        }
                                    }
                                }
                                Some(crate::window_rules::WindowRuleMode::Tiled) => {
                                    // Explicitly tiled: overrides `floats_as_dialog`.
                                }
                                None => {
                                    if !is_fullscreen && floats_as_dialog {
                                        let can_float = state
                                            .managed_window_state(window)
                                            .is_some_and(|managed| {
                                                managed.mode
                                                    == crate::state::ManagedWindowMode::Tiled
                                                    && !managed.fullscreen
                                            });
                                        if can_float {
                                            state.set_window_floating(window, true);
                                            if rule.center.unwrap_or(true) {
                                                if let Some(toplevel) = id.try_ref_mut(state) {
                                                    toplevel.set_center_on_map(true);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(layout) = rule.workspace_layout {
                                crate::window_rules::apply_workspace_layout_rule(
                                    state, dispatcher, window, layout,
                                );
                            }
                            rule_floating_size = rule.size.filter(|_| {
                                state.managed_window_state(window).is_some_and(|m| {
                                    m.mode == crate::state::ManagedWindowMode::Floating
                                        && !m.fullscreen
                                        && !m.maximized
                                })
                            });
                        }
                    }
                    let initial_tiled_geometry = crate::tiling::initial_root_geometry_for_surface(
                        state,
                        surface_id,
                        surface_decoration_insets,
                        id.try_ref(state)
                            .map(|toplevel| toplevel.decoration_mode_for_configure())
                            .unwrap_or(xdg_toplevel::ToplevelDecorationMode::ClientSide),
                        committed_window_geometry,
                        target_min_size,
                        configure_bounds,
                    );
                    let floating_restore = if initial_tiled_geometry.is_none() {
                        id.try_ref(state)
                            .map(|toplevel| toplevel.window())
                            .filter(|window| !state.window_is_fullscreen(*window))
                            .and_then(|window| state.take_window_floating_restore(window))
                    } else {
                        None
                    };
                    let initial_floating_size = floating_restore
                        .map(|r| r.configure_size)
                        .or(rule_floating_size);
                    if let Some(session) = restored {
                        if let Some(session) = session.try_ref(state) {
                            session.send_event(
                                crate::protocol_generated::xdg_toplevel_session_v1::Event::Restored,
                                dispatcher,
                            );
                        }
                    }
                    id.send_initial_configure(
                        state,
                        configure_bounds,
                        initial_tiled_geometry,
                        initial_floating_size,
                        self,
                        dispatcher,
                    );
                    role_changes.initial_commit_complete = true;
                    return role_changes;
                }
                RoleObject::Popup(id) => {
                    id.send_initial_configure(self, client, state, dispatcher);
                    role_changes.initial_commit_complete = true;
                    return role_changes;
                }
            }
        }

        if !capture.reset_on_unmap {
            if let Some(window) = size_constraints_changed {
                let floated = matches!(
                    role_object,
                    RoleObject::Toplevel(id)
                        if id.maybe_float_late_fixed_size(
                            state,
                            self,
                            surface_id,
                            window,
                            configure_bounds,
                            dispatcher,
                        )
                );
                if !floated {
                    xdg_toplevel::XdgToplevel::relayout_after_constraint_change(
                        window, state, dispatcher,
                    );
                }
            }
        }

        role_changes
    }

    /// Check, capture and apply one commit of the xdg part, back to back.
    #[cfg(test)]
    pub(crate) fn test_commit(
        self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        has_pending_buffer_attach: bool,
        is_null_buffer_commit: bool,
        configure_bounds: Option<(i32, i32)>,
    ) -> Option<CommitRoleChanges> {
        let kind = self.rref(state).check_commit(
            client,
            dispatcher,
            has_pending_buffer_attach,
            is_null_buffer_commit,
        )?;
        let capture = self.take_commit_capture(state, kind);
        let role_changes = self.apply_commit(client, state, dispatcher, &capture, configure_bounds);
        self.apply_commit_role_changes(client, state, dispatcher, role_changes, &capture);
        Some(role_changes)
    }

    pub(crate) fn destroy_toplevel_role(
        self,
        state: &mut State,
        toplevel: Resolved<XdgToplevelId>,
    ) {
        let wl_surface = {
            let xdg = self.ref_mut(state);
            if xdg.role_object != RoleObject::Toplevel(toplevel) {
                return;
            }
            xdg.role_object = RoleObject::None;
            xdg.reset_configure_state();
            xdg.clear_request_state();
            xdg.wl_surface
        };
        if let Some(surface) = wl_surface.try_ref_mut(state) {
            surface.bump_role_epoch();
        }
    }

    pub(crate) fn destroy_popup_role(self, state: &mut State, popup: Resolved<XdgPopupId>) {
        let wl_surface = {
            let xdg = self.ref_mut(state);
            if xdg.role_object != RoleObject::Popup(popup) {
                return;
            }
            xdg.role_object = RoleObject::None;
            xdg.reset_configure_state();
            xdg.clear_request_state();
            xdg.wl_surface
        };
        if let Some(surface) = wl_surface.try_ref_mut(state) {
            surface.bump_role_epoch();
        }
    }
}

impl WaylandObject for XdgSurface {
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
        use xdg_surface::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            request if this.rref(state).surface_gone(state) && !matches!(request, Destroy) => {}
            Destroy => {
                if this.rref(state).has_live_role_object() {
                    this.rref(state).send_surface_error(
                        client,
                        dispatcher,
                        xdg_surface::Error::DefunctRoleObject,
                        "xdg_surface destroyed before its role object",
                    );
                    return Ok(());
                }
                this.delete_self(client, state, dispatcher);
            }
            GetToplevel { id } => {
                if this
                    .ref_mut(state)
                    .set_role_kind(RoleKind::Toplevel, client, dispatcher)
                    .is_err()
                {
                    return Ok(());
                }
                let window = state.allocate_window_id();
                let (wm_base_version, wl_surface) = {
                    let xdg = this.rref(state);
                    (xdg.wm_base_version, xdg.wl_surface)
                };
                let xdg_toplevel =
                    xdg_toplevel::XdgToplevel::new(id, this, wm_base_version, window);
                xdg_toplevel.send_capabilities(dispatcher);
                let (toplevel, _) = client.insert_object(state, xdg_toplevel);
                toplevel.ref_mut(state).bind_object_id(toplevel.object_id());
                this.ref_mut(state).role_object = RoleObject::Toplevel(toplevel);
                state.insert_window(window, wl_surface, toplevel.object_id());
            }
            GetPopup { id, parent, positioner } => {
                let positioner = client.resolve_or_disconnect(positioner, state, dispatcher)?;

                let parent = match parent.to_opt() {
                    None => None,
                    Some(parent) if parent == this.wayland_id() => {
                        this.rref(state).send_wm_base_error(
                            client,
                            dispatcher,
                            xdg_wm_base::Error::InvalidPopupParent,
                            "a popup cannot be its own parent",
                        );
                        return Ok(());
                    }
                    Some(parent) => Some(client.resolve_or_disconnect(parent, state, dispatcher)?),
                };

                let positioner_state = positioner.rref(state).snapshot();
                if !positioner_state.is_complete() {
                    this.rref(state).send_wm_base_error(
                        client,
                        dispatcher,
                        xdg_wm_base::Error::InvalidPositioner,
                        "xdg_surface.get_popup requires a complete xdg_positioner",
                    );
                    return Ok(());
                }

                if let Some(parent_surface_id) = parent {
                    let valid_parent = {
                        let parent_surface = parent_surface_id.try_ref(state).unwrap();
                        !parent_surface.surface_gone(state)
                            && (parent_surface.is_toplevel_parent()
                                || parent_surface.is_popup_parent())
                    };
                    if !valid_parent {
                        this.rref(state).send_wm_base_error(
                            client,
                            dispatcher,
                            xdg_wm_base::Error::InvalidPopupParent,
                            "popup parent must be a toplevel or a popup",
                        );
                        return Ok(());
                    }
                    if let Some(parent_wl) =
                        parent_surface_id.try_ref(state).map(XdgSurface::wl_surface)
                    {
                        let parent_depth =
                            crate::wayland_objects::wl_surface::surface_tree_ancestor_depth(
                                parent_wl, state,
                            );
                        let (wl_surface, popup_children) = {
                            let xdg = this.rref(state);
                            (xdg.wl_surface, xdg.popup_children.clone())
                        };
                        let mut child_height =
                            crate::wayland_objects::wl_surface::surface_tree_descendant_depth(
                                wl_surface, state,
                            );
                        for popup_id in &popup_children {
                            if let Some(popup_wl) = popup_id
                                .try_ref(state)
                                .and_then(|popup| popup.xdg_surface().try_ref(state))
                                .map(XdgSurface::wl_surface)
                            {
                                let h = crate::wayland_objects::wl_surface::surface_tree_descendant_depth(
                                    popup_wl, state,
                                )
                                .saturating_add(1);
                                child_height = child_height.max(h);
                            }
                        }
                        if parent_depth.saturating_add(1).saturating_add(child_height)
                            > crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH
                        {
                            this.rref(state).send_wm_base_error(
                                client,
                                dispatcher,
                                xdg_wm_base::Error::InvalidPopupParent,
                                "popup nesting exceeds maximum surface tree depth",
                            );
                            return Ok(());
                        }
                    }
                }

                if this
                    .ref_mut(state)
                    .set_role_kind(RoleKind::Popup, client, dispatcher)
                    .is_err()
                {
                    return Ok(());
                }
                let (wm_base_version, wl_surface) = {
                    let xdg = this.rref(state);
                    (xdg.wm_base_version, xdg.wl_surface)
                };
                let popup_obj = XdgPopup::new(id, this, parent, positioner_state, wm_base_version);
                let (popup, _) = client.insert_object(state, popup_obj);
                this.ref_mut(state).role_object = RoleObject::Popup(popup);
                let _ = state.clear_root_surface_workspace_assignment(wl_surface);
                if let Some(parent_surface_id) = parent {
                    let parent_surface = parent_surface_id.ref_mut(state);
                    parent_surface.add_popup_child(popup);
                }
            }
            SetWindowGeometry { x, y, width, height } => {
                let Some(window_geometry) = RectI::new(x, y, width, height) else {
                    this.rref(state).send_surface_error(
                        client,
                        dispatcher,
                        xdg_surface::Error::InvalidSize,
                        "xdg_surface.set_window_geometry requires positive dimensions",
                    );
                    return Ok(());
                };
                if window_geometry.is_empty() {
                    this.rref(state).send_surface_error(
                        client,
                        dispatcher,
                        xdg_surface::Error::InvalidSize,
                        "xdg_surface.set_window_geometry requires positive dimensions",
                    );
                    return Ok(());
                }
                this.ref_mut(state).pending_window_geometry = Some(window_geometry);
            }
            AckConfigure { serial } => {
                let (role_object, acked) = {
                    let xdg = this.ref_mut(state);
                    let Some(position) = xdg
                        .pending_configures
                        .iter()
                        .position(|configure| configure.serial == serial)
                    else {
                        xdg.send_surface_error(
                            client,
                            dispatcher,
                            xdg_surface::Error::InvalidSerial,
                            "xdg_surface.ack_configure referenced an unknown serial",
                        );
                        return Ok(());
                    };

                    let acked = xdg.pending_configures[position].clone();
                    xdg.pending_configures.drain(..=position);
                    xdg.last_acked = Some(acked.clone());
                    xdg.last_acked_committed = false;
                    (xdg.role_object, acked)
                };

                match (role_object, acked.state) {
                    (
                        RoleObject::Toplevel(id),
                        ConfigureState::Toplevel(ToplevelConfigureState {
                            width,
                            height,
                            states,
                            decoration_mode,
                        }),
                    ) => {
                        let toplevel = id.ref_mut(state);
                        toplevel.apply_acked_configure(width, height, states, decoration_mode);
                    }
                    (
                        RoleObject::Popup(popup_resolved),
                        ConfigureState::Popup(PopupConfigureState { geometry }),
                    ) => {
                        let popup = popup_resolved.ref_mut(state);
                        popup.apply_acked_configure(geometry);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(XdgSurface);

pub mod xdg_toplevel {
    use std::{collections::BTreeSet, rc::Rc};

    use crate::{
        clients::{
            Client, ClientAction, ClientDispatcher, ClientId, EventWriter, RawRequest, Resolved,
        },
        drm::{begin_managed_toplevel_close_id, request_outputs},
        object::{Parser, RequestResult, WaylandObject},
        protocol_generated::{
            xdg_toplevel as proto_xdg_toplevel, zxdg_toplevel_decoration_v1, Array, WaylandId,
            XdgDialogV1Id, XdgToplevelDragV1Id, XdgToplevelId, XdgToplevelSessionV1Id,
            ZxdgToplevelDecorationV1Id,
        },
        region::RectI,
        runner::Dispatcher,
        state::{ObjectId, State},
        wayland_objects::{
            wl_display::WlDisplay, zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
        },
        window::{Toplevel, WindowId},
    };

    pub use crate::window::{InteractiveSizeConstraints, ToplevelDecorationMode};

    use super::XdgSurface;

    #[derive(Debug)]
    pub struct XdgToplevel {
        id: XdgToplevelId,
        window: WindowId,
        /// Owning client. Known when the toplevel is constructed.
        client_id: ClientId,
        /// Object id, filled in once the toplevel is inserted. Close and resize dispatch this.
        object_id: Option<ObjectId>,
        xdg_surface: Resolved<super::XdgSurfaceId>,
        wm_base_version: u32,
        title: String,
        app_id: String,
        tag: Option<String>,
        description: Option<String>,
        icon: Option<Rc<crate::toplevel_icon::ToplevelIcon>>,
        pending_icon: Option<Option<Rc<crate::toplevel_icon::ToplevelIcon>>>,
        session: Option<Resolved<XdgToplevelSessionV1Id>>,
        pending_session_restore: Option<(String, crate::session_store::ToplevelRecord)>,
        session_restored_on_initial_commit: bool,
        toplevel_drag: Option<Resolved<XdgToplevelDragV1Id>>,
        /// Live `xdg_dialog_v1` for this toplevel.
        dialog: Option<Resolved<XdgDialogV1Id>>,
        /// The last request on that dialog was `set_modal`.
        dialog_modal: bool,
        /// Floated as a dialog; center on the next map.
        center_on_map: bool,
        parent: Option<Resolved<XdgToplevelId>>,
        parent_window: Option<WindowId>,
        /// Import whose `set_parent_of` set `parent`. `None` when the client's own
        /// `set_parent` set it, or there is no parent.
        foreign_parent: Option<crate::wayland_objects::xdg_foreign::ImportedRef>,
        min_size: Option<(i32, i32)>,
        max_size: Option<(i32, i32)>,
        pending_min_size: Option<Option<(i32, i32)>>,
        pending_max_size: Option<Option<(i32, i32)>>,
        requested_fullscreen: bool,
        requested_maximized: bool,
        /// First mapped buffer has been committed. Later configures keep `Maximized`.
        mapped_once: bool,
        /// Client maximize request last published to foreign-toplevel.
        /// The protocol `Maximized` bit is forced after map and is not this flag.
        published_maximized: bool,
        /// `Fullscreen` bit last sent in `xdg_toplevel.configure`.
        published_fullscreen: bool,
        current_width: i32,
        current_height: i32,
        current_states: BTreeSet<proto_xdg_toplevel::State>,
        /// Compositor-side activation: this toplevel's root holds keyboard focus.
        activated: bool,
        decoration_mode: ToplevelDecorationMode,
        pending_decoration_mode: Option<ToplevelDecorationMode>,
        window_geometry: Option<RectI>,
        decoration_object: Option<Resolved<ZxdgToplevelDecorationV1Id>>,
        /// Version 2+ decorations switch back to an unnegotiated mode on the next surface commit.
        decoration_revert_on_commit: bool,
        /// `configure_bounds` passed with the last configure, sent or not (old
        /// clients do not get the event).
        last_configure_bounds: Option<(i32, i32)>,
    }

    impl XdgToplevel {
        /// The `wl_surface` of this toplevel was destroyed first: only `destroy`
        /// still does anything.
        fn surface_gone(&self, state: &State) -> bool {
            self.xdg_surface
                .try_ref(state)
                .is_some_and(|xdg_surface| xdg_surface.surface_gone(state))
        }

        pub fn new(
            id: XdgToplevelId,
            xdg_surface: Resolved<super::XdgSurfaceId>,
            wm_base_version: u32,
            window: WindowId,
        ) -> Self {
            Self {
                id,
                window,
                client_id: xdg_surface.client_id(),
                object_id: None,
                xdg_surface,
                wm_base_version,
                title: String::new(),
                app_id: String::new(),
                tag: None,
                description: None,
                icon: None,
                pending_icon: None,
                session: None,
                pending_session_restore: None,
                session_restored_on_initial_commit: false,
                toplevel_drag: None,
                dialog: None,
                dialog_modal: false,
                center_on_map: false,
                parent: None,
                parent_window: None,
                foreign_parent: None,
                min_size: None,
                max_size: None,
                pending_min_size: None,
                pending_max_size: None,
                requested_fullscreen: false,
                requested_maximized: false,
                mapped_once: false,
                published_maximized: false,
                published_fullscreen: false,
                current_width: 0,
                current_height: 0,
                current_states: BTreeSet::default(),
                activated: false,
                decoration_mode: ToplevelDecorationMode::ClientSide,
                pending_decoration_mode: None,
                window_geometry: None,
                decoration_object: None,
                decoration_revert_on_commit: false,
                last_configure_bounds: None,
            }
        }

        fn send_error(
            &self,
            client: &Client,
            dispatcher: &mut ClientDispatcher,
            code: proto_xdg_toplevel::Error,
            message: impl AsRef<str>,
        ) {
            client.send_protocol_error(dispatcher, self.id.into(), code as u32, message);
        }

        /// `Tiled*` since xdg_toplevel state version 2. Hyprland pushes all four at creation.
        const TILED_STATES_SINCE: u32 = 2;

        /// Hyprland forces these so clients that skip xdg-decoration still drop CSD.
        /// All four `Tiled*` states from the first configure. `Maximized` after the first
        /// map, including fullscreen, and never removed. Real tiling stays in `tiled_edges`.
        fn forced_shell_states(&self) -> BTreeSet<proto_xdg_toplevel::State> {
            let mut states = BTreeSet::default();
            if self.wm_base_version >= Self::TILED_STATES_SINCE {
                states.insert(proto_xdg_toplevel::State::TiledLeft);
                states.insert(proto_xdg_toplevel::State::TiledRight);
                states.insert(proto_xdg_toplevel::State::TiledTop);
                states.insert(proto_xdg_toplevel::State::TiledBottom);
            }
            if self.mapped_once {
                states.insert(proto_xdg_toplevel::State::Maximized);
            }
            states
        }

        fn shell_states(&self, fullscreen: bool, resizing: bool) -> Vec<u32> {
            let mut states = self.forced_shell_states();
            if fullscreen {
                states.insert(proto_xdg_toplevel::State::Fullscreen);
            }
            if resizing {
                states.insert(proto_xdg_toplevel::State::Resizing);
            }
            if self.activated {
                states.insert(proto_xdg_toplevel::State::Activated);
            }
            for state in self.current_states.iter().cloned() {
                if matches!(state, proto_xdg_toplevel::State::Suspended) {
                    states.insert(state);
                }
            }
            states.into_iter().map(|state| state as u32).collect()
        }

        fn effective_states(&self) -> Vec<u32> {
            self.shell_states(self.requested_fullscreen, false)
        }

        fn layout_states(&self, fullscreen: bool, resizing: bool) -> Vec<u32> {
            self.shell_states(fullscreen, resizing)
        }

        /// Ask the client to close. Sway's `kill` sends this request and leaves the client
        /// connected; the client may ignore it.
        pub(crate) fn send_close(&self, dispatcher: &mut ClientDispatcher) {
            self.send_event(proto_xdg_toplevel::Event::Close, dispatcher);
        }

        fn send_configure(
            &self,
            width: i32,
            height: i32,
            states: &[u32],
            dispatcher: &mut ClientDispatcher,
        ) {
            self.send_event(
                proto_xdg_toplevel::Event::Configure {
                    width,
                    height,
                    states: Array::from_u32s(states),
                },
                dispatcher,
            );
        }

        fn preserved_configure_size_and_resizing(
            &self,
            xdg_surface: &XdgSurface,
        ) -> (i32, i32, bool) {
            match xdg_surface.latest_toplevel_configure() {
                Some(latest) => (
                    latest.width,
                    latest.height,
                    latest
                        .states
                        .contains(&(proto_xdg_toplevel::State::Resizing as u32)),
                ),
                None => (self.current_width, self.current_height, false),
            }
        }

        pub(crate) fn configure_bounds_for_xdg_surface(
            _client: &Client,
            state: &State,
            xdg_surface: &XdgSurface,
        ) -> Option<(i32, i32)> {
            state.configure_bounds_for_surface(xdg_surface.wl_surface(), None)
        }

        fn send_configure_bounds(
            &mut self,
            configure_bounds: Option<(i32, i32)>,
            dispatcher: &mut ClientDispatcher,
        ) {
            self.last_configure_bounds = configure_bounds;
            if self.wm_base_version < proto_xdg_toplevel::CONFIGURE_BOUNDS_SINCE {
                return;
            }
            let Some((width, height)) = configure_bounds else {
                return;
            };
            self.send_event(
                proto_xdg_toplevel::Event::ConfigureBounds { width, height },
                dispatcher,
            );
        }

        pub fn apply_acked_configure(
            &mut self,
            width: i32,
            height: i32,
            states: Vec<u32>,
            decoration_mode: ToplevelDecorationMode,
        ) {
            self.current_width = width;
            self.current_height = height;
            self.current_states = states.into_iter().filter_map(decode_state).collect();
            self.decoration_mode = decoration_mode;
            self.pending_decoration_mode = None;
        }

        pub fn xdg_surface(&self) -> Resolved<super::XdgSurfaceId> {
            self.xdg_surface
        }

        pub fn toplevel_id(&self) -> XdgToplevelId {
            self.id
        }

        pub fn window(&self) -> WindowId {
            self.window
        }

        pub(crate) fn toplevel_drag(&self) -> Option<Resolved<XdgToplevelDragV1Id>> {
            self.toplevel_drag
        }

        pub(crate) fn set_toplevel_drag(&mut self, drag: Option<Resolved<XdgToplevelDragV1Id>>) {
            self.toplevel_drag = drag;
        }

        pub(crate) fn bind_object_id(&mut self, object_id: ObjectId) {
            self.object_id = Some(object_id);
        }

        pub(crate) fn resolved(&self) -> Option<Resolved<XdgToplevelId>> {
            Some(Resolved::new(self.client_id, self.id, self.object_id?))
        }

        pub fn interactive_size_constraints(&self) -> InteractiveSizeConstraints {
            InteractiveSizeConstraints::new(self.min_size, self.max_size)
        }

        pub fn clamp_interactive_size(&self, width: i32, height: i32) -> (i32, i32) {
            self.interactive_size_constraints().clamp(width, height)
        }

        pub fn minimum_size(&self) -> Option<(i32, i32)> {
            self.min_size.and_then(|(width, height)| {
                let width = if width > 0 { width } else { 1 };
                let height = if height > 0 { height } else { 1 };
                ((width > 1) || (height > 1) || self.min_size == Some((1, 1)))
                    .then_some((width, height))
            })
        }

        pub fn decoration_mode(&self) -> ToplevelDecorationMode {
            self.decoration_mode
        }

        pub fn decoration_mode_for_configure(&self) -> ToplevelDecorationMode {
            self.pending_decoration_mode.unwrap_or(self.decoration_mode)
        }

        /// True when a configure with these values would repeat the last one
        /// sent, so it can be skipped.
        pub(super) fn configure_is_current(
            &self,
            xdg_surface: &XdgSurface,
            width: i32,
            height: i32,
            states: &[u32],
            configure_bounds: Option<(i32, i32)>,
        ) -> bool {
            let Some(latest) = xdg_surface.latest_toplevel_configure() else {
                return false;
            };
            latest.width == width
                && latest.height == height
                && latest.states == states
                && latest.decoration_mode == self.decoration_mode_for_configure()
                && self.last_configure_bounds == configure_bounds
        }

        pub fn requested_decoration_mode(&self, state: &State) -> Option<ToplevelDecorationMode> {
            self.decoration_object.and_then(|decoration| {
                decoration
                    .try_ref(state)
                    .and_then(ZxdgToplevelDecorationV1::requested_mode)
            })
        }

        pub fn window_geometry(&self) -> Option<RectI> {
            self.window_geometry
        }

        pub fn title(&self) -> &str {
            &self.title
        }

        pub fn app_id(&self) -> &str {
            &self.app_id
        }

        pub(crate) fn set_tag(&mut self, tag: Option<String>) -> bool {
            if self.tag == tag {
                return false;
            }
            self.tag = tag;
            true
        }

        pub(crate) fn session(&self) -> Option<Resolved<XdgToplevelSessionV1Id>> {
            self.session
        }

        pub(crate) fn set_session(&mut self, session: Option<Resolved<XdgToplevelSessionV1Id>>) {
            self.session = session;
        }

        pub(crate) fn set_pending_session_restore(
            &mut self,
            pending: Option<(String, crate::session_store::ToplevelRecord)>,
        ) {
            self.pending_session_restore = pending;
        }

        pub(crate) fn pending_session_restore(
            &self,
        ) -> Option<&(String, crate::session_store::ToplevelRecord)> {
            self.pending_session_restore.as_ref()
        }

        pub(crate) fn take_pending_session_restore(
            &mut self,
        ) -> Option<(String, crate::session_store::ToplevelRecord)> {
            self.pending_session_restore.take()
        }

        pub(crate) fn has_parent(&self) -> bool {
            self.parent_window.is_some()
        }

        pub(crate) fn foreign_parent(
            &self,
        ) -> Option<crate::wayland_objects::xdg_foreign::ImportedRef> {
            self.foreign_parent
        }

        /// Parent from another client's export, set by `zxdg_imported_*.set_parent_of`.
        pub(crate) fn set_foreign_parent(
            &mut self,
            parent: Resolved<XdgToplevelId>,
            parent_window: WindowId,
            imported: crate::wayland_objects::xdg_foreign::ImportedRef,
        ) {
            self.parent = Some(parent);
            self.parent_window = Some(parent_window);
            self.foreign_parent = Some(imported);
        }

        /// Drop the parent when `imported` set it. Returns whether it did.
        pub(crate) fn clear_foreign_parent(
            &mut self,
            imported: crate::wayland_objects::xdg_foreign::ImportedRef,
        ) -> bool {
            if self.foreign_parent != Some(imported) {
                return false;
            }
            self.parent = None;
            self.parent_window = None;
            self.foreign_parent = None;
            true
        }

        pub(crate) fn dialog(&self) -> Option<Resolved<XdgDialogV1Id>> {
            self.dialog
        }

        pub(crate) fn attach_dialog(&mut self, dialog: Resolved<XdgDialogV1Id>) {
            self.dialog = Some(dialog);
            self.dialog_modal = false;
        }

        pub(crate) fn detach_dialog(&mut self) {
            self.dialog = None;
            self.dialog_modal = false;
        }

        pub(crate) fn set_dialog_modal(&mut self, modal: bool) {
            self.dialog_modal = modal;
        }

        /// Parent window while this toplevel is a modal dialog.
        pub(crate) fn dialog_modal_parent(&self) -> Option<WindowId> {
            if self.dialog.is_some() && self.dialog_modal && self.parent.is_some() {
                self.parent_window
            } else {
                None
            }
        }

        /// True when the client committed equal, non-zero minimum and maximum sizes.
        pub(crate) fn is_fixed_size(&self) -> bool {
            matches!(
                (self.min_size, self.max_size),
                (Some((min_w, min_h)), Some((max_w, max_h)))
                    if min_w > 0 && min_h > 0 && min_w == max_w && min_h == max_h
            )
        }

        /// A live `xdg_dialog_v1`, a live parent toplevel, or equal non-zero min/max size:
        /// floats at the first initial commit unless overridden by a `window-rule`.
        pub(crate) fn floats_as_dialog(&self) -> bool {
            self.dialog.is_some()
                || (self.parent.is_some() && self.parent_window.is_some())
                || self.is_fixed_size()
        }

        /// Parent window, `None` once `set_parent(null)` or an unmap cleared `parent`.
        pub(crate) fn dialog_parent_window(&self) -> Option<WindowId> {
            self.parent.and(self.parent_window)
        }

        pub(crate) fn has_mapped_once(&self) -> bool {
            self.mapped_once
        }

        pub(crate) fn set_session_restored_on_initial_commit(&mut self, restored: bool) {
            self.session_restored_on_initial_commit = restored;
        }

        pub(crate) fn session_restored_on_initial_commit(&self) -> bool {
            self.session_restored_on_initial_commit
        }

        pub(crate) fn set_center_on_map(&mut self, center: bool) {
            self.center_on_map = center;
        }

        pub(crate) fn take_center_on_map(&mut self) -> bool {
            std::mem::take(&mut self.center_on_map)
        }

        #[cfg(test)]
        pub(crate) fn test_center_on_map(&self) -> bool {
            self.center_on_map
        }

        pub(crate) fn set_description(&mut self, description: Option<String>) -> bool {
            if self.description == description {
                return false;
            }
            self.description = description;
            true
        }

        pub(crate) fn set_pending_icon(
            &mut self,
            pending: Option<Rc<crate::toplevel_icon::ToplevelIcon>>,
        ) {
            self.pending_icon = Some(pending);
        }

        pub(crate) fn take_pending_icon(
            &mut self,
        ) -> Option<Option<Rc<crate::toplevel_icon::ToplevelIcon>>> {
            self.pending_icon.take()
        }

        pub(crate) fn set_icon(&mut self, icon: Option<Rc<crate::toplevel_icon::ToplevelIcon>>) {
            self.icon = icon;
        }

        pub(crate) fn metadata(
            &self,
        ) -> (Option<String>, Option<String>, Option<crate::capture::IconSummary>) {
            (
                self.tag.clone(),
                self.description.clone(),
                self.icon.as_ref().map(|icon| icon.summary()),
            )
        }

        #[cfg(test)]
        pub(crate) fn test_set_identity(&mut self, title: &str, app_id: &str) {
            self.title = title.to_string();
            self.app_id = app_id.to_string();
        }

        pub(crate) fn published_shell_state(&self) -> (bool, bool) {
            (self.published_maximized, self.published_fullscreen)
        }

        pub(crate) fn parent_toplevel(&self) -> Option<Resolved<XdgToplevelId>> {
            self.parent
        }

        /// Remember the shell bits just sent to the client. A mapped toplevel copies them onto
        /// the shared capture record once the configure is queued.
        fn note_published_shell_state(
            &mut self,
            states: &[u32],
            compositor_maximized: bool,
        ) -> Option<(WindowId, bool, bool)> {
            // The protocol `Maximized` bit is forced after map. Foreign toplevel and
            // capture follow the client's request or compositor-driven maximize, as
            // Hyprland's fullscreen controller does.
            let maximized = self.requested_maximized || compositor_maximized;
            let fullscreen = states.contains(&(proto_xdg_toplevel::State::Fullscreen as u32));
            if self.published_maximized == maximized && self.published_fullscreen == fullscreen {
                return None;
            }
            self.published_maximized = maximized;
            self.published_fullscreen = fullscreen;
            Some((self.window, maximized, fullscreen))
        }

        pub fn set_decoration_mode(&mut self, mode: ToplevelDecorationMode) -> bool {
            if self.decoration_mode == mode {
                return false;
            }
            self.decoration_mode = mode;
            true
        }

        pub fn schedule_decoration_mode(&mut self, mode: ToplevelDecorationMode) -> bool {
            if self.decoration_mode_for_configure() == mode {
                return false;
            }
            self.pending_decoration_mode = Some(mode);
            true
        }

        pub fn set_window_geometry(&mut self, window_geometry: Option<RectI>) {
            self.window_geometry = window_geometry;
        }

        pub fn has_decoration_object(&self) -> bool {
            self.decoration_object.is_some()
        }

        pub fn decoration_object(&self) -> Option<Resolved<ZxdgToplevelDecorationV1Id>> {
            self.decoration_object
        }

        pub fn set_decoration_object(
            &mut self,
            decoration: Resolved<ZxdgToplevelDecorationV1Id>,
        ) -> bool {
            if self.decoration_object.is_some() {
                return false;
            }
            self.decoration_object = Some(decoration);
            self.decoration_revert_on_commit = false;
            true
        }

        pub fn clear_decoration_object(
            &mut self,
            decoration: Resolved<ZxdgToplevelDecorationV1Id>,
        ) {
            if self.decoration_object == Some(decoration) {
                self.decoration_object = None;
            }
        }

        pub fn decoration_revert_on_commit(&self) -> bool {
            self.decoration_revert_on_commit
        }

        pub fn mark_decoration_revert_on_commit(&mut self) {
            self.decoration_revert_on_commit = true;
        }

        pub fn clear_decoration_revert_on_commit(&mut self) {
            self.decoration_revert_on_commit = false;
        }

        pub fn set_requested_fullscreen(&mut self, fullscreen: bool) {
            self.requested_fullscreen = fullscreen;
        }

        /// True when the client requested maximize.
        ///
        /// Configures advertise `Maximized` after the first map so clients drop
        /// client-side decorations. That bit is not a maximize request.
        /// `CWaylandBackend::setMaximized` in Hyprland is a no-op for the same reason.
        pub fn is_maximized(&self) -> bool {
            self.requested_maximized
        }

        /// Remember that this toplevel has mapped. The forced `Maximized` bit stays set.
        pub(crate) fn note_mapped(&mut self) {
            self.mapped_once = true;
        }

        pub fn is_fullscreen(&self) -> bool {
            self.requested_fullscreen
                || self
                    .current_states
                    .contains(&proto_xdg_toplevel::State::Fullscreen)
        }

        fn has_known_configure_size(&self) -> bool {
            self.current_width > 0 && self.current_height > 0
        }

        pub(super) fn relayout_after_constraint_change(
            window: WindowId,
            state: &mut State,
            dispatcher: &mut ClientDispatcher,
        ) {
            if !state.window_is_tiled(window)
                && !state.window_is_fullscreen(window)
                && !state.window_is_maximized(window)
            {
                return;
            }
            let Some(workspace_id) = state
                .managed_window_state(window)
                .map(|managed| managed.workspace_id)
            else {
                return;
            };
            let affected_outputs = state.workspace_output_ids(workspace_id);
            crate::tiling::mark_workspace_dirty(state, workspace_id);
            state.schedule_workspace_publish(dispatcher, affected_outputs);
        }

        #[cfg(test)]
        pub(crate) fn test_set_maximized(&mut self, maximized: bool) {
            self.requested_maximized = maximized;
        }

        #[cfg(test)]
        pub(crate) fn test_set_fullscreen(&mut self, fullscreen: bool) {
            self.requested_fullscreen = fullscreen;
        }

        #[cfg(test)]
        pub(crate) fn test_current_size(&self) -> (i32, i32) {
            (self.current_width, self.current_height)
        }

        #[cfg(test)]
        pub(crate) fn test_current_states(&self) -> Vec<u32> {
            self.current_states
                .iter()
                .cloned()
                .map(|state| state as u32)
                .collect()
        }

        #[cfg(test)]
        pub(crate) fn test_set_interactive_size_constraints(
            &mut self,
            min_size: Option<(i32, i32)>,
            max_size: Option<(i32, i32)>,
        ) {
            self.min_size = min_size;
            self.max_size = max_size;
        }

        #[cfg(test)]
        pub(crate) fn test_set_decoration_mode(&mut self, mode: ToplevelDecorationMode) {
            self.decoration_mode = mode;
        }

        #[cfg(test)]
        pub(super) fn test_set_last_configure_bounds(&mut self, bounds: Option<(i32, i32)>) {
            self.last_configure_bounds = bounds;
        }

        pub fn reset_on_unmap(&mut self) {
            // `mapped_once` stays set. Hyprland never removes the forced maximized state.
            self.parent = None;
            self.requested_fullscreen = false;
            self.requested_maximized = false;
            self.current_width = 0;
            self.current_height = 0;
            self.current_states.clear();
            self.activated = false;
            self.decoration_mode = ToplevelDecorationMode::ClientSide;
            self.pending_decoration_mode = None;
            self.window_geometry = None;
            self.pending_min_size = None;
            self.pending_max_size = None;
            self.session_restored_on_initial_commit = false;
        }

        /// Set the compositor activation flag. The next configure carries it.
        pub(crate) fn set_activated(&mut self, activated: bool) {
            self.activated = activated;
        }

        /// `wm_capabilities` exists only since xdg_wm_base version 5; older clients (e.g. wev) must
        /// not receive wire opcode 3 or libwayland aborts with a NULL listener.
        pub fn send_capabilities(&self, dispatcher: &mut ClientDispatcher) {
            if self.wm_base_version < proto_xdg_toplevel::WM_CAPABILITIES_SINCE {
                return;
            }
            use proto_xdg_toplevel::WmCapabilities;
            let capabilities_list =
                [WmCapabilities::Fullscreen as u32, WmCapabilities::Maximize as u32];
            self.send_event(
                proto_xdg_toplevel::Event::WmCapabilities {
                    capabilities: Array::from_u32s(&capabilities_list),
                },
                dispatcher,
            );
        }

        pub(crate) fn validate_parent(
            &self,
            parent: Option<Resolved<XdgToplevelId>>,
            state: &State,
        ) -> bool {
            let Some(mut current) = parent else {
                return true;
            };
            loop {
                // Wire ids repeat across clients; an xdg-foreign parent is another client's.
                if current.client_id() == self.client_id && current.wayland_id() == self.id {
                    return false;
                }
                let Some(toplevel) = current.try_ref(state) else {
                    return true;
                };
                let Some(next) = toplevel.parent else {
                    return true;
                };
                current = next;
            }
        }

        pub(crate) fn take_pending_size_constraints(
            &mut self,
        ) -> (Option<Option<(i32, i32)>>, Option<Option<(i32, i32)>>) {
            (self.pending_min_size.take(), self.pending_max_size.take())
        }

        /// Applies double-buffered min/max size updates from a commit.
        /// Returns `true` when the committed `min_size` or `max_size` changed.
        pub(crate) fn apply_committed_size_constraints(
            &mut self,
            min_size: Option<Option<(i32, i32)>>,
            max_size: Option<Option<(i32, i32)>>,
        ) -> bool {
            let prev_min = self.min_size;
            let prev_max = self.max_size;
            if let Some(next_min) = min_size {
                self.min_size = next_min;
            }
            if let Some(next_max) = max_size {
                self.max_size = next_max;
            }
            if let (Some((min_w, min_h)), Some((max_w, max_h))) = (self.min_size, self.max_size) {
                if (max_w > 0 && min_w > max_w) || (max_h > 0 && min_h > max_h) {
                    log::debug!(
                        "xdg_toplevel {:?} committed contradictory size limits min=({min_w},{min_h}) max=({max_w},{max_h}); ignoring contradictory max axis",
                        self.id
                    );
                }
            }
            self.min_size != prev_min || self.max_size != prev_max
        }

        fn store_size_pair(
            &mut self,
            client: &Client,
            dispatcher: &mut ClientDispatcher,
            width: i32,
            height: i32,
            is_min: bool,
        ) {
            if width < 0 || height < 0 {
                self.send_error(
                    client,
                    dispatcher,
                    proto_xdg_toplevel::Error::InvalidSize,
                    "xdg_toplevel size constraints must be non-negative",
                );
                return;
            }
            let candidate = if width == 0 && height == 0 { None } else { Some((width, height)) };

            if is_min {
                self.pending_min_size = Some(candidate);
            } else {
                self.pending_max_size = Some(candidate);
            }
        }
    }

    fn decode_state(raw: u32) -> Option<proto_xdg_toplevel::State> {
        Some(match raw {
            1 => proto_xdg_toplevel::State::Maximized,
            2 => proto_xdg_toplevel::State::Fullscreen,
            3 => proto_xdg_toplevel::State::Resizing,
            4 => proto_xdg_toplevel::State::Activated,
            5 => proto_xdg_toplevel::State::TiledLeft,
            6 => proto_xdg_toplevel::State::TiledRight,
            7 => proto_xdg_toplevel::State::TiledTop,
            8 => proto_xdg_toplevel::State::TiledBottom,
            9 => proto_xdg_toplevel::State::Suspended,
            10 => proto_xdg_toplevel::State::ConstrainedLeft,
            11 => proto_xdg_toplevel::State::ConstrainedRight,
            12 => proto_xdg_toplevel::State::ConstrainedTop,
            13 => proto_xdg_toplevel::State::ConstrainedBottom,
            _ => return None,
        })
    }

    fn decode_resize_edge(raw: u32) -> Option<proto_xdg_toplevel::ResizeEdge> {
        Some(match raw {
            0 => proto_xdg_toplevel::ResizeEdge::None,
            1 => proto_xdg_toplevel::ResizeEdge::Top,
            2 => proto_xdg_toplevel::ResizeEdge::Bottom,
            4 => proto_xdg_toplevel::ResizeEdge::Left,
            5 => proto_xdg_toplevel::ResizeEdge::TopLeft,
            6 => proto_xdg_toplevel::ResizeEdge::BottomLeft,
            8 => proto_xdg_toplevel::ResizeEdge::Right,
            9 => proto_xdg_toplevel::ResizeEdge::TopRight,
            10 => proto_xdg_toplevel::ResizeEdge::BottomRight,
            _ => return None,
        })
    }

    impl Toplevel for XdgToplevel {
        fn window(&self) -> WindowId {
            XdgToplevel::window(self)
        }

        fn title(&self) -> &str {
            XdgToplevel::title(self)
        }

        fn app_id(&self) -> &str {
            XdgToplevel::app_id(self)
        }

        fn parent_window(&self) -> Option<WindowId> {
            self.parent_window
        }

        fn tag(&self) -> Option<&str> {
            self.tag.as_deref()
        }

        fn description(&self) -> Option<&str> {
            self.description.as_deref()
        }

        fn icon(&self) -> Option<&Rc<crate::toplevel_icon::ToplevelIcon>> {
            self.icon.as_ref()
        }

        fn modal_parent(&self) -> Option<WindowId> {
            self.dialog_modal_parent()
        }

        fn size_constraints(&self) -> InteractiveSizeConstraints {
            self.interactive_size_constraints()
        }

        fn minimum_size(&self) -> Option<(i32, i32)> {
            XdgToplevel::minimum_size(self)
        }

        fn is_maximized(&self) -> bool {
            XdgToplevel::is_maximized(self)
        }

        fn is_fullscreen_requested(&self) -> bool {
            self.requested_fullscreen
        }

        fn decoration_mode(&self) -> ToplevelDecorationMode {
            XdgToplevel::decoration_mode(self)
        }

        fn request_close(&self, dispatcher: &mut Dispatcher) {
            let Some(toplevel) = self.resolved() else {
                return;
            };
            dispatcher.dispatch_to(self.client_id, ClientAction::RequestToplevelClose { toplevel });
        }

        fn interactive_resize(
            &self,
            dispatcher: &mut Dispatcher,
            size: (i32, i32),
            resizing: bool,
        ) {
            let Some(xdg_toplevel) = self.resolved() else {
                return;
            };
            dispatcher.dispatch_to(
                self.client_id,
                ClientAction::InteractiveResizeConfigure {
                    xdg_toplevel,
                    width: size.0,
                    height: size.1,
                    resizing,
                },
            );
        }

        fn set_requested_fullscreen(&mut self, fullscreen: bool) {
            XdgToplevel::set_requested_fullscreen(self, fullscreen);
        }
    }

    impl Resolved<XdgToplevelId> {
        pub(crate) fn schedule_configure(
            self,
            state: &mut State,
            configure_bounds: Option<(i32, i32)>,
            xdg_surface: Resolved<super::XdgSurfaceId>,
            dispatcher: &mut ClientDispatcher,
        ) {
            let (width, height, resizing) = self
                .rref(state)
                .preserved_configure_size_and_resizing(xdg_surface.rref(state));
            let compositor_maximized = state
                .managed_window_state(self.rref(state).window)
                .is_some_and(|m| m.maximized);
            let (states, decoration_mode, decoration_object, published_shell_state) = {
                let toplevel_ref = self.ref_mut(state);
                let states = toplevel_ref.shell_states(toplevel_ref.requested_fullscreen, resizing);
                let published_shell_state =
                    toplevel_ref.note_published_shell_state(&states, compositor_maximized);
                toplevel_ref.send_configure_bounds(configure_bounds, dispatcher);
                toplevel_ref.send_configure(width, height, &states, dispatcher);
                (
                    states,
                    toplevel_ref.decoration_mode_for_configure(),
                    toplevel_ref.decoration_object,
                    published_shell_state,
                )
            };
            if let Some(decoration) = decoration_object.and_then(|d| d.try_ref(state)) {
                decoration.send_configure_mode(decoration_mode, dispatcher);
            }
            xdg_surface.ref_mut(state).queue_toplevel_configure(
                width,
                height,
                states,
                decoration_mode,
                dispatcher,
            );
            if let Some((window, maximized, fullscreen)) = published_shell_state {
                crate::capture::note_window_state(state, dispatcher, window, maximized, fullscreen);
            }
        }

        /// Compositor-driven reconfigure: skips the configure when it would
        /// repeat the last one sent. Replies to client requests must use the
        /// plain method, which always sends.
        pub(crate) fn schedule_configure_if_changed(
            self,
            state: &mut State,
            configure_bounds: Option<(i32, i32)>,
            xdg_surface: Resolved<super::XdgSurfaceId>,
            dispatcher: &mut ClientDispatcher,
        ) {
            let is_current = {
                let toplevel_ref = self.rref(state);
                let xdg_surface_ref = xdg_surface.rref(state);
                let (width, height, resizing) =
                    toplevel_ref.preserved_configure_size_and_resizing(xdg_surface_ref);
                let states = toplevel_ref.shell_states(toplevel_ref.requested_fullscreen, resizing);
                toplevel_ref.configure_is_current(
                    xdg_surface_ref,
                    width,
                    height,
                    &states,
                    configure_bounds,
                )
            };
            if is_current {
                return;
            }
            self.schedule_configure(state, configure_bounds, xdg_surface, dispatcher);
        }

        pub(super) fn maybe_float_late_fixed_size(
            self,
            state: &mut State,
            xdg_surface: Resolved<super::XdgSurfaceId>,
            surface_id: Resolved<crate::protocol_generated::WlSurfaceId>,
            window: WindowId,
            configure_bounds: Option<(i32, i32)>,
            dispatcher: &mut ClientDispatcher,
        ) -> bool {
            if crate::input::toplevel_drag::tracks_root(state, surface_id) {
                return false;
            }
            let Some((app_id, title)) = self
                .try_ref(state)
                .filter(|toplevel| {
                    !toplevel.has_mapped_once()
                        && !toplevel.session_restored_on_initial_commit()
                        && !toplevel.is_fullscreen()
                        && toplevel.is_fixed_size()
                })
                .map(|toplevel| (toplevel.app_id().to_string(), toplevel.title().to_string()))
            else {
                return false;
            };
            let rule = crate::window_rules::resolve_window_rules(
                &state.config.window_rules,
                &app_id,
                &title,
            );
            if rule.mode.is_some() {
                return false;
            }
            let Some(workspace_id) = state
                .managed_window_state(window)
                .filter(|managed| {
                    managed.mode == crate::state::ManagedWindowMode::Tiled
                        && !managed.fullscreen
                        && !managed.maximized
                })
                .map(|managed| managed.workspace_id)
            else {
                return false;
            };
            state.set_window_floating(window, true);
            if rule.center.unwrap_or(true) {
                if let Some(toplevel) = self.try_ref_mut(state) {
                    toplevel.set_center_on_map(true);
                }
            }
            self.send_interactive_resize_configure(
                state,
                configure_bounds,
                xdg_surface,
                0,
                0,
                false,
                dispatcher,
            );
            let affected_outputs = state.workspace_output_ids(workspace_id);
            state.schedule_workspace_publish(dispatcher, affected_outputs);
            true
        }

        pub fn send_initial_configure(
            self,
            state: &mut State,
            configure_bounds: Option<(i32, i32)>,
            initial_tiled_geometry: Option<crate::root_geometry::CommittedRootGeometry>,
            initial_floating_size: Option<(i32, i32)>,
            xdg_surface: Resolved<super::XdgSurfaceId>,
            dispatcher: &mut ClientDispatcher,
        ) {
            if let Some(geometry) = initial_tiled_geometry {
                let configure_geometry = crate::root_geometry::project_configure_geometry(geometry);
                self.send_tiled_layout_configure(
                    state,
                    xdg_surface,
                    geometry,
                    configure_geometry,
                    false,
                    dispatcher,
                );
            } else if let Some((width, height)) = initial_floating_size {
                self.send_interactive_resize_configure(
                    state,
                    configure_bounds,
                    xdg_surface,
                    width,
                    height,
                    false,
                    dispatcher,
                );
            } else {
                self.schedule_configure(state, configure_bounds, xdg_surface, dispatcher);
            }
        }

        pub fn send_tiled_layout_configure(
            self,
            state: &mut State,
            xdg_surface: Resolved<super::XdgSurfaceId>,
            geometry: crate::root_geometry::CommittedRootGeometry,
            configure_geometry: crate::root_geometry::ConfigureGeometry,
            resizing: bool,
            dispatcher: &mut ClientDispatcher,
        ) {
            let (width, height) = configure_geometry.size;
            self.send_layout_configure(
                state,
                Some(configure_geometry.size),
                xdg_surface,
                width,
                height,
                geometry.fullscreen,
                resizing,
                dispatcher,
            );
        }

        /// Compositor-driven reconfigure: skips the configure when it would
        /// repeat the last one sent. Replies to client requests must use the
        /// plain method, which always sends.
        pub fn send_tiled_layout_configure_if_changed(
            self,
            state: &mut State,
            xdg_surface: Resolved<super::XdgSurfaceId>,
            geometry: crate::root_geometry::CommittedRootGeometry,
            configure_geometry: crate::root_geometry::ConfigureGeometry,
            resizing: bool,
            dispatcher: &mut ClientDispatcher,
        ) {
            let (width, height) = configure_geometry.size;
            let is_current = {
                let toplevel_ref = self.rref(state);
                let xdg_surface_ref = xdg_surface.rref(state);
                let states = toplevel_ref.layout_states(geometry.fullscreen, resizing);
                toplevel_ref.configure_is_current(
                    xdg_surface_ref,
                    width,
                    height,
                    &states,
                    Some(configure_geometry.size),
                )
            };
            if is_current {
                return;
            }
            self.send_tiled_layout_configure(
                state,
                xdg_surface,
                geometry,
                configure_geometry,
                resizing,
                dispatcher,
            );
        }

        /// Tiled configure during an interactive resize: skipped when unchanged,
        /// and held back while the previous resize configure is not committed yet
        /// (up to `RESIZE_CONFIGURE_TIMEOUT`).
        pub fn send_tiled_resize_configure_throttled(
            self,
            state: &mut State,
            xdg_surface: Resolved<super::XdgSurfaceId>,
            geometry: crate::root_geometry::CommittedRootGeometry,
            configure_geometry: crate::root_geometry::ConfigureGeometry,
            now: std::time::Instant,
            dispatcher: &mut ClientDispatcher,
        ) {
            let (width, height) = configure_geometry.size;
            let is_current = {
                let toplevel_ref = self.rref(state);
                let xdg_surface_ref = xdg_surface.rref(state);
                let states = toplevel_ref.layout_states(geometry.fullscreen, true);
                toplevel_ref.configure_is_current(
                    xdg_surface_ref,
                    width,
                    height,
                    &states,
                    Some(configure_geometry.size),
                )
            };
            if is_current {
                return;
            }
            if !xdg_surface.ref_mut(state).resize_configure_allowed(now) {
                return;
            }
            self.send_tiled_layout_configure(
                state,
                xdg_surface,
                geometry,
                configure_geometry,
                true,
                dispatcher,
            );
            xdg_surface.ref_mut(state).note_resize_configure_sent(now);
        }

        pub fn send_layout_configure(
            self,
            state: &mut State,
            configure_bounds: Option<(i32, i32)>,
            xdg_surface: Resolved<super::XdgSurfaceId>,
            width: i32,
            height: i32,
            fullscreen: bool,
            resizing: bool,
            dispatcher: &mut ClientDispatcher,
        ) {
            let compositor_maximized = state
                .managed_window_state(self.rref(state).window)
                .is_some_and(|m| m.maximized);
            let (states, decoration_mode, decoration_object, published_shell_state) = {
                let toplevel_ref = self.ref_mut(state);
                let states = toplevel_ref.layout_states(fullscreen, resizing);
                let published_shell_state =
                    toplevel_ref.note_published_shell_state(&states, compositor_maximized);
                toplevel_ref.send_configure_bounds(configure_bounds, dispatcher);
                toplevel_ref.send_event(
                    proto_xdg_toplevel::Event::Configure {
                        width,
                        height,
                        states: Array::from_u32s(&states),
                    },
                    dispatcher,
                );
                (
                    states,
                    toplevel_ref.decoration_mode_for_configure(),
                    toplevel_ref.decoration_object,
                    published_shell_state,
                )
            };
            if let Some(decoration) = decoration_object.and_then(|d| d.try_ref(state)) {
                decoration.send_configure_mode(decoration_mode, dispatcher);
            }
            xdg_surface.ref_mut(state).queue_toplevel_configure(
                width,
                height,
                states,
                decoration_mode,
                dispatcher,
            );
            if let Some((window, maximized, fullscreen)) = published_shell_state {
                crate::capture::note_window_state(state, dispatcher, window, maximized, fullscreen);
            }
        }

        pub fn send_interactive_resize_configure(
            self,
            state: &mut State,
            configure_bounds: Option<(i32, i32)>,
            xdg_surface: Resolved<super::XdgSurfaceId>,
            width: i32,
            height: i32,
            resizing: bool,
            dispatcher: &mut ClientDispatcher,
        ) {
            let compositor_maximized = state
                .managed_window_state(self.rref(state).window)
                .is_some_and(|m| m.maximized);
            let (width, height, states, decoration_mode, decoration_object, published_shell_state) = {
                let toplevel_ref = self.ref_mut(state);
                let (width, height) = toplevel_ref.clamp_interactive_size(width, height);
                let mut states = toplevel_ref.effective_states();
                if resizing {
                    let resizing_flag = proto_xdg_toplevel::State::Resizing as u32;
                    if !states.contains(&resizing_flag) {
                        states.push(resizing_flag);
                    }
                } else {
                    states.retain(|state| *state != proto_xdg_toplevel::State::Resizing as u32);
                }
                let published_shell_state =
                    toplevel_ref.note_published_shell_state(&states, compositor_maximized);
                toplevel_ref.send_configure_bounds(configure_bounds, dispatcher);
                toplevel_ref.send_event(
                    proto_xdg_toplevel::Event::Configure {
                        width,
                        height,
                        states: Array::from_u32s(&states),
                    },
                    dispatcher,
                );
                (
                    width,
                    height,
                    states,
                    toplevel_ref.decoration_mode_for_configure(),
                    toplevel_ref.decoration_object,
                    published_shell_state,
                )
            };
            if let Some(decoration) = decoration_object.and_then(|d| d.try_ref(state)) {
                decoration.send_configure_mode(decoration_mode, dispatcher);
            }
            xdg_surface.ref_mut(state).queue_toplevel_configure(
                width,
                height,
                states,
                decoration_mode,
                dispatcher,
            );
            if let Some((window, maximized, fullscreen)) = published_shell_state {
                crate::capture::note_window_state(state, dispatcher, window, maximized, fullscreen);
            }
        }

        /// Floating configure during an interactive resize: held back while the
        /// previous resize configure is not committed yet (up to
        /// `RESIZE_CONFIGURE_TIMEOUT`). The grab keeps the newest size in
        /// `last_size`; the deferred flush reads it from there.
        pub fn send_interactive_resize_configure_throttled(
            self,
            state: &mut State,
            configure_bounds: Option<(i32, i32)>,
            xdg_surface: Resolved<super::XdgSurfaceId>,
            width: i32,
            height: i32,
            now: std::time::Instant,
            dispatcher: &mut ClientDispatcher,
        ) {
            if !xdg_surface.ref_mut(state).resize_configure_allowed(now) {
                return;
            }
            self.send_interactive_resize_configure(
                state,
                configure_bounds,
                xdg_surface,
                width,
                height,
                true,
                dispatcher,
            );
            xdg_surface.ref_mut(state).note_resize_configure_sent(now);
        }
    }

    fn release_toplevel_drag(
        state: &mut State,
        drag: Option<Resolved<XdgToplevelDragV1Id>>,
        toplevel: XdgToplevelId,
        client_id: ClientId,
    ) {
        if let Some(drag) = drag {
            if let Some(mut drag) = drag.try_ref_mut(state) {
                drag.take_pending_if(toplevel);
            }
        }
        crate::input::toplevel_drag::clear_attached_toplevel(state, toplevel, client_id);
    }

    /// Outputs of the workspace whose layout currently contains `window`.
    ///
    /// `None` when the toplevel was never placed. Destroying it must not
    /// reconfigure the windows that are on screen.
    fn workspace_outputs_if_in_layout(
        state: &State,
        window: WindowId,
    ) -> Option<Vec<crate::state::OutputId>> {
        let root = state.window_root_surface(window)?;
        let workspace_id = state.root_surface_workspace(root)?;
        let in_layout = state
            .workspaces
            .try_get(workspace_id)?
            .layout
            .contains_window(window);
        in_layout.then(|| state.workspace_output_ids(workspace_id))
    }

    impl WaylandObject for XdgToplevel {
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
            use proto_xdg_toplevel::Request::*;

            match client.parse::<Self>(req, dispatcher)? {
                request if this.rref(state).surface_gone(state) && !matches!(request, Destroy) => {}
                Destroy => {
                    let (
                        window,
                        decoration_mode,
                        xdg_surface,
                        session,
                        toplevel_drag,
                        dialog,
                        decoration_object,
                    ) = {
                        let toplevel = this.ref_mut(state);
                        (
                            toplevel.window,
                            toplevel.decoration_mode(),
                            toplevel.xdg_surface,
                            toplevel.session.take(),
                            toplevel.toplevel_drag.take(),
                            toplevel.dialog.take(),
                            toplevel.decoration_object,
                        )
                    };
                    if let Some(surface_id) = xdg_surface
                        .try_ref(state)
                        .filter(|xdg_surface| !xdg_surface.surface_gone(state))
                        .map(|xdg_surface| xdg_surface.wl_surface())
                    {
                        begin_managed_toplevel_close_id(
                            state,
                            window,
                            surface_id,
                            Some(decoration_mode),
                            dispatcher,
                        );
                        // `destroy_window` below drops the managed window. The
                        // surface destroy that follows can no longer see that
                        // this was the focused window, so record it first.
                        if let Some(close) =
                            crate::input::focus::focused_window_close(state, surface_id)
                        {
                            if let Some(surface) = surface_id.try_ref_mut(state) {
                                surface.remember_closed_window_focus(close);
                            }
                        }
                    }
                    // Role destroy does not commit. A null-buffer unmap flushes
                    // the dirty tile tree from that commit; without this, the
                    // sibling keeps its old size until the client socket closes.
                    let affected_outputs = workspace_outputs_if_in_layout(state, window);
                    if let Some(session) = session {
                        crate::session::toplevel_gone(state, client, session, window);
                    }
                    release_toplevel_drag(
                        state,
                        toplevel_drag,
                        this.wayland_id(),
                        client.client_id(),
                    );
                    if let Some(dialog) = dialog {
                        if let Some(dialog) = dialog.try_ref_mut(state) {
                            dialog.toplevel_destroyed();
                        }
                    }
                    this.ref_mut(state).dialog_modal = false;
                    // A dialog of this window may have been modal; IPC re-reads it.
                    crate::ipc::mark_dirty_topics(
                        state,
                        dispatcher,
                        crate::ipc::TopicMask::FOCUSED_WINDOW
                            | crate::ipc::TopicMask::WINDOWS
                            | crate::ipc::TopicMask::ANR,
                    );
                    // Exports of this toplevel end; importers get `destroyed`.
                    crate::wayland_objects::xdg_foreign::toplevel_destroyed(
                        state, dispatcher, this,
                    );
                    crate::capture::unmap_window(state, dispatcher, window);
                    state.destroy_window(window);
                    if let Some(affected_outputs) = affected_outputs {
                        if !affected_outputs.is_empty() {
                            request_outputs(state, affected_outputs, dispatcher);
                        }
                        state.schedule_workspace_reconcile(dispatcher);
                    }
                    if let Some(decoration) = decoration_object {
                        let decoration_id = decoration
                            .exists(state)
                            .then(|| decoration.wayland_id().into());
                        if let Some(decoration_id) = decoration_id {
                            client.protocol_violation_disconnect(
                                dispatcher,
                                decoration_id,
                                zxdg_toplevel_decoration_v1::Error::Orphaned as u32,
                                "xdg_toplevel destroyed before xdg_toplevel_decoration",
                            );
                        }
                        this.ref_mut(state).decoration_object = None;
                    }
                    let popups: Vec<_> = xdg_surface
                        .rref(state)
                        .popup_children()
                        .iter()
                        .copied()
                        .filter(|popup| popup.exists(state))
                        .collect();
                    if !popups.is_empty() {
                        client.dismiss_popup_ids(state, dispatcher, popups, None);
                    }
                    xdg_surface.destroy_toplevel_role(state, this);
                    client.delete_id(
                        &WlDisplay::default(),
                        state,
                        dispatcher,
                        this.wayland_id().into(),
                    );
                }
                SetParent { parent } => {
                    let parent = match parent.to_opt() {
                        None => None,
                        Some(parent) if parent == this.wayland_id() => {
                            this.rref(state).send_error(
                                client,
                                dispatcher,
                                proto_xdg_toplevel::Error::InvalidParent,
                                "xdg_toplevel cannot be its own parent",
                            );
                            return Ok(());
                        }
                        Some(parent) => {
                            Some(client.resolve_or_disconnect(parent, state, dispatcher)?)
                        }
                    };
                    if !this.rref(state).validate_parent(parent, state) {
                        this.rref(state).send_error(
                            client,
                            dispatcher,
                            proto_xdg_toplevel::Error::InvalidParent,
                            "xdg_toplevel parent would create a cycle",
                        );
                        return Ok(());
                    }
                    let parent_window = parent
                        .and_then(|parent| parent.try_ref(state).map(|parent| parent.window()));
                    let (window, modal_changed) = {
                        let toplevel = this.ref_mut(state);
                        let modal_before = toplevel.dialog_modal_parent();
                        toplevel.parent = parent;
                        toplevel.foreign_parent = None;
                        toplevel.parent_window = parent_window;
                        (toplevel.window, toplevel.dialog_modal_parent() != modal_before)
                    };
                    crate::capture::note_window_parent(state, dispatcher, window, parent_window);
                    if modal_changed {
                        crate::ipc::mark_dirty_topics(
                            state,
                            dispatcher,
                            crate::ipc::TopicMask::FOCUSED_WINDOW | crate::ipc::TopicMask::WINDOWS,
                        );
                    }
                }
                SetTitle { title } => {
                    let window = {
                        let toplevel = this.ref_mut(state);
                        toplevel.title = title.clone();
                        toplevel.window
                    };
                    crate::capture::retitle_window(state, dispatcher, window, title);
                }
                SetAppId { app_id } => {
                    let window = {
                        let toplevel = this.ref_mut(state);
                        toplevel.app_id = app_id.clone();
                        toplevel.window
                    };
                    crate::capture::reapp_window(state, dispatcher, window, app_id);
                }
                ShowWindowMenu { seat: _, serial: _, x: _, y: _ } => {
                    log::debug!("xdg_toplevel.show_window_menu is not integrated yet");
                }
                Move { seat, serial } => {
                    let seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
                    let Some(seat) = crate::seats::seat_of_wl_seat(state, seat) else {
                        return Ok(());
                    };
                    let (xdg_surface, decoration_mode, is_maximized, window) = {
                        let toplevel = this.rref(state);
                        (
                            toplevel.xdg_surface,
                            toplevel.decoration_mode_for_configure(),
                            toplevel.is_maximized(),
                            toplevel.window,
                        )
                    };
                    let surface = xdg_surface.rref(state).wl_surface();
                    if surface.try_ref(state).is_none() {
                        return Ok(());
                    }
                    let root_surface = state.root_surface_for_surface(surface).unwrap_or(surface);
                    if !crate::input::request_toplevel_move(
                        state,
                        dispatcher,
                        seat,
                        client.client_id(),
                        surface,
                        serial,
                        root_surface,
                        this,
                        decoration_mode,
                        is_maximized,
                        state.window_is_fullscreen(window),
                    ) {
                        log::debug!(
                            "xdg_toplevel.move ignored due to invalid pointer grab serial {}",
                            serial
                        );
                    }
                }
                Resize { seat, serial, edges } => {
                    if edges == proto_xdg_toplevel::ResizeEdge::None as u32 {
                        this.rref(state).send_error(
                            client,
                            dispatcher,
                            proto_xdg_toplevel::Error::InvalidResizeEdge,
                            "xdg_toplevel.resize requires a non-zero resize edge",
                        );
                        return Ok(());
                    }
                    if decode_resize_edge(edges).is_none() {
                        this.rref(state).send_error(
                            client,
                            dispatcher,
                            proto_xdg_toplevel::Error::InvalidResizeEdge,
                            "xdg_toplevel.resize received an unknown resize edge",
                        );
                        return Ok(());
                    }
                    let seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
                    let Some(seat) = crate::seats::seat_of_wl_seat(state, seat) else {
                        return Ok(());
                    };
                    let (
                        xdg_surface,
                        configure_decoration_mode,
                        size_constraints,
                        is_maximized,
                        window,
                    ) = {
                        let toplevel = this.rref(state);
                        (
                            toplevel.xdg_surface,
                            toplevel.decoration_mode_for_configure(),
                            toplevel.interactive_size_constraints(),
                            toplevel.is_maximized(),
                            toplevel.window,
                        )
                    };
                    let surface = xdg_surface.rref(state).wl_surface();
                    let Some(surface_ref) = surface.try_ref(state) else {
                        return Ok(());
                    };
                    if surface_ref.logical_size().is_none() {
                        log::debug!("xdg_toplevel.resize ignored for unmapped surface");
                        return Ok(());
                    }
                    let root_surface = state.root_surface_for_surface(surface).unwrap_or(surface);

                    let is_fullscreen = state.window_is_fullscreen(window);
                    if !crate::input::request_toplevel_resize(
                        state,
                        dispatcher,
                        seat,
                        client.client_id(),
                        surface,
                        serial,
                        root_surface,
                        this,
                        configure_decoration_mode,
                        size_constraints,
                        is_maximized,
                        is_fullscreen,
                        edges,
                    ) {
                        log::debug!(
                            "xdg_toplevel.resize ignored due to invalid pointer grab serial {}",
                            serial
                        );
                    }
                }
                SetMaxSize { width, height } => {
                    this.ref_mut(state)
                        .store_size_pair(client, dispatcher, width, height, false);
                }
                SetMinSize { width, height } => {
                    this.ref_mut(state)
                        .store_size_pair(client, dispatcher, width, height, true);
                }
                SetMaximized => {
                    let xdg_surface = {
                        let toplevel = this.ref_mut(state);
                        toplevel.requested_maximized = true;
                        if !toplevel.has_known_configure_size() {
                            return Ok(());
                        }
                        toplevel.xdg_surface
                    };
                    let bounds = {
                        let xdg_surface = xdg_surface.rref(state);
                        Self::configure_bounds_for_xdg_surface(client, state, xdg_surface)
                    };
                    this.schedule_configure(state, bounds, xdg_surface, dispatcher);
                }
                UnsetMaximized => {
                    let xdg_surface = {
                        let toplevel = this.ref_mut(state);
                        toplevel.requested_maximized = false;
                        if !toplevel.has_known_configure_size() {
                            return Ok(());
                        }
                        toplevel.xdg_surface
                    };
                    let bounds = {
                        let xdg_surface = xdg_surface.rref(state);
                        Self::configure_bounds_for_xdg_surface(client, state, xdg_surface)
                    };
                    this.schedule_configure(state, bounds, xdg_surface, dispatcher);
                }
                SetFullscreen { output: _ } => {
                    let (xdg_surface, window) = {
                        let toplevel = this.ref_mut(state);
                        toplevel.requested_fullscreen = true;
                        (toplevel.xdg_surface, toplevel.window)
                    };
                    let surface = xdg_surface.rref(state).wl_surface();
                    let Some(root_surface) = state.root_surface_for_surface(surface) else {
                        return Ok(());
                    };
                    let affected_outputs = state
                        .root_surface_workspace(root_surface)
                        .map(|workspace_id| state.workspace_output_ids(workspace_id))
                        .unwrap_or_default();
                    if state.set_window_fullscreen(window, true) {
                        if !affected_outputs.is_empty() {
                            request_outputs(state, affected_outputs.into_iter(), dispatcher);
                        }
                        for seat in state.seats.ids() {
                            crate::input::focus::refresh_pointer_focus_only(
                                state, dispatcher, seat,
                            );
                        }
                        state.schedule_workspace_reconcile(dispatcher);
                        for seat in state.seats.ids() {
                            crate::input::focus::focus_fullscreen_window(
                                state, dispatcher, seat, window,
                            );
                        }
                    }
                }
                UnsetFullscreen => {
                    let (xdg_surface, window) = {
                        let toplevel = this.ref_mut(state);
                        toplevel.requested_fullscreen = false;
                        (toplevel.xdg_surface, toplevel.window)
                    };
                    let surface = xdg_surface.rref(state).wl_surface();
                    let Some(root_surface) = state.root_surface_for_surface(surface) else {
                        return Ok(());
                    };
                    let affected_outputs = state
                        .root_surface_workspace(root_surface)
                        .map(|workspace_id| state.workspace_output_ids(workspace_id))
                        .unwrap_or_default();
                    if state.set_window_fullscreen(window, false) {
                        if !affected_outputs.is_empty() {
                            request_outputs(state, affected_outputs.into_iter(), dispatcher);
                        }
                        for seat in state.seats.ids() {
                            crate::input::focus::refresh_pointer_focus_only(
                                state, dispatcher, seat,
                            );
                        }
                        state.schedule_workspace_reconcile(dispatcher);
                    }
                }
                SetMinimized => {
                    log::debug!("xdg_toplevel.set_minimized has no compositor integration yet");
                }
            }
            Ok(())
        }

        fn on_client_disconnect(
            this: Resolved<Self::Id>,
            client: &mut Client,
            state: &mut State,
            dispatcher: &mut ClientDispatcher,
        ) {
            // Same as the Destroy arm. Idempotent: the exported object's own disconnect
            // hook may already have ended the export, and then nothing is found.
            crate::wayland_objects::xdg_foreign::toplevel_destroyed(state, dispatcher, this);
            let (window, session, toplevel_drag, client_id) = {
                let toplevel = this.ref_mut(state);
                (
                    toplevel.window,
                    toplevel.session.take(),
                    toplevel.toplevel_drag.take(),
                    toplevel.client_id,
                )
            };
            if let Some(session) = session {
                crate::session::toplevel_gone(state, client, session, window);
            }
            release_toplevel_drag(state, toplevel_drag, this.wayland_id(), client_id);
            crate::capture::unmap_window(state, dispatcher, window);
            state.destroy_window(window);
        }
    }

    crate::object::impl_object_for_wayland!(toplevel XdgToplevel);

    #[cfg(test)]
    mod tests {
        use {super::*, crate::window::WindowId};

        fn test_toplevel(wm_base_version: u32) -> XdgToplevel {
            XdgToplevel::new(
                XdgToplevelId::from(1),
                Resolved::new(
                    crate::clients::ClientId::from_raw(1),
                    super::super::XdgSurfaceId::from(2),
                    ObjectId::from(2usize),
                ),
                wm_base_version,
                WindowId::for_tests(u64::MAX),
            )
        }

        fn assert_tiled_states(states: &[u32]) {
            assert!(states.contains(&(proto_xdg_toplevel::State::TiledLeft as u32)));
            assert!(states.contains(&(proto_xdg_toplevel::State::TiledRight as u32)));
            assert!(states.contains(&(proto_xdg_toplevel::State::TiledTop as u32)));
            assert!(states.contains(&(proto_xdg_toplevel::State::TiledBottom as u32)));
        }

        #[test]
        fn send_close_queues_the_toplevel_close_event() {
            let client =
                crate::clients::Client::new_for_tests(crate::clients::ClientId::from_raw(1));
            let toplevel = XdgToplevel::new(
                XdgToplevelId::from(9),
                Resolved::new(
                    crate::clients::ClientId::from_raw(1),
                    super::super::XdgSurfaceId::from(8),
                    ObjectId::from(8usize),
                ),
                7,
                WindowId::for_tests(u64::MAX),
            );
            let mut dispatcher = crate::runner::Dispatcher::default();
            {
                let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
                toplevel.send_close(&mut client_dispatcher);
            }
            assert!(dispatcher.test_has_sent_event(|event| {
                let buffer = &event.buffer;
                buffer.len() == 8
                    && u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff == 1
            }));
        }

        #[test]
        fn acked_tiled_maximized_hint_does_not_count_as_maximized() {
            let mut toplevel = XdgToplevel::new(
                XdgToplevelId::from(7),
                Resolved::new(
                    crate::clients::ClientId::from_raw(1),
                    super::super::XdgSurfaceId::from(8),
                    ObjectId::from(8usize),
                ),
                7,
                WindowId::for_tests(u64::MAX),
            );

            toplevel.apply_acked_configure(
                100,
                80,
                vec![
                    proto_xdg_toplevel::State::Maximized as u32,
                    proto_xdg_toplevel::State::TiledLeft as u32,
                    proto_xdg_toplevel::State::TiledRight as u32,
                    proto_xdg_toplevel::State::TiledTop as u32,
                    proto_xdg_toplevel::State::TiledBottom as u32,
                ],
                ToplevelDecorationMode::ServerSide,
            );

            assert!(!toplevel.is_maximized());
            let states = toplevel.effective_states();
            assert!(!states.contains(&(proto_xdg_toplevel::State::Maximized as u32)));
            assert_tiled_states(&states);
            toplevel.test_set_maximized(true);
            assert!(toplevel.is_maximized());
        }

        #[test]
        fn initial_configure_sends_tiled_states_without_maximized() {
            let mut toplevel = test_toplevel(7);
            toplevel.test_set_maximized(true);

            let states = toplevel.effective_states();

            assert!(!states.contains(&(proto_xdg_toplevel::State::Maximized as u32)));
            assert_tiled_states(&states);
            assert!(toplevel.is_maximized());
        }

        #[test]
        fn mapped_floating_configure_keeps_maximized_after_unset() {
            let mut toplevel = test_toplevel(7);
            toplevel.note_mapped();
            toplevel.test_set_maximized(true);
            toplevel.test_set_maximized(false);

            let states = toplevel.effective_states();

            assert!(states.contains(&(proto_xdg_toplevel::State::Maximized as u32)));
            assert_tiled_states(&states);
            assert!(!toplevel.is_maximized());
        }

        #[test]
        fn fullscreen_layout_keeps_forced_maximized_after_map() {
            let mut toplevel = test_toplevel(7);
            toplevel.note_mapped();

            let states = toplevel.layout_states(true, false);

            assert!(states.contains(&(proto_xdg_toplevel::State::Maximized as u32)));
            assert!(states.contains(&(proto_xdg_toplevel::State::Fullscreen as u32)));
            assert_tiled_states(&states);
        }

        #[test]
        fn version_one_toplevels_get_maximized_without_tiled_states() {
            let mut toplevel = test_toplevel(1);

            let before_map = toplevel.effective_states();
            assert!(!before_map.contains(&(proto_xdg_toplevel::State::Maximized as u32)));
            assert!(!before_map.contains(&(proto_xdg_toplevel::State::TiledLeft as u32)));

            toplevel.note_mapped();
            let states = toplevel.effective_states();
            assert!(states.contains(&(proto_xdg_toplevel::State::Maximized as u32)));
            assert!(!states.contains(&(proto_xdg_toplevel::State::TiledLeft as u32)));
            assert!(!states.contains(&(proto_xdg_toplevel::State::TiledRight as u32)));
            assert!(!states.contains(&(proto_xdg_toplevel::State::TiledTop as u32)));
            assert!(!states.contains(&(proto_xdg_toplevel::State::TiledBottom as u32)));
        }

        #[test]
        fn unmap_keeps_forced_maximized() {
            let mut toplevel = test_toplevel(7);
            toplevel.note_mapped();
            toplevel.test_set_maximized(true);

            toplevel.reset_on_unmap();

            assert!(!toplevel.is_maximized());
            let states = toplevel.effective_states();
            assert!(states.contains(&(proto_xdg_toplevel::State::Maximized as u32)));
            assert_tiled_states(&states);
        }

        #[test]
        fn layout_states_include_resizing_and_every_tiled_edge() {
            let toplevel = test_toplevel(7);

            let states = toplevel.layout_states(false, true);

            assert!(states.contains(&(proto_xdg_toplevel::State::Resizing as u32)));
            assert!(!states.contains(&(proto_xdg_toplevel::State::Maximized as u32)));
            assert_tiled_states(&states);
        }

        #[test]
        fn effective_states_drop_stale_fullscreen_from_acked_state() {
            let mut toplevel = XdgToplevel::new(
                XdgToplevelId::from(7),
                Resolved::new(
                    crate::clients::ClientId::from_raw(1),
                    super::super::XdgSurfaceId::from(8),
                    ObjectId::from(8usize),
                ),
                7,
                WindowId::for_tests(u64::MAX),
            );
            toplevel.apply_acked_configure(
                800,
                600,
                vec![
                    proto_xdg_toplevel::State::Activated as u32,
                    proto_xdg_toplevel::State::Fullscreen as u32,
                ],
                ToplevelDecorationMode::ClientSide,
            );
            toplevel.set_activated(true);

            let states = toplevel.effective_states();

            assert!(states.contains(&(proto_xdg_toplevel::State::Activated as u32)));
            assert!(!states.contains(&(proto_xdg_toplevel::State::Fullscreen as u32)));
            assert!(!states.contains(&(proto_xdg_toplevel::State::Maximized as u32)));
            assert_tiled_states(&states);
        }

        fn fresh_toplevel_for_activation_tests() -> XdgToplevel {
            XdgToplevel::new(
                XdgToplevelId::from(17),
                Resolved::new(
                    crate::clients::ClientId::from_raw(1),
                    super::super::XdgSurfaceId::from(18),
                    ObjectId::from(18usize),
                ),
                7,
                WindowId::for_tests(u64::MAX - 1),
            )
        }

        #[test]
        fn acked_activated_is_not_copied_without_the_flag() {
            let mut toplevel = fresh_toplevel_for_activation_tests();
            toplevel.apply_acked_configure(
                800,
                600,
                vec![crate::protocol_generated::xdg_toplevel::State::Activated as u32],
                ToplevelDecorationMode::ClientSide,
            );

            let states = toplevel.effective_states();

            assert!(!states.contains(&(proto_xdg_toplevel::State::Activated as u32)));
        }

        #[test]
        fn activated_flag_adds_the_state() {
            let mut toplevel = fresh_toplevel_for_activation_tests();

            toplevel.set_activated(true);
            assert!(toplevel
                .effective_states()
                .contains(&(proto_xdg_toplevel::State::Activated as u32)));

            toplevel.set_activated(false);
            assert!(!toplevel
                .effective_states()
                .contains(&(proto_xdg_toplevel::State::Activated as u32)));
        }

        #[test]
        fn reset_on_unmap_clears_activated() {
            let mut toplevel = fresh_toplevel_for_activation_tests();
            toplevel.set_activated(true);

            toplevel.reset_on_unmap();

            assert!(!toplevel
                .effective_states()
                .contains(&(proto_xdg_toplevel::State::Activated as u32)));
        }

        #[test]
        fn tiled_layout_configure_uses_content_size_for_server_side_mode() {
            let mut state = crate::test_support::state_for_tests();
            let mut client =
                crate::clients::Client::new_for_tests(crate::clients::ClientId::from_raw(1));
            let mut dispatcher = crate::runner::Dispatcher::default();
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let (xdg_surface, _) = client.insert_object(
                &mut state,
                XdgSurface::new(
                    crate::protocol_generated::XdgSurfaceId::from(9),
                    Resolved::new(
                        crate::clients::ClientId::from_raw(1),
                        crate::protocol_generated::XdgWmBaseId::from(10),
                        ObjectId::from(10usize),
                    ),
                    Resolved::new(
                        crate::clients::ClientId::from_raw(1),
                        crate::protocol_generated::WlSurfaceId::from(11),
                        ObjectId::from(11usize),
                    ),
                    7,
                ),
            );
            let (toplevel, _) = client.insert_object(
                &mut state,
                XdgToplevel::new(
                    XdgToplevelId::from(12),
                    xdg_surface,
                    7,
                    WindowId::for_tests(u64::MAX),
                ),
            );
            let geometry = crate::root_geometry::CommittedRootGeometry {
                layout_rect_global: RectI { x: 20, y: 20, width: 1240, height: 760 },
                root_pos: (25, 25),
                surface_bounds_local: Some(RectI { x: -5, y: -5, width: 1240, height: 760 }),
                logical_window_local: Some(RectI { x: 0, y: 0, width: 1230, height: 750 }),
                decoration_mode: Some(ToplevelDecorationMode::ServerSide),
                decoration_insets: crate::config::DecorationInsets {
                    top: 5,
                    right: 5,
                    bottom: 5,
                    left: 5,
                },
                tiled_edges: crate::tiling::EDGE_TOP | crate::tiling::EDGE_LEFT,
                fullscreen: false,
            };

            toplevel
                .ref_mut(&mut state)
                .schedule_decoration_mode(ToplevelDecorationMode::ServerSide);
            toplevel.send_tiled_layout_configure(
                &mut state,
                xdg_surface,
                geometry,
                crate::root_geometry::project_configure_geometry(geometry),
                false,
                &mut client_dispatcher,
            );

            let xdg_surface_ref = xdg_surface.rref(&state);
            let pending = xdg_surface_ref
                .pending_configures
                .back()
                .expect("pending configure");
            let super::super::ConfigureState::Toplevel(configure) = &pending.state else {
                panic!("expected toplevel configure");
            };
            assert_eq!((configure.width, configure.height), (1230, 750));
            assert_eq!(configure.decoration_mode, ToplevelDecorationMode::ServerSide);
        }

        #[test]
        fn tiled_layout_configure_uses_frame_size_when_pending_mode_switches_to_client_side() {
            let mut state = crate::test_support::state_for_tests();
            let mut client =
                crate::clients::Client::new_for_tests(crate::clients::ClientId::from_raw(1));
            let mut dispatcher = crate::runner::Dispatcher::default();
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let (xdg_surface, _) = client.insert_object(
                &mut state,
                XdgSurface::new(
                    crate::protocol_generated::XdgSurfaceId::from(9),
                    Resolved::new(
                        crate::clients::ClientId::from_raw(1),
                        crate::protocol_generated::XdgWmBaseId::from(10),
                        ObjectId::from(10usize),
                    ),
                    Resolved::new(
                        crate::clients::ClientId::from_raw(1),
                        crate::protocol_generated::WlSurfaceId::from(11),
                        ObjectId::from(11usize),
                    ),
                    7,
                ),
            );
            let (toplevel, _) = client.insert_object(
                &mut state,
                XdgToplevel::new(
                    XdgToplevelId::from(12),
                    xdg_surface,
                    7,
                    WindowId::for_tests(u64::MAX),
                ),
            );
            let geometry = crate::root_geometry::CommittedRootGeometry {
                layout_rect_global: RectI { x: 20, y: 20, width: 1240, height: 760 },
                root_pos: (25, 25),
                surface_bounds_local: Some(RectI { x: -5, y: -5, width: 1240, height: 760 }),
                logical_window_local: Some(RectI { x: 0, y: 0, width: 1230, height: 750 }),
                decoration_mode: Some(ToplevelDecorationMode::ServerSide),
                decoration_insets: crate::config::DecorationInsets {
                    top: 5,
                    right: 5,
                    bottom: 5,
                    left: 5,
                },
                tiled_edges: crate::tiling::EDGE_TOP | crate::tiling::EDGE_LEFT,
                fullscreen: false,
            };

            toplevel
                .ref_mut(&mut state)
                .schedule_decoration_mode(ToplevelDecorationMode::ClientSide);
            toplevel.send_tiled_layout_configure(
                &mut state,
                xdg_surface,
                geometry,
                crate::root_geometry::project_configure_geometry(geometry),
                false,
                &mut client_dispatcher,
            );

            let xdg_surface_ref = xdg_surface.rref(&state);
            let pending = xdg_surface_ref
                .pending_configures
                .back()
                .expect("pending configure");
            let super::super::ConfigureState::Toplevel(configure) = &pending.state else {
                panic!("expected toplevel configure");
            };
            assert_eq!((configure.width, configure.height), (1230, 750));
            assert_eq!(configure.decoration_mode, ToplevelDecorationMode::ClientSide);
        }

        #[test]
        fn reset_on_unmap_restores_default_decoration_mode() {
            let mut toplevel = XdgToplevel::new(
                XdgToplevelId::from(9),
                Resolved::new(
                    crate::clients::ClientId::from_raw(1),
                    super::super::XdgSurfaceId::from(10),
                    ObjectId::from(10usize),
                ),
                7,
                WindowId::for_tests(u64::MAX),
            );
            toplevel.set_decoration_mode(ToplevelDecorationMode::ClientSide);
            toplevel.set_window_geometry(Some(RectI { x: 1, y: 2, width: 3, height: 4 }));

            toplevel.reset_on_unmap();

            assert_eq!(toplevel.decoration_mode(), ToplevelDecorationMode::ClientSide);
            assert_eq!(toplevel.window_geometry(), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{Client, ClientId, ClientManagerAction, RawEvent},
            protocol_generated::{
                WaylandId, WlSurfaceId, XdgPopupId, XdgToplevelId, ZwlrLayerShellV1Id,
                ZwlrLayerSurfaceV1Id,
            },
            runner::Dispatcher,
            state::{ObjectId, State},
            test_support::{resolved_wl_surface as root, state_for_tests, test_output_drm0_wh},
            wayland_objects::{
                wl_surface::Role,
                xdg_popup::XdgPopup,
                xdg_positioner::PositionerState,
                xdg_surface::xdg_toplevel::{ToplevelDecorationMode, XdgToplevel},
                zwlr_layer_surface_v1::{LayerShellLayer, ZwlrLayerSurfaceV1},
                zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
            },
        },
    };

    #[test]
    fn toplevel_destroy_bumps_the_role_epoch() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(78);
        let (wl_surface, xdg_surface) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(12),
            XdgSurfaceId::from(13),
        );
        let toplevel = Resolved::new(client_id, XdgToplevelId::from(14), ObjectId::from(14usize));
        xdg_surface.ref_mut(&mut state).role_object = RoleObject::Toplevel(toplevel);
        let epoch = wl_surface.rref(&state).test_role_epoch();

        xdg_surface.destroy_toplevel_role(&mut state, toplevel);
        assert_eq!(wl_surface.rref(&state).test_role_epoch(), epoch + 1);
    }

    #[test]
    fn popup_destroy_bumps_the_role_epoch() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(79);
        let (wl_surface, xdg_surface) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(16),
            XdgSurfaceId::from(17),
        );
        let popup = Resolved::new(client_id, XdgPopupId::from(18), ObjectId::from(18usize));
        xdg_surface.ref_mut(&mut state).role_object = RoleObject::Popup(popup);
        let epoch = wl_surface.rref(&state).test_role_epoch();

        xdg_surface.destroy_popup_role(&mut state, popup);
        assert_eq!(wl_surface.rref(&state).test_role_epoch(), epoch + 1);
    }

    fn insert_test_xdg_surface(
        state: &mut State,
        client_id: ClientId,
        wl_surface_id: WlSurfaceId,
        xdg_surface_id: XdgSurfaceId,
    ) -> (Resolved<WlSurfaceId>, Resolved<XdgSurfaceId>) {
        let surface_object_id = state.insert_object(WlSurface::new(wl_surface_id, client_id, 6));
        let wl_surface = Resolved::new(client_id, wl_surface_id, surface_object_id);
        state.register_root_surface(wl_surface);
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

    fn insert_test_popup(
        state: &mut State,
        client_id: ClientId,
        popup_id: XdgPopupId,
        popup_xdg_surface: Resolved<XdgSurfaceId>,
        parent_xdg_surface: Option<Resolved<XdgSurfaceId>>,
        geometry: RectI,
        window_geometry: RectI,
    ) -> Resolved<XdgPopupId> {
        let popup_object_id = state.insert_object(XdgPopup::new(
            popup_id,
            popup_xdg_surface,
            parent_xdg_surface,
            PositionerState::default(),
            7,
        ));
        let popup = Resolved::new(client_id, popup_id, popup_object_id);
        state
            .objects
            .get_mut(popup_object_id)
            .downcast_mut::<XdgPopup>()
            .unwrap()
            .apply_acked_configure(geometry);
        {
            let popup_xdg = state
                .objects
                .get_mut(popup_xdg_surface.object_id())
                .downcast_mut::<XdgSurface>()
                .unwrap();
            popup_xdg.test_set_current_window_geometry(Some(window_geometry));
            popup_xdg.test_set_popup_role(popup);
        }
        if let Some(parent_xdg_surface) = parent_xdg_surface {
            state
                .objects
                .get_mut(parent_xdg_surface.object_id())
                .downcast_mut::<XdgSurface>()
                .unwrap()
                .add_popup_child(popup);
        }
        popup
    }

    #[test]
    fn geometry_commit_updates_toplevel_window_geometry() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(120, 80));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let mut client = Client::new_for_tests(ClientId::from_raw(77));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let wl_surface_id = WlSurfaceId::from(10u32);
        let xdg_surface_id = XdgSurfaceId::from(11u32);
        let toplevel_id = XdgToplevelId::from(12u32);

        let (surface_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(wl_surface_id, client.client_id(), 6));
        let surface_object_id = surface_resolved.object_id();
        {
            let surface = surface_resolved.ref_mut(&mut state);
            assert!(surface
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .is_ok());
        }
        state.register_root_surface(surface_resolved);

        let xdg_surface = XdgSurface {
            id: xdg_surface_id,
            wm_base: Resolved::new(
                client.client_id(),
                XdgWmBaseId::from(1),
                ObjectId::from(1usize),
            ),
            wl_surface: Resolved::new(client.client_id(), wl_surface_id, surface_object_id),
            wm_base_version: 7,
            role_kind: Some(RoleKind::Toplevel),
            role_object: RoleObject::None,
            initial_commit_requested: true,
            initial_commit_complete: true,
            next_configure_serial: 1,
            pending_configures: VecDeque::new(),
            last_acked: None,
            last_acked_committed: true,
            pending_window_geometry: None,
            current_window_geometry: None,
            popup_children: Vec::new(),
            resize_throttle: None,
            deferred_resize_configure: false,
        };
        let (xdg_surface_resolved, _) = client.insert_object(&mut state, xdg_surface);
        let xdg_surface_object_id = xdg_surface_resolved.object_id();
        {
            let surface = surface_resolved.ref_mut(&mut state);
            surface.set_xdg_surface_impl(Resolved::new(
                client.client_id(),
                xdg_surface_id,
                xdg_surface_object_id,
            ));
            surface.test_map(ObjectId::from(950usize), 0, 0, 80, 60);
        }
        let window = state.allocate_window_id();
        let (toplevel_resolved, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(
                toplevel_id,
                Resolved::new(client.client_id(), xdg_surface_id, xdg_surface_object_id),
                7,
                window,
            ),
        );
        state.insert_window(window, surface_resolved, toplevel_resolved.object_id());
        state
            .objects
            .get_mut(xdg_surface_object_id)
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .role_object = RoleObject::Toplevel(toplevel_resolved);

        assert_eq!(
            state.root_surface_workspace(root(&state, surface_object_id)),
            Some(workspace_id)
        );
        state.relayout_dirty_workspaces();
        let surface = state
            .objects
            .try_ref_object::<WlSurface>(surface_object_id)
            .unwrap();
        assert_eq!(surface.root_position(), (0, 0));

        {
            let xdg_surface = client.ref_object_mut(xdg_surface_id, &mut state);
            xdg_surface.pending_window_geometry =
                Some(RectI { x: 0, y: -12, width: 80, height: 72 });
        }

        xdg_surface_resolved
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .expect("geometry-only commit should be accepted");

        let toplevel = state
            .objects
            .try_ref_object::<XdgToplevel>(toplevel_resolved.object_id())
            .unwrap();
        assert_eq!(toplevel.window_geometry(), Some(RectI { x: 0, y: -12, width: 80, height: 72 }));
    }

    #[test]
    fn reset_configure_state_clears_window_geometry() {
        let mut xdg_surface = XdgSurface::new(
            XdgSurfaceId::from(20),
            Resolved::new(ClientId::from_raw(1), XdgWmBaseId::from(21), ObjectId::from(21usize)),
            Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(22), ObjectId::from(22usize)),
            7,
        );
        xdg_surface.pending_window_geometry = Some(RectI { x: 1, y: 2, width: 3, height: 4 });
        xdg_surface.current_window_geometry = Some(RectI { x: 5, y: 6, width: 7, height: 8 });

        xdg_surface.reset_configure_state();

        // Request-time state (the pending geometry) is not reset here.
        assert_eq!(
            xdg_surface.pending_window_geometry,
            Some(RectI { x: 1, y: 2, width: 3, height: 4 })
        );
        assert_eq!(xdg_surface.current_window_geometry, None);
    }

    fn test_xdg_surface() -> XdgSurface {
        XdgSurface::new(
            XdgSurfaceId::from(11),
            Resolved::new(ClientId::from_raw(1), XdgWmBaseId::from(1), ObjectId::from(1usize)),
            Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(10), ObjectId::from(10usize)),
            7,
        )
    }

    fn test_toplevel() -> XdgToplevel {
        XdgToplevel::new(
            XdgToplevelId::from(12),
            Resolved::new(ClientId::from_raw(1), XdgSurfaceId::from(11), ObjectId::from(11usize)),
            7,
            crate::window::WindowId::for_tests(1),
        )
    }

    fn queue_test_toplevel_configure(xdg_surface: &mut XdgSurface) -> Vec<u32> {
        let client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let states = vec![1, 4];
        xdg_surface.queue_toplevel_configure(
            80,
            60,
            states.clone(),
            ToplevelDecorationMode::ClientSide,
            &mut client_dispatcher,
        );
        states
    }

    #[test]
    fn configure_is_current_is_false_before_any_configure() {
        let xdg_surface = test_xdg_surface();
        let toplevel = test_toplevel();
        assert!(!toplevel.configure_is_current(&xdg_surface, 80, 60, &[], None));
    }

    #[test]
    fn configure_is_current_matches_last_pending_configure() {
        let mut xdg_surface = test_xdg_surface();
        let mut toplevel = test_toplevel();
        let states = queue_test_toplevel_configure(&mut xdg_surface);
        toplevel.test_set_last_configure_bounds(Some((80, 60)));

        assert!(toplevel.configure_is_current(&xdg_surface, 80, 60, &states, Some((80, 60))));
        assert!(!toplevel.configure_is_current(&xdg_surface, 81, 60, &states, Some((80, 60))));
        assert!(!toplevel.configure_is_current(&xdg_surface, 80, 61, &states, Some((80, 60))));
        let mut other_states = states.clone();
        other_states[0] = 9;
        assert!(!toplevel.configure_is_current(
            &xdg_surface,
            80,
            60,
            &other_states,
            Some((80, 60)),
        ));
        assert!(!toplevel.configure_is_current(&xdg_surface, 80, 60, &states, Some((79, 60))));
    }

    #[test]
    fn configure_is_current_falls_back_to_last_acked() {
        let mut xdg_surface = test_xdg_surface();
        let mut toplevel = test_toplevel();
        let states = queue_test_toplevel_configure(&mut xdg_surface);
        toplevel.test_set_last_configure_bounds(Some((80, 60)));
        xdg_surface.last_acked = xdg_surface.pending_configures.pop_back();

        assert!(xdg_surface.pending_configures.is_empty());
        assert!(toplevel.configure_is_current(&xdg_surface, 80, 60, &states, Some((80, 60))));
    }

    #[test]
    fn configure_is_current_is_false_after_reset() {
        let mut xdg_surface = test_xdg_surface();
        let mut toplevel = test_toplevel();
        let states = queue_test_toplevel_configure(&mut xdg_surface);
        toplevel.test_set_last_configure_bounds(Some((80, 60)));
        // Role destruction runs the request-time clear as well.
        xdg_surface.clear_request_state();
        xdg_surface.reset_configure_state();

        assert!(!toplevel.configure_is_current(&xdg_surface, 80, 60, &states, Some((80, 60))));
    }

    #[test]
    fn resize_configure_allowed_when_nothing_in_flight() {
        let mut xdg_surface = test_xdg_surface();
        let t0 = std::time::Instant::now();

        assert!(xdg_surface.resize_configure_allowed(t0));
        assert!(!xdg_surface.deferred_resize_configure);
    }

    #[test]
    fn resize_configure_deferred_while_in_flight() {
        let mut xdg_surface = test_xdg_surface();
        let t0 = std::time::Instant::now();
        queue_test_toplevel_configure(&mut xdg_surface);
        xdg_surface.note_resize_configure_sent(t0);

        assert!(!xdg_surface.resize_configure_allowed(t0 + std::time::Duration::from_millis(10)));
        assert!(xdg_surface.deferred_resize_configure);
    }

    #[test]
    fn resize_configure_allowed_after_timeout() {
        let mut xdg_surface = test_xdg_surface();
        let t0 = std::time::Instant::now();
        queue_test_toplevel_configure(&mut xdg_surface);
        xdg_surface.note_resize_configure_sent(t0);

        assert!(xdg_surface.resize_configure_allowed(t0 + std::time::Duration::from_millis(50)));
    }

    #[test]
    fn release_on_commit_needs_ack_of_throttled_serial() {
        let mut xdg_surface = test_xdg_surface();
        let t0 = std::time::Instant::now();
        queue_test_toplevel_configure(&mut xdg_surface);
        xdg_surface.note_resize_configure_sent(t0);
        assert!(!xdg_surface.resize_configure_allowed(t0 + std::time::Duration::from_millis(10)));

        assert!(!xdg_surface.release_resize_throttle_on_commit(xdg_surface.acked_serial()));
        assert!(xdg_surface.resize_throttle.is_some());

        xdg_surface.last_acked = xdg_surface.pending_configures.pop_back();
        assert!(xdg_surface.release_resize_throttle_on_commit(xdg_surface.acked_serial()));
        assert!(xdg_surface.resize_throttle.is_none());
        assert!(!xdg_surface.deferred_resize_configure);
        assert!(!xdg_surface.release_resize_throttle_on_commit(xdg_surface.acked_serial()));
    }

    #[test]
    fn release_on_commit_accepts_newer_ack() {
        let mut xdg_surface = test_xdg_surface();
        let t0 = std::time::Instant::now();
        queue_test_toplevel_configure(&mut xdg_surface);
        xdg_surface.note_resize_configure_sent(t0);
        assert!(!xdg_surface.resize_configure_allowed(t0 + std::time::Duration::from_millis(10)));
        queue_test_toplevel_configure(&mut xdg_surface);
        xdg_surface.last_acked = xdg_surface.pending_configures.pop_back();

        assert!(xdg_surface.release_resize_throttle_on_commit(xdg_surface.acked_serial()));
        assert!(xdg_surface.resize_throttle.is_none());
        assert!(!xdg_surface.deferred_resize_configure);
    }

    #[test]
    fn reset_clears_resize_throttle() {
        let mut xdg_surface = test_xdg_surface();
        let t0 = std::time::Instant::now();
        queue_test_toplevel_configure(&mut xdg_surface);
        xdg_surface.note_resize_configure_sent(t0);
        assert!(!xdg_surface.resize_configure_allowed(t0 + std::time::Duration::from_millis(10)));

        xdg_surface.reset_configure_state();

        assert!(xdg_surface.resize_throttle.is_none());
        assert!(!xdg_surface.deferred_resize_configure);
        assert!(xdg_surface.resize_configure_allowed(t0));
    }

    fn queue_toplevel_size(xdg_surface: &mut XdgSurface, width: i32, height: i32) {
        let client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        xdg_surface.queue_toplevel_configure(
            width,
            height,
            vec![4],
            ToplevelDecorationMode::ClientSide,
            &mut client_dispatcher,
        );
    }

    fn ack_newest_configure(xdg_surface: &mut XdgSurface) {
        xdg_surface.last_acked = xdg_surface.pending_configures.pop_back();
        xdg_surface.last_acked_committed = false;
    }

    #[test]
    fn size_request_stays_pending_until_the_commit() {
        let mut xdg_surface = test_xdg_surface();
        let committed = (80, 60);
        assert!(!xdg_surface.size_request_pending(committed));
        queue_toplevel_size(&mut xdg_surface, 120, 60);
        assert!(xdg_surface.size_request_pending(committed));
        ack_newest_configure(&mut xdg_surface);
        assert!(xdg_surface.pending_configures.is_empty());
        assert!(xdg_surface.size_request_pending(committed));
        xdg_surface.last_acked_committed = true;
        assert!(!xdg_surface.size_request_pending((120, 60)));
    }

    #[test]
    fn size_request_ends_when_the_client_commits_a_different_size() {
        let mut xdg_surface = test_xdg_surface();
        queue_toplevel_size(&mut xdg_surface, 120, 60);
        ack_newest_configure(&mut xdg_surface);
        xdg_surface.last_acked_committed = true;
        assert!(!xdg_surface.size_request_pending((90, 50)));
    }

    #[test]
    fn deferred_resize_stays_pending_until_that_configure_is_committed() {
        let mut xdg_surface = test_xdg_surface();
        let t0 = std::time::Instant::now();
        queue_toplevel_size(&mut xdg_surface, 100, 60);
        xdg_surface.note_resize_configure_sent(t0);
        assert!(!xdg_surface.resize_configure_allowed(t0 + std::time::Duration::from_millis(10)));
        assert!(xdg_surface.size_request_pending((80, 60)));
        ack_newest_configure(&mut xdg_surface);
        assert!(xdg_surface.size_request_pending((80, 60)));
        assert!(xdg_surface.release_resize_throttle_on_commit(xdg_surface.acked_serial()));
        xdg_surface.last_acked_committed = true;
        queue_toplevel_size(&mut xdg_surface, 140, 60);
        xdg_surface.note_resize_configure_sent(t0 + std::time::Duration::from_millis(10));
        assert!(xdg_surface.size_request_pending((100, 60)));
        ack_newest_configure(&mut xdg_surface);
        assert!(xdg_surface.size_request_pending((100, 60)));
        assert!(!xdg_surface.release_resize_throttle_on_commit(xdg_surface.acked_serial()));
        xdg_surface.last_acked_committed = true;
        assert!(!xdg_surface.size_request_pending((140, 60)));
    }

    #[test]
    fn state_only_configure_and_client_chosen_size_are_not_size_requests() {
        let mut xdg_surface = test_xdg_surface();
        queue_toplevel_size(&mut xdg_surface, 80, 60);
        assert!(!xdg_surface.size_request_pending((80, 60)));
        ack_newest_configure(&mut xdg_surface);
        assert!(!xdg_surface.size_request_pending((80, 60)));
        queue_toplevel_size(&mut xdg_surface, 0, 0);
        assert!(!xdg_surface.size_request_pending((80, 60)));
    }

    #[test]
    fn size_request_stays_pending_when_the_client_never_acks() {
        let mut xdg_surface = test_xdg_surface();
        queue_toplevel_size(&mut xdg_surface, 120, 60);
        assert!(xdg_surface.size_request_pending((80, 60)));
        assert!(xdg_surface.pending_configures.len() == 1);
        assert!(xdg_surface.size_request_pending((80, 60)));
    }

    #[test]
    fn tiled_size_answer_pending_follows_the_xdg_request_and_ignores_other_modes() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let client_id = ClientId::from_raw(77);
        let (wl_surface, xdg_surface) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(10),
            XdgSurfaceId::from(11),
        );
        let mut dispatcher = Dispatcher::default();
        let client = Client::new_for_tests(client_id);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        {
            let surface = wl_surface.ref_mut(&mut state);
            assert!(surface
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .is_ok());
            surface.test_map(ObjectId::from(950usize), 0, 0, 80, 60);
        }
        assert!(!state.tiled_size_answer_pending(wl_surface));
        let window = state.allocate_window_id();
        let toplevel_object_id =
            state.insert_object(XdgToplevel::new(XdgToplevelId::from(12), xdg_surface, 7, window));
        let toplevel = Resolved::new(client_id, XdgToplevelId::from(12), toplevel_object_id);
        state.insert_window(window, wl_surface, toplevel.object_id());
        state
            .objects
            .get_mut(xdg_surface.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .role_object = RoleObject::Toplevel(toplevel);
        assert!(state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .insert_tiled(window));
        state.relayout_dirty_workspaces();
        assert!(state.is_tiled_root_surface(wl_surface));
        assert!(!state.tiled_size_answer_pending(wl_surface));

        {
            let mut dispatcher = Dispatcher::default();
            let client = Client::new_for_tests(client_id);
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            state
                .objects
                .get_mut(xdg_surface.object_id())
                .downcast_mut::<XdgSurface>()
                .unwrap()
                .queue_toplevel_configure(
                    200,
                    100,
                    vec![4],
                    ToplevelDecorationMode::ClientSide,
                    &mut client_dispatcher,
                );
        }
        assert!(state.tiled_size_answer_pending(wl_surface));
        assert!(state.set_root_surface_floating(wl_surface, true));
        assert!(!state.tiled_size_answer_pending(wl_surface));
        assert!(state.set_root_surface_floating(wl_surface, false));
        assert!(state.tiled_size_answer_pending(wl_surface));
        assert!(state.set_window_fullscreen(window, true));
        assert!(!state.tiled_size_answer_pending(wl_surface));
    }

    #[test]
    fn tiled_size_answer_pending_is_false_for_xwayland() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(800, 600));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let object_id = crate::test_support::insert_root_surface(&mut state, 30);
        let wl_surface = root(&state, object_id);
        assert!(wl_surface.ref_mut(&mut state).assign_xwayland_role());
        let window = crate::test_support::insert_window(&mut state, wl_surface);
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .insert_tiled(window);
        assert!(state.is_tiled_root_surface(wl_surface));
        assert!(!state.tiled_size_answer_pending(wl_surface));
    }

    fn geometry_for_size(width: i32, height: i32) -> crate::root_geometry::CommittedRootGeometry {
        crate::root_geometry::CommittedRootGeometry {
            layout_rect_global: RectI { x: 0, y: 0, width, height },
            root_pos: (0, 0),
            surface_bounds_local: None,
            logical_window_local: None,
            decoration_mode: None,
            decoration_insets: crate::config::DecorationInsets {
                top: 0,
                right: 0,
                bottom: 0,
                left: 0,
            },
            tiled_edges: 0,
            fullscreen: false,
        }
    }

    fn insert_test_surface_and_toplevel(
        state: &mut State,
        client: &mut Client,
    ) -> (Resolved<XdgSurfaceId>, Resolved<XdgToplevelId>) {
        let (xdg_surface, _) = client.insert_object(state, test_xdg_surface());
        let (toplevel, _) = client.insert_object(state, test_toplevel());
        (xdg_surface, toplevel)
    }

    fn send_tiled_resize(
        state: &mut State,
        toplevel: Resolved<XdgToplevelId>,
        xdg_surface: Resolved<XdgSurfaceId>,
        width: i32,
        height: i32,
        now: std::time::Instant,
    ) {
        let client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let geometry = geometry_for_size(width, height);
        let configure_geometry = crate::root_geometry::project_configure_geometry(geometry);
        toplevel.send_tiled_resize_configure_throttled(
            state,
            xdg_surface,
            geometry,
            configure_geometry,
            now,
            &mut client_dispatcher,
        );
    }

    #[test]
    fn tiled_resize_configure_is_throttled_to_one_in_flight() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (xdg_surface, toplevel) = insert_test_surface_and_toplevel(&mut state, &mut client);
        let t0 = std::time::Instant::now();

        send_tiled_resize(&mut state, toplevel, xdg_surface, 100, 80, t0);
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 1);

        send_tiled_resize(
            &mut state,
            toplevel,
            xdg_surface,
            110,
            80,
            t0 + std::time::Duration::from_millis(10),
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 1);
        assert!(xdg_surface.rref(&state).deferred_resize_configure);

        send_tiled_resize(
            &mut state,
            toplevel,
            xdg_surface,
            100,
            80,
            t0 + std::time::Duration::from_millis(10),
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 1);

        send_tiled_resize(
            &mut state,
            toplevel,
            xdg_surface,
            110,
            80,
            t0 + std::time::Duration::from_millis(60),
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 2);

        {
            let xdg = xdg_surface.ref_mut(&mut state);
            xdg.last_acked = xdg.pending_configures.pop_back();
            xdg.pending_configures.clear();
            let acked = xdg.acked_serial();
            assert!(!xdg.release_resize_throttle_on_commit(acked));
        }
        send_tiled_resize(
            &mut state,
            toplevel,
            xdg_surface,
            120,
            80,
            t0 + std::time::Duration::from_millis(1),
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 1);
    }

    fn send_floating_resize(
        state: &mut State,
        toplevel: Resolved<XdgToplevelId>,
        xdg_surface: Resolved<XdgSurfaceId>,
        width: i32,
        height: i32,
        now: std::time::Instant,
    ) {
        let client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        toplevel.send_interactive_resize_configure_throttled(
            state,
            None,
            xdg_surface,
            width,
            height,
            now,
            &mut client_dispatcher,
        );
    }

    #[test]
    fn floating_resize_configure_is_throttled_to_one_in_flight() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (xdg_surface, toplevel) = insert_test_surface_and_toplevel(&mut state, &mut client);
        let t0 = std::time::Instant::now();

        send_floating_resize(&mut state, toplevel, xdg_surface, 200, 100, t0);
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 1);

        send_floating_resize(
            &mut state,
            toplevel,
            xdg_surface,
            220,
            100,
            t0 + std::time::Duration::from_millis(10),
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 1);
        assert!(xdg_surface.rref(&state).deferred_resize_configure);

        send_floating_resize(
            &mut state,
            toplevel,
            xdg_surface,
            240,
            100,
            t0 + std::time::Duration::from_millis(60),
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 2);

        {
            let xdg = xdg_surface.ref_mut(&mut state);
            xdg.last_acked = xdg.pending_configures.pop_back();
            xdg.pending_configures.clear();
            let acked = xdg.acked_serial();
            assert!(!xdg.release_resize_throttle_on_commit(acked));
        }
        send_floating_resize(
            &mut state,
            toplevel,
            xdg_surface,
            260,
            100,
            t0 + std::time::Duration::from_millis(1),
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 1);
    }

    #[test]
    fn floating_resize_end_still_sends_while_a_throttle_is_active() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (xdg_surface, toplevel) = insert_test_surface_and_toplevel(&mut state, &mut client);
        let t0 = std::time::Instant::now();
        send_floating_resize(&mut state, toplevel, xdg_surface, 200, 100, t0);
        assert!(xdg_surface.rref(&state).resize_throttle.is_some());

        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        toplevel.send_interactive_resize_configure(
            &mut state,
            None,
            xdg_surface,
            180,
            90,
            false,
            &mut client_dispatcher,
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 2);
        assert!(xdg_surface.rref(&state).resize_throttle.is_some());
    }

    #[test]
    fn schedule_configure_if_changed_preserves_in_flight_interactive_resize_size() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (xdg_surface, toplevel) = insert_test_surface_and_toplevel(&mut state, &mut client);
        toplevel.ref_mut(&mut state).apply_acked_configure(
            1000,
            800,
            vec![crate::protocol_generated::xdg_toplevel::State::Activated as u32],
            ToplevelDecorationMode::ClientSide,
        );
        toplevel.ref_mut(&mut state).set_activated(true);

        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        toplevel.send_interactive_resize_configure(
            &mut state,
            None,
            xdg_surface,
            849,
            679,
            false,
            &mut client_dispatcher,
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 1);

        // A WorkspaceStateChanged reconfigure arriving before the client acks
        // must not overwrite the in-flight preview size with the stale acked size.
        toplevel.schedule_configure_if_changed(
            &mut state,
            None,
            xdg_surface,
            &mut client_dispatcher,
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 1);
        let latest = xdg_surface
            .rref(&state)
            .latest_toplevel_configure()
            .unwrap();
        assert_eq!((latest.width, latest.height), (849, 679));
    }

    #[test]
    fn schedule_configure_preserves_in_flight_size_and_resizing_when_state_changes() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let (xdg_surface, toplevel) = insert_test_surface_and_toplevel(&mut state, &mut client);
        toplevel.ref_mut(&mut state).apply_acked_configure(
            1000,
            800,
            Vec::new(),
            ToplevelDecorationMode::ClientSide,
        );

        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        toplevel.send_interactive_resize_configure(
            &mut state,
            None,
            xdg_surface,
            849,
            679,
            true,
            &mut client_dispatcher,
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 1);

        toplevel.ref_mut(&mut state).set_activated(true);
        toplevel.schedule_configure_if_changed(
            &mut state,
            None,
            xdg_surface,
            &mut client_dispatcher,
        );
        assert_eq!(xdg_surface.rref(&state).test_pending_configure_count(), 2);
        let latest = xdg_surface
            .rref(&state)
            .latest_toplevel_configure()
            .unwrap();
        assert_eq!((latest.width, latest.height), (849, 679));
        assert!(latest
            .states
            .contains(&(crate::protocol_generated::xdg_toplevel::State::Resizing as u32)));
        assert!(latest
            .states
            .contains(&(crate::protocol_generated::xdg_toplevel::State::Activated as u32)));
    }

    #[test]
    fn destroying_toplevel_before_decoration_disconnects_client_with_orphaned_error() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(88));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let wl_surface_id = WlSurfaceId::from(30u32);
        let xdg_surface_id = XdgSurfaceId::from(31u32);
        let toplevel_id = XdgToplevelId::from(32u32);
        let decoration_id = crate::protocol_generated::ZxdgToplevelDecorationV1Id::from(33u32);

        let (surface_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(wl_surface_id, client.client_id(), 6));
        let surface_object_id = surface_resolved.object_id();
        {
            let surface = surface_resolved.ref_mut(&mut state);
            assert!(surface
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .is_ok());
        }
        let (xdg_surface_resolved, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                xdg_surface_id,
                Resolved::new(client.client_id(), XdgWmBaseId::from(1), ObjectId::from(1usize)),
                Resolved::new(client.client_id(), wl_surface_id, surface_object_id),
                7,
            ),
        );
        let xdg_surface_object_id = xdg_surface_resolved.object_id();
        state
            .objects
            .get_mut(surface_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_xdg_surface_impl(Resolved::new(
                client.client_id(),
                xdg_surface_id,
                xdg_surface_object_id,
            ));
        let window = state.allocate_window_id();
        let (toplevel_resolved, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(
                toplevel_id,
                Resolved::new(client.client_id(), xdg_surface_id, xdg_surface_object_id),
                7,
                window,
            ),
        );
        let toplevel_object_id = toplevel_resolved.object_id();
        state.insert_window(window, surface_resolved, toplevel_resolved.object_id());
        let (decoration_resolved, _) = client.insert_object(
            &mut state,
            ZxdgToplevelDecorationV1::new(decoration_id, toplevel_resolved, 1),
        );
        let decoration_object_id = decoration_resolved.object_id();
        {
            let toplevel = state
                .objects
                .get_mut(toplevel_object_id)
                .downcast_mut::<XdgToplevel>()
                .unwrap();
            assert!(toplevel.set_decoration_object(Resolved::new(
                client.client_id(),
                decoration_id,
                decoration_object_id,
            )));
        }

        let destroy_request: RawRequest<'static> =
            (&*crate::clients::RawEvent::new(toplevel_id.into(), 0, 0).into_bytes())
                .try_into()
                .unwrap();
        let _ = client.dispatch_request_for_tests(
            toplevel_id,
            &mut state,
            destroy_request,
            &mut client_dispatcher,
        );
        drop(client_dispatcher);

        assert!(!client.contains_object(toplevel_id, &state));
        assert!(client.contains_object(decoration_id, &state));
        assert!(dispatcher.test_has_queued_action::<crate::clients::ClientManagerAction>(
            |action| matches!(action, crate::clients::ClientManagerAction::Close { id } if *id == client.client_id())
        ));
        assert!(dispatcher.test_has_sent_event(|_| true));
    }

    #[test]
    fn set_min_size_defers_workspace_relayout_to_client_manager() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(120, 80));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let mut client = Client::new_for_tests(ClientId::from_raw(89));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let wl_surface_id = WlSurfaceId::from(40u32);
        let xdg_surface_id = XdgSurfaceId::from(41u32);
        let toplevel_id = XdgToplevelId::from(42u32);

        let (surface_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(wl_surface_id, client.client_id(), 6));
        let surface_object_id = surface_resolved.object_id();
        {
            let surface = surface_resolved.ref_mut(&mut state);
            assert!(surface
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .is_ok());
        }
        state.register_root_surface(surface_resolved);

        let (xdg_surface_resolved, _) = client.insert_object(
            &mut state,
            XdgSurface {
                id: xdg_surface_id,
                wm_base: Resolved::new(
                    client.client_id(),
                    XdgWmBaseId::from(1),
                    ObjectId::from(1usize),
                ),
                wl_surface: Resolved::new(client.client_id(), wl_surface_id, surface_object_id),
                wm_base_version: 7,
                role_kind: Some(RoleKind::Toplevel),
                role_object: RoleObject::None,
                initial_commit_requested: true,
                initial_commit_complete: true,
                next_configure_serial: 1,
                pending_configures: VecDeque::new(),
                last_acked: None,
                last_acked_committed: true,
                pending_window_geometry: None,
                current_window_geometry: None,
                popup_children: Vec::new(),
                resize_throttle: None,
                deferred_resize_configure: false,
            },
        );
        let xdg_surface_object_id = xdg_surface_resolved.object_id();
        {
            let surface = surface_resolved.ref_mut(&mut state);
            surface.set_xdg_surface_impl(Resolved::new(
                client.client_id(),
                xdg_surface_id,
                xdg_surface_object_id,
            ));
            surface.test_map(ObjectId::from(951usize), 0, 0, 80, 60);
        }
        let window = state.allocate_window_id();
        let (toplevel_resolved, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(
                toplevel_id,
                Resolved::new(client.client_id(), xdg_surface_id, xdg_surface_object_id),
                7,
                window,
            ),
        );
        state.insert_window(window, surface_resolved, toplevel_resolved.object_id());
        state
            .objects
            .get_mut(xdg_surface_object_id)
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .role_object = RoleObject::Toplevel(toplevel_resolved);

        assert_eq!(
            state.root_surface_workspace(root(&state, surface_object_id)),
            Some(workspace_id)
        );
        state.relayout_dirty_workspaces();
        assert!(state.is_tiled_root_surface(root(&state, surface_object_id)));

        let set_min_size_request: RawRequest<'static> = (&*{
            let mut event = RawEvent::new(toplevel_id.into(), 8, 2);
            event.int(120);
            event.int(90);
            event.into_bytes()
        })
            .try_into()
            .unwrap();

        let _ = client.dispatch_request_for_tests(
            toplevel_id,
            &mut state,
            set_min_size_request,
            &mut client_dispatcher,
        );
        drop(client_dispatcher);

        assert!(!dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::ReconcileLayout)
        }));

        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        xdg_surface_resolved
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .unwrap();
        drop(client_dispatcher);

        assert!(dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::ReconcileLayout)
        }));
        assert_eq!(state.pending_layout.affected_outputs, vec![output_id]);
        assert!(state.pending_layout.workspace);
        assert!(state.pending_layout.refresh_focus);
    }

    fn size_limit_request(
        toplevel_id: XdgToplevelId,
        opcode: u16,
        width: i32,
        height: i32,
    ) -> RawRequest<'static> {
        let mut event = RawEvent::new(toplevel_id.into(), opcode, 2);
        event.int(width);
        event.int(height);
        let bytes: &'static [u8] = Box::leak(event.into_bytes());
        bytes.try_into().unwrap()
    }

    fn setup_size_limit_toplevel(
        state: &mut State,
        client: &mut Client,
        client_dispatcher: &mut ClientDispatcher,
    ) -> (Resolved<XdgSurfaceId>, Resolved<XdgToplevelId>) {
        let (wl_surface, xdg_surface) = insert_test_xdg_surface(
            state,
            client.client_id(),
            WlSurfaceId::from(10),
            XdgSurfaceId::from(11),
        );
        let window = state.allocate_window_id();
        let (toplevel, _) = client.insert_object(
            state,
            XdgToplevel::new(XdgToplevelId::from(12), xdg_surface, 7, window),
        );
        state.insert_window(window, wl_surface, toplevel.object_id());
        wl_surface
            .ref_mut(state)
            .set_role(Role::XdgSurface, client_dispatcher)
            .unwrap();
        xdg_surface
            .ref_mut(state)
            .test_assign_toplevel_role(toplevel);
        (xdg_surface, toplevel)
    }

    #[test]
    fn set_min_size_exceeding_old_max_size_before_commit_does_not_error() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(90));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (xdg_surface, toplevel) =
            setup_size_limit_toplevel(&mut state, &mut client, &mut client_dispatcher);
        let toplevel_id = toplevel.wayland_id();

        client
            .dispatch_request_for_tests(
                toplevel_id,
                &mut state,
                size_limit_request(toplevel_id, 7, 400, 300),
                &mut client_dispatcher,
            )
            .unwrap();
        xdg_surface
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .unwrap();

        // LibreOffice / GTK3 sequence: raise min above old max, then clear max to 0x0 before commit.
        client
            .dispatch_request_for_tests(
                toplevel_id,
                &mut state,
                size_limit_request(toplevel_id, 8, 600, 500),
                &mut client_dispatcher,
            )
            .unwrap();
        client
            .dispatch_request_for_tests(
                toplevel_id,
                &mut state,
                size_limit_request(toplevel_id, 7, 0, 0),
                &mut client_dispatcher,
            )
            .unwrap();
        xdg_surface
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .unwrap();
        drop(client_dispatcher);

        assert!(queued_protocol_errors(&dispatcher).is_empty());
        assert_eq!(
            toplevel.rref(&state).interactive_size_constraints(),
            crate::window::InteractiveSizeConstraints::new(Some((600, 500)), None)
        );
    }

    #[test]
    fn committing_contradictory_min_and_max_size_does_not_disconnect_and_clamps_safely() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(91));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (xdg_surface, toplevel) =
            setup_size_limit_toplevel(&mut state, &mut client, &mut client_dispatcher);
        let toplevel_id = toplevel.wayland_id();

        client
            .dispatch_request_for_tests(
                toplevel_id,
                &mut state,
                size_limit_request(toplevel_id, 8, 600, 500),
                &mut client_dispatcher,
            )
            .unwrap();
        client
            .dispatch_request_for_tests(
                toplevel_id,
                &mut state,
                size_limit_request(toplevel_id, 7, 400, 300),
                &mut client_dispatcher,
            )
            .unwrap();
        xdg_surface
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .unwrap();
        drop(client_dispatcher);

        assert!(queued_protocol_errors(&dispatcher).is_empty());
        assert_eq!(toplevel.rref(&state).clamp_interactive_size(450, 350), (600, 500));
    }

    #[test]
    fn negative_min_or_max_size_sends_invalid_size_error() {
        for (opcode, width, height) in [(8u16, -1, 100), (7u16, 100, -1)] {
            let mut state = state_for_tests();
            let mut client = Client::new_for_tests(ClientId::from_raw(92));
            let mut dispatcher = Dispatcher::default();
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let (_xdg_surface, toplevel) =
                setup_size_limit_toplevel(&mut state, &mut client, &mut client_dispatcher);
            let toplevel_id = toplevel.wayland_id();

            client
                .dispatch_request_for_tests(
                    toplevel_id,
                    &mut state,
                    size_limit_request(toplevel_id, opcode, width, height),
                    &mut client_dispatcher,
                )
                .unwrap();
            drop(client_dispatcher);

            assert_eq!(
                queued_protocol_errors(&dispatcher),
                vec![(
                    toplevel_id.into(),
                    crate::protocol_generated::xdg_toplevel::Error::InvalidSize as u32
                )]
            );
        }
    }

    #[test]
    fn destroying_a_placed_toplevel_flushes_the_workspace_layout() {
        let mut state = state_for_tests();
        state.config.animations.set_close_duration_msec(0);
        let output_id = state.insert_output(test_output_drm0_wh(120, 80));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let mut client = Client::new_for_tests(ClientId::from_raw(89));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let wl_surface_id = WlSurfaceId::from(40u32);
        let xdg_surface_id = XdgSurfaceId::from(41u32);
        let toplevel_id = XdgToplevelId::from(42u32);

        let (surface_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(wl_surface_id, client.client_id(), 6));
        let surface_object_id = surface_resolved.object_id();
        {
            let surface = surface_resolved.ref_mut(&mut state);
            assert!(surface
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .is_ok());
        }
        state.register_root_surface(surface_resolved);

        let (xdg_surface_resolved, _) = client.insert_object(
            &mut state,
            XdgSurface {
                id: xdg_surface_id,
                wm_base: Resolved::new(
                    client.client_id(),
                    XdgWmBaseId::from(1),
                    ObjectId::from(1usize),
                ),
                wl_surface: Resolved::new(client.client_id(), wl_surface_id, surface_object_id),
                wm_base_version: 7,
                role_kind: Some(RoleKind::Toplevel),
                role_object: RoleObject::None,
                initial_commit_requested: true,
                initial_commit_complete: true,
                next_configure_serial: 1,
                pending_configures: VecDeque::new(),
                last_acked: None,
                last_acked_committed: true,
                pending_window_geometry: None,
                current_window_geometry: None,
                popup_children: Vec::new(),
                resize_throttle: None,
                deferred_resize_configure: false,
            },
        );
        let xdg_surface_object_id = xdg_surface_resolved.object_id();
        {
            let surface = surface_resolved.ref_mut(&mut state);
            surface.set_xdg_surface_impl(Resolved::new(
                client.client_id(),
                xdg_surface_id,
                xdg_surface_object_id,
            ));
            surface.test_map(ObjectId::from(951usize), 0, 0, 80, 60);
        }
        let window = state.allocate_window_id();
        let (toplevel_resolved, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(
                toplevel_id,
                Resolved::new(client.client_id(), xdg_surface_id, xdg_surface_object_id),
                7,
                window,
            ),
        );
        state.insert_window(window, surface_resolved, toplevel_resolved.object_id());
        state
            .objects
            .get_mut(xdg_surface_object_id)
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .role_object = RoleObject::Toplevel(toplevel_resolved);

        assert_eq!(
            state.root_surface_workspace(root(&state, surface_object_id)),
            Some(workspace_id)
        );
        state.relayout_dirty_workspaces();
        assert!(state.is_tiled_root_surface(root(&state, surface_object_id)));

        let destroy_request: RawRequest<'static> = (&*RawEvent::new(toplevel_id.into(), 0, 0)
            .into_bytes())
            .try_into()
            .unwrap();
        client
            .dispatch_request_for_tests(
                toplevel_id,
                &mut state,
                destroy_request,
                &mut client_dispatcher,
            )
            .unwrap();

        assert!(state.window_for_root(surface_resolved).is_none());
        assert!(state.pending_layout.workspace);
        assert!(dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::ReconcileLayout)
        }));
    }

    #[test]
    fn destroying_a_focused_toplevel_focuses_the_previous_window_when_the_surface_goes() {
        let mut state = state_for_tests();
        state.config.animations.set_close_duration_msec(0);
        let output_id = state.insert_output(test_output_drm0_wh(120, 80));
        let workspace_id = state.active_workspace_for_output(output_id).unwrap();
        let mut client = Client::new_for_tests(ClientId::from_raw(89));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let sibling_wl = WlSurfaceId::from(30u32);
        let (sibling, _) =
            client.insert_object(&mut state, WlSurface::new(sibling_wl, client.client_id(), 6));
        state.register_root_surface(sibling);
        {
            let surface = sibling.ref_mut(&mut state);
            surface.test_map(ObjectId::from(900usize), 90, 40, 20, 20);
        }
        let sibling_window = state.allocate_window_id();
        state.insert_window(sibling_window, sibling, ObjectId::from(1_000_001usize));

        let wl_surface_id = WlSurfaceId::from(40u32);
        let xdg_surface_id = XdgSurfaceId::from(41u32);
        let toplevel_id = XdgToplevelId::from(42u32);
        let (surface_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(wl_surface_id, client.client_id(), 6));
        let surface_object_id = surface_resolved.object_id();
        {
            let surface = surface_resolved.ref_mut(&mut state);
            assert!(surface
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .is_ok());
        }
        state.register_root_surface(surface_resolved);
        let (xdg_surface_resolved, _) = client.insert_object(
            &mut state,
            XdgSurface {
                id: xdg_surface_id,
                wm_base: Resolved::new(
                    client.client_id(),
                    XdgWmBaseId::from(1),
                    ObjectId::from(1usize),
                ),
                wl_surface: Resolved::new(client.client_id(), wl_surface_id, surface_object_id),
                wm_base_version: 7,
                role_kind: Some(RoleKind::Toplevel),
                role_object: RoleObject::None,
                initial_commit_requested: true,
                initial_commit_complete: true,
                next_configure_serial: 1,
                pending_configures: VecDeque::new(),
                last_acked: None,
                last_acked_committed: true,
                pending_window_geometry: None,
                current_window_geometry: None,
                popup_children: Vec::new(),
                resize_throttle: None,
                deferred_resize_configure: false,
            },
        );
        let xdg_surface_object_id = xdg_surface_resolved.object_id();
        {
            let surface = surface_resolved.ref_mut(&mut state);
            surface.set_xdg_surface_impl(Resolved::new(
                client.client_id(),
                xdg_surface_id,
                xdg_surface_object_id,
            ));
            surface.test_map(ObjectId::from(951usize), 0, 0, 80, 40);
        }
        let window = state.allocate_window_id();
        let (toplevel_resolved, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(
                toplevel_id,
                Resolved::new(client.client_id(), xdg_surface_id, xdg_surface_object_id),
                7,
                window,
            ),
        );
        state.insert_window(window, surface_resolved, toplevel_resolved.object_id());
        state
            .objects
            .get_mut(xdg_surface_object_id)
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .role_object = RoleObject::Toplevel(toplevel_resolved);
        state.relayout_dirty_workspaces();
        state.managed_window_mut(sibling).unwrap().mapped = true;
        state.managed_window_mut(surface_resolved).unwrap().mapped = true;
        state
            .workspaces
            .try_get_mut(workspace_id)
            .unwrap()
            .layout
            .floating
            .stack = vec![sibling_window];

        crate::input::focus::set_keyboard_focus(
            &mut state,
            &mut client_dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(crate::input::SurfaceFocus::new(sibling)),
        );
        crate::input::focus::set_keyboard_focus(
            &mut state,
            &mut client_dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(crate::input::SurfaceFocus::new(surface_resolved)),
        );
        // The pointer sits in the corner the closed window used to occupy, so the
        // successor comes from focus history rather than a hit-test.
        state.seats.seat0.pointer_pos = (119.0, 79.0);

        let destroy_request: RawRequest<'static> = (&*RawEvent::new(toplevel_id.into(), 0, 0)
            .into_bytes())
            .try_into()
            .unwrap();
        client
            .dispatch_request_for_tests(
                toplevel_id,
                &mut state,
                destroy_request,
                &mut client_dispatcher,
            )
            .unwrap();
        assert_eq!(
            state
                .seats
                .seat0
                .keyboard_focus()
                .map(|focus| focus.surface),
            Some(surface_resolved)
        );

        let destroy_surface: RawRequest<'static> = (&*RawEvent::new(wl_surface_id.into(), 0, 0)
            .into_bytes())
            .try_into()
            .unwrap();
        client
            .dispatch_request_for_tests(
                wl_surface_id,
                &mut state,
                destroy_surface,
                &mut client_dispatcher,
            )
            .unwrap();

        assert_eq!(
            state
                .seats
                .seat0
                .keyboard_focus()
                .map(|focus| focus.surface),
            Some(sibling)
        );
    }

    #[test]
    fn popup_scene_origin_tracks_parent_move_and_nested_popup_offsets() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(7);
        let (parent_wl, parent_xdg) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(60),
            XdgSurfaceId::from(61),
        );
        let (popup_wl, popup_xdg) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(62),
            XdgSurfaceId::from(63),
        );
        let (nested_wl, nested_xdg) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(64),
            XdgSurfaceId::from(65),
        );
        state
            .objects
            .get_mut(parent_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(960usize), 640, 0, 640, 800);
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
            .test_map(ObjectId::from(961usize), 0, 0, 299, 457);
        state
            .objects
            .get_mut(nested_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(962usize), 0, 0, 110, 140);

        let popup = insert_test_popup(
            &mut state,
            client_id,
            XdgPopupId::from(66),
            popup_xdg,
            Some(parent_xdg),
            RectI { x: 387, y: 40, width: 253, height: 411 },
            RectI { x: 23, y: 21, width: 253, height: 411 },
        );
        insert_test_popup(
            &mut state,
            client_id,
            XdgPopupId::from(67),
            nested_xdg,
            Some(popup_xdg),
            RectI { x: 50, y: 60, width: 100, height: 120 },
            RectI { x: 5, y: 6, width: 100, height: 120 },
        );

        assert_eq!(state.root_surface_for_surface(popup_wl), Some(parent_wl));
        assert_eq!(state.root_surface_for_surface(nested_wl), Some(parent_wl));
        assert_eq!(state.surface_scene_origin(popup_wl), Some((1004, 19)));
        assert_eq!(state.surface_scene_origin(nested_wl), Some((1049, 73)));

        state
            .objects
            .get_mut(popup.object_id())
            .downcast_mut::<XdgPopup>()
            .unwrap()
            .apply_acked_configure(RectI { x: 420, y: 50, width: 253, height: 411 });
        state
            .objects
            .get_mut(parent_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_root_position(700, 10);

        assert_eq!(state.surface_scene_origin(popup_wl), Some((1097, 39)));
        assert_eq!(state.surface_scene_origin(nested_wl), Some((1142, 93)));
    }

    #[test]
    fn layer_parent_popup_scene_origin_uses_layer_root_transform() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(9);
        let layer_root_object_id =
            state.insert_object(WlSurface::new(WlSurfaceId::from(70), client_id, 6));
        let layer_root = Resolved::new(client_id, WlSurfaceId::from(70), layer_root_object_id);
        state.register_root_surface(layer_root);
        state
            .objects
            .get_mut(layer_root_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(970usize), 50, 60, 200, 40);
        state
            .objects
            .get_mut(layer_root_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_root_position(50, 60);

        let layer_object_id = state.insert_object(ZwlrLayerSurfaceV1::new(
            ZwlrLayerSurfaceV1Id::from(71),
            Resolved::new(client_id, ZwlrLayerShellV1Id::from(1), ObjectId::from(1usize)),
            5,
            layer_root,
            None,
            LayerShellLayer::Top,
            "panel".to_string(),
        ));
        let layer_surface =
            Resolved::new(client_id, ZwlrLayerSurfaceV1Id::from(71), layer_object_id);
        state
            .objects
            .get_mut(layer_root_object_id)
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_layer_surface_impl(layer_surface);

        let (popup_wl, popup_xdg) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(72),
            XdgSurfaceId::from(73),
        );
        state
            .objects
            .get_mut(popup_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(971usize), 0, 0, 40, 50);
        state
            .objects
            .get_mut(popup_wl.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .set_popup_parent_layer_surface(Some(layer_surface));

        let popup_object_id = state.insert_object(XdgPopup::new(
            XdgPopupId::from(74),
            popup_xdg,
            None,
            PositionerState::default(),
            7,
        ));
        let popup = Resolved::new(client_id, XdgPopupId::from(74), popup_object_id);
        state
            .objects
            .get_mut(popup_object_id)
            .downcast_mut::<XdgPopup>()
            .unwrap()
            .assign_layer_parent(layer_surface)
            .expect("layer parent assignment should succeed");
        state
            .objects
            .get_mut(popup_object_id)
            .downcast_mut::<XdgPopup>()
            .unwrap()
            .apply_acked_configure(RectI { x: 12, y: 18, width: 30, height: 40 });
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_popup_role(popup);
        state
            .objects
            .get_mut(popup_xdg.object_id())
            .downcast_mut::<XdgSurface>()
            .unwrap()
            .test_set_current_window_geometry(Some(RectI { x: 2, y: 3, width: 30, height: 40 }));
        state
            .objects
            .get_mut(layer_object_id)
            .downcast_mut::<ZwlrLayerSurfaceV1>()
            .unwrap()
            .add_popup_child(popup);

        assert_eq!(state.root_surface_for_surface(popup_wl), Some(layer_root));
        assert_eq!(state.surface_scene_origin(popup_wl), Some((60, 75)));
    }

    #[test]
    fn check_rejects_a_buffer_on_the_initial_commit() {
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let mut xdg_surface = test_xdg_surface();
        xdg_surface.test_assign_toplevel_role(Resolved::new(
            ClientId::from_raw(1),
            XdgToplevelId::from(12),
            ObjectId::from(12usize),
        ));

        assert_eq!(
            xdg_surface.check_commit(&mut client, &mut client_dispatcher, true, false),
            None
        );
        assert!(!xdg_surface.initial_commit_requested());
        assert_eq!(
            xdg_surface.check_commit(&mut client, &mut client_dispatcher, false, false),
            Some(XdgCommitKind::Initial)
        );
    }

    #[test]
    fn capture_takes_window_geometry_and_icon() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(1);
        let xdg_object = state.insert_object(test_xdg_surface());
        let xdg_surface = Resolved::new(client_id, XdgSurfaceId::from(11), xdg_object);
        let geometry = RectI { x: 1, y: 2, width: 30, height: 40 };
        xdg_surface
            .ref_mut(&mut state)
            .test_set_pending_window_geometry(Some(geometry));
        let toplevel_object = state.insert_object(test_toplevel());
        let toplevel = Resolved::new(client_id, XdgToplevelId::from(12), toplevel_object);
        toplevel.ref_mut(&mut state).set_pending_icon(None);
        xdg_surface
            .ref_mut(&mut state)
            .test_assign_toplevel_role(toplevel);

        let capture = xdg_surface.take_commit_capture(&mut state, XdgCommitKind::Other);

        assert_eq!(capture.window_geometry, Some(geometry));
        assert!(matches!(capture.icon, Some(None)));
        assert_eq!(xdg_surface.rref(&state).pending_window_geometry, None);
        let pending_icon = toplevel.ref_mut(&mut state).take_pending_icon();
        assert!(pending_icon.is_none());
    }

    #[test]
    fn unmap_capture_resets_last_acked_and_initial_commit_requested() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (xdg_surface, _) = client.insert_object(&mut state, test_xdg_surface());
        let serial = {
            let xdg = xdg_surface.ref_mut(&mut state);
            queue_test_toplevel_configure(xdg);
            xdg.last_acked = xdg.pending_configures.pop_back();
            let serial = xdg.acked_serial();
            xdg.test_set_initial_commit_complete(true);
            serial
        };

        let kind =
            xdg_surface
                .rref(&state)
                .check_commit(&mut client, &mut client_dispatcher, false, true);
        assert_eq!(kind, Some(XdgCommitKind::Unmap));
        let capture = xdg_surface.take_commit_capture(&mut state, XdgCommitKind::Unmap);

        assert_eq!(capture.acked_serial, serial);
        assert!(capture.reset_on_unmap);
        let xdg = xdg_surface.rref(&state);
        assert!(xdg.last_acked.is_none());
        assert!(xdg.pending_configures.is_empty());
        assert!(!xdg.initial_commit_requested());
    }

    #[test]
    fn popup_map_capture_sets_map_requested_before_a_layer_parent_is_assigned() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(80);
        let (_, popup_xdg_surface) = insert_test_xdg_surface(
            &mut state,
            client_id,
            WlSurfaceId::from(42),
            XdgSurfaceId::from(43),
        );
        let popup = insert_test_popup(
            &mut state,
            client_id,
            XdgPopupId::from(44),
            popup_xdg_surface,
            None,
            RectI { x: 0, y: 0, width: 10, height: 10 },
            RectI { x: 0, y: 0, width: 10, height: 10 },
        );
        popup_xdg_surface.take_commit_capture(&mut state, XdgCommitKind::Map);
        assert!(popup.rref(&state).test_map_requested());

        let layer =
            Resolved::new(client_id, ZwlrLayerSurfaceV1Id::from(45), ObjectId::from(45usize));
        assert_eq!(
            popup.ref_mut(&mut state).assign_layer_parent(layer),
            Err(crate::wayland_objects::xdg_popup::AssignLayerParentError::AlreadyMapped)
        );
    }

    #[test]
    fn ack_after_capture_leaves_last_acked_committed_false() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (xdg_surface, _) = client.insert_object(&mut state, test_xdg_surface());
        {
            let xdg = xdg_surface.ref_mut(&mut state);
            queue_test_toplevel_configure(xdg);
            xdg.last_acked = xdg.pending_configures.pop_back();
        }
        let capture = xdg_surface.take_commit_capture(&mut state, XdgCommitKind::Other);

        {
            let xdg = xdg_surface.ref_mut(&mut state);
            queue_test_toplevel_configure(xdg);
            xdg.last_acked = xdg.pending_configures.pop_back();
        }
        xdg_surface.apply_commit_role_changes(
            &mut client,
            &mut state,
            &mut client_dispatcher,
            CommitRoleChanges::default(),
            &capture,
        );

        assert!(!xdg_surface.rref(&state).last_acked_committed);
    }

    #[test]
    fn a_rejected_wl_surface_check_leaves_xdg_state_untouched() {
        let mut state = state_for_tests();
        let client_id = ClientId::from_raw(82);
        let mut client = Client::new_for_tests(client_id);
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (wl_surface, _) =
            client.insert_object(&mut state, WlSurface::new(WlSurfaceId::from(46), client_id, 6));
        wl_surface
            .ref_mut(&mut state)
            .set_role(Role::XdgSurface, &mut client_dispatcher)
            .unwrap();
        state.register_root_surface(wl_surface);
        let (xdg_surface, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(47),
                Resolved::new(client_id, XdgWmBaseId::from(1), ObjectId::from(1usize)),
                wl_surface,
                7,
            ),
        );
        wl_surface
            .ref_mut(&mut state)
            .set_xdg_surface_impl(xdg_surface);
        let geometry = RectI { x: 0, y: 0, width: 50, height: 40 };
        {
            let xdg = xdg_surface.ref_mut(&mut state);
            xdg.test_assign_toplevel_role(Resolved::new(
                client_id,
                XdgToplevelId::from(48),
                ObjectId::from(48usize),
            ));
            xdg.test_set_initial_commit_complete(true);
            queue_test_toplevel_configure(xdg);
            xdg.test_commit_answered_configure();
            xdg.test_set_pending_window_geometry(Some(geometry));
        }
        // A viewport source larger than the 80x60 buffer: rejected by the
        // wl_surface checks, after the xdg checks passed.
        wl_surface.ref_mut(&mut state).pending_viewport_mut().src =
            Some(crate::transform::RectF { x: 0.0, y: 0.0, width: 200.0, height: 200.0 });
        crate::wayland_objects::wl_surface::test_commit_new_buffer(
            &mut client,
            &mut state,
            &mut dispatcher,
            wl_surface,
            80,
            60,
        );

        assert!(!wl_surface.rref(&state).test_latest_buffer_is_some());
        assert_eq!(xdg_surface.rref(&state).pending_window_geometry, Some(geometry));
    }

    /// The `(object, code)` of every `wl_display.error` queued for the client.
    fn queued_protocol_errors(dispatcher: &Dispatcher) -> Vec<(u32, u32)> {
        let mut errors = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            let word = |index: usize| {
                u32::from_ne_bytes(buffer[index * 4..index * 4 + 4].try_into().unwrap())
            };
            if word(0) == 1 && word(1) & 0xffff == 0 {
                errors.push((word(2), word(3)));
            }
        });
        errors
    }

    /// The `(object_id, opcode)` of every wire event queued for the client in emission order.
    fn queued_sent_events(dispatcher: &Dispatcher) -> Vec<(u32, u32)> {
        let mut events = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            if buffer.len() >= 8 {
                let object_id = u32::from_ne_bytes(buffer[0..4].try_into().unwrap());
                let opcode = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff;
                events.push((object_id, opcode));
            }
        });
        events
    }

    fn insert_roled_xdg_surface(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut Dispatcher,
        wl_id: u32,
        xdg_id: u32,
        wm_base: Resolved<XdgWmBaseId>,
    ) -> (Resolved<WlSurfaceId>, Resolved<XdgSurfaceId>) {
        let (wl_surface, _) = client
            .insert_object(state, WlSurface::new(WlSurfaceId::from(wl_id), client.client_id(), 6));
        {
            let mut cd = client.test_dispatcher(dispatcher);
            wl_surface
                .ref_mut(state)
                .set_role(Role::XdgSurface, &mut cd)
                .unwrap();
        }
        state.register_root_surface(wl_surface);
        let (xdg_surface, _) = client.insert_object(
            state,
            XdgSurface::new(XdgSurfaceId::from(xdg_id), wm_base, wl_surface, 7),
        );
        wl_surface.ref_mut(state).set_xdg_surface_impl(xdg_surface);
        (wl_surface, xdg_surface)
    }

    fn insert_complete_positioner(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut Dispatcher,
        pos_id: u32,
    ) -> Resolved<crate::protocol_generated::XdgPositionerId> {
        use std::collections::VecDeque;

        use crate::{
            clients::{Arguments, RawRequest},
            protocol_generated::XdgPositionerId,
            wayland_objects::xdg_positioner::XdgPositioner,
        };

        let (positioner, _) =
            client.insert_object(state, XdgPositioner::new(XdgPositionerId::from(pos_id)));
        let mut cd = client.test_dispatcher(dispatcher);
        cd.set_requester_object_id_for_tests(pos_id.into());
        client
            .dispatch_request_for_tests(
                positioner.wayland_id(),
                state,
                RawRequest {
                    object_id: pos_id,
                    request_id: 1,
                    arguments: Arguments::from_words(VecDeque::from([100, 50])),
                    fds: None,
                },
                &mut cd,
            )
            .unwrap();
        client
            .dispatch_request_for_tests(
                positioner.wayland_id(),
                state,
                RawRequest {
                    object_id: pos_id,
                    request_id: 2,
                    arguments: Arguments::from_words(VecDeque::from([0, 0, 10, 10])),
                    fds: None,
                },
                &mut cd,
            )
            .unwrap();
        positioner
    }

    fn map_xdg_surface_via_commit(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut Dispatcher,
        wl_surface: Resolved<WlSurfaceId>,
        xdg_surface: Resolved<XdgSurfaceId>,
        width: i32,
        height: i32,
    ) {
        use std::collections::VecDeque;

        use crate::clients::{Arguments, RawRequest};

        let wl_wire: u32 = wl_surface.wayland_id().into();
        {
            let mut cd = client.test_dispatcher(dispatcher);
            cd.set_requester_object_id_for_tests(wl_wire.into());
            client
                .dispatch_request_for_tests(
                    wl_surface.wayland_id(),
                    state,
                    RawRequest {
                        object_id: wl_wire,
                        request_id: 6,
                        arguments: Arguments::from_words(VecDeque::new()),
                        fds: None,
                    },
                    &mut cd,
                )
                .unwrap();
        }
        let serial = xdg_surface
            .rref(state)
            .pending_configures
            .back()
            .expect("initial commit should queue configure")
            .serial;
        let xdg_wire: u32 = xdg_surface.wayland_id().into();
        {
            let mut cd = client.test_dispatcher(dispatcher);
            cd.set_requester_object_id_for_tests(xdg_wire.into());
            client
                .dispatch_request_for_tests(
                    xdg_surface.wayland_id(),
                    state,
                    RawRequest {
                        object_id: xdg_wire,
                        request_id: 4,
                        arguments: Arguments::from_words(VecDeque::from([serial])),
                        fds: None,
                    },
                    &mut cd,
                )
                .unwrap();
        }
        crate::wayland_objects::wl_surface::test_commit_new_buffer(
            client, state, dispatcher, wl_surface, width, height,
        );
        assert!(wl_surface.rref(state).has_committed_buffer());
    }

    fn dispatch_get_popup(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut Dispatcher,
        popup_xdg: Resolved<XdgSurfaceId>,
        popup_id: u32,
        parent_xdg_wire: u32,
        positioner_wire: u32,
    ) -> Resolved<XdgPopupId> {
        use std::collections::VecDeque;

        use crate::clients::{Arguments, RawRequest};

        let xdg_wire: u32 = popup_xdg.wayland_id().into();
        let mut cd = client.test_dispatcher(dispatcher);
        cd.set_requester_object_id_for_tests(xdg_wire.into());
        client
            .dispatch_request_for_tests(
                popup_xdg.wayland_id(),
                state,
                RawRequest {
                    object_id: xdg_wire,
                    request_id: 2,
                    arguments: Arguments::from_words(VecDeque::from([
                        popup_id,
                        parent_xdg_wire,
                        positioner_wire,
                    ])),
                    fds: None,
                },
                &mut cd,
            )
            .unwrap();
        drop(cd);
        client.resolve(XdgPopupId::from(popup_id), state).unwrap()
    }

    #[test]
    fn destroying_parent_layer_surface_recursively_dismisses_nested_popup_chain() {
        use std::collections::VecDeque;

        use crate::clients::{Arguments, RawRequest};

        let mut state = state_for_tests();
        state.insert_output(test_output_drm0_wh(1920, 1080));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let wm_base =
            Resolved::new(client.client_id(), XdgWmBaseId::from(2), ObjectId::from(2usize));

        let (layer_wl, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(10), client.client_id(), 6),
        );
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            layer_wl
                .ref_mut(&mut state)
                .set_role(Role::LayerSurface, &mut cd)
                .unwrap();
        }
        state.register_root_surface(layer_wl);
        let (layer, _) = client.insert_object(
            &mut state,
            ZwlrLayerSurfaceV1::new(
                ZwlrLayerSurfaceV1Id::from(11),
                Resolved::new(
                    client.client_id(),
                    ZwlrLayerShellV1Id::from(3),
                    ObjectId::from(3usize),
                ),
                4,
                layer_wl,
                None,
                LayerShellLayer::Overlay,
                "panel".to_string(),
            ),
        );
        state.register_layer_surface_object(layer);
        layer_wl.ref_mut(&mut state).set_layer_surface_impl(layer);
        layer_wl
            .ref_mut(&mut state)
            .test_map(ObjectId::from(900usize), 0, 0, 200, 40);

        let pos = insert_complete_positioner(&mut state, &mut client, &mut dispatcher, 20);
        let pos_wire: u32 = pos.wayland_id().into();

        let (popup1_wl, popup1_xdg) =
            insert_roled_xdg_surface(&mut state, &mut client, &mut dispatcher, 12, 13, wm_base);
        let popup1 = dispatch_get_popup(
            &mut state,
            &mut client,
            &mut dispatcher,
            popup1_xdg,
            31,
            0,
            pos_wire,
        );
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            cd.set_requester_object_id_for_tests(11.into());
            client
                .dispatch_request_for_tests(
                    layer.wayland_id(),
                    &mut state,
                    RawRequest {
                        object_id: 11,
                        request_id: 5,
                        arguments: Arguments::from_words(VecDeque::from([31])),
                        fds: None,
                    },
                    &mut cd,
                )
                .unwrap();
        }
        map_xdg_surface_via_commit(
            &mut state,
            &mut client,
            &mut dispatcher,
            popup1_wl,
            popup1_xdg,
            100,
            50,
        );

        let (popup2_wl, popup2_xdg) =
            insert_roled_xdg_surface(&mut state, &mut client, &mut dispatcher, 14, 15, wm_base);
        let popup2 = dispatch_get_popup(
            &mut state,
            &mut client,
            &mut dispatcher,
            popup2_xdg,
            32,
            13,
            pos_wire,
        );
        map_xdg_surface_via_commit(
            &mut state,
            &mut client,
            &mut dispatcher,
            popup2_wl,
            popup2_xdg,
            100,
            50,
        );

        // Destroy zwlr_layer_surface_v1 (opcode 7).
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            cd.set_requester_object_id_for_tests(11.into());
            client
                .dispatch_request_for_tests(
                    layer.wayland_id(),
                    &mut state,
                    RawRequest {
                        object_id: 11,
                        request_id: 7,
                        arguments: Arguments::from_words(VecDeque::new()),
                        fds: None,
                    },
                    &mut cd,
                )
                .unwrap();
        }

        assert!(queued_protocol_errors(&dispatcher).is_empty());
        assert!(!client.contains_object(ZwlrLayerSurfaceV1Id::from(11), &state));
        assert_eq!(popup2.rref(&state).parent_surface(), None);
        assert_eq!(popup1.rref(&state).parent_layer_surface(), None);
        assert!(!popup2_wl.rref(&state).has_committed_buffer());
        assert!(!popup1_wl.rref(&state).has_committed_buffer());

        let popup_dones: Vec<_> = queued_sent_events(&dispatcher)
            .into_iter()
            .filter(|(id, opcode)| (*id == 31 || *id == 32) && *opcode == 1)
            .collect();
        assert_eq!(popup_dones, vec![(32, 1), (31, 1)]);
    }

    #[test]
    fn destroying_non_topmost_nested_popup_raises_not_the_topmost_popup() {
        use std::collections::VecDeque;

        use crate::clients::{Arguments, RawRequest};

        let mut state = state_for_tests();
        state.insert_output(test_output_drm0_wh(1920, 1080));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let wm_base =
            Resolved::new(client.client_id(), XdgWmBaseId::from(2), ObjectId::from(2usize));

        let (_, root_xdg) =
            insert_roled_xdg_surface(&mut state, &mut client, &mut dispatcher, 10, 11, wm_base);
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            cd.set_requester_object_id_for_tests(11.into());
            client
                .dispatch_request_for_tests(
                    root_xdg.wayland_id(),
                    &mut state,
                    RawRequest {
                        object_id: 11,
                        request_id: 1,
                        arguments: Arguments::from_words(VecDeque::from([30])),
                        fds: None,
                    },
                    &mut cd,
                )
                .unwrap();
        }
        let pos = insert_complete_positioner(&mut state, &mut client, &mut dispatcher, 20);
        let pos_wire: u32 = pos.wayland_id().into();

        let (_, popup1_xdg) =
            insert_roled_xdg_surface(&mut state, &mut client, &mut dispatcher, 12, 13, wm_base);
        let popup1 = dispatch_get_popup(
            &mut state,
            &mut client,
            &mut dispatcher,
            popup1_xdg,
            31,
            11,
            pos_wire,
        );

        let (_, popup2_xdg) =
            insert_roled_xdg_surface(&mut state, &mut client, &mut dispatcher, 14, 15, wm_base);
        let _popup2 = dispatch_get_popup(
            &mut state,
            &mut client,
            &mut dispatcher,
            popup2_xdg,
            32,
            13,
            pos_wire,
        );

        // Send xdg_popup.destroy (opcode 0) on non-topmost popup1 while popup2 is alive.
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            cd.set_requester_object_id_for_tests(31.into());
            client
                .dispatch_request_for_tests(
                    popup1.wayland_id(),
                    &mut state,
                    RawRequest {
                        object_id: 31,
                        request_id: 0,
                        arguments: Arguments::from_words(VecDeque::new()),
                        fds: None,
                    },
                    &mut cd,
                )
                .unwrap();
        }

        assert_eq!(
            queued_protocol_errors(&dispatcher),
            vec![(2, xdg_wm_base::Error::NotTheTopmostPopup as u32)]
        );
        assert!(client.resolve(XdgPopupId::from(31), &state).is_some());
    }

    #[allow(clippy::type_complexity)]
    fn setup_mapped_toplevel_with_nested_popups(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut Dispatcher,
        wm_base: Resolved<XdgWmBaseId>,
    ) -> (
        Resolved<WlSurfaceId>,
        Resolved<XdgToplevelId>,
        Resolved<WlSurfaceId>,
        Resolved<XdgPopupId>,
        Resolved<WlSurfaceId>,
        Resolved<XdgPopupId>,
    ) {
        use std::collections::VecDeque;

        use crate::clients::{Arguments, RawRequest};

        let (root_wl, root_xdg) =
            insert_roled_xdg_surface(state, client, dispatcher, 10, 11, wm_base);
        {
            let mut cd = client.test_dispatcher(dispatcher);
            cd.set_requester_object_id_for_tests(11.into());
            client
                .dispatch_request_for_tests(
                    root_xdg.wayland_id(),
                    state,
                    RawRequest {
                        object_id: 11,
                        request_id: 1,
                        arguments: Arguments::from_words(VecDeque::from([30])),
                        fds: None,
                    },
                    &mut cd,
                )
                .unwrap();
        }
        let toplevel = client.resolve(XdgToplevelId::from(30), state).unwrap();
        map_xdg_surface_via_commit(state, client, dispatcher, root_wl, root_xdg, 200, 150);

        let pos = insert_complete_positioner(state, client, dispatcher, 20);
        let pos_wire: u32 = pos.wayland_id().into();

        let (popup1_wl, popup1_xdg) =
            insert_roled_xdg_surface(state, client, dispatcher, 12, 13, wm_base);
        let popup1 = dispatch_get_popup(state, client, dispatcher, popup1_xdg, 31, 11, pos_wire);
        map_xdg_surface_via_commit(state, client, dispatcher, popup1_wl, popup1_xdg, 100, 50);

        let (popup2_wl, popup2_xdg) =
            insert_roled_xdg_surface(state, client, dispatcher, 14, 15, wm_base);
        let popup2 = dispatch_get_popup(state, client, dispatcher, popup2_xdg, 32, 13, pos_wire);
        map_xdg_surface_via_commit(state, client, dispatcher, popup2_wl, popup2_xdg, 100, 50);

        (root_wl, toplevel, popup1_wl, popup1, popup2_wl, popup2)
    }

    #[test]
    fn parent_unmap_and_toplevel_destroy_dismiss_open_nested_popups() {
        use std::collections::VecDeque;

        use crate::clients::{Arguments, RawRequest};

        // Sub-case A: unmapping a mapped toplevel via null-buffer commit dismisses nested popups.
        {
            let mut state = state_for_tests();
            state.insert_output(test_output_drm0_wh(1920, 1080));
            let mut client = Client::new_for_tests(ClientId::from_raw(1));
            let mut dispatcher = Dispatcher::default();
            let wm_base =
                Resolved::new(client.client_id(), XdgWmBaseId::from(2), ObjectId::from(2usize));

            let (root_wl, _toplevel, popup1_wl, popup1, popup2_wl, popup2) =
                setup_mapped_toplevel_with_nested_popups(
                    &mut state,
                    &mut client,
                    &mut dispatcher,
                    wm_base,
                );

            crate::wayland_objects::wl_surface::test_commit_null_buffer(
                &mut client,
                &mut state,
                &mut dispatcher,
                root_wl,
            );

            assert!(queued_protocol_errors(&dispatcher).is_empty());
            assert_eq!(popup2.rref(&state).parent_surface(), None);
            assert_eq!(popup1.rref(&state).parent_surface(), None);
            assert!(!popup2_wl.rref(&state).has_committed_buffer());
            assert!(!popup1_wl.rref(&state).has_committed_buffer());

            let popup_dones: Vec<_> = queued_sent_events(&dispatcher)
                .into_iter()
                .filter(|(id, opcode)| (*id == 31 || *id == 32) && *opcode == 1)
                .collect();
            assert_eq!(popup_dones, vec![(32, 1), (31, 1)]);
        }

        // Sub-case B: xdg_toplevel.destroy dismisses open nested popups.
        {
            let mut state = state_for_tests();
            state.insert_output(test_output_drm0_wh(1920, 1080));
            let mut client = Client::new_for_tests(ClientId::from_raw(1));
            let mut dispatcher = Dispatcher::default();
            let wm_base =
                Resolved::new(client.client_id(), XdgWmBaseId::from(2), ObjectId::from(2usize));

            let (_root_wl, toplevel, popup1_wl, popup1, popup2_wl, popup2) =
                setup_mapped_toplevel_with_nested_popups(
                    &mut state,
                    &mut client,
                    &mut dispatcher,
                    wm_base,
                );

            // Destroy xdg_toplevel (opcode 0).
            {
                let mut cd = client.test_dispatcher(&mut dispatcher);
                cd.set_requester_object_id_for_tests(30.into());
                client
                    .dispatch_request_for_tests(
                        toplevel.wayland_id(),
                        &mut state,
                        RawRequest {
                            object_id: 30,
                            request_id: 0,
                            arguments: Arguments::from_words(VecDeque::new()),
                            fds: None,
                        },
                        &mut cd,
                    )
                    .unwrap();
            }

            assert!(queued_protocol_errors(&dispatcher).is_empty());
            assert_eq!(popup2.rref(&state).parent_surface(), None);
            assert_eq!(popup1.rref(&state).parent_surface(), None);
            assert!(!popup2_wl.rref(&state).has_committed_buffer());
            assert!(!popup1_wl.rref(&state).has_committed_buffer());

            let popup_dones: Vec<_> = queued_sent_events(&dispatcher)
                .into_iter()
                .filter(|(id, opcode)| (*id == 31 || *id == 32) && *opcode == 1)
                .collect();
            assert_eq!(popup_dones, vec![(32, 1), (31, 1)]);
        }
    }

    #[test]
    fn get_popup_with_itself_as_parent_is_an_invalid_popup_parent() {
        use std::collections::VecDeque;

        use crate::{
            clients::{Arguments, RawRequest},
            protocol_generated::XdgPositionerId,
            wayland_objects::xdg_positioner::XdgPositioner,
        };
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let (wl_surface, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(10), client.client_id(), 6),
        );
        let (xdg_surface, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(11),
                Resolved::new(client.client_id(), XdgWmBaseId::from(2), ObjectId::from(2usize)),
                wl_surface,
                7,
            ),
        );
        client.insert_object(&mut state, XdgPositioner::new(XdgPositionerId::from(20)));
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(11.into());
        let request = RawRequest {
            object_id: 11,
            request_id: 2,
            arguments: Arguments::from_words(VecDeque::from([30, 11, 20])),
            fds: None,
        };
        client
            .dispatch_request_for_tests(
                xdg_surface.wayland_id(),
                &mut state,
                request,
                &mut client_dispatcher,
            )
            .unwrap();
        assert_eq!(
            queued_protocol_errors(&dispatcher),
            vec![(2, xdg_wm_base::Error::InvalidPopupParent as u32)]
        );
        assert!(client.resolve(XdgPopupId::from(30), &state).is_none());
    }

    #[test]
    fn get_popup_accepts_non_grabbing_popup_parent() {
        use std::collections::VecDeque;

        use crate::{
            clients::{Arguments, RawRequest},
            protocol_generated::XdgPositionerId,
            wayland_objects::xdg_positioner::XdgPositioner,
        };
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();

        // Toplevel root.
        let (root_wl, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(10), client.client_id(), 6),
        );
        let (root_xdg, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(11),
                Resolved::new(client.client_id(), XdgWmBaseId::from(2), ObjectId::from(2usize)),
                root_wl,
                7,
            ),
        );
        // Complete xdg_positioner.
        let (positioner, _) =
            client.insert_object(&mut state, XdgPositioner::new(XdgPositionerId::from(20)));
        // First (non-grabbing) popup surface.
        let (popup1_wl, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(12), client.client_id(), 6),
        );
        let (popup1_xdg, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(13),
                Resolved::new(client.client_id(), XdgWmBaseId::from(2), ObjectId::from(2usize)),
                popup1_wl,
                7,
            ),
        );
        // Nested popup surface parented to the non-grabbing popup.
        let (popup2_wl, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(14), client.client_id(), 6),
        );
        let (popup2_xdg, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(15),
                Resolved::new(client.client_id(), XdgWmBaseId::from(2), ObjectId::from(2usize)),
                popup2_wl,
                7,
            ),
        );

        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        // Assign toplevel role to root_xdg (request_id 1 = get_toplevel).
        client_dispatcher.set_requester_object_id_for_tests(11.into());
        client
            .dispatch_request_for_tests(
                root_xdg.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 11,
                    request_id: 1,
                    arguments: Arguments::from_words(VecDeque::from([30])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        // Set positioner size (request_id 1) and anchor rect (request_id 2).
        client_dispatcher.set_requester_object_id_for_tests(20.into());
        client
            .dispatch_request_for_tests(
                positioner.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 20,
                    request_id: 1,
                    arguments: Arguments::from_words(VecDeque::from([100, 50])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        client
            .dispatch_request_for_tests(
                positioner.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 20,
                    request_id: 2,
                    arguments: Arguments::from_words(VecDeque::from([0, 0, 10, 10])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        // Create popup1 (id 31) parented to root_xdg (11) without calling grab.
        client_dispatcher.set_requester_object_id_for_tests(13.into());
        client
            .dispatch_request_for_tests(
                popup1_xdg.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 13,
                    request_id: 2,
                    arguments: Arguments::from_words(VecDeque::from([31, 11, 20])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        assert!(!popup1_xdg
            .rref(&state)
            .popup_has_explicit_grab(&client, &state));
        // Create popup2 (id 32) parented to non-grabbing popup1_xdg (13).
        client_dispatcher.set_requester_object_id_for_tests(15.into());
        client
            .dispatch_request_for_tests(
                popup2_xdg.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 15,
                    request_id: 2,
                    arguments: Arguments::from_words(VecDeque::from([32, 13, 20])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        drop(client_dispatcher);

        assert!(queued_protocol_errors(&dispatcher).is_empty());
        assert!(client.resolve(XdgPopupId::from(32), &state).is_some());
    }

    #[test]
    fn set_parent_to_itself_is_an_invalid_parent() {
        use std::collections::VecDeque;

        use crate::clients::{Arguments, RawRequest};
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let (_, xdg_surface) = insert_test_xdg_surface(
            &mut state,
            client.client_id(),
            WlSurfaceId::from(10),
            XdgSurfaceId::from(11),
        );
        let (toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(
                XdgToplevelId::from(12),
                xdg_surface,
                7,
                crate::window::WindowId::for_tests(1),
            ),
        );
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(12.into());
        let request = RawRequest {
            object_id: 12,
            request_id: 1,
            arguments: Arguments::from_words(VecDeque::from([12])),
            fds: None,
        };
        client
            .dispatch_request_for_tests(
                toplevel.wayland_id(),
                &mut state,
                request,
                &mut client_dispatcher,
            )
            .unwrap();
        assert_eq!(
            queued_protocol_errors(&dispatcher),
            vec![(12, crate::protocol_generated::xdg_toplevel::Error::InvalidParent as u32)]
        );
    }

    #[test]
    fn move_on_a_removed_seat_is_ignored() {
        use std::collections::VecDeque;

        use crate::{
            clients::{Arguments, RawRequest},
            protocol_generated::{WlSeatId, XdgSurfaceId as SurfaceId},
            seats::SeatId,
            wayland_objects::wl_seat::WlSeat,
        };
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let (_, xdg_surface) = insert_test_xdg_surface(
            &mut state,
            client.client_id(),
            WlSurfaceId::from(10),
            SurfaceId::from(11),
        );
        let _ =
            client.insert_object(&mut state, WlSeat::new_on(WlSeatId::from(4), SeatId::TOMBSTONE));
        let (toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(
                XdgToplevelId::from(12),
                xdg_surface,
                7,
                crate::window::WindowId::for_tests(1),
            ),
        );
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(12.into());
        let request = RawRequest {
            object_id: 12,
            request_id: 5,
            arguments: Arguments::from_words(VecDeque::from([4, 1])),
            fds: None,
        };
        client
            .dispatch_request_for_tests(
                toplevel.wayland_id(),
                &mut state,
                request,
                &mut client_dispatcher,
            )
            .unwrap();
        assert!(state.seats.seat0.pointer_interactive_grab.is_none());
        assert!(state.seats.tombstone_is_pristine());
    }

    #[test]
    fn get_popup_rejects_nesting_past_max_depth() {
        use std::collections::VecDeque;

        use crate::{
            clients::{Arguments, RawRequest},
            protocol_generated::{WlSubsurfaceId, XdgPositionerId},
            wayland_objects::{
                wl_subsurface::WlSubsurface, wl_surface::MAX_SURFACE_TREE_DEPTH,
                xdg_positioner::XdgPositioner,
            },
        };
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();

        // Parent toplevel xdg_surface.
        let (parent_wl, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(10), client.client_id(), 6),
        );
        let (parent_xdg, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(11),
                Resolved::new(client.client_id(), XdgWmBaseId::from(2), ObjectId::from(2usize)),
                parent_wl,
                7,
            ),
        );
        parent_wl
            .ref_mut(&mut state)
            .set_xdg_surface_impl(parent_xdg);
        let (parent_toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(
                XdgToplevelId::from(12),
                parent_xdg,
                7,
                crate::window::WindowId::for_tests(1),
            ),
        );
        parent_xdg
            .ref_mut(&mut state)
            .test_assign_toplevel_role(parent_toplevel);

        // Popup wl_surface & xdg_surface.
        let (popup_wl, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(20), client.client_id(), 6),
        );
        let (popup_xdg, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(21),
                Resolved::new(client.client_id(), XdgWmBaseId::from(2), ObjectId::from(2usize)),
                popup_wl,
                7,
            ),
        );
        popup_wl.ref_mut(&mut state).set_xdg_surface_impl(popup_xdg);

        // Attach a subsurface chain of height MAX_SURFACE_TREE_DEPTH under popup_wl.
        let mut current_parent = popup_wl;
        for depth in 0..MAX_SURFACE_TREE_DEPTH {
            let child_id = WlSurfaceId::from(100 + depth as u32);
            let sub_id = WlSubsurfaceId::from(200 + depth as u32);
            let (child, _) =
                client.insert_object(&mut state, WlSurface::new(child_id, client.client_id(), 6));
            let (sub, _) =
                client.insert_object(&mut state, WlSubsurface::new(sub_id, child, current_parent));
            child
                .ref_mut(&mut state)
                .assign_subsurface(sub, current_parent);
            current_parent.ref_mut(&mut state).add_pending_child(child);
            current_parent = child;
        }

        // Complete xdg_positioner.
        let (positioner, _) =
            client.insert_object(&mut state, XdgPositioner::new(XdgPositionerId::from(30)));
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(30.into());
        client
            .dispatch_request_for_tests(
                positioner.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 30,
                    request_id: 1,
                    arguments: Arguments::from_words(VecDeque::from([10, 10])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        client
            .dispatch_request_for_tests(
                positioner.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 30,
                    request_id: 2,
                    arguments: Arguments::from_words(VecDeque::from([0, 0, 10, 10])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();

        client_dispatcher.set_requester_object_id_for_tests(21.into());
        let request = RawRequest {
            object_id: 21,
            request_id: 2,
            arguments: Arguments::from_words(VecDeque::from([40, 11, 30])),
            fds: None,
        };
        client
            .dispatch_request_for_tests(
                popup_xdg.wayland_id(),
                &mut state,
                request,
                &mut client_dispatcher,
            )
            .unwrap();
        drop(client_dispatcher);

        assert_eq!(
            queued_protocol_errors(&dispatcher),
            vec![(2, xdg_wm_base::Error::InvalidPopupParent as u32)]
        );
        assert!(client.resolve(XdgPopupId::from(40), &state).is_none());
    }

    #[test]
    fn window_rule_floats_centers_sizes_and_assigns_workspace_on_initial_commit() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(1920, 1080));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let workspaces = state.workspace_groups.get(group_id).workspaces.clone();
        assert!(workspaces.len() >= 2);
        state
            .config
            .window_rules
            .push(crate::window_rules::WindowRule {
                app_id: Some("tema-settings".to_string()),
                title: None,
                mode: Some(crate::window_rules::WindowRuleMode::Floating),
                center: Some(true),
                size: Some((900, 640)),
                workspace: Some(crate::window_rules::WindowRuleWorkspace {
                    index: 2,
                    follow: false,
                }),
                workspace_layout: None,
            });

        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let (wl_surface, xdg_surface) = insert_test_xdg_surface(
            &mut state,
            client.client_id(),
            WlSurfaceId::from(10),
            XdgSurfaceId::from(11),
        );
        wl_surface
            .ref_mut(&mut state)
            .set_role(Role::XdgSurface, &mut client_dispatcher)
            .unwrap();
        let window = state.allocate_window_id();
        let (toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(XdgToplevelId::from(12), xdg_surface, 7, window),
        );
        state.insert_window(window, wl_surface, toplevel.object_id());
        xdg_surface
            .ref_mut(&mut state)
            .test_assign_toplevel_role(toplevel);
        toplevel
            .ref_mut(&mut state)
            .test_set_identity("", "tema-settings");

        xdg_surface
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .expect("initial commit should succeed");

        let managed = state.managed_window_state(window).unwrap();
        assert_eq!(managed.mode, crate::state::ManagedWindowMode::Floating);
        assert_eq!(managed.workspace_id, workspaces[1]);
        assert!(toplevel.rref(&state).test_center_on_map());
        assert_eq!(
            xdg_surface
                .rref(&state)
                .test_latest_toplevel_configure_size(),
            Some((900, 640))
        );
        let states = xdg_surface
            .rref(&state)
            .test_latest_toplevel_configure_states()
            .unwrap();
        assert!(
            !states.contains(&(crate::protocol_generated::xdg_toplevel::State::Resizing as u32))
        );
    }

    #[test]
    fn window_rule_floating_false_overrides_dialog_auto_float() {
        use std::collections::VecDeque;

        use crate::{
            clients::{Arguments, RawRequest},
            protocol_generated::XdgDialogV1Id,
            wayland_objects::xdg_dialog_v1::XdgDialogV1,
        };

        let mut state = state_for_tests();
        state.insert_output(test_output_drm0_wh(1920, 1080));
        state
            .config
            .window_rules
            .push(crate::window_rules::WindowRule {
                app_id: Some("my-dialog".to_string()),
                title: None,
                mode: Some(crate::window_rules::WindowRuleMode::Tiled),
                center: None,
                size: None,
                workspace: None,
                workspace_layout: None,
            });

        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();

        // Parent toplevel.
        let (parent_wl, parent_xdg) = insert_test_xdg_surface(
            &mut state,
            client.client_id(),
            WlSurfaceId::from(10),
            XdgSurfaceId::from(11),
        );
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            parent_wl
                .ref_mut(&mut state)
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .unwrap();
        }
        let parent_window = state.allocate_window_id();
        let (parent_toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(XdgToplevelId::from(12), parent_xdg, 7, parent_window),
        );
        state.insert_window(parent_window, parent_wl, parent_toplevel.object_id());
        parent_xdg
            .ref_mut(&mut state)
            .test_assign_toplevel_role(parent_toplevel);

        // Child dialog toplevel.
        let (child_wl, child_xdg) = insert_test_xdg_surface(
            &mut state,
            client.client_id(),
            WlSurfaceId::from(20),
            XdgSurfaceId::from(21),
        );
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            child_wl
                .ref_mut(&mut state)
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .unwrap();
        }
        let child_window = state.allocate_window_id();
        let (child_toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(XdgToplevelId::from(22), child_xdg, 7, child_window),
        );
        state.insert_window(child_window, child_wl, child_toplevel.object_id());
        child_xdg
            .ref_mut(&mut state)
            .test_assign_toplevel_role(child_toplevel);
        child_toplevel
            .ref_mut(&mut state)
            .test_set_identity("", "my-dialog");

        let (dialog, _) = client
            .insert_object(&mut state, XdgDialogV1::new(XdgDialogV1Id::from(30), child_toplevel));
        child_toplevel.ref_mut(&mut state).attach_dialog(dialog);

        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(22.into());
        client
            .dispatch_request_for_tests(
                child_toplevel.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 22,
                    request_id: 1,
                    arguments: Arguments::from_words(VecDeque::from([12])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        assert!(child_toplevel.rref(&state).floats_as_dialog());

        child_xdg
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .expect("initial commit should succeed");

        assert_eq!(
            state.managed_window_state(child_window).unwrap().mode,
            crate::state::ManagedWindowMode::Tiled
        );
        assert!(!child_toplevel.rref(&state).test_center_on_map());
    }

    #[test]
    fn window_rule_mode_maximized_fullscreen_and_workspace_follow_on_initial_commit() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(1920, 1080));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let workspaces = state.workspace_groups.get(group_id).workspaces.clone();
        assert!(workspaces.len() >= 2);
        assert_eq!(state.active_workspace_for_output(output_id), Some(workspaces[0]));

        state
            .config
            .window_rules
            .push(crate::window_rules::WindowRule {
                app_id: Some("monocle-app".to_string()),
                title: None,
                mode: Some(crate::window_rules::WindowRuleMode::Maximized),
                center: None,
                size: None,
                workspace: Some(crate::window_rules::WindowRuleWorkspace {
                    index: 2,
                    follow: true,
                }),
                workspace_layout: None,
            });
        state
            .config
            .window_rules
            .push(crate::window_rules::WindowRule {
                app_id: Some("fullscreen-app".to_string()),
                title: None,
                mode: Some(crate::window_rules::WindowRuleMode::Fullscreen),
                center: None,
                size: None,
                workspace: None,
                workspace_layout: None,
            });

        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        // Maximized + workspace 2 follow=#true.
        let (max_wl, max_xdg) = insert_test_xdg_surface(
            &mut state,
            client.client_id(),
            WlSurfaceId::from(10),
            XdgSurfaceId::from(11),
        );
        max_wl
            .ref_mut(&mut state)
            .set_role(Role::XdgSurface, &mut client_dispatcher)
            .unwrap();
        let max_window = state.allocate_window_id();
        let (max_toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(XdgToplevelId::from(12), max_xdg, 7, max_window),
        );
        state.insert_window(max_window, max_wl, max_toplevel.object_id());
        max_xdg
            .ref_mut(&mut state)
            .test_assign_toplevel_role(max_toplevel);
        max_toplevel
            .ref_mut(&mut state)
            .test_set_identity("", "monocle-app");

        max_xdg
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .expect("initial commit for maximized rule should succeed");

        let max_managed = state.managed_window_state(max_window).unwrap();
        assert!(max_managed.maximized);
        assert!(!max_managed.fullscreen);
        assert_eq!(max_managed.workspace_id, workspaces[1]);
        assert_eq!(state.active_workspace_for_output(output_id), Some(workspaces[1]));
        assert_eq!(max_toplevel.rref(&state).published_shell_state(), (true, false));

        // Fullscreen mode rule.
        let (fs_wl, fs_xdg) = insert_test_xdg_surface(
            &mut state,
            client.client_id(),
            WlSurfaceId::from(20),
            XdgSurfaceId::from(21),
        );
        fs_wl
            .ref_mut(&mut state)
            .set_role(Role::XdgSurface, &mut client_dispatcher)
            .unwrap();
        let fs_window = state.allocate_window_id();
        let (fs_toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(XdgToplevelId::from(22), fs_xdg, 7, fs_window),
        );
        state.insert_window(fs_window, fs_wl, fs_toplevel.object_id());
        fs_xdg
            .ref_mut(&mut state)
            .test_assign_toplevel_role(fs_toplevel);
        fs_toplevel
            .ref_mut(&mut state)
            .test_set_identity("", "fullscreen-app");

        fs_xdg
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .expect("initial commit for fullscreen rule should succeed");

        let fs_managed = state.managed_window_state(fs_window).unwrap();
        assert!(fs_managed.fullscreen);
        assert!(!fs_managed.maximized);
        assert!(fs_toplevel.rref(&state).is_fullscreen());
        assert_eq!(fs_toplevel.rref(&state).published_shell_state(), (false, true));
        let fs_states = fs_xdg
            .rref(&state)
            .test_latest_toplevel_configure_states()
            .unwrap();
        assert!(fs_states
            .contains(&(crate::protocol_generated::xdg_toplevel::State::Fullscreen as u32)));
    }

    #[test]
    fn window_rule_workspace_layout_monocle_and_tiled_respects_follow_false() {
        let mut state = state_for_tests();
        let output_id = state.insert_output(test_output_drm0_wh(1920, 1080));
        let group_id = state.workspace_group_for_output(output_id).unwrap();
        let workspaces = state.workspace_groups.get(group_id).workspaces.clone();
        assert!(workspaces.len() >= 2);
        assert_eq!(state.active_workspace_for_output(output_id), Some(workspaces[0]));

        state
            .config
            .window_rules
            .push(crate::window_rules::WindowRule {
                app_id: Some("emacs".to_string()),
                title: None,
                mode: None,
                center: None,
                size: None,
                workspace: Some(crate::window_rules::WindowRuleWorkspace {
                    index: 2,
                    follow: false,
                }),
                workspace_layout: Some(crate::window_rules::WorkspaceRuleLayout::Monocle),
            });
        state
            .config
            .window_rules
            .push(crate::window_rules::WindowRule {
                app_id: Some("tiled-reset".to_string()),
                title: None,
                mode: None,
                center: None,
                size: None,
                workspace: Some(crate::window_rules::WindowRuleWorkspace {
                    index: 2,
                    follow: false,
                }),
                workspace_layout: Some(crate::window_rules::WorkspaceRuleLayout::Tiled),
            });

        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        // Existing focused window on workspace 1 must keep focus when follow=#false.
        let (first_wl, first_xdg) = insert_test_xdg_surface(
            &mut state,
            client.client_id(),
            WlSurfaceId::from(1),
            XdgSurfaceId::from(2),
        );
        first_wl
            .ref_mut(&mut state)
            .set_role(Role::XdgSurface, &mut client_dispatcher)
            .unwrap();
        let first_window = state.allocate_window_id();
        let (first_toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(XdgToplevelId::from(3), first_xdg, 7, first_window),
        );
        state.insert_window(first_window, first_wl, first_toplevel.object_id());
        first_xdg
            .ref_mut(&mut state)
            .test_assign_toplevel_role(first_toplevel);
        first_toplevel
            .ref_mut(&mut state)
            .test_set_identity("", "other-app");
        first_xdg
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .expect("initial commit for first window should succeed");
        crate::input::set_keyboard_focus(
            &mut state,
            &mut client_dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(crate::input::SurfaceFocus::new(first_wl)),
        );

        let (mono_wl, mono_xdg) = insert_test_xdg_surface(
            &mut state,
            client.client_id(),
            WlSurfaceId::from(10),
            XdgSurfaceId::from(11),
        );
        mono_wl
            .ref_mut(&mut state)
            .set_role(Role::XdgSurface, &mut client_dispatcher)
            .unwrap();
        let mono_window = state.allocate_window_id();
        let (mono_toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(XdgToplevelId::from(12), mono_xdg, 7, mono_window),
        );
        state.insert_window(mono_window, mono_wl, mono_toplevel.object_id());
        mono_xdg
            .ref_mut(&mut state)
            .test_assign_toplevel_role(mono_toplevel);
        mono_toplevel
            .ref_mut(&mut state)
            .test_set_identity("", "emacs");
        mono_xdg
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .expect("initial commit for monocle rule should succeed");

        assert_eq!(state.active_workspace_for_output(output_id), Some(workspaces[0]));
        assert_eq!(
            state.focused_root_surface_for_seat(crate::seats::SeatId::SEAT0),
            Some(first_wl)
        );
        assert!(!state.workspaces.get(workspaces[0]).layout.monocle);
        let ws2 = &state.workspaces.get(workspaces[1]).layout;
        assert!(ws2.monocle);
        assert_eq!(ws2.monocle_window, Some(mono_window));

        // A second window with `workspace-layout "tiled"` on workspace 2 returns it to tiled.
        let (tiled_wl, tiled_xdg) = insert_test_xdg_surface(
            &mut state,
            client.client_id(),
            WlSurfaceId::from(20),
            XdgSurfaceId::from(21),
        );
        tiled_wl
            .ref_mut(&mut state)
            .set_role(Role::XdgSurface, &mut client_dispatcher)
            .unwrap();
        let tiled_window = state.allocate_window_id();
        let (tiled_toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(XdgToplevelId::from(22), tiled_xdg, 7, tiled_window),
        );
        state.insert_window(tiled_window, tiled_wl, tiled_toplevel.object_id());
        tiled_xdg
            .ref_mut(&mut state)
            .test_assign_toplevel_role(tiled_toplevel);
        tiled_toplevel
            .ref_mut(&mut state)
            .test_set_identity("", "tiled-reset");
        tiled_xdg
            .test_commit(&mut client, &mut state, &mut client_dispatcher, false, false, None)
            .expect("initial commit for tiled reset rule should succeed");

        assert!(!state.workspaces.get(workspaces[1]).layout.monocle);
        assert_eq!(state.active_workspace_for_output(output_id), Some(workspaces[0]));
    }

    fn setup_late_fixed_size_toplevel(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut Dispatcher,
        app_id: &str,
    ) -> (
        crate::state::OutputId,
        Resolved<XdgSurfaceId>,
        Resolved<XdgToplevelId>,
        crate::window::WindowId,
    ) {
        let output_id = state.insert_output(test_output_drm0_wh(1920, 1080));
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        let (xdg_surface, toplevel) =
            setup_size_limit_toplevel(state, client, &mut client_dispatcher);
        let window = toplevel.rref(state).window();
        toplevel.ref_mut(state).test_set_identity("", app_id);
        xdg_surface
            .test_commit(client, state, &mut client_dispatcher, false, false, None)
            .expect("initial commit should succeed");
        (output_id, xdg_surface, toplevel, window)
    }

    fn commit_fixed_size_limits(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut Dispatcher,
        xdg_surface: Resolved<XdgSurfaceId>,
        toplevel: Resolved<XdgToplevelId>,
        width: i32,
        height: i32,
    ) {
        xdg_surface.ref_mut(state).test_commit_answered_configure();
        let toplevel_id = toplevel.wayland_id();
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client
            .dispatch_request_for_tests(
                toplevel_id,
                state,
                size_limit_request(toplevel_id, 8, width, height),
                &mut client_dispatcher,
            )
            .unwrap();
        client
            .dispatch_request_for_tests(
                toplevel_id,
                state,
                size_limit_request(toplevel_id, 7, width, height),
                &mut client_dispatcher,
            )
            .unwrap();
        xdg_surface
            .test_commit(client, state, &mut client_dispatcher, true, false, None)
            .expect("subsequent commit should succeed");
    }

    #[test]
    fn late_fixed_size_commit_before_first_map_floats_and_centers() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let (output_id, xdg_surface, toplevel, window) =
            setup_late_fixed_size_toplevel(&mut state, &mut client, &mut dispatcher, "late-fixed");

        assert_eq!(
            state.managed_window_state(window).unwrap().mode,
            crate::state::ManagedWindowMode::Tiled
        );
        assert!(!toplevel.rref(&state).test_center_on_map());

        commit_fixed_size_limits(
            &mut state,
            &mut client,
            &mut dispatcher,
            xdg_surface,
            toplevel,
            300,
            109,
        );

        assert_eq!(
            state.managed_window_state(window).unwrap().mode,
            crate::state::ManagedWindowMode::Floating
        );
        assert!(toplevel.rref(&state).test_center_on_map());
        assert_eq!(
            xdg_surface
                .rref(&state)
                .test_latest_toplevel_configure_size(),
            Some((300, 109))
        );
        assert!(dispatcher.test_has_queued_action::<ClientManagerAction>(|action| {
            matches!(action, ClientManagerAction::ReconcileLayout)
        }));
        assert!(state.pending_layout.workspace);
        assert_eq!(state.pending_layout.affected_outputs, vec![output_id]);
    }

    #[test]
    fn late_fixed_size_commit_respects_window_rule_tiled() {
        let mut state = state_for_tests();
        state
            .config
            .window_rules
            .push(crate::window_rules::WindowRule {
                app_id: Some("my-tiled".to_string()),
                title: None,
                mode: Some(crate::window_rules::WindowRuleMode::Tiled),
                center: None,
                size: None,
                workspace: None,
                workspace_layout: None,
            });
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let (_output_id, xdg_surface, toplevel, window) =
            setup_late_fixed_size_toplevel(&mut state, &mut client, &mut dispatcher, "my-tiled");

        commit_fixed_size_limits(
            &mut state,
            &mut client,
            &mut dispatcher,
            xdg_surface,
            toplevel,
            300,
            109,
        );

        assert_eq!(
            state.managed_window_state(window).unwrap().mode,
            crate::state::ManagedWindowMode::Tiled
        );
        assert!(!toplevel.rref(&state).test_center_on_map());
    }

    #[test]
    fn post_map_fixed_size_commit_does_not_float_mapped_tiled_window() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let (_output_id, xdg_surface, toplevel, window) =
            setup_late_fixed_size_toplevel(&mut state, &mut client, &mut dispatcher, "mapped-app");

        toplevel.ref_mut(&mut state).note_mapped();

        commit_fixed_size_limits(
            &mut state,
            &mut client,
            &mut dispatcher,
            xdg_surface,
            toplevel,
            300,
            109,
        );

        assert_eq!(
            state.managed_window_state(window).unwrap().mode,
            crate::state::ManagedWindowMode::Tiled
        );
        assert!(!toplevel.rref(&state).test_center_on_map());
    }

    #[test]
    fn session_restored_toplevel_does_not_auto_float_on_late_fixed_size_commit() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();
        let (_output_id, xdg_surface, toplevel, window) = setup_late_fixed_size_toplevel(
            &mut state,
            &mut client,
            &mut dispatcher,
            "restored-app",
        );

        toplevel
            .ref_mut(&mut state)
            .set_session_restored_on_initial_commit(true);

        commit_fixed_size_limits(
            &mut state,
            &mut client,
            &mut dispatcher,
            xdg_surface,
            toplevel,
            300,
            109,
        );

        assert_eq!(
            state.managed_window_state(window).unwrap().mode,
            crate::state::ManagedWindowMode::Tiled
        );
        assert!(!toplevel.rref(&state).test_center_on_map());
    }
}
