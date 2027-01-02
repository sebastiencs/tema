use std::{
    any::TypeId,
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixListener,
    },
    path::PathBuf,
    rc::Rc,
};

use libc::getsockopt;

use crate::{
    dbus::Dbus,
    drm::{kick_visual_animation_pump, request_active_output, request_output},
    globals::ClientClass,
    input::ime::{ImEvent, KeyboardGrabClientEvent, TextInputClientEvent},
    io_uring::{
        model::IoUringAction,
        ring::{AcceptCompleted, PollCompleted, RecvmsgCompleted, RingId},
    },
    object::{
        dispatch_wayland_disconnect, dispatch_wayland_on, AbortRequest, IdDisconnectFn, IdOnFn,
        IdToObject, Object, Parser, ParserError, RequestResult, WaylandObject,
    },
    protocol_generated::{
        wl_data_device_manager::DndAction, wl_data_offer, wl_display, wl_pointer,
        wp_drm_lease_device_v1, xdg_wm_base, Array, Constants, ExtDataControlSourceV1Id,
        ExtWorkspaceManagerV1Id, WaylandId, WlCallbackId, WlDataOfferId, WlDataSourceId,
        WlOutputId, WlRegistryId, WlSurfaceId, WpDrmLeaseDeviceV1Id, WpDrmLeaseV1Id,
        WpPresentationFeedbackId, XdgPopupId, XdgToplevelId, XdgWmBaseId,
        ZwlrDataControlSourceV1Id, ZwlrGammaControlV1Id, ZwlrLayerSurfaceV1Id,
        ZwlrOutputManagerV1Id, ZwpInputMethodKeyboardGrabV2Id, ZwpInputMethodV2Id,
        ZwpInputPopupSurfaceV2Id, ZwpPrimarySelectionSourceV1Id, ZwpTextInputV3Id, ZxdgOutputV1Id,
    },
    region::RectI,
    runner::{Dispatcher, Model, ModelAction, ModelInstanceId, Phase, Redispatcher},
    scene::visibility::root_has_protocol_visibility,
    seat::SeatClientEvent,
    security_context::SecurityContextMetadata,
    state::{DataOfferRole, DrmId, ObjectId, OutputId, SelectionSourceState, State},
    sync::AcquireReadyWaiterId,
    udev::Udev,
    wayland_objects::{
        ext_data_control_offer_v1::{
            create_ext_data_control_offer, create_ext_data_control_primary_offer,
            inert_ext_data_control_offer,
        },
        wl_data_offer::WlDataOffer,
        wl_display::WlDisplay,
        wl_output::WlOutput,
        wp_drm_lease_device_v1::WpDrmLeaseDeviceV1,
        wp_drm_lease_v1::WpDrmLeaseV1,
        wp_presentation_feedback::WpPresentationFeedback,
        zwlr_data_control_offer_v1::{
            create_data_control_offer, create_data_control_primary_offer, inert_data_control_offer,
        },
        zwlr_layer_surface_v1::relayout_client_layer_surfaces,
        zwp_primary_selection_offer_v1::{
            create_primary_selection_offer, inert_primary_selection_offer,
        },
        zxdg_output_v1::ZxdgOutputV1,
    },
    wire_scale::WireScale,
};

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, derive_more::Into)]
pub struct ClientId(u64);

#[cfg(test)]
impl ClientId {
    pub(crate) fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Resolved<K> {
    client_id: ClientId,
    wayland_id: K,
    object_id: ObjectId,
}

impl<K> Resolved<K> {
    pub fn new(client_id: ClientId, wayland_id: K, object_id: ObjectId) -> Self {
        Self { client_id, wayland_id, object_id }
    }

    pub fn client_id(self) -> ClientId {
        self.client_id
    }

    pub fn object_id(self) -> ObjectId {
        self.object_id
    }

    pub fn wayland_id(&self) -> K
    where
        K: Copy,
    {
        self.wayland_id
    }
}

impl<K> Resolved<K>
where
    K: IdToObject,
{
    pub fn try_ref<'a>(self, state: &'a State) -> Option<&'a K::Object> {
        state.objects.try_ref_object::<K::Object>(self.object_id)
    }
    pub fn rref<'a>(self, state: &'a State) -> &'a K::Object {
        state
            .objects
            .try_ref_object::<K::Object>(self.object_id)
            .unwrap()
    }

    pub fn try_ref_mut<'a>(self, state: &'a mut State) -> Option<&'a mut K::Object> {
        state
            .objects
            .try_ref_object_mut::<K::Object>(self.object_id)
    }

    pub fn ref_mut<'a>(self, state: &'a mut State) -> &'a mut K::Object {
        state
            .objects
            .try_ref_object_mut::<K::Object>(self.object_id)
            .unwrap()
    }

    pub fn exists(&self, state: &State) -> bool {
        state.objects.contains(self.object_id)
    }
}

pub const WAYLAND_DISPLAY_NAME: &str = "tema-0";

pub struct ClientManager {
    current_id: u64,
    fd: UnixListener,
    path: PathBuf,
    set: BTreeSet<ClientId>,
    /// Notified once, when an adopted client is closed.
    closed: BTreeMap<ClientId, Redispatcher<ClientId>>,
    /// The Xwayland client, when one is adopted. `SetWireScale` goes only here.
    xwayland_client: Option<ClientId>,
    accept_op_id: Option<RingId>,
    /// Accepting stopped on `EMFILE`/`ENFILE`: re-arming would fail again at once, so it
    /// resumes when a client closes.
    accept_paused: bool,
    accepting: bool,
    unlinked: bool,
    security_listeners: BTreeMap<SecurityListenerId, SecurityListener>,
    next_security_listener: u64,
    /// Listener each live sandboxed client came from.
    security_client_listener: BTreeMap<ClientId, SecurityListenerId>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SecurityListenerId(u64);

/// A committed `wp_security_context_v1` whose listener is accepting clients.
struct SecurityListener {
    listen_fd: Rc<OwnedFd>,
    close_fd: Rc<OwnedFd>,
    metadata: Rc<SecurityContextMetadata>,
    accept_op_id: Option<RingId>,
    close_poll_id: RingId,
    /// Live clients accepted on this listener.
    clients: BTreeSet<ClientId>,
    /// Accept not re-armed: client cap reached, or `EMFILE`/`ENFILE`.
    paused: bool,
}

/// How an adopted client differs from one accepted on the Wayland socket.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClientOrigin {
    pub(crate) xwayland: bool,
    /// Replaces the pid from `SO_PEERCRED`. Uid and gid still come from there.
    pub(crate) pid: Option<i32>,
}

#[derive(Debug)]
pub struct SocketBindError {
    path: PathBuf,
    source: io::Error,
}

impl std::fmt::Display for SocketBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bind Wayland socket {}: {}", self.path.display(), self.source)
    }
}

impl std::error::Error for SocketBindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug)]
pub enum ClientManagerAction {
    Start,
    /// The accept on the main socket failed.
    AcceptFailed {
        errno: Option<i32>,
    },
    NewClient {
        new_client: RawFd,
    },
    /// Take ownership of an already-connected socket and run it as a client.
    AdoptClient {
        fd: OwnedFd,
        origin: ClientOrigin,
        adopted: Redispatcher<ClientId>,
        closed: Redispatcher<ClientId>,
    },
    /// A committed `wp_security_context_v1`. Start accepting sandboxed clients.
    AddSecurityListener {
        listen_fd: Rc<OwnedFd>,
        close_fd: Rc<OwnedFd>,
        metadata: Rc<SecurityContextMetadata>,
    },
    SecurityClientAccepted {
        listener: SecurityListenerId,
        new_client: RawFd,
    },
    SecurityAcceptFailed {
        listener: SecurityListenerId,
        errno: Option<i32>,
    },
    /// `close_fd` hung up (or the poll failed). Stop that listener.
    SecurityListenerClosed {
        listener: SecurityListenerId,
    },
    LibinputEvent,
    UdevEvent,
    RegistryGlobalAdded {
        name: u32,
        interface: String,
        version: u32,
    },
    RegistryGlobalRemoved {
        name: u32,
    },
    OutputStateChanged {
        output_id: OutputId,
    },
    OutputRemoved {
        output_id: OutputId,
    },
    /// An output appeared; output-management heads must be announced.
    OutputHeadsChanged,
    OutputColorDescriptionChanged {
        output_id: OutputId,
    },
    /// `effects.blur.enabled` may have changed. Every client resends `capabilities`.
    BackgroundEffectCapabilitiesChanged,
    /// Applying the gamma ramp failed: only the output's owning control is told.
    GammaControlFailed {
        output_id: OutputId,
    },
    /// The output is going away: `failed` to its owning control. The owner is read
    /// by the sender, since the output record may already be gone when this runs.
    InvalidateGammaControl {
        control: Resolved<ZwlrGammaControlV1Id>,
    },
    /// Every client sends `mode` with `powered` to its power controls of this
    /// output. The value travels with the action, so a fast off/on is seen as
    /// mode(off) then mode(on).
    OutputPowerChanged {
        output_id: OutputId,
        powered: bool,
    },
    DiscardSurfacePresentationFeedbacksForBackend {
        drm_id: DrmId,
    },
    /// One step of a tiled resize: reconfigure the windows accumulated in
    /// `state.pending_tiled_resize_roots`. IPC, session, idle inhibit, output
    /// membership and workspace protocols are left for the `ReconcileLayout`
    /// scheduled when the grab ends.
    TiledResizeStep,
    ReconcileLayout,
    Close {
        id: ClientId,
    },
    /// Recompute the wire scale and update the Xwayland client when it changes.
    #[cfg_attr(not(test), allow(dead_code))]
    XwaylandWireScaleChanged,
    /// Drop the retired seats whose queued client events are written.
    PurgeRetiredSeats,
    Stop,
}

impl ModelAction for ClientManagerAction {
    fn phase(&self) -> usize {
        match self {
            Self::TiledResizeStep | Self::ReconcileLayout => Phase::Layout as usize,
            _ => Phase::EventHandling as usize,
        }
    }

    fn coalesce(&self) -> bool {
        matches!(self, Self::ReconcileLayout | Self::TiledResizeStep)
    }
}

impl ClientManager {
    pub fn new() -> Result<Box<Self>, SocketBindError> {
        let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
        let path = PathBuf::from(runtime).join(WAYLAND_DISPLAY_NAME);
        Self::bind(path).map(Box::new)
    }

    pub(crate) fn bind(path: impl Into<PathBuf>) -> Result<Self, SocketBindError> {
        let path = path.into();
        if path.exists() {
            if let Err(error) = std::fs::remove_file(&path) {
                log::warn!("could not remove stale Wayland socket {}: {error}", path.display());
            }
        }
        let fd = UnixListener::bind(&path)
            .map_err(|source| SocketBindError { path: path.clone(), source })?;
        log::info!("Listening on Wayland socket {}", path.display());
        Ok(Self {
            current_id: 0,
            fd,
            path,
            set: BTreeSet::default(),
            closed: BTreeMap::new(),
            xwayland_client: None,
            accept_op_id: None,
            accept_paused: false,
            accepting: true,
            unlinked: false,
            security_listeners: BTreeMap::new(),
            next_security_listener: 0,
            security_client_listener: BTreeMap::new(),
        })
    }

    fn next_id(&mut self) -> ClientId {
        let id = self.current_id;
        self.current_id += 1;
        ClientId(id)
    }

    fn dispatch_accept(&mut self, dispatcher: &mut Dispatcher) {
        if !self.accepting || self.accept_paused || self.accept_op_id.is_some() {
            return;
        }
        let accept_op_id = RingId::fresh();
        self.accept_op_id = Some(accept_op_id);
        dispatcher.dispatch(IoUringAction::Accept {
            id: Some(accept_op_id),
            fd: self.fd.as_raw_fd(),
            dispatch_to: Redispatcher::to::<Self>(|result: std::io::Result<AcceptCompleted>| {
                match result {
                    Ok(AcceptCompleted { fd: _, new_client }) => {
                        ClientManagerAction::NewClient { new_client }
                    }
                    Err(e) => ClientManagerAction::AcceptFailed { errno: e.raw_os_error() },
                }
            }),
        });
    }

    fn close_client(&mut self, dispatcher: &mut Dispatcher, id: ClientId) {
        log::trace!("client {:?} closed", id);
        if self.xwayland_client == Some(id) {
            self.xwayland_client = None;
        }
        if self.set.remove(&id) {
            dispatcher.stop_model(id);
        }
        if let Some(closed) = self.closed.remove(&id) {
            dispatcher.redispatch_to(closed, id);
        }
        self.security_client_closed(dispatcher, id);
        if std::mem::take(&mut self.accept_paused) {
            self.dispatch_accept(dispatcher);
        }
    }

    fn unlink_socket(&mut self) {
        if self.unlinked {
            return;
        }
        self.unlinked = true;
        if let Err(error) = std::fs::remove_file(&self.path) {
            if error.kind() != io::ErrorKind::NotFound {
                log::warn!("could not unlink Wayland socket {}: {error}", self.path.display());
            }
        }
    }

    fn stop(&mut self, dispatcher: &mut Dispatcher) {
        self.accepting = false;
        if let Some(accept_op_id) = self.accept_op_id.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target: accept_op_id });
        }
        for listener in self.security_listeners.keys().copied().collect::<Vec<_>>() {
            self.remove_security_listener(dispatcher, listener);
        }
        for id in self.set.iter().copied().collect::<Vec<_>>() {
            self.close_client(dispatcher, id);
        }
        self.unlink_socket();
    }

    /// Recompute S and queue `SetWireScale` when it changed.
    ///
    /// `state.xwayland_wire_scale` moves here, before Xwayland has processed the
    /// output events that follow. For that short window the XWM may convert a
    /// stale X geometry with the new S. The `Reconfigure` dispatched from
    /// `SetWireScale` converges it; nothing else waits.
    fn queue_xwayland_wire_scale(&mut self, state: &mut State, dispatcher: &mut Dispatcher) {
        let Some(scale) = state.refresh_xwayland_wire_scale() else { return };
        let Some(client_id) = self.xwayland_client else { return };
        dispatcher.dispatch_to(client_id, ClientAction::SetWireScale { scale });
    }

    fn add_security_listener(
        &mut self,
        dispatcher: &mut Dispatcher,
        listen_fd: Rc<OwnedFd>,
        close_fd: Rc<OwnedFd>,
        metadata: Rc<SecurityContextMetadata>,
    ) {
        if !self.accepting {
            return; // dropping the Rcs closes the fds
        }
        if self.security_listeners.len() >= crate::security_context::MAX_SECURITY_LISTENERS {
            log::warn!("security context listener refused, limit reached: {metadata:?}");
            return;
        }
        let listener = SecurityListenerId(self.next_security_listener);
        self.next_security_listener += 1;
        let close_poll_id = RingId::fresh();
        let keep_close_fd = close_fd.clone();
        dispatcher.dispatch(IoUringAction::Poll {
            id: Some(close_poll_id),
            fd: close_fd.as_raw_fd(),
            dispatch_to: Redispatcher::to::<Self>(move |_result| {
                let _keep_open = &keep_close_fd;
                ClientManagerAction::SecurityListenerClosed { listener }
            }),
        });
        log::info!("security context listener {listener:?} started: {metadata:?}");
        self.security_listeners.insert(
            listener,
            SecurityListener {
                listen_fd,
                close_fd,
                metadata,
                accept_op_id: None,
                close_poll_id,
                clients: BTreeSet::new(),
                paused: false,
            },
        );
        self.dispatch_security_accept(dispatcher, listener);
    }

    fn dispatch_security_accept(
        &mut self,
        dispatcher: &mut Dispatcher,
        listener: SecurityListenerId,
    ) {
        if !self.accepting {
            return;
        }
        let Some(entry) = self.security_listeners.get_mut(&listener) else {
            return;
        };
        if entry.paused || entry.accept_op_id.is_some() {
            return;
        }
        let accept_op_id = RingId::fresh();
        entry.accept_op_id = Some(accept_op_id);
        let keep_listen_fd = entry.listen_fd.clone();
        dispatcher.dispatch(IoUringAction::Accept {
            id: Some(accept_op_id),
            fd: entry.listen_fd.as_raw_fd(),
            dispatch_to: Redispatcher::to::<Self>(
                move |result: std::io::Result<AcceptCompleted>| {
                    let _keep_open = &keep_listen_fd;
                    match result {
                        Ok(AcceptCompleted { fd: _, new_client }) => {
                            ClientManagerAction::SecurityClientAccepted { listener, new_client }
                        }
                        Err(error) => ClientManagerAction::SecurityAcceptFailed {
                            listener,
                            errno: error.raw_os_error(),
                        },
                    }
                },
            ),
        });
    }

    fn remove_security_listener(
        &mut self,
        dispatcher: &mut Dispatcher,
        listener: SecurityListenerId,
    ) {
        let Some(entry) = self.security_listeners.remove(&listener) else {
            return;
        };
        if let Some(target) = entry.accept_op_id {
            dispatcher.dispatch(IoUringAction::Cancel { target });
        }
        dispatcher.dispatch(IoUringAction::PollRemove { target: entry.close_poll_id });
        // Its clients stay connected; they just no longer count against a listener.
        for client_id in &entry.clients {
            self.security_client_listener.remove(client_id);
        }
        log::info!("security context listener {listener:?} stopped: {:?}", entry.metadata);
        // `entry` drops here; the io_uring callbacks still hold the fds until their ops end.
    }

    /// A client went away: forget it, then un-pause every paused listener that is
    /// below its client cap (the close also freed an fd, which ends `EMFILE`).
    fn security_client_closed(&mut self, dispatcher: &mut Dispatcher, id: ClientId) {
        if let Some(listener) = self.security_client_listener.remove(&id) {
            if let Some(entry) = self.security_listeners.get_mut(&listener) {
                entry.clients.remove(&id);
            }
        }
        let resumable = self
            .security_listeners
            .iter_mut()
            .filter(|(_, entry)| {
                entry.paused
                    && entry.clients.len()
                        < crate::security_context::MAX_CLIENTS_PER_SECURITY_LISTENER
            })
            .map(|(listener, entry)| {
                entry.paused = false;
                *listener
            })
            .collect::<Vec<_>>();
        for listener in resumable {
            self.dispatch_security_accept(dispatcher, listener);
        }
    }
}

impl Drop for ClientManager {
    fn drop(&mut self) {
        self.unlink_socket();
    }
}

impl Model for ClientManager {
    type State = State;
    type Action = ClientManagerAction;

    const START: Option<Self::Action> = Some(ClientManagerAction::Start);
    const STOP: Option<Self::Action> = Some(ClientManagerAction::Stop);

    fn process(
        &mut self,
        state: &mut State,
        action: ClientManagerAction,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        use ClientManagerAction::*;

        match action {
            Start => {
                self.dispatch_accept(dispatcher);
                dispatcher.start::<Dbus>();
                dispatcher.start::<Udev>();
            }
            AcceptFailed { errno } => {
                self.accept_op_id = None;
                match errno {
                    Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP) => {
                        // Re-arming would fail the same way for ever.
                        log::error!("accept failed for good: errno {errno:?}");
                    }
                    Some(libc::EMFILE | libc::ENFILE) => {
                        // Wait for a client to close, which also frees an fd.
                        self.accept_paused = true;
                        log::warn!("accept paused: errno {errno:?}");
                    }
                    _ => {
                        log::error!("accept failed: errno {errno:?}");
                        self.dispatch_accept(dispatcher);
                    }
                }
            }
            NewClient { new_client } => {
                self.accept_op_id = None;
                if !self.accepting {
                    drop(unsafe { OwnedFd::from_raw_fd(new_client) });
                    return Ok(());
                }
                self.dispatch_accept(dispatcher);

                let client_id = self.next_id();
                self.set.insert(client_id);
                let fd = unsafe { OwnedFd::from_raw_fd(new_client) };
                dispatcher.start_model(
                    client_id,
                    Client::new(client_id, fd, ClientOrigin { xwayland: false, pid: None }),
                );

                log::trace!("new_client id={:?} fd={:?}", client_id, new_client);
            }
            AdoptClient { fd, origin, adopted, closed } => {
                if !self.accepting {
                    drop(fd);
                    return Ok(());
                }
                let client_id = self.next_id();
                self.set.insert(client_id);
                self.closed.insert(client_id, closed);
                if origin.xwayland {
                    self.xwayland_client = Some(client_id);
                }
                let client = client_for_adoption(client_id, fd, origin, state);
                dispatcher.start_model(client_id, client);
                dispatcher.redispatch_to(adopted, client_id);
                log::trace!("adopted client id={:?} xwayland={}", client_id, origin.xwayland);
            }
            AddSecurityListener { listen_fd, close_fd, metadata } => {
                self.add_security_listener(dispatcher, listen_fd, close_fd, metadata);
            }
            SecurityClientAccepted { listener, new_client } => {
                let fd = unsafe { OwnedFd::from_raw_fd(new_client) };
                let metadata = match self.security_listeners.get_mut(&listener) {
                    Some(entry) => {
                        entry.accept_op_id = None;
                        entry.metadata.clone()
                    }
                    None => return Ok(()), // listener already stopped: `fd` drops, closed
                };
                if !self.accepting {
                    return Ok(());
                }
                let client_id = self.next_id();
                self.set.insert(client_id);
                self.security_client_listener.insert(client_id, listener);
                let entry = self
                    .security_listeners
                    .get_mut(&listener)
                    .expect("listener checked above");
                entry.clients.insert(client_id);
                if entry.clients.len() >= crate::security_context::MAX_CLIENTS_PER_SECURITY_LISTENER
                {
                    entry.paused = true;
                    log::warn!(
                        "security context listener {listener:?} paused: client limit reached"
                    );
                }
                self.dispatch_security_accept(dispatcher, listener); // no-op when paused
                dispatcher
                    .start_model(client_id, client_for_security_context(client_id, fd, metadata));
                log::trace!("sandboxed client id={client_id:?} listener={listener:?}");
            }
            SecurityAcceptFailed { listener, errno } => {
                let Some(entry) = self.security_listeners.get_mut(&listener) else {
                    return Ok(());
                };
                entry.accept_op_id = None;
                match errno {
                    Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP) => {
                        log::warn!(
                            "security context listener {listener:?} accept failed: errno {errno:?}"
                        );
                        self.remove_security_listener(dispatcher, listener);
                    }
                    Some(libc::EMFILE | libc::ENFILE) => {
                        // Re-arming would fail again at once; wait for a client to close.
                        entry.paused = true;
                        log::warn!(
                            "security context listener {listener:?} paused: errno {errno:?}"
                        );
                    }
                    _ => {
                        log::error!(
                            "security context listener {listener:?} accept failed: errno {errno:?}"
                        );
                        self.dispatch_security_accept(dispatcher, listener);
                    }
                }
            }
            SecurityListenerClosed { listener } => {
                self.remove_security_listener(dispatcher, listener)
            }
            LibinputEvent => {
                // self.libinput.dispatch();
                // while let Some(event) = self.libinput.next_event() {
                //     log::info!("libinput event={:?}", event);
                // }
            }
            UdevEvent => {
                eprintln!("UDEV EVENT");
                // for e in self.udev.udev_monitor.iter() {
                //     let prop = e.property_value("ID_VENDOR_FROM_DATABASE");
                //     dbg!(prop);
                //     // match e.event_type() {
                //     //     udev::EventType::Add => todo!(),
                //     //     udev::EventType::Change => todo!(),
                //     //     udev::EventType::Remove => todo!(),
                //     //     udev::EventType::Bind => todo!(),
                //     //     udev::EventType::Unbind => todo!(),
                //     //     udev::EventType::Unknown => todo!(),
                //     // }
                //     // eprintln!("EVENT={:?}", e);
                // }
            }
            RegistryGlobalAdded { name, interface, version } => {
                // A new `wl_output` is already in the layout. Recompute S before
                // announcing the global, so `SetWireScale` is queued first.
                if interface == WlOutput::INTERFACE_NAME {
                    self.queue_xwayland_wire_scale(state, dispatcher);
                }
                for client_id in self.set.iter().copied() {
                    dispatcher.dispatch_to(
                        client_id,
                        ClientAction::RegistryGlobalAdded {
                            name,
                            interface: interface.clone(),
                            version,
                        },
                    );
                }
            }
            RegistryGlobalRemoved { name } => {
                // Read the offer set now: it is dropped once every registry has acked.
                let mut by_client: BTreeMap<ClientId, Vec<Resolved<WlRegistryId>>> =
                    BTreeMap::new();
                for registry in state
                    .globals
                    .offered_registries(crate::globals::GlobalName::from_raw(name))
                {
                    by_client
                        .entry(registry.client_id())
                        .or_default()
                        .push(registry);
                }
                for (client_id, registries) in by_client {
                    if self.set.contains(&client_id) {
                        dispatcher.dispatch_to(
                            client_id,
                            ClientAction::RegistryGlobalRemoved { name, registries },
                        );
                    }
                }
            }
            OutputStateChanged { output_id } => {
                crate::ipc::mark_dirty_topics(
                    state,
                    dispatcher,
                    crate::ipc::TopicMask::OUTPUTS
                        | crate::ipc::TopicMask::WORKSPACES
                        | crate::ipc::TopicMask::WINDOWS
                        | crate::ipc::TopicMask::FOCUSED_WINDOW,
                );
                // The output's new scale is already stored. Queue `SetWireScale`
                // before this broadcast so the Xwayland client applies S first.
                self.queue_xwayland_wire_scale(state, dispatcher);
                crate::wayland_objects::ext_session_lock_v1::on_output_state_changed(
                    state, dispatcher, output_id,
                );
                for client_id in self.set.iter().copied() {
                    dispatcher
                        .dispatch_to(client_id, ClientAction::OutputStateChanged { output_id });
                }
            }
            OutputRemoved { output_id } => {
                crate::ipc::mark_dirty_topics(
                    state,
                    dispatcher,
                    crate::ipc::TopicMask::OUTPUTS
                        | crate::ipc::TopicMask::WORKSPACES
                        | crate::ipc::TopicMask::WINDOWS
                        | crate::ipc::TopicMask::FOCUSED_WINDOW,
                );
                // The output has already left the layout. Recompute S before the
                // clients are told it is gone.
                self.queue_xwayland_wire_scale(state, dispatcher);
                state.forget_ctm_output(output_id);
                for client_id in self.set.iter().copied() {
                    dispatcher.dispatch_to(client_id, ClientAction::OutputRemoved { output_id });
                }
            }
            OutputHeadsChanged => {
                for client_id in self.set.iter().copied() {
                    dispatcher.dispatch_to(client_id, ClientAction::OutputHeadsChanged);
                }
            }
            OutputColorDescriptionChanged { output_id } => {
                for client_id in self.set.iter().copied() {
                    dispatcher.dispatch_to(
                        client_id,
                        ClientAction::OutputColorDescriptionChanged { output_id },
                    );
                }
            }
            BackgroundEffectCapabilitiesChanged => {
                for client_id in self.set.iter().copied() {
                    dispatcher
                        .dispatch_to(client_id, ClientAction::BackgroundEffectCapabilitiesChanged);
                }
            }
            GammaControlFailed { output_id } => {
                if let Some(control) = state.gamma_control_owner(output_id) {
                    dispatcher.dispatch_to(
                        control.client_id(),
                        ClientAction::InvalidateGammaControl { control, request_output: true },
                    );
                }
            }
            InvalidateGammaControl { control } => {
                dispatcher.dispatch_to(
                    control.client_id(),
                    ClientAction::InvalidateGammaControl { control, request_output: false },
                );
            }
            OutputPowerChanged { output_id, powered } => {
                for client_id in self.set.iter().copied() {
                    dispatcher.dispatch_to(
                        client_id,
                        ClientAction::OutputPowerChanged { output_id, powered },
                    );
                }
            }
            DiscardSurfacePresentationFeedbacksForBackend { drm_id } => {
                for client_id in self.set.iter().copied() {
                    dispatcher.dispatch_to(
                        client_id,
                        ClientAction::DiscardSurfacePresentationFeedbacksForBackend { drm_id },
                    );
                }
            }
            TiledResizeStep => {
                let roots = std::mem::take(&mut state.pending_tiled_resize_roots);
                if roots.is_empty() {
                    return Ok(());
                }
                let mut by_client: BTreeMap<ClientId, Vec<Resolved<WlSurfaceId>>> = BTreeMap::new();
                for root in roots {
                    by_client.entry(root.client_id()).or_default().push(root);
                }
                for client_id in self.set.iter().copied() {
                    let Some(roots) = by_client.remove(&client_id) else {
                        continue;
                    };
                    dispatcher.dispatch_to(
                        client_id,
                        ClientAction::ReconfigureToplevelsForRoots { roots },
                    );
                }
                dispatcher.dispatch(crate::xwayland::XwaylandAction::Reconfigure);
            }
            ReconcileLayout => {
                reconcile_layout_with_clients(self.set.iter().copied(), state, dispatcher);
            }
            XwaylandWireScaleChanged => {
                self.queue_xwayland_wire_scale(state, dispatcher);
            }
            Close { id } => self.close_client(dispatcher, id),
            PurgeRetiredSeats => state.seats.purge_retired(),
            Stop => self.stop(dispatcher),
        }
        Ok(())
    }
}

fn reconcile_layout_with_clients(
    clients: impl IntoIterator<Item = ClientId>,
    state: &mut State,
    dispatcher: &mut Dispatcher,
) {
    let mut pending = state.take_pending_layout_reconcile();
    if pending.is_empty() {
        return;
    }
    if pending.layer_shell {
        crate::wayland_objects::zwlr_layer_surface_v1::ensure_layer_surface_output_assignments(
            state,
        );
    }
    let opened = state.relayout_dirty_workspaces();
    if !opened.is_empty() {
        kick_visual_animation_pump(dispatcher);
    }
    if pending.refresh_focus {
        for seat in state.seats.ids() {
            crate::input::focus::refresh_pointer_focus_only(state, dispatcher, seat);
            crate::input::focus::keep_or_restore_keyboard_focus(state, dispatcher, seat);
            crate::input::pointer_lock::recheck_pointer_capture(state, dispatcher, seat);
        }
    }
    if !pending.affected_outputs.is_empty() {
        pending.affected_outputs.sort_unstable();
        pending.affected_outputs.dedup();
        crate::drm::request_outputs(state, pending.affected_outputs.iter().copied(), dispatcher);
    }
    if pending.workspace {
        crate::ipc::mark_dirty_topics(
            state,
            dispatcher,
            crate::ipc::TopicMask::OUTPUTS
                | crate::ipc::TopicMask::WORKSPACES
                | crate::ipc::TopicMask::WINDOWS
                | crate::ipc::TopicMask::FOCUSED_WINDOW,
        );
        crate::session::note_window_changed(state, dispatcher);
    }
    crate::idle_inhibit::refresh(state, dispatcher, std::time::Instant::now());
    if pending.workspace || pending.layer_shell {
        for client_id in clients {
            dispatcher.dispatch_to(
                client_id,
                ClientAction::ReconcileLayout {
                    workspace: pending.workspace,
                    layer_shell: pending.layer_shell,
                },
            );
        }
        dispatcher.dispatch(crate::xwayland::XwaylandAction::Reconfigure);
    }
}

#[cfg(test)]
pub(crate) fn reconcile_layout_for_tests(state: &mut State, dispatcher: &mut Dispatcher) {
    reconcile_layout_with_clients(std::iter::empty(), state, dispatcher);
}

/// Build the client for an adoption. The Xwayland client starts with the
/// running wire scale, before its model begins reading output state, so its
/// first `wl_output` bind already sees S. Every other client keeps `ONE`.
fn client_for_adoption(
    client_id: ClientId,
    fd: OwnedFd,
    origin: ClientOrigin,
    state: &State,
) -> Client {
    let mut client = Client::new(client_id, fd, origin);
    if origin.xwayland {
        client.wire_scale = state.xwayland_wire_scale;
    }
    client
}

/// A client accepted on a security-context listener.
fn client_for_security_context(
    client_id: ClientId,
    fd: OwnedFd,
    metadata: Rc<SecurityContextMetadata>,
) -> Client {
    Client::new(client_id, fd, ClientOrigin { xwayland: false, pid: None })
        .with_security_context(metadata)
}

#[derive(Debug)]
pub(crate) struct ProcessInfo {
    command: Rc<str>,
    cred: libc::ucred,
}

impl ProcessInfo {
    pub(crate) fn command(&self) -> &str {
        &self.command
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.cred.pid.try_into().ok().filter(|&p| p > 0)
    }

    #[cfg(test)]
    pub(crate) fn for_tests(command: &str, pid: libc::pid_t) -> Self {
        Self {
            command: Rc::from(command),
            cred: libc::ucred { pid, uid: 0, gid: 0 },
        }
    }
}

const MIN_SERVER_ID: u32 = 0xff00_0000;

/// The most file descriptors a client may have sent that no request consumed yet. One
/// `sendmsg` carries at most 253 of them, so this admits a full batch; a client past it
/// is not following the protocol and is disconnected.
const MAX_PENDING_FDS: usize = 256;

/// A server-allocated id may only disappear while its own destructor is the
/// request being handled. Anything else leaves the client holding a proxy
/// whose next request is a fatal protocol error.
fn is_server_side_removal_of_server_id(id: WaylandId, requester: Option<WaylandId>) -> bool {
    u32::from(id) >= MIN_SERVER_ID && requester != Some(id)
}

#[derive(Clone, Copy)]
struct ClientObjectEntry {
    type_id: TypeId,
    object_id: ObjectId,
    on_fn: IdOnFn,
    disconnect_fn: IdDisconnectFn,
}

/// Maximum queued outgoing bytes per client before disconnecting a peer that stopped reading.
pub(crate) const MAX_QUEUED_SEND_BYTES: usize = 4 * 1024 * 1024;
/// Maximum queued outgoing file descriptors per client before disconnecting.
pub(crate) const MAX_QUEUED_SEND_FDS: usize = 512;
/// `libwayland-client`'s `recvmsg` cmsg buffer holds at most 28 fds per message (`MAX_FDS_OUT`).
const MAX_FDS_PER_SENDMSG: usize = 28;
/// Compact the outbox buffer once at least this many leading bytes have been sent and half is dead.
const OUTBOX_COMPACT_THRESHOLD: usize = 64 * 1024;

struct QueuedFd {
    /// Monotonic stream byte offset where the event carrying this fd starts.
    byte_offset: u64,
    fd: Rc<OwnedFd>,
}

#[derive(Debug, Eq, PartialEq)]
enum OutboxOverflow {
    Bytes,
    Fds,
}

enum FlushResult {
    Drained,
    WouldBlock,
    Error(std::io::Error),
}

#[derive(Default)]
struct ClientOutbox {
    bytes: Vec<u8>,
    read_pos: usize,
    /// Monotonic byte offset corresponding to `bytes[0]`.
    base_offset: u64,
    fds: VecDeque<QueuedFd>,
    /// True once `ClientAction::Flush` has been dispatched and has not run yet.
    flush_scheduled: bool,
    /// True once `ClientAction::Close` or an outbox overflow has started tearing down the client.
    closing: bool,
}

impl ClientOutbox {
    fn pending_bytes(&self) -> usize {
        self.bytes.len() - self.read_pos
    }

    fn is_empty(&self) -> bool {
        self.read_pos == self.bytes.len()
    }

    fn push(
        &mut self,
        event_bytes: &[u8],
        event_fds: Vec<Rc<OwnedFd>>,
    ) -> Result<(), OutboxOverflow> {
        if self.pending_bytes().saturating_add(event_bytes.len()) > MAX_QUEUED_SEND_BYTES {
            return Err(OutboxOverflow::Bytes);
        }
        if self.fds.len().saturating_add(event_fds.len()) > MAX_QUEUED_SEND_FDS {
            return Err(OutboxOverflow::Fds);
        }
        let event_start = self.base_offset + self.bytes.len() as u64;
        self.bytes.extend_from_slice(event_bytes);
        for fd in event_fds {
            self.fds
                .push_back(QueuedFd { byte_offset: event_start, fd });
        }
        Ok(())
    }

    fn next_chunk(&self) -> (&[u8], usize) {
        let avail = &self.bytes[self.read_pos..];
        let start_offset = self.base_offset + self.read_pos as u64;
        if self.fds.is_empty() {
            return (avail, 0);
        }
        if self.fds[0].byte_offset > start_offset {
            let len = (self.fds[0].byte_offset - start_offset) as usize;
            return (&avail[..len], 0);
        }
        if self.fds.len() > MAX_FDS_PER_SENDMSG {
            let boundary = self.fds[MAX_FDS_PER_SENDMSG].byte_offset;
            let chunk_len = if boundary > start_offset {
                (boundary - start_offset) as usize
            } else {
                // At least 1 byte is required for `SCM_RIGHTS` on `SOCK_STREAM`.
                1
            };
            return (&avail[..chunk_len], MAX_FDS_PER_SENDMSG);
        }
        (avail, self.fds.len())
    }

    fn flush(&mut self, fd: RawFd) -> FlushResult {
        while !self.is_empty() {
            let (chunk, fd_count) = self.next_chunk();
            let mut raw_fds = [0 as RawFd; MAX_FDS_PER_SENDMSG];
            for (slot, queued) in raw_fds[..fd_count].iter_mut().zip(self.fds.iter()) {
                *slot = queued.fd.as_raw_fd();
            }
            let buffer_aux = if fd_count > 0 {
                crate::io_uring::model::write_fds(&raw_fds[..fd_count])
            } else {
                Box::new([])
            };
            let mut iov = libc::iovec { iov_base: chunk.as_ptr() as *mut _, iov_len: chunk.len() };
            let mut msghdr = crate::io_uring::model::empty_msghdr();
            msghdr.msg_iov = &mut iov;
            msghdr.msg_iovlen = 1;
            if !buffer_aux.is_empty() {
                msghdr.msg_control = buffer_aux.as_ptr() as *mut _;
                msghdr.msg_controllen = buffer_aux.len();
            }
            let res =
                unsafe { libc::sendmsg(fd, &msghdr, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
            if res < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    return FlushResult::WouldBlock;
                }
                self.clear();
                return FlushResult::Error(err);
            }
            if res == 0 {
                self.clear();
                return FlushResult::Error(std::io::ErrorKind::WriteZero.into());
            }
            let sent = res as usize;
            self.read_pos += sent;
            // The kernel transferred the ancillary fds with the first byte; dropping
            // sole-owner `Rc<OwnedFd>`s closes clipboard pipe ends immediately.
            for _ in 0..fd_count {
                self.fds.pop_front();
            }
            if self.read_pos == self.bytes.len() {
                self.base_offset += self.bytes.len() as u64;
                self.bytes.clear();
                self.read_pos = 0;
                if self.bytes.capacity() > OUTBOX_COMPACT_THRESHOLD {
                    self.bytes.shrink_to(OUTBOX_COMPACT_THRESHOLD);
                }
            } else if self.read_pos >= OUTBOX_COMPACT_THRESHOLD
                && self.read_pos * 2 >= self.bytes.len()
            {
                self.bytes.drain(..self.read_pos);
                self.base_offset += self.read_pos as u64;
                self.read_pos = 0;
            }
        }
        FlushResult::Drained
    }

    fn clear(&mut self) {
        self.base_offset += self.bytes.len() as u64;
        self.bytes.clear();
        self.read_pos = 0;
        self.fds.clear();
    }
}

pub struct Client {
    id: ClientId,
    fd: OwnedFd,
    /// Set once the client was sent a fatal `wl_display.error` or was asked to disconnect.
    /// Its remaining requests are dropped. Shared with the `ClientDispatcher`s of this client.
    dead: Rc<Cell<bool>>,
    outbox: Rc<RefCell<ClientOutbox>>,
    poll_out_op_id: Option<RingId>,
    #[cfg(test)]
    dummy_fd: bool,
    xwayland: bool,
    /// Pid to use instead of `SO_PEERCRED`, for a client we spawned ourselves.
    pid_override: Option<i32>,
    reader_id: Option<ClientReaderId>,
    /// the key `WaylandId` is the id we share with the client
    /// the value `ObjectId` is an index in our `State::objects`
    /// So this `objects` is just used to lookup into `State::objects`, from the client `WaylandId`
    // TODO: Replace `BTreeMap` with a `IndexMap` here ?
    objects: BTreeMap<WaylandId, ClientObjectEntry>,
    info: Option<Rc<ProcessInfo>>,
    pending_fds: VecDeque<OwnedFd>,
    next_server_id: u32,
    /// Highest `xwayland_surface_v1.set_serial` accepted for this client. `0` means none.
    last_xwayland_serial: u64,
    /// Integer scale of the Xwayland wire. `ONE` for every normal client.
    wire_scale: WireScale,
    /// Set when this client was accepted on a security-context listener.
    security_context: Option<Rc<SecurityContextMetadata>>,
    /// Index of `objects` by object type: the wayland ids of every object of each type, in
    /// wayland-id order. Always in sync with `objects` (see `add_object_entry` and
    /// `remove_object_entry`, the only places that mutate either), empty sets are removed.
    objects_by_type: BTreeMap<TypeId, BTreeSet<WaylandId>>,
}

impl ModelInstanceId for ClientId {
    type Model = Client;

    fn into_raw(self) -> u64 {
        self.0
    }
}

pub enum ClientAction {
    Start,
    /// Update this client's Xwayland wire scale. Phase 9 resends output state.
    SetWireScale {
        scale: WireScale,
    },
    MsgReceived {
        request: RawRequest<'static>,
    },
    FdsReceived {
        fds: Vec<OwnedFd>,
    },
    SeatEvent {
        seat: crate::seats::SeatId,
        event: SeatClientEvent,
    },
    TextInputEvent {
        text_input: Resolved<ZwpTextInputV3Id>,
        event: TextInputClientEvent,
    },
    /// One batch for `zwp_input_method_v2`. `Done` is incremented when it is written.
    InputMethodEvent {
        input_method: Resolved<ZwpInputMethodV2Id>,
        events: Vec<ImEvent>,
    },
    /// The seat of this input method was removed: `unavailable`, then inert.
    InputMethodUnavailable {
        input_method: Resolved<ZwpInputMethodV2Id>,
    },
    /// The seat of these data-control devices was removed: `finished`, offers inert.
    FinishSeatDataControlDevices {
        seat: crate::seats::SeatId,
    },
    KeyboardGrabEvent {
        grab: Resolved<ZwpInputMethodKeyboardGrabV2Id>,
        event: KeyboardGrabClientEvent,
    },
    InputPopupEvent {
        popup: Resolved<ZwpInputPopupSurfaceV2Id>,
        cursor: RectI,
    },
    RequestToplevelClose {
        toplevel: Resolved<crate::protocol_generated::XdgToplevelId>,
    },
    SendWmBasePing {
        wm_base: Resolved<XdgWmBaseId>,
        serial: u32,
    },
    RefreshDataDeviceSelection {
        seat: crate::seats::SeatId,
    },
    RefreshDataControlSelection {
        seat: crate::seats::SeatId,
    },
    RefreshDataControlPrimarySelection {
        seat: crate::seats::SeatId,
    },
    RefreshExtDataControlSelection {
        seat: crate::seats::SeatId,
    },
    RefreshExtDataControlPrimarySelection {
        seat: crate::seats::SeatId,
    },
    RefreshPrimarySelection {
        seat: crate::seats::SeatId,
    },
    DataDeviceDragEnter {
        seat: crate::seats::SeatId,
        serial: u32,
        surface: Resolved<WlSurfaceId>,
        x: f32,
        y: f32,
        source: Option<Resolved<WlDataSourceId>>,
    },
    DataDeviceDragLeave {
        seat: crate::seats::SeatId,
    },
    DataDeviceDragMotion {
        seat: crate::seats::SeatId,
        time: u32,
        x: f32,
        y: f32,
    },
    DataDeviceDragDrop {
        seat: crate::seats::SeatId,
    },
    DataControlSourceEvent {
        source: Resolved<ZwlrDataControlSourceV1Id>,
        event: DataControlSourceEvent,
    },
    ExtDataControlSourceEvent {
        source: Resolved<ExtDataControlSourceV1Id>,
        event: ExtDataControlSourceEvent,
    },
    PrimarySelectionSourceEvent {
        source: Resolved<ZwpPrimarySelectionSourceV1Id>,
        event: PrimarySelectionSourceEvent,
    },
    DataSourceEvent {
        source: Resolved<WlDataSourceId>,
        event: DataSourceClientEvent,
    },
    RegistryGlobalAdded {
        name: u32,
        interface: String,
        version: u32,
    },
    /// `registries` are the registries of this client that were offered `name`.
    RegistryGlobalRemoved {
        name: u32,
        registries: Vec<Resolved<WlRegistryId>>,
    },
    OutputStateChanged {
        output_id: OutputId,
    },
    OutputRemoved {
        output_id: OutputId,
    },
    OutputHeadsChanged,
    OutputColorDescriptionChanged {
        output_id: OutputId,
    },
    BackgroundEffectCapabilitiesChanged,
    InvalidateGammaControl {
        control: Resolved<ZwlrGammaControlV1Id>,
        /// Schedule a redraw of the output afterwards, if it still exists.
        request_output: bool,
    },
    OutputPowerChanged {
        output_id: OutputId,
        powered: bool,
    },
    ReconcileLayout {
        workspace: bool,
        layer_shell: bool,
    },
    RefreshSurfaceOutputs,
    /// Recompute output membership for one root surface tree of this client
    /// (root, subsurfaces, popups). Cheaper than `RefreshSurfaceOutputs` when
    /// only one tree moved, e.g. the drag icon or cursor on pointer motion.
    RefreshSurfaceTreeOutputs {
        root: Resolved<WlSurfaceId>,
    },
    /// Reconfigure only the toplevels whose root surface is in `roots`. Used for
    /// each step of a tiled resize, where only the two resized subtrees change
    /// size. Does not refresh output membership or workspace protocols.
    ReconfigureToplevelsForRoots {
        roots: Vec<Resolved<WlSurfaceId>>,
    },
    ReleaseBuffer {
        buffer: Resolved<crate::protocol_generated::WlBufferId>,
    },
    CompleteBufferReleaseCallbacks {
        callbacks: Vec<Resolved<WlCallbackId>>,
    },
    CompleteFrameCallbacks {
        callbacks: Vec<Resolved<WlCallbackId>>,
        time_msec: u32,
    },
    SendSessionLockLocked,
    ReconfigureLockOutput {
        output_id: OutputId,
    },
    PresentationFeedbackPresented {
        feedbacks: Vec<Resolved<WpPresentationFeedbackId>>,
        output_id: Option<OutputId>,
        tv_sec_hi: u32,
        tv_sec_lo: u32,
        tv_nsec: u32,
        refresh: u32,
        seq_hi: u32,
        seq_lo: u32,
        flags: u32,
    },
    PresentationFeedbackDiscarded {
        feedbacks: Vec<Resolved<WpPresentationFeedbackId>>,
    },
    DiscardSurfacePresentationFeedbacksForBackend {
        drm_id: DrmId,
    },
    /// Queued commits of this client may be ready.
    FlushCommitQueues,
    /// The io_uring read of an ICC file for `image` ended (`op` is the read).
    IccFileRead {
        image: Resolved<crate::protocol_generated::WpImageDescriptionV1Id>,
        op: crate::io_uring::ring::RingId,
        result: std::io::Result<Box<[u8]>>,
    },
    /// The timeout of the ICC file read `op` for `image` fired.
    IccFileTimeout {
        image: Resolved<crate::protocol_generated::WpImageDescriptionV1Id>,
        op: crate::io_uring::ring::RingId,
    },
    /// The acquire wait of a queue head of one of this client's surfaces ended.
    AcquireWaitDone {
        surface: Resolved<WlSurfaceId>,
        waiter_id: AcquireReadyWaiterId,
        failed: bool,
    },
    DismissPopupGrab {
        popups: Vec<Resolved<XdgPopupId>>,
    },
    InteractiveResizeConfigure {
        xdg_toplevel: Resolved<XdgToplevelId>,
        width: i32,
        height: i32,
        resizing: bool,
    },
    /// A throttled resize configure was skipped while the window was busy, and
    /// the window has now committed. Work out the newest size and send it.
    FlushDeferredResizeConfigure {
        xdg_toplevel: Resolved<XdgToplevelId>,
    },
    Close,
    /// Flush coalesced outgoing Wayland events on the client socket.
    Flush,
    /// The client socket became writable after a non-blocking send hit `EAGAIN`.
    Writable(std::io::Result<PollCompleted>),
    /// Send capture `stopped`, `failed`, `closed`, or foreign-toplevel announcements queued for
    /// this client.
    DeliverCaptureEvents,
    IdleNotification {
        id: crate::protocol_generated::ExtIdleNotificationV1Id,
        notice: crate::wayland_objects::ext_idle_notification_v1::IdleNotice,
    },
    /// Resend the current dmabuf feedback table to one feedback object.
    SendDmabufFeedback {
        id: crate::protocol_generated::ZwpLinuxDmabufFeedbackV1Id,
    },
    /// `xdg_session_v1.replaced` for a session another client took over.
    SessionReplaced {
        session: Resolved<crate::protocol_generated::XdgSessionV1Id>,
    },
    /// `zwp_keyboard_shortcuts_inhibitor_v1.active` / `.inactive` after a user toggle.
    ShortcutsInhibitorState {
        inhibitor: Resolved<crate::protocol_generated::ZwpKeyboardShortcutsInhibitorV1Id>,
        active: bool,
    },
    /// `zxdg_imported_v1/v2.destroyed`: the export behind the import is gone,
    /// or its handle named no export.
    XdgImportedDestroyed {
        imported: crate::wayland_objects::xdg_foreign::ImportedRef,
    },
    DrmLeaseDeviceSync {
        device: Resolved<WpDrmLeaseDeviceV1Id>,
        added: Vec<crate::drm::lease::LeaseableConnector>,
        removed: Vec<crate::kms::ConnectorId>,
    },
    DrmLeaseFinished {
        lease: Resolved<WpDrmLeaseV1Id>,
    },
}

impl ModelAction for ClientAction {
    fn phase(&self) -> usize {
        match self {
            Self::ReconfigureToplevelsForRoots { .. }
            | Self::ReconcileLayout { .. }
            | Self::FlushCommitQueues
            | Self::FlushDeferredResizeConfigure { .. } => Phase::Layout as usize,
            Self::Flush => Phase::Flush as usize,
            _ => Phase::EventHandling as usize,
        }
    }

    fn coalesce(&self) -> bool {
        matches!(self, Self::FlushCommitQueues | Self::Flush | Self::RefreshSurfaceOutputs)
    }
}

#[derive(Debug)]
pub enum DataControlSourceEvent {
    Send { mime_type: String, fd: Rc<OwnedFd> },
    Cancelled,
}

#[derive(Debug)]
pub enum ExtDataControlSourceEvent {
    Send { mime_type: String, fd: Rc<OwnedFd> },
    Cancelled,
}

#[derive(Debug)]
pub enum PrimarySelectionSourceEvent {
    Send { mime_type: String, fd: Rc<OwnedFd> },
    Cancelled,
}

pub enum DataSourceClientEvent {
    Target(Option<String>),
    Send { mime_type: String, fd: Rc<OwnedFd> },
    Cancelled,
    DndDropPerformed,
    DndFinished,
    Action { dnd_action: u32 },
}

impl Client {
    fn new(client_id: ClientId, fd: OwnedFd, origin: ClientOrigin) -> Self {
        Self {
            id: client_id,
            fd,
            dead: Rc::default(),
            outbox: Rc::default(),
            poll_out_op_id: None,
            #[cfg(test)]
            dummy_fd: false,
            xwayland: origin.xwayland,
            pid_override: origin.pid,
            reader_id: None,
            objects: BTreeMap::default(),
            info: None,
            pending_fds: VecDeque::new(),
            next_server_id: MIN_SERVER_ID,
            last_xwayland_serial: 0,
            wire_scale: WireScale::ONE,
            security_context: None,
            objects_by_type: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_tests(client_id: ClientId) -> Self {
        let fd = std::fs::File::open("/dev/null").unwrap().into();
        let mut client = Self::new(client_id, fd, ClientOrigin { xwayland: false, pid: None });
        client.dummy_fd = true;
        client
    }

    #[cfg(test)]
    pub(crate) fn new_xwayland_for_tests(client_id: ClientId) -> Self {
        let fd = std::fs::File::open("/dev/null").unwrap().into();
        let mut client = Self::new(client_id, fd, ClientOrigin { xwayland: true, pid: None });
        client.dummy_fd = true;
        client
    }

    fn is_dummy_fd(&self) -> bool {
        #[cfg(test)]
        {
            self.dummy_fd
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    pub fn is_xwayland(&self) -> bool {
        self.xwayland
    }

    /// Mark a freshly built client as sandboxed. Called before its model starts.
    pub(crate) fn with_security_context(mut self, metadata: Rc<SecurityContextMetadata>) -> Self {
        self.security_context = Some(metadata);
        self
    }

    pub(crate) fn security_context(&self) -> Option<&Rc<SecurityContextMetadata>> {
        self.security_context.as_ref()
    }

    pub(crate) fn global_class(&self) -> ClientClass {
        ClientClass {
            xwayland: self.xwayland,
            sandboxed: self.security_context.is_some(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_sandboxed_for_tests(
        client_id: ClientId,
        metadata: SecurityContextMetadata,
    ) -> Self {
        Self::new_for_tests(client_id).with_security_context(Rc::new(metadata))
    }

    /// The scale of the Xwayland wire for this client. `ONE` for normal clients.
    pub fn wire_scale(&self) -> WireScale {
        self.wire_scale
    }

    #[cfg(test)]
    pub(crate) fn set_wire_scale_for_tests(&mut self, scale: WireScale) {
        self.wire_scale = scale;
    }

    /// Store a new wire scale on the client and on the dispatcher that sends its
    /// events in this `process` call.
    fn apply_wire_scale(&mut self, dispatcher: &mut ClientDispatcher<'_>, scale: WireScale) {
        self.wire_scale = scale;
        dispatcher.wire_scale = scale;
    }

    /// Apply a wire scale that really changed: store it, resend every bound
    /// output, recompute on-screen surfaces from their raw wire inputs, and ask
    /// the X window manager to reconfigure and refresh DPI and cursor hints.
    fn apply_changed_wire_scale(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher<'_>,
        scale: WireScale,
    ) {
        if self.wire_scale == scale {
            return;
        }
        self.apply_wire_scale(dispatcher, scale);
        let output_ids = state
            .outputs
            .iter()
            .map(|(output_id, _)| output_id)
            .collect::<Vec<_>>();
        for output_id in output_ids {
            self.handle_output_state_changed(state, dispatcher, output_id);
        }
        self.refresh_surface_outputs(state, dispatcher);
        self.recompute_wire_scaled_surfaces(state, dispatcher);
        dispatcher.dispatch(crate::xwayland::XwaylandAction::Reconfigure);
        dispatcher.dispatch(crate::xwayland::XwaylandAction::RefreshHints);
    }

    /// Recompute each of this client's on-screen surfaces for the scale just
    /// stored, then mark root geometry dirty and ask the covered outputs to draw.
    fn recompute_wire_scaled_surfaces(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher<'_>,
    ) {
        let scale = dispatcher.wire_scale();
        let surfaces = self
            .iter_resolved_of::<WlSurfaceId>(state)
            .collect::<Vec<_>>();
        for surface_id in surfaces {
            let changed = surface_id
                .try_ref_mut(state)
                .is_some_and(|surface| surface.recompute_for_wire_scale(scale));
            if !changed {
                continue;
            }
            let root = state
                .root_surface_for_surface(surface_id)
                .unwrap_or(surface_id);
            state.mark_root_geometry_dirty(root);
            if let Some(bounds) = state.surface_scene_bounds(surface_id) {
                crate::drm::request_outputs_for_rect(state, bounds, dispatcher);
            }
        }
    }

    pub fn client_id(&self) -> ClientId {
        self.id
    }

    pub(crate) fn last_xwayland_serial(&self) -> u64 {
        self.last_xwayland_serial
    }

    pub(crate) fn set_last_xwayland_serial(&mut self, serial: u64) {
        self.last_xwayland_serial = serial;
    }

    /// Send `wl_display.error` for `object_id` with a protocol error `code`, then disconnect the client.
    pub fn protocol_violation_disconnect(
        &mut self,
        dispatcher: &mut ClientDispatcher,
        object_id: WaylandId,
        code: u32,
        message: impl AsRef<str>,
    ) {
        dispatcher.send_wl_display_error(object_id, code, message.as_ref());
    }

    /// Send `wl_display.error` for `object_id`. The error is fatal: the client is
    /// disconnected, like with [`Self::protocol_violation_disconnect`].
    pub fn send_protocol_error(
        &self,
        dispatcher: &mut ClientDispatcher,
        object_id: WaylandId,
        code: u32,
        message: impl AsRef<str>,
    ) {
        dispatcher.send_wl_display_error(object_id, code, message.as_ref());
    }

    fn read_process_info(&mut self) {
        let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = std::mem::size_of::<libc::ucred>() as u32;
        let result = unsafe {
            getsockopt(
                self.fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut _ as *mut _,
                &mut len as *mut _,
            )
        };
        if result == -1 {
            let e = std::io::Error::last_os_error();
            log::error!("Unable to `getsockopt` of new client: {:?}", e);
            return;
        }
        if let Some(pid) = self.pid_override {
            cred.pid = pid;
        }
        let command = match std::fs::read(format!("/proc/{}/cmdline", cred.pid)) {
            Ok(cmdline) if !cmdline.is_empty() => {
                let argv = cmdline
                    .split(|byte| *byte == 0)
                    .filter(|arg| !arg.is_empty())
                    .map(String::from_utf8_lossy)
                    .map(|arg| arg.into_owned())
                    .collect::<Vec<_>>();
                if argv.is_empty() {
                    None
                } else {
                    Some(argv.join(" "))
                }
            }
            Ok(_) | Err(_) => match std::fs::read(format!("/proc/{}/comm", cred.pid)) {
                Ok(comm) => Some(String::from_utf8_lossy(&comm).trim().to_string()),
                Err(e) => {
                    log::error!("Unable to read process name of new client: {:?}", e);
                    None
                }
            },
        };
        let Some(command) = command else {
            return;
        };
        let command = Rc::from(command);

        self.info = Some(Rc::new(ProcessInfo { command, cred }))
    }

    pub fn ref_object_mut<'a, K>(&self, id: K, state: &'a mut State) -> &'a mut K::Object
    where
        K: IdToObject,
    {
        let id: WaylandId = id.into();
        let obj_id = self.objects[&id].object_id;
        state.objects[obj_id].downcast_mut().unwrap()
    }

    pub fn ref_object<'a, K>(&self, id: K, state: &'a State) -> &'a K::Object
    where
        K: IdToObject,
    {
        let id: WaylandId = id.into();
        let obj_id = self.objects[&id].object_id;
        state.objects[obj_id].downcast_ref().unwrap()
    }

    /// Resolve a client-visible Wayland id to a live compositor object of the
    /// expected interface type.
    pub fn resolve<K>(&self, id: K, state: &State) -> Option<Resolved<K>>
    where
        K: IdToObject,
    {
        let wayland_id: WaylandId = id.into();
        let entry = self.objects.get(&wayland_id)?;
        (entry.type_id == TypeId::of::<K::Object>() && state.objects.contains(entry.object_id))
            .then_some(Resolved {
                client_id: self.id,
                wayland_id: id,
                object_id: entry.object_id,
            })
    }

    pub fn resolve_or_disconnect<K>(
        &mut self,
        id: K,
        state: &State,
        dispatcher: &mut ClientDispatcher,
    ) -> Result<Resolved<K>, AbortRequest>
    where
        K: IdToObject,
        K::Object: Constants,
    {
        let Some(resolved) = self.resolve(id, state) else {
            let requester_object_id = dispatcher
                .requester_object_id
                .expect("missing requester object id");
            self.protocol_violation_disconnect(
                dispatcher,
                requester_object_id,
                wl_display::Error::InvalidObject as u32,
                format!("requires a live {}", K::Object::INTERFACE_NAME),
            );
            return Err(AbortRequest::InvalidObject);
        };
        Ok(resolved)
    }

    /// Resolve a client-visible Wayland id to our internal `ObjectId` if the id
    /// is still live in both the per-client object map and `State::objects`.
    ///
    /// This is useful for request validation paths where we must distinguish
    /// "the client sent an unknown/deleted object id" from "the id exists but is
    /// the wrong interface", without panicking on a typed downcast.
    pub fn try_object_id<K>(&self, id: K, state: &State) -> Option<ObjectId>
    where
        K: Into<WaylandId>,
    {
        let id: WaylandId = id.into();
        let object_id = self.objects.get(&id)?.object_id;
        state.objects.contains(object_id).then_some(object_id)
    }

    /// Deprecated: Use `iter_resolved_of()` instead.
    fn iter_object_ids_of<'a, T: Object>(
        &'a self,
        state: &'a State,
    ) -> impl Iterator<Item = ObjectId> + 'a {
        self.ids_of_type(TypeId::of::<T>())
            .filter_map(move |wayland_id| {
                let object_id = self.objects.get(&wayland_id)?.object_id;
                state.objects.contains(object_id).then_some(object_id)
            })
    }

    /// Wayland ids of this client's objects of `type_id`, in wayland-id order, live or not.
    fn ids_of_type(&self, type_id: TypeId) -> impl Iterator<Item = WaylandId> + '_ {
        self.objects_by_type
            .get(&type_id)
            .into_iter()
            .flatten()
            .copied()
    }

    /// The only way to add to `objects`: keeps `objects_by_type` in sync.
    fn add_object_entry(&mut self, wayland_id: WaylandId, entry: ClientObjectEntry) {
        let type_id = entry.type_id;
        let old = self.objects.insert(wayland_id, entry);
        debug_assert!(
            old.is_none(),
            "duplicate wayland id {wayland_id:?} inserted for client {:?}",
            self.id
        );
        if let Some(old) = old {
            self.unindex_object(wayland_id, old.type_id);
        }
        self.objects_by_type
            .entry(type_id)
            .or_default()
            .insert(wayland_id);
        self.debug_check_type_index();
    }

    /// The only way to remove from `objects`: keeps `objects_by_type` in sync.
    fn remove_object_entry(&mut self, wayland_id: WaylandId) -> Option<ClientObjectEntry> {
        let entry = self.objects.remove(&wayland_id)?;
        self.unindex_object(wayland_id, entry.type_id);
        self.debug_check_type_index();
        Some(entry)
    }

    fn unindex_object(&mut self, wayland_id: WaylandId, type_id: TypeId) {
        if let Some(set) = self.objects_by_type.get_mut(&type_id) {
            set.remove(&wayland_id);
            if set.is_empty() {
                self.objects_by_type.remove(&type_id);
            }
        }
    }

    /// Cheap check that the index and the table agree (sizes only, in debug builds); the full
    /// check is `assert_type_index_consistent`.
    fn debug_check_type_index(&self) {
        debug_assert_eq!(
            self.objects_by_type
                .values()
                .map(BTreeSet::len)
                .sum::<usize>(),
            self.objects.len(),
            "objects_by_type out of sync with objects",
        );
    }

    #[cfg(test)]
    pub(crate) fn assert_type_index_consistent(&self) {
        let mut expected: BTreeMap<TypeId, BTreeSet<WaylandId>> = BTreeMap::new();
        for (wayland_id, entry) in &self.objects {
            expected
                .entry(entry.type_id)
                .or_default()
                .insert(*wayland_id);
        }
        assert_eq!(expected, self.objects_by_type);
    }

    fn iter_resolved_of<'a, K>(&'a self, state: &'a State) -> impl Iterator<Item = Resolved<K>> + 'a
    where
        K: IdToObject,
    {
        self.ids_of_type(TypeId::of::<K::Object>())
            .filter_map(move |wayland_id| {
                let object_id = self.objects.get(&wayland_id)?.object_id;
                state.objects.contains(object_id).then_some(Resolved::new(
                    self.id,
                    K::from(wayland_id),
                    object_id,
                ))
            })
    }

    /// Live objects of `K`'s interface this client holds, inert or not.
    pub(crate) fn count_objects_of<K>(&self, state: &State) -> usize
    where
        K: IdToObject,
    {
        self.iter_resolved_of::<K>(state).count()
    }

    /// Return whether a client-visible Wayland id currently refers to a live
    /// object of the expected interface type `K::Object`.
    ///
    /// This is intentionally stricter than `contains_object()`: it checks both
    /// liveness and the concrete object type, which lets protocol handlers reject
    /// malformed ids with a protocol error instead of panicking in `get_object()`.
    pub fn object_is<K>(&self, id: K, state: &State) -> bool
    where
        K: IdToObject,
    {
        self.resolve(id, state).is_some()
    }

    pub fn object_id<K>(&self, id: K) -> ObjectId
    where
        K: Into<WaylandId>,
    {
        let id: WaylandId = id.into();
        self.objects[&id].object_id
    }

    pub fn object_id_for_wayland<K: Into<WaylandId>>(&self, id: K) -> Option<ObjectId> {
        self.objects.get(&id.into()).map(|entry| entry.object_id)
    }

    pub fn allocate_server_object_id<I>(&mut self) -> I
    where
        I: From<u32>,
    {
        loop {
            let next = self.next_server_id;
            self.next_server_id = self
                .next_server_id
                .checked_add(1)
                .expect("per-client server object id space exhausted");

            let wayland_id = WaylandId::from(next);
            if self.objects.contains_key(&wayland_id) {
                continue;
            }

            return I::from(next);
        }
    }

    pub fn insert_object<'a, O: WaylandObject>(
        &mut self,
        state: &'a mut State,
        object: O,
    ) -> (Resolved<O::Id>, &'a mut O) {
        let wayland_id = object.wayland_id();
        let object_id = state.insert_object(object);
        self.add_object_entry(
            wayland_id,
            ClientObjectEntry {
                type_id: TypeId::of::<O>(),
                object_id,
                on_fn: dispatch_wayland_on::<O>,
                disconnect_fn: dispatch_wayland_disconnect::<O>,
            },
        );
        let object: &mut O = state.objects[object_id].downcast_mut::<O>().unwrap();
        let id = O::Id::from(wayland_id);
        (Resolved::new(self.client_id(), id, object_id), object)
    }

    pub fn contains_object<K>(&self, id: K, state: &State) -> bool
    where
        K: IdToObject,
    {
        let id: WaylandId = id.into();
        let Some(obj_id) = self.objects.get(&id).map(|entry| entry.object_id) else {
            return false;
        };
        state.objects.contains(obj_id)
    }

    pub fn delete_id(
        &mut self,
        wl_display: &WlDisplay,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        id: WaylandId,
    ) {
        if is_server_side_removal_of_server_id(id, dispatcher.requester_object_id()) {
            log::warn!(
                "removing server-allocated object {id:?} of client {:?} outside its own request; \
                 the client still holds it and its next request on it will be a fatal error",
                self.id,
            );
        }
        let entry = self.remove_object_entry(id).unwrap();
        state.remove_object(entry.object_id);
        // `delete_id` exists so the client can reuse *client-allocated* ids. Server-created
        // objects (ids from MIN_SERVER_ID up) are never announced with it: libwayland's
        // client drops its map entry when the proxy is destroyed, so a later delete_id
        // references an unknown id, which some clients (Firefox) treat as fatal.
        if u32::from(id) < MIN_SERVER_ID {
            wl_display.send_event(wl_display::Event::DeleteId { id: id.into() }, dispatcher);
        }
    }

    pub(crate) fn dismiss_popup_ids(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        popups: Vec<Resolved<XdgPopupId>>,
        detached_parent_layer_surface_id: Option<ZwlrLayerSurfaceV1Id>,
    ) {
        for popup in popups.into_iter().rev() {
            if !popup.exists(state) {
                continue;
            }

            let xdg_surface_id = popup.rref(state).xdg_surface();
            let nested_popups: Vec<_> = if xdg_surface_id.exists(state) {
                xdg_surface_id
                    .rref(state)
                    .popup_children()
                    .iter()
                    .copied()
                    .filter(|child| child.exists(state))
                    .collect()
            } else {
                Vec::new()
            };
            if !nested_popups.is_empty() {
                self.dismiss_popup_ids(state, dispatcher, nested_popups, None);
            }
            if !popup.exists(state) {
                continue;
            }

            crate::seat::remove_popup_grab(state, dispatcher, popup, None);

            let (xdg_surface_id, parent_surface_id, parent_layer_surface) = {
                let popup = popup.rref(state);
                (popup.xdg_surface(), popup.parent_surface(), popup.parent_layer_surface())
            };

            if let Some(parent_surface_id) = parent_surface_id {
                if parent_surface_id.exists(state) {
                    parent_surface_id.ref_mut(state).remove_popup_child(popup);
                }
            }
            if let Some(parent_layer_surface) = parent_layer_surface {
                if Some(parent_layer_surface.wayland_id()) != detached_parent_layer_surface_id
                    && parent_layer_surface.exists(state)
                {
                    parent_layer_surface
                        .ref_mut(state)
                        .remove_popup_child(popup);
                }
            }

            if xdg_surface_id.exists(state) {
                let wl_surface = {
                    let xdg_surface = xdg_surface_id.rref(state);
                    xdg_surface.wl_surface()
                };
                if wl_surface.exists(state) && self.contains_object(wl_surface.wayland_id(), state)
                {
                    wl_surface.force_unmap_for_role_dismissal(self, state, dispatcher);
                }
            }

            popup.ref_mut(state).parent_destroyed();
            popup.ref_mut(state).dismiss(dispatcher);
        }
    }

    /// Scale 1 keeps the `f32` bits. Any other scale multiplies exactly.
    fn wire_coord(scale: WireScale, value: f32) -> f32 {
        if scale.is_one() {
            value
        } else {
            scale.to_wire_f64(f64::from(value)) as f32
        }
    }

    fn wire_point(scale: WireScale, x: f32, y: f32) -> (f32, f32) {
        (Self::wire_coord(scale, x), Self::wire_coord(scale, y))
    }

    /// Continuous axis distance is multiplied. Wheel steps (`axis_discrete` and
    /// `axis_value120`) stay in hardware units.
    fn wire_scroll_frame(
        scale: WireScale,
        mut frame: crate::seat::PointerScrollFrame,
    ) -> crate::seat::PointerScrollFrame {
        if scale.is_one() {
            return frame;
        }
        frame.vertical = frame
            .vertical
            .map(|change| Self::wire_axis_change(scale, change));
        frame.horizontal = frame
            .horizontal
            .map(|change| Self::wire_axis_change(scale, change));
        frame
    }

    fn wire_axis_change(
        scale: WireScale,
        change: crate::seat::PointerAxisChange,
    ) -> crate::seat::PointerAxisChange {
        match change {
            crate::seat::PointerAxisChange::Scroll {
                value,
                discrete,
                value120,
                relative_direction,
            } => crate::seat::PointerAxisChange::Scroll {
                value: Self::wire_coord(scale, value),
                discrete,
                value120,
                relative_direction,
            },
            stop @ crate::seat::PointerAxisChange::Stop => stop,
        }
    }

    fn handle_seat_event(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
        event: SeatClientEvent,
    ) {
        if state.seats.get(seat).is_none() {
            return;
        }
        if crate::logger::ENABLE_NOISY_LOG {
            log::debug!("client {:?} seat event {:?}", self.id, event);
        }
        // Surface-local pointer values are logical. A wire-scaled client
        // receives them multiplied by S: positions, relative motion and gesture
        // deltas. Pinch scale and rotation are unitless. wl_touch is not
        // advertised; tablet does not exist. wp_pointer_warp_v1 coordinates are
        // converted from wire to logical before they reach the seat.
        let scale = dispatcher.wire_scale();
        match event {
            SeatClientEvent::PointerEnter { serial, surface, x, y } => {
                let (x, y) = Self::wire_point(scale, x, y);
                for pointer in state.seats[seat].pointer_resources(self.id) {
                    if !pointer.exists(state) {
                        continue;
                    }
                    state.seats[seat].record_client_serial(self.id, serial);
                    pointer
                        .ref_mut(state)
                        .send_enter(serial, surface, x, y, dispatcher);
                }
            }
            SeatClientEvent::PointerLeave { serial, surface } => {
                if surface.exists(state) {
                    for pointer in state.seats[seat].pointer_resources(self.id) {
                        if !pointer.exists(state) {
                            continue;
                        }
                        state.seats[seat].record_client_serial(self.id, serial);
                        pointer
                            .ref_mut(state)
                            .send_leave(serial, surface, dispatcher);
                    }
                }
            }
            SeatClientEvent::PointerMotion { time, x, y } => {
                let (x, y) = Self::wire_point(scale, x, y);
                for pointer in state.seats[seat].pointer_resources(self.id) {
                    if !pointer.exists(state) {
                        continue;
                    }
                    crate::input::timestamps::send_pointer_timestamps(
                        state, seat, pointer, time, dispatcher,
                    );
                    pointer
                        .ref_mut(state)
                        .send_motion(time.msec(), x, y, dispatcher);
                }
            }
            SeatClientEvent::PointerWarp { time, x, y } => {
                let (x, y) = Self::wire_point(scale, x, y);
                for pointer in state.seats[seat].pointer_resources(self.id) {
                    if !pointer.exists(state) {
                        continue;
                    }
                    if pointer.rref(state).version() >= wl_pointer::WARP_SINCE {
                        // `warp` carries no time, so it gets no timestamp.
                        pointer.rref(state).send_warp(x, y, dispatcher);
                    } else {
                        crate::input::timestamps::send_pointer_timestamps(
                            state, seat, pointer, time, dispatcher,
                        );
                        pointer
                            .rref(state)
                            .send_motion(time.msec(), x, y, dispatcher);
                    }
                }
            }
            SeatClientEvent::PointerButton { serial, time, button, state: button_state } => {
                for pointer in state.seats[seat].pointer_resources(self.id) {
                    if !pointer.exists(state) {
                        continue;
                    }
                    state.seats[seat].record_client_serial(self.id, serial);
                    crate::input::timestamps::send_pointer_timestamps(
                        state, seat, pointer, time, dispatcher,
                    );
                    pointer.ref_mut(state).send_button(
                        serial,
                        time.msec(),
                        button,
                        button_state,
                        dispatcher,
                    );
                }
            }
            SeatClientEvent::PointerLockLocked { lock } => {
                if let Some(lock) = lock.try_ref(state) {
                    lock.send_locked(dispatcher);
                }
            }
            SeatClientEvent::PointerLockUnlocked { lock } => {
                if let Some(lock) = lock.try_ref(state) {
                    lock.send_unlocked(dispatcher);
                }
            }
            SeatClientEvent::PointerConfineConfined { confine } => {
                if let Some(confine) = confine.try_ref(state) {
                    confine.send_confined(dispatcher);
                }
            }
            SeatClientEvent::PointerConfineUnconfined { confine } => {
                if let Some(confine) = confine.try_ref(state) {
                    confine.send_unconfined(dispatcher);
                }
            }
            SeatClientEvent::PointerFrame => {
                for pointer in state.seats[seat].pointer_resources(self.id) {
                    if !pointer.exists(state) {
                        continue;
                    }
                    pointer.ref_mut(state).send_frame(dispatcher);
                }
            }
            SeatClientEvent::RelativePointerMotion {
                utime_hi,
                utime_lo,
                dx,
                dy,
                dx_unaccel,
                dy_unaccel,
            } => {
                let (dx, dy) = Self::wire_point(scale, dx, dy);
                let (dx_unaccel, dy_unaccel) = Self::wire_point(scale, dx_unaccel, dy_unaccel);
                for relative in state.seats[seat].relative_pointers_for_client(self.id) {
                    if !relative.exists(state) {
                        continue;
                    }
                    relative.ref_mut(state).send_relative_motion(
                        utime_hi, utime_lo, dx, dy, dx_unaccel, dy_unaccel, dispatcher,
                    );
                }
            }
            SeatClientEvent::PointerGestureBegin { kind, serial, time, surface, fingers } => {
                if surface.exists(state) {
                    let gestures = state.seats[seat].pointer_gestures_for_client(self.id, kind);
                    if !gestures.is_empty() {
                        state.seats[seat].record_client_serial(self.id, serial);
                    }
                    for gesture in gestures {
                        gesture.send_begin(state, serial, time, surface, fingers, dispatcher);
                    }
                }
            }
            SeatClientEvent::PointerGestureSwipeUpdate { time, dx, dy } => {
                let (dx, dy) = Self::wire_point(scale, dx, dy);
                for gesture in state.seats[seat].pointer_gestures_for_client(
                    self.id,
                    crate::input::gesture::PointerGestureKind::Swipe,
                ) {
                    if let crate::input::gesture::PointerGestureResource::Swipe(swipe) = gesture {
                        if let Some(swipe) = swipe.try_ref(state) {
                            swipe.send_update(time, dx, dy, dispatcher);
                        }
                    }
                }
            }
            SeatClientEvent::PointerGesturePinchUpdate {
                time,
                dx,
                dy,
                scale: pinch_scale,
                rotation,
            } => {
                let (dx, dy) = Self::wire_point(scale, dx, dy);
                for gesture in state.seats[seat].pointer_gestures_for_client(
                    self.id,
                    crate::input::gesture::PointerGestureKind::Pinch,
                ) {
                    if let crate::input::gesture::PointerGestureResource::Pinch(pinch) = gesture {
                        if let Some(pinch) = pinch.try_ref(state) {
                            pinch.send_update(time, dx, dy, pinch_scale, rotation, dispatcher);
                        }
                    }
                }
            }
            SeatClientEvent::PointerGestureEnd { kind, serial, time, cancelled } => {
                let gestures = state.seats[seat].pointer_gestures_for_client(self.id, kind);
                if !gestures.is_empty() {
                    state.seats[seat].record_client_serial(self.id, serial);
                }
                for gesture in gestures {
                    gesture.send_end(state, serial, time, cancelled, dispatcher);
                }
            }
            SeatClientEvent::PointerScroll(frame) => {
                let frame = Self::wire_scroll_frame(scale, frame);
                for pointer in state.seats[seat].pointer_resources(self.id) {
                    if !pointer.exists(state) {
                        continue;
                    }
                    let version = pointer.rref(state).version();
                    for event in crate::seat::pointer_scroll_protocol_events(version, &frame) {
                        if matches!(
                            event,
                            crate::seat::PointerScrollWireEvent::Axis { .. }
                                | crate::seat::PointerScrollWireEvent::Stop { .. }
                        ) {
                            crate::input::timestamps::send_pointer_timestamps(
                                state, seat, pointer, frame.time, dispatcher,
                            );
                        }
                        pointer
                            .rref(state)
                            .send_scroll_wire_event(event, dispatcher);
                    }
                }
            }
            SeatClientEvent::KeyboardEnter { serial, surface, keys } => {
                for keyboard in state.seats[seat].keyboard_resources(self.id) {
                    if !keyboard.exists(state) {
                        continue;
                    }
                    state.seats[seat].record_client_serial(self.id, serial);
                    keyboard
                        .ref_mut(state)
                        .send_enter(serial, surface, keys.clone(), dispatcher);
                }
            }
            SeatClientEvent::KeyboardLeave { serial, surface } => {
                if surface.exists(state) {
                    for keyboard in state.seats[seat].keyboard_resources(self.id) {
                        if !keyboard.exists(state) {
                            continue;
                        }
                        state.seats[seat].record_client_serial(self.id, serial);
                        keyboard
                            .ref_mut(state)
                            .send_leave(serial, surface, dispatcher);
                    }
                }
            }
            SeatClientEvent::KeyboardKey { serial, time, key, state: key_state } => {
                for keyboard in state.seats[seat].keyboard_resources(self.id) {
                    if !keyboard.exists(state) {
                        continue;
                    }
                    state.seats[seat].record_client_serial(self.id, serial);
                    crate::input::timestamps::send_keyboard_timestamps(
                        state, seat, keyboard, time, dispatcher,
                    );
                    keyboard.ref_mut(state).send_key(
                        serial,
                        time.msec(),
                        key,
                        key_state,
                        dispatcher,
                    );
                }
            }
            SeatClientEvent::KeyboardKeymap {
                serial,
                surface,
                keymap,
                keys,
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            } => {
                let held = !keys.0.is_empty() && surface.exists(state);
                for keyboard in state.seats[seat].keyboard_resources(self.id) {
                    if !keyboard.exists(state) {
                        continue;
                    }
                    state.seats[seat].record_client_serial(self.id, serial);
                    let keyboard = keyboard.ref_mut(state);
                    if held {
                        keyboard.send_leave(serial, surface, dispatcher);
                    }
                    keyboard.send_keymap_blob(&keymap, dispatcher);
                    if held {
                        keyboard.send_enter(serial, surface, keys.clone(), dispatcher);
                    }
                    keyboard.send_modifiers(
                        serial,
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        group,
                        dispatcher,
                    );
                }
            }
            SeatClientEvent::KeyboardModifiers {
                serial,
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            } => {
                for keyboard in state.seats[seat].keyboard_resources(self.id) {
                    if !keyboard.exists(state) {
                        continue;
                    }
                    state.seats[seat].record_client_serial(self.id, serial);
                    keyboard.ref_mut(state).send_modifiers(
                        serial,
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        group,
                        dispatcher,
                    );
                }
            }
        }
    }

    /// Detach a drag offer from the drag and its source without removing the
    /// Wayland object. Offers have server-allocated ids, so the client is never
    /// told about a removal (no `delete_id`); requests it already sent, or sends
    /// before it handles `leave`, must still find the object. The object is
    /// removed when the client sends `wl_data_offer.destroy`.
    pub(crate) fn detach_drag_offer(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        offer: Resolved<WlDataOfferId>,
    ) {
        if offer.client_id() != self.id {
            return;
        }
        if !offer.exists(state) {
            return;
        }
        let source = {
            let Some(offer_obj) = offer.try_ref(state) else {
                return;
            };
            if offer_obj.is_detached() {
                return;
            }
            offer_obj.source_object_id()
        };
        if let Some(source) = source {
            state.unregister_data_offer_for_source(source, offer);
        }
        offer.before_destroy(self.id, state, dispatcher);
        if let Some(offer_obj) = offer.try_ref_mut(state) {
            offer_obj.mark_detached();
        }
    }

    fn create_data_offer_for_device(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
        device_id: crate::protocol_generated::WlDataDeviceId,
        source: Resolved<WlDataSourceId>,
        role: DataOfferRole,
    ) -> Option<Resolved<WlDataOfferId>> {
        if !self.contains_object(device_id, state) {
            return None;
        }
        let (device_version, previous_chosen_action) = {
            let device = self.ref_object(device_id, state);
            (
                device.version(),
                state.seats[seat]
                    .active_drag()
                    .map(|drag| drag.negotiation.chosen_action)
                    .unwrap_or(0),
            )
        };
        let mime_types = SelectionSourceState::WlData(source).mime_types(state)?;
        let source_actions = source.try_ref(state)?.effective_dnd_actions();
        let chosen_action = if role == DataOfferRole::Drag
            && device_version < wl_data_offer::SOURCE_ACTIONS_SINCE
        {
            if previous_chosen_action != 0 {
                previous_chosen_action
            } else if source_actions & DndAction::Copy as u32 != 0 {
                DndAction::Copy as u32
            } else {
                0
            }
        } else {
            previous_chosen_action
        };

        let offer_id = self.allocate_server_object_id::<WlDataOfferId>();
        let offer = WlDataOffer::new(offer_id, device_version, role, Some(source));
        let (resolved_offer, _) = self.insert_object(state, offer);
        state.register_data_offer_for_source(source.object_id(), resolved_offer);
        {
            let device = self.ref_object(device_id, state);
            device.send_data_offer(resolved_offer, dispatcher);
        }
        for mime_type in mime_types {
            let offer = self.ref_object(offer_id, state);
            offer.send_offer(mime_type, dispatcher);
        }
        if role == DataOfferRole::Drag && device_version >= wl_data_offer::SOURCE_ACTIONS_SINCE {
            let offer = self.ref_object_mut(offer_id, state);
            offer.send_source_actions(source_actions, dispatcher);
            if chosen_action != 0 {
                offer.send_action(chosen_action, dispatcher);
            }
        }
        Some(resolved_offer)
    }

    fn refresh_data_device_selection(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
    ) {
        if state.seats.get(seat).is_none() {
            return;
        }
        let has_keyboard_focus = state.seats[seat]
            .keyboard_focus()
            .is_some_and(|focus| focus.client_id() == self.id);
        let selection_source = has_keyboard_focus
            .then(|| state.seats[seat].selection_source())
            .flatten();

        for data_device in state.seats[seat].data_device_resources(self.id) {
            if !data_device.exists(state) {
                continue;
            }

            let previous_offer = {
                let data_device = data_device.ref_mut(state);
                data_device.take_selection_offer()
            };
            if let Some(previous_offer) = previous_offer {
                previous_offer.make_selection_offer_inert(state);
            }

            let next_offer = selection_source.and_then(|selection| {
                self.create_selection_data_offer(
                    state,
                    dispatcher,
                    data_device.wayland_id(),
                    selection,
                )
            });

            let data_device = data_device.ref_mut(state);
            data_device.set_selection_offer(next_offer);
            data_device.send_selection(next_offer, dispatcher);
        }
    }

    fn create_selection_data_offer(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        device_id: crate::protocol_generated::WlDataDeviceId,
        selection: SelectionSourceState,
    ) -> Option<Resolved<WlDataOfferId>> {
        if !self.contains_object(device_id, state) {
            return None;
        }
        let device_version = self.ref_object(device_id, state).version();
        let mime_types = selection.mime_types(state)?;
        let offer_id = self.allocate_server_object_id::<WlDataOfferId>();
        let offer = WlDataOffer::from_selection(offer_id, device_version, selection);
        let (resolved_offer, _) = self.insert_object(state, offer);
        state.register_data_offer_for_source(selection.object_id(), resolved_offer);
        {
            let device = self.ref_object(device_id, state);
            device.send_data_offer(resolved_offer, dispatcher);
        }
        for mime_type in mime_types {
            self.ref_object(offer_id, state)
                .send_offer(mime_type, dispatcher);
        }
        Some(resolved_offer)
    }

    fn refresh_data_control_selection(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
    ) {
        if state.seats.get(seat).is_none() {
            return;
        }
        let selection = state.seats[seat].selection_source();
        for device in state.seats[seat].data_control_devices(self.id) {
            if !device.exists(state) || device.rref(state).is_inert() {
                continue;
            }
            let previous_offer = device.ref_mut(state).take_selection_offer();
            if let Some(previous_offer) = previous_offer {
                inert_data_control_offer(previous_offer, state);
            }
            let next_offer = selection.and_then(|selection| {
                create_data_control_offer(self, state, dispatcher, device, selection)
            });
            let device = device.ref_mut(state);
            device.set_selection_offer(next_offer);
            device.send_selection(next_offer, dispatcher);
        }
    }

    fn refresh_data_control_primary_selection(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
    ) {
        if state.seats.get(seat).is_none() {
            return;
        }
        let selection = state.seats[seat].primary_selection_source();
        for device in state.seats[seat].data_control_devices(self.id) {
            if !device.exists(state) || device.rref(state).is_inert() {
                continue;
            }
            if device.rref(state).version()
                < crate::protocol_generated::zwlr_data_control_device_v1::PRIMARY_SELECTION_SINCE
            {
                continue;
            }
            let previous_offer = device.ref_mut(state).take_primary_offer();
            if let Some(previous_offer) = previous_offer {
                inert_data_control_offer(previous_offer, state);
            }
            let next_offer = selection.and_then(|selection| {
                create_data_control_primary_offer(self, state, dispatcher, device, selection)
            });
            let device = device.ref_mut(state);
            device.set_primary_offer(next_offer);
            device.send_primary_selection(next_offer, dispatcher);
        }
    }

    fn refresh_ext_data_control_selection(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
    ) {
        if state.seats.get(seat).is_none() {
            return;
        }
        let selection = state.seats[seat].selection_source();
        for device in state.seats[seat].ext_data_control_devices(self.id) {
            if !device.exists(state) || device.rref(state).is_inert() {
                continue;
            }
            let previous_offer = device.ref_mut(state).take_selection_offer();
            if let Some(previous_offer) = previous_offer {
                inert_ext_data_control_offer(previous_offer, state);
            }
            let next_offer = selection.and_then(|selection| {
                create_ext_data_control_offer(self, state, dispatcher, device, selection)
            });
            let device = device.ref_mut(state);
            device.set_selection_offer(next_offer);
            device.send_selection(next_offer, dispatcher);
        }
    }

    fn refresh_ext_data_control_primary_selection(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
    ) {
        if state.seats.get(seat).is_none() {
            return;
        }
        let selection = state.seats[seat].primary_selection_source();
        for device in state.seats[seat].ext_data_control_devices(self.id) {
            if !device.exists(state) || device.rref(state).is_inert() {
                continue;
            }
            let previous_offer = device.ref_mut(state).take_primary_offer();
            if let Some(previous_offer) = previous_offer {
                inert_ext_data_control_offer(previous_offer, state);
            }
            let next_offer = selection.and_then(|selection| {
                create_ext_data_control_primary_offer(self, state, dispatcher, device, selection)
            });
            let device = device.ref_mut(state);
            device.set_primary_offer(next_offer);
            device.send_primary_selection(next_offer, dispatcher);
        }
    }

    fn refresh_primary_selection(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
    ) {
        if state.seats.get(seat).is_none() {
            return;
        }
        let has_keyboard_focus = state.seats[seat]
            .keyboard_focus()
            .is_some_and(|focus| focus.client_id() == self.id);
        let selection = has_keyboard_focus
            .then(|| state.seats[seat].primary_selection_source())
            .flatten();

        for device in state.seats[seat].primary_selection_devices(self.id) {
            if !device.exists(state) {
                continue;
            }
            let previous_offer = device.ref_mut(state).take_selection_offer();
            if let Some(previous_offer) = previous_offer {
                inert_primary_selection_offer(previous_offer, state);
            }
            let next_offer = selection.and_then(|selection| {
                create_primary_selection_offer(self, state, dispatcher, device, selection)
            });
            let device = device.ref_mut(state);
            device.set_selection_offer(next_offer);
            device.send_selection(next_offer, dispatcher);
        }
    }

    fn handle_data_device_drag_enter(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
        serial: u32,
        surface: Resolved<WlSurfaceId>,
        x: f32,
        y: f32,
        source: Option<Resolved<WlDataSourceId>>,
    ) {
        if state.seats.get(seat).is_none() {
            return;
        }
        let has_legacy_device = state.seats[seat]
            .data_device_resources(self.id)
            .into_iter()
            .filter(|data_device| data_device.exists(state))
            .any(|data_device| {
                data_device.rref(state).version() < wl_data_offer::SOURCE_ACTIONS_SINCE
            });
        if has_legacy_device
            && state.seats[seat]
                .active_drag()
                .is_some_and(|drag| drag.negotiation.chosen_action == 0)
        {
            let source_actions = source
                .and_then(|source| {
                    source
                        .try_ref(state)
                        .map(|source| source.effective_dnd_actions())
                })
                .unwrap_or(0);
            if source_actions & DndAction::Copy as u32 != 0 {
                let _ = state.seats[seat]
                    .set_active_drag_chosen_action(self.id, DndAction::Copy as u32);
            }
        }
        for data_device in state.seats[seat].data_device_resources(self.id) {
            if !data_device.exists(state) {
                continue;
            }
            let device_version = data_device.rref(state).version();

            let previous_offer = {
                let data_device = data_device.ref_mut(state);
                data_device.take_drag_offer()
            };
            if let Some(previous_offer) = previous_offer {
                self.detach_drag_offer(state, dispatcher, previous_offer);
            }

            let offer = source.and_then(|source| {
                self.create_data_offer_for_device(
                    state,
                    dispatcher,
                    seat,
                    data_device.wayland_id(),
                    source,
                    DataOfferRole::Drag,
                )
            });
            if let Some(offer) = offer {
                let _ = state.seats[seat].register_active_drag_offer(
                    self.id,
                    offer,
                    device_version >= wl_data_offer::ACTION_SINCE,
                );
            }

            let data_device = data_device.ref_mut(state);
            data_device.set_drag_offer(offer);
            data_device.send_enter(serial, surface, x, y, offer, dispatcher);
        }
    }

    fn handle_data_device_drag_leave(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
    ) {
        if state.seats.get(seat).is_none() {
            return;
        }
        for data_device in state.seats[seat].data_device_resources(self.id) {
            if !data_device.exists(state) {
                continue;
            }
            let previous_offer = {
                let data_device = data_device.ref_mut(state);
                data_device.send_leave(dispatcher);
                data_device.take_drag_offer()
            };
            if let Some(previous_offer) = previous_offer {
                self.detach_drag_offer(state, dispatcher, previous_offer);
            }
        }
    }

    fn handle_data_device_drag_motion(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
        time: u32,
        x: f32,
        y: f32,
    ) {
        if state.seats.get(seat).is_none() {
            return;
        }
        for data_device in state.seats[seat].data_device_resources(self.id) {
            if !data_device.exists(state) {
                continue;
            }
            data_device.rref(state).send_motion(time, x, y, dispatcher);
        }
    }

    fn handle_data_device_drag_drop(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
    ) {
        if state.seats.get(seat).is_none() {
            return;
        }
        for data_device in state.seats[seat].data_device_resources(self.id) {
            if !data_device.exists(state) {
                continue;
            }
            data_device.rref(state).send_drop(dispatcher);
        }

        if let Some(drag) = state.seats[seat].active_drag() {
            if drag
                .target
                .is_some_and(|target| target.client_id() == self.id)
            {
                if let Some(source) = drag.source.resolved() {
                    if drag.negotiation.chosen_action == 0 {
                        return;
                    }
                    dispatcher.dispatch_to(
                        source.client_id(),
                        ClientAction::DataSourceEvent {
                            source,
                            event: DataSourceClientEvent::Action {
                                dnd_action: drag.negotiation.chosen_action,
                            },
                        },
                    );
                }
            }
        }
    }

    fn handle_data_control_source_event(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        source: Resolved<ZwlrDataControlSourceV1Id>,
        event: DataControlSourceEvent,
    ) {
        if !source.exists(state) {
            if let DataControlSourceEvent::Send { fd, .. } = event {
                drop(fd);
            }
            return;
        }
        let source = source.ref_mut(state);
        match event {
            DataControlSourceEvent::Send { mime_type, fd } => {
                source.send_send(mime_type, fd, dispatcher);
            }
            DataControlSourceEvent::Cancelled => source.send_cancelled(dispatcher),
        }
    }

    fn handle_ext_data_control_source_event(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        source: Resolved<ExtDataControlSourceV1Id>,
        event: ExtDataControlSourceEvent,
    ) {
        if !source.exists(state) {
            if let ExtDataControlSourceEvent::Send { fd, .. } = event {
                drop(fd);
            }
            return;
        }
        let source = source.ref_mut(state);
        match event {
            ExtDataControlSourceEvent::Send { mime_type, fd } => {
                source.send_send(mime_type, fd, dispatcher);
            }
            ExtDataControlSourceEvent::Cancelled => source.send_cancelled(dispatcher),
        }
    }

    fn handle_primary_selection_source_event(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        source: Resolved<ZwpPrimarySelectionSourceV1Id>,
        event: PrimarySelectionSourceEvent,
    ) {
        if !source.exists(state) {
            if let PrimarySelectionSourceEvent::Send { fd, .. } = event {
                drop(fd);
            }
            return;
        }
        let source = source.ref_mut(state);
        match event {
            PrimarySelectionSourceEvent::Send { mime_type, fd } => {
                source.send_send(mime_type, fd, dispatcher);
            }
            PrimarySelectionSourceEvent::Cancelled => source.send_cancelled(dispatcher),
        }
    }

    fn handle_data_source_event(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        source: Resolved<WlDataSourceId>,
        event: DataSourceClientEvent,
    ) {
        if !source.exists(state) {
            if let DataSourceClientEvent::Send { fd, .. } = event {
                drop(fd);
            }
            return;
        };
        let source = source.ref_mut(state);
        match event {
            DataSourceClientEvent::Target(mime_type) => {
                source.send_target(mime_type, dispatcher);
            }
            DataSourceClientEvent::Send { mime_type, fd } => {
                source.send_send(mime_type, fd, dispatcher);
            }
            DataSourceClientEvent::Cancelled => {
                source.send_cancelled(dispatcher);
            }
            DataSourceClientEvent::DndDropPerformed => {
                source.send_dnd_drop_performed(dispatcher);
            }
            DataSourceClientEvent::DndFinished => {
                source.send_dnd_finished(dispatcher);
            }
            DataSourceClientEvent::Action { dnd_action } => {
                source.send_action(dnd_action, dispatcher);
            }
        }
    }

    fn output_resources_for_feedback(&self, state: &State, output_id: OutputId) -> Vec<WaylandId> {
        self.output_object_ids_for_output(state, output_id)
            .into_iter()
            .map(|wl_output| wl_output.wayland_id().into())
            .collect()
    }

    fn present_feedback(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        feedbacks: Vec<Resolved<WpPresentationFeedbackId>>,
        output_id: Option<OutputId>,
        tv_sec_hi: u32,
        tv_sec_lo: u32,
        tv_nsec: u32,
        refresh: u32,
        seq_hi: u32,
        seq_lo: u32,
        flags: u32,
    ) {
        let display = WlDisplay::default();
        let sync_outputs =
            output_id.map(|output_id| self.output_resources_for_feedback(state, output_id));
        for feedback in feedbacks {
            if !feedback.exists(state) {
                continue;
            }
            {
                let feedback: &mut WpPresentationFeedback = feedback.ref_mut(state);
                if let Some(sync_outputs) = sync_outputs.as_ref() {
                    for output in sync_outputs {
                        feedback.send_sync_output((*output).into(), dispatcher);
                    }
                }
                feedback.send_presented(
                    tv_sec_hi, tv_sec_lo, tv_nsec, refresh, seq_hi, seq_lo, flags, dispatcher,
                );
            }
            self.delete_id(&display, state, dispatcher, feedback.wayland_id().into());
        }
    }

    fn discard_presentation_feedback(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        feedbacks: Vec<Resolved<WpPresentationFeedbackId>>,
    ) {
        let display = WlDisplay::default();
        for feedback in feedbacks {
            if !feedback.exists(state) {
                continue;
            }
            {
                let feedback = feedback.rref(state);
                feedback.send_discarded(dispatcher);
            }
            self.delete_id(&display, state, dispatcher, feedback.wayland_id().into());
        }
    }

    fn discard_surface_presentation_feedbacks_for_backend(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        drm_id: DrmId,
    ) {
        let backend = crate::state::BackendOutputRef::new(drm_id);
        let surface_ids = self
            .iter_resolved_of::<WlSurfaceId>(state)
            .collect::<Vec<_>>();
        for surface_id in surface_ids {
            if !surface_id.exists(state) {
                continue;
            }
            surface_id.discard_presentation_feedbacks_for_backend(self, state, dispatcher, backend);
        }
    }

    fn log_request<R: Parser>(&self, object_id: u32, result: Result<&R::Request, &ParserError>)
    where
        R::Request: std::fmt::Debug,
    {
        let interface_name = R::INTERFACE_NAME;
        let (proc, pid) = match self.info.as_ref() {
            Some(info) => (&*info.command, info.cred.pid),
            None => ("UNKNOWN", 0),
        };
        let id = self.id;
        let s = format!("in {:?}-{}-{}", proc, pid, id.0);
        match result {
            Ok(req) => {
                log::trace!(target: &s, "[{}] {}::{:?}", object_id, interface_name, req)
            }
            Err(err) => {
                log::error!(target: &s, "[{}] {}: {:?}", object_id, interface_name, err)
            }
        }
    }

    fn log_event<E: EventWriter + Constants>(
        writer: &E,
        event: &E::Event,
        dispatcher: &mut ClientDispatcher,
    ) {
        if log::Level::Trace > log::max_level() {
            return;
        }
        let (proc, pid) = match dispatcher.command.as_ref() {
            Some(info) => (&*info.command, info.cred.pid),
            None => ("UNKNOWN", 0),
        };
        let id = dispatcher.client_id;
        let s = format!("out {:?}-{}-{}", proc, pid, id.0);
        let skip = (!crate::logger::ENABLE_NOISY_LOG)
            .then(|| ["wl_pointer"].contains(&E::INTERFACE_NAME))
            .unwrap_or(false);
        if skip {
            return;
        }
        log::trace!(target: &s, "[{}] {}::{:?}", u32::from(writer.object_id()), E::INTERFACE_NAME, event);
    }

    /// Helper that just log the request
    pub fn parse_and_log<R: Parser>(&self, req: RawRequest) -> Result<R::Request, ParserError>
    where
        R::Request: std::fmt::Debug,
    {
        let object_id = req.object_id;
        let decoder = RequestDecoder::for_client(req, &self.objects);
        let result = R::parse_request(decoder);
        if log::Level::Trace <= log::max_level() {
            self.log_request::<R>(object_id, result.as_ref());
        }
        result
    }

    /// Decode a request. On failure, post `wl_display.invalid_object` (for invalid `new_id`s) or
    /// `wl_display.invalid_method` and disconnect this client.
    pub fn parse<R: Parser>(
        &mut self,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> Result<R::Request, AbortRequest>
    where
        R::Request: std::fmt::Debug,
    {
        let object_id = req.object_id();
        match self.parse_and_log::<R>(req) {
            Ok(request) => Ok(request),
            Err(ParserError::InvalidNewId(id)) => {
                log::warn!(
                    "invalid new_id {id} in {} request on object {object_id:?} for client {:?}",
                    R::INTERFACE_NAME,
                    self.id
                );
                self.protocol_violation_disconnect(
                    dispatcher,
                    WaylandId::from(1u32),
                    wl_display::Error::InvalidObject as u32,
                    format!("invalid new id {id}"),
                );
                Err(AbortRequest::InvalidObject)
            }
            Err(error) => {
                log::warn!(
                    "malformed {} request on object {object_id:?}: {error:?}",
                    R::INTERFACE_NAME
                );
                self.protocol_violation_disconnect(
                    dispatcher,
                    object_id,
                    wl_display::Error::InvalidMethod as u32,
                    format!("malformed request: {error:?}"),
                );
                Err(AbortRequest::Malformed)
            }
        }
    }

    /// The seat of these devices was removed: `finished`, offers inert.
    fn finish_seat_data_control_devices(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        seat: crate::seats::SeatId,
    ) {
        use crate::wayland_objects::{
            ext_data_control_offer_v1::inert_ext_data_control_offer,
            zwlr_data_control_offer_v1::inert_data_control_offer,
        };
        let devices = state
            .seats
            .get(seat)
            .map(|seat| seat.data_control_devices(self.id))
            .unwrap_or_default();
        for device in devices {
            let finish = device
                .try_ref(state)
                .is_some_and(|device| !device.is_inert());
            if !finish {
                continue;
            }
            let (offer, primary_offer) = {
                let device = device.ref_mut(state);
                device.finish(dispatcher);
                (device.take_selection_offer(), device.take_primary_offer())
            };
            if let Some(seat_state) = state.seats.get_mut(seat) {
                seat_state.unregister_data_control_device(device);
            }
            if let Some(offer) = offer {
                inert_data_control_offer(offer, state);
            }
            if let Some(offer) = primary_offer {
                inert_data_control_offer(offer, state);
            }
        }
        let devices = state
            .seats
            .get(seat)
            .map(|seat| seat.ext_data_control_devices(self.id))
            .unwrap_or_default();
        for device in devices {
            let finish = device
                .try_ref(state)
                .is_some_and(|device| !device.is_inert());
            if !finish {
                continue;
            }
            let (offer, primary_offer) = {
                let device = device.ref_mut(state);
                device.finish(dispatcher);
                (device.take_selection_offer(), device.take_primary_offer())
            };
            if let Some(seat_state) = state.seats.get_mut(seat) {
                seat_state.unregister_ext_data_control_device(device);
            }
            if let Some(offer) = offer {
                inert_ext_data_control_offer(offer, state);
            }
            if let Some(offer) = primary_offer {
                inert_ext_data_control_offer(offer, state);
            }
        }
    }

    fn handle_registry_global_added(
        &self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        name: u32,
        interface: String,
        version: u32,
    ) {
        let global_name = crate::globals::GlobalName::from_raw(name);
        if !state.globals.is_live(global_name) {
            // Withdrawn before this broadcast reached the client: never announce it.
            return;
        }
        let class = self.global_class();
        if state.globals.is_hidden_from(global_name, class)
            || (class.sandboxed && !crate::security_context::sandbox_may_see(&interface))
        {
            return;
        }
        let registries = self
            .iter_resolved_of::<WlRegistryId>(state)
            .collect::<Vec<_>>();
        for registry in registries {
            // A registry hears of a global once: its initial listing or
            // `announce_global_now` may already have sent it.
            if state.globals.was_offered(global_name, registry) {
                continue;
            }
            registry
                .rref(state)
                .send_global(dispatcher, name, interface.clone(), version);
            state
                .globals
                .note_offer(crate::globals::GlobalName::from_raw(name), registry);
        }
    }

    /// Announce global `name` to this client's registries now, instead of
    /// waiting for the `ClientAction::RegistryGlobalAdded` broadcast (which
    /// then skips these registries). Used when the next event names the
    /// global, like `ext_transient_seat_v1.ready`.
    pub(crate) fn announce_global_now(
        &self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        name: crate::globals::GlobalName,
    ) {
        let Some((interface, version)) = state
            .globals
            .iter()
            .find(|(global_name, _)| *global_name == name)
            .map(|(_, global)| {
                let (interface, version) = crate::globals::Global::interface(&**global);
                (interface.to_string(), version)
            })
        else {
            return;
        };
        self.handle_registry_global_added(state, dispatcher, name.as_u32(), interface, version);
    }

    fn handle_registry_global_removed(
        &self,
        state: &State,
        dispatcher: &mut ClientDispatcher,
        name: u32,
        registries: Vec<Resolved<WlRegistryId>>,
    ) {
        let global_name = crate::globals::GlobalName::from_raw(name);
        if state
            .globals
            .is_hidden_from(global_name, self.global_class())
        {
            return;
        }
        for registry in registries {
            if !state.globals.was_offered(global_name, registry) {
                continue;
            }
            if let Some(registry) = registry.try_ref(state) {
                registry.send_global_remove(dispatcher, name);
            }
        }
    }

    fn handle_output_state_changed(
        &mut self,
        state: &State,
        dispatcher: &mut ClientDispatcher,
        output_id: OutputId,
    ) {
        let xdg_output_ids = self
            .iter_resolved_of::<ZxdgOutputV1Id>(state)
            .collect::<Vec<_>>();
        let wl_output_ids = self.output_object_ids_for_output(state, output_id);

        for xdg_output in xdg_output_ids {
            let xdg_output = xdg_output.rref(state);
            if xdg_output.matches_output(output_id) {
                xdg_output.send_state(state, dispatcher);
            }
        }

        for wl_output in wl_output_ids {
            wl_output.rref(state).send_state(state, dispatcher);
        }
    }

    pub(crate) fn output_object_ids_for_output(
        &self,
        state: &State,
        output_id: OutputId,
    ) -> Vec<Resolved<WlOutputId>> {
        self.iter_resolved_of::<WlOutputId>(state)
            .filter(|wl_output| wl_output.rref(state).matches_output(output_id))
            .collect()
    }

    fn send_surface_output_membership_event(
        &self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        surface: Resolved<WlSurfaceId>,
        output: Resolved<WlOutputId>,
        entered: bool,
    ) {
        log::debug!(
            "surface output event surface={:?} output={:?} entered={} wl_output_resources={:?}",
            surface.object_id(),
            output.wayland_id(),
            entered,
            [output.wayland_id()]
        );
        let Some(surface) = surface.try_ref(state) else {
            return;
        };
        if entered {
            surface.send_output_enter(output, dispatcher);
        } else {
            surface.send_output_leave(output, dispatcher);
        }
    }

    pub(crate) fn refresh_workspace_protocols(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let manager_object_ids = self
            .iter_resolved_of::<ExtWorkspaceManagerV1Id>(state)
            .collect::<Vec<_>>();
        for manager in manager_object_ids {
            manager.sync(self, state, dispatcher, true);
        }
    }

    pub(crate) fn refresh_output_managers(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let managers = self
            .iter_resolved_of::<ZwlrOutputManagerV1Id>(state)
            .collect::<Vec<_>>();
        for manager in managers {
            crate::wayland_objects::zwlr_output_manager_v1::ZwlrOutputManagerV1::sync(
                manager, self, state, dispatcher, false,
            );
        }
    }

    pub(crate) fn replay_surface_output_for_output(
        &self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        output_id: OutputId,
    ) {
        let object_ids = self
            .iter_resolved_of::<WlSurfaceId>(state)
            .collect::<Vec<_>>();
        let mut surfaces = Vec::new();
        for surface in object_ids {
            let surface_ref = surface.rref(state);
            if surface_ref.contains_output(output_id) {
                surfaces.push(surface);
            }
        }
        let output_objects = self.output_object_ids_for_output(state, output_id);
        for surface in surfaces {
            for output in &output_objects {
                self.send_surface_output_membership_event(
                    state, dispatcher, surface, *output, true,
                );
            }
        }
    }

    pub(crate) fn refresh_surface_outputs(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let root_surface_ids = state.root_surfaces();
        let active_cursor_surfaces = all_active_cursor_surfaces(state, self.id);
        let active_dnd_icon_surfaces = all_active_dnd_icon_surfaces(state, self.id);
        log::debug!("refresh_surface_outputs client={:?} roots={:?}", self.id, root_surface_ids);
        for root_surface in root_surface_ids {
            self.refresh_root_surface_outputs(
                state,
                dispatcher,
                root_surface,
                &active_cursor_surfaces,
                &active_dnd_icon_surfaces,
            );
        }
    }

    fn refresh_root_surface_outputs(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        root_surface: Resolved<WlSurfaceId>,
        active_cursor_surfaces: &[(Resolved<WlSurfaceId>, i32, i32)],
        active_dnd_icon_surfaces: &[(Resolved<WlSurfaceId>, i32, i32)],
    ) {
        let Some(surface) = root_surface.try_ref(state) else {
            return;
        };
        log::debug!(
            "refresh_surface_outputs root candidate object={:?} client={:?} is_root={}",
            surface.object_id(),
            surface.client_id(),
            surface.is_root()
        );
        if surface.client_id() != self.id || !surface.is_root() {
            return;
        }
        if state.is_popup_root_surface(root_surface) {
            return;
        }
        if surface.has_cursor_role() {
            if let Some(&(_, base_x, base_y)) = active_cursor_surfaces
                .iter()
                .find(|(active_surface, _, _)| *active_surface == root_surface)
            {
                refresh_surface_tree_outputs(self, state, dispatcher, root_surface, base_x, base_y);
            } else {
                clear_surface_tree_outputs(self, state, dispatcher, root_surface);
            }
            return;
        }
        if surface.has_input_popup_role() {
            if let Some((base_x, base_y)) =
                crate::input::ime::popup_output_base(state, root_surface)
            {
                refresh_surface_tree_outputs(self, state, dispatcher, root_surface, base_x, base_y);
            } else {
                clear_surface_tree_outputs(self, state, dispatcher, root_surface);
            }
            return;
        }
        if surface.has_dnd_icon_role() {
            if let Some(&(_, base_x, base_y)) = active_dnd_icon_surfaces
                .iter()
                .find(|(active_surface, _, _)| *active_surface == root_surface)
            {
                refresh_surface_tree_outputs(self, state, dispatcher, root_surface, base_x, base_y);
            } else {
                clear_surface_tree_outputs(self, state, dispatcher, root_surface);
            }
            return;
        }
        if !root_has_protocol_visibility(state, root_surface) {
            clear_surface_tree_outputs(self, state, dispatcher, root_surface);
            return;
        }
        refresh_surface_tree_outputs(self, state, dispatcher, root_surface, 0, 0);
    }

    pub(crate) fn refresh_surface_tree_outputs_for_root(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        root: Resolved<WlSurfaceId>,
    ) {
        if root.client_id() != self.id || !root.exists(state) {
            return;
        }
        let cursors = all_active_cursor_surfaces(state, self.id);
        let dnd_icons = all_active_dnd_icon_surfaces(state, self.id);
        self.refresh_root_surface_outputs(state, dispatcher, root, &cursors, &dnd_icons);
    }

    fn reconfigure_mapped_toplevels_for_client(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let tiled_resize_surfaces = crate::seat::tiled_resize_active_root_surfaces(state);
        // Every xdg_toplevel has a window from its creation; Xwayland windows are
        // skipped here and reconfigured through `XwaylandAction::Reconfigure`.
        let toplevels = state.xdg_toplevels_of_client(self.id);
        for toplevel in toplevels {
            self.reconfigure_mapped_toplevel(state, dispatcher, toplevel, &tiled_resize_surfaces);
        }
    }

    fn reconfigure_mapped_toplevels(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let opened = state.relayout_dirty_workspaces();
        if !opened.is_empty() {
            kick_visual_animation_pump(dispatcher);
        }
        self.reconfigure_mapped_toplevels_for_client(state, dispatcher);
        dispatcher.dispatch(crate::xwayland::XwaylandAction::Reconfigure);
    }

    /// Send the compositor-driven configure for one toplevel, and publish its
    /// shell state to capture. Skips toplevels without protocol visibility.
    fn reconfigure_mapped_toplevel(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        toplevel: Resolved<XdgToplevelId>,
        tiled_resize_surfaces: &BTreeSet<Resolved<WlSurfaceId>>,
    ) {
        let toplevel_ref = toplevel.rref(state);
        let xdg_surface = toplevel_ref.xdg_surface();
        let has_decoration_object = toplevel_ref.has_decoration_object();
        let xdg_surface_ref = xdg_surface.rref(state);
        let wl_surface = xdg_surface_ref.wl_surface();
        let Some(root_surface) = state.root_surface_for_surface(wl_surface) else {
            return;
        };
        if !root_has_protocol_visibility(state, root_surface) {
            return;
        }
        let window = toplevel_ref.window();
        if state.window_has_drag_preview(window) {
            return;
        }
        let activated = state.window_focused_by_any_seat(window);
        let tiled_geometry = state.tiled_window_geometry(window);
        let resizing = tiled_resize_surfaces.contains(&root_surface);
        let surface_configure_bounds = state.configure_bounds_for_surface(wl_surface, None);
        let scheduled_floating_restore =
            if tiled_geometry.is_none() && !state.window_is_fullscreen(window) {
                state.take_window_floating_restore(window)
            } else {
                None
            };
        let desired_decoration_mode =
            Some(state.xdg_decoration_mode_for_surface(has_decoration_object));

        {
            let toplevel_ref = toplevel.ref_mut(state);
            toplevel_ref.set_activated(activated);
            if let Some(mode) = desired_decoration_mode {
                toplevel_ref.schedule_decoration_mode(mode);
            }
        }
        let tiled_configure_geometry = tiled_geometry
            .map(|geometry| crate::root_geometry::project_configure_geometry(geometry));
        let configure_bounds = tiled_configure_geometry
            .map(|geometry| geometry.size)
            .or(surface_configure_bounds);
        if let Some((geometry, configure_geometry)) = tiled_geometry.zip(tiled_configure_geometry) {
            if resizing {
                toplevel.send_tiled_resize_configure_throttled(
                    state,
                    xdg_surface,
                    geometry,
                    configure_geometry,
                    std::time::Instant::now(),
                    dispatcher,
                );
            } else {
                toplevel.send_tiled_layout_configure_if_changed(
                    state,
                    xdg_surface,
                    geometry,
                    configure_geometry,
                    resizing,
                    dispatcher,
                );
            }
        } else if let Some(remembered_state) = scheduled_floating_restore {
            toplevel.send_interactive_resize_configure(
                state,
                configure_bounds,
                xdg_surface,
                remembered_state.configure_size.0,
                remembered_state.configure_size.1,
                false,
                dispatcher,
            );
        } else {
            toplevel.schedule_configure_if_changed(
                state,
                configure_bounds,
                xdg_surface,
                dispatcher,
            );
        }
    }

    /// The window committed the resize configure it was busy with. Send the
    /// newest size if one was skipped, through the same path a resize step uses.
    fn flush_deferred_resize_configure(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        xdg_toplevel: Resolved<XdgToplevelId>,
    ) {
        let (window, xdg_surface) = {
            let Some(toplevel) = xdg_toplevel.try_ref(state) else {
                return;
            };
            (toplevel.window(), toplevel.xdg_surface())
        };
        let Some(wl_surface) = xdg_surface
            .try_ref(state)
            .map(|surface| surface.wl_surface())
        else {
            return;
        };
        let Some(root) = state.root_surface_for_surface(wl_surface) else {
            return;
        };
        for seat in state.seats.ids() {
            if let Some(crate::input::types::ActiveGrab::Resize {
                window: grab_window,
                last_size,
                ..
            }) = state.seats[seat].pointer_interactive_grab
            {
                if grab_window == window {
                    dispatcher.dispatch_to(
                        self.id,
                        ClientAction::InteractiveResizeConfigure {
                            xdg_toplevel,
                            width: last_size.0,
                            height: last_size.1,
                            resizing: true,
                        },
                    );
                    return;
                }
            }
        }
        if state.tiled_window_geometry(window).is_some() {
            self.reconfigure_toplevels_for_roots(state, dispatcher, vec![root]);
        }
    }

    fn reconfigure_toplevels_for_roots(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        roots: Vec<Resolved<WlSurfaceId>>,
    ) {
        let opened = state.relayout_dirty_workspaces();
        if !opened.is_empty() {
            kick_visual_animation_pump(dispatcher);
        }
        let tiled_resize_surfaces = crate::seat::tiled_resize_active_root_surfaces(state);
        let roots = roots.into_iter().collect::<BTreeSet<_>>();
        let toplevels = roots
            .iter()
            .filter(|root| root.client_id() == self.id)
            .filter_map(|root| state.window_for_root(*root))
            .filter_map(|window| state.window_xdg_toplevel(window))
            .collect::<Vec<_>>();
        for toplevel in toplevels {
            self.reconfigure_mapped_toplevel(state, dispatcher, toplevel, &tiled_resize_surfaces);
        }
    }

    #[cfg(test)]
    pub(crate) fn test_reconfigure_mapped_toplevels(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.reconfigure_mapped_toplevels(state, dispatcher);
    }

    #[cfg(test)]
    pub(crate) fn test_reconfigure_toplevels_for_roots(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        roots: Vec<Resolved<WlSurfaceId>>,
    ) {
        self.reconfigure_toplevels_for_roots(state, dispatcher, roots);
    }

    #[cfg(test)]
    pub(crate) fn test_flush_deferred_resize_configure(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        xdg_toplevel: Resolved<XdgToplevelId>,
    ) {
        self.flush_deferred_resize_configure(state, dispatcher, xdg_toplevel);
    }

    fn send_background_effect_capabilities(
        &self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let flags = crate::wayland_objects::ext_background_effect_manager_v1::background_effect_capabilities(state);
        let managers = self
            .iter_resolved_of::<crate::protocol_generated::ExtBackgroundEffectManagerV1Id>(state)
            .collect::<Vec<_>>();
        for manager in managers {
            let Some(manager) = manager.try_ref(state) else {
                continue;
            };
            manager.send_event(
                crate::protocol_generated::ext_background_effect_manager_v1::Event::Capabilities {
                    flags,
                },
                dispatcher,
            );
        }
    }

    pub(crate) fn notify_output_color_description(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        output_id: OutputId,
    ) {
        let color_outputs = self
            .iter_resolved_of::<crate::protocol_generated::WpColorManagementOutputV1Id>(state)
            .collect::<Vec<_>>();
        let mut sent_changed = false;
        for color_output in color_outputs {
            let matches = color_output
                .try_ref(state)
                .is_some_and(|object| object.output_id() == Some(output_id));
            if matches {
                color_output
                    .rref(state)
                    .send_image_description_changed(dispatcher);
                sent_changed = true;
            }
        }
        if sent_changed {
            for wl_output in self.output_object_ids_for_output(state, output_id) {
                wl_output.rref(state).send_done(dispatcher);
            }
        }
        let surfaces = self
            .iter_resolved_of::<WlSurfaceId>(state)
            .collect::<Vec<_>>();
        for surface in surfaces {
            if surface
                .try_ref(state)
                .is_some_and(|s| s.active_output_id() == Some(output_id))
            {
                surface.send_preferred_color_description(state, dispatcher);
            }
        }
    }

    fn handle_output_removed(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        output_id: OutputId,
    ) {
        self.fail_output_power_for_output(state, dispatcher, output_id);
        self.refresh_surface_outputs(state, dispatcher);
        let wl_output_ids = self
            .output_object_ids_for_output(state, output_id)
            .into_iter()
            .map(|wl_output| wl_output.object_id())
            .collect::<Vec<_>>();
        let xdg_output_ids = self
            .iter_object_ids_of::<ZxdgOutputV1>(state)
            .collect::<Vec<_>>();

        for object_id in wl_output_ids {
            let Some(object) = state.objects.try_get_mut(object_id) else {
                continue;
            };
            let Some(wl_output) = object.downcast_mut::<WlOutput>() else {
                continue;
            };
            if wl_output.matches_output(output_id) {
                wl_output.mark_removed();
            }
        }
        for object_id in xdg_output_ids {
            let Some(object) = state.objects.try_get_mut(object_id) else {
                continue;
            };
            let Some(xdg_output) = object.downcast_mut::<ZxdgOutputV1>() else {
                continue;
            };
            if xdg_output.matches_output(output_id) {
                xdg_output.mark_removed();
            }
        }
        self.reconfigure_mapped_toplevels(state, dispatcher);
        relayout_client_layer_surfaces(self, state, dispatcher);
    }

    pub(crate) fn send_output_power_mode(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        output_id: OutputId,
        powered: bool,
    ) {
        let controls = self
            .iter_resolved_of::<crate::protocol_generated::ZwlrOutputPowerV1Id>(state)
            .collect::<Vec<_>>();
        for control in controls {
            let Some(control) = control.try_ref(state) else {
                continue;
            };
            if control.output_id() == Some(output_id) {
                control.send_mode(powered, dispatcher);
            }
        }
    }

    /// The output is gone: each of its power controls sends `failed` and turns inert.
    pub(crate) fn fail_output_power_for_output(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        output_id: OutputId,
    ) {
        let controls = self
            .iter_resolved_of::<crate::protocol_generated::ZwlrOutputPowerV1Id>(state)
            .collect::<Vec<_>>();
        for control in controls {
            let Some(control) = control.try_ref_mut(state) else {
                continue;
            };
            if control.output_id() == Some(output_id) {
                control.fail(dispatcher);
            }
        }
    }
}

fn surface_intersecting_outputs(
    state: &State,
    render_state: &crate::wayland_objects::wl_surface::SurfaceRenderState,
) -> Vec<OutputId> {
    let Some(surface_bounds) =
        RectI::new(render_state.x, render_state.y, render_state.width, render_state.height)
    else {
        return Vec::new();
    };
    let mut outputs = state.outputs_intersecting_rect(surface_bounds);
    if let Some(primary_output_id) = state.primary_output_for_rect(surface_bounds, None) {
        outputs.sort_by_key(|output_id| (*output_id != primary_output_id, output_id.as_u64()));
    }
    outputs
}

fn refresh_surface_tree_outputs(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    surface: Resolved<WlSurfaceId>,
    base_x: i32,
    base_y: i32,
) {
    let (stack, child_base, delta) = {
        let Some(surface_obj) = surface.try_ref(state) else {
            return;
        };
        let render_state = surface_obj.render_state_at(base_x, base_y);
        let surface_origin = render_state
            .as_ref()
            .map(|render_state| (render_state.x, render_state.y))
            .unwrap_or_else(|| {
                let (x, y) = surface_obj.root_position();
                (base_x.saturating_add(x), base_y.saturating_add(y))
            });
        let current_position = surface_obj.current_subsurface_position();
        let next_outputs = render_state
            .as_ref()
            .map(|render_state| surface_intersecting_outputs(state, render_state))
            .unwrap_or_default();
        let child_base = (
            surface_origin.0.saturating_add(current_position.0),
            surface_origin.1.saturating_add(current_position.1),
        );
        log::debug!(
            "surface output refresh surface={:?} render={:?} child_base={:?} next_outputs={:?}",
            surface.object_id(),
            render_state.as_ref().map(|r| (r.x, r.y, r.width, r.height)),
            child_base,
            next_outputs
        );
        let Some(surface_obj) = surface.try_ref_mut(state) else {
            return;
        };
        let delta = surface_obj.update_output_membership(next_outputs);
        log::debug!(
            "surface output delta surface={:?} entered={:?} left={:?} active_changed={}",
            surface.object_id(),
            delta.entered,
            delta.left,
            delta.active_output_changed
        );
        (surface_obj.current_stack().to_vec(), child_base, delta)
    };
    if let Some(window) = state.window_for_root(surface) {
        crate::capture::sync_toplevel_outputs(state, dispatcher, window);
    }

    for output_id in delta.left {
        for output in client.output_object_ids_for_output(state, output_id) {
            client.send_surface_output_membership_event(state, dispatcher, surface, output, false);
        }
    }
    for output_id in delta.entered {
        for output in client.output_object_ids_for_output(state, output_id) {
            client.send_surface_output_membership_event(state, dispatcher, surface, output, true);
        }
    }

    let preferred_output = surface
        .try_ref(state)
        .and_then(|surface_ref| surface_ref.preferred_output_id_for_object(state, surface))
        .and_then(|output_id| {
            state
                .outputs
                .try_get(output_id)
                .map(|output| (output_id, output.legacy_scale().max(1), output.transform as u32))
        });
    if let Some((output_id, scale, transform)) = preferred_output {
        if !surface.exists(state) {
            return;
        }
        surface.send_preferred_fractional_scale_for_resolved(state, Some(output_id), dispatcher);
        if let Some(surface_obj) = surface.try_ref_mut(state) {
            surface_obj.send_preferred_buffer_state_for_output(scale, transform, dispatcher);
        }
        surface.send_preferred_color_description(state, dispatcher);
    } else {
        surface.send_preferred_color_description(state, dispatcher);
    }
    crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::refresh_surface_feedback(
        state, dispatcher, surface,
    );

    for entry in stack {
        if let crate::wayland_objects::wl_surface::StackEntry::Child(child_surface) = entry {
            refresh_surface_tree_outputs(
                client,
                state,
                dispatcher,
                child_surface,
                child_base.0,
                child_base.1,
            );
        }
    }
    for popup_surface in state.popup_child_surfaces(surface) {
        let Some((popup_x, popup_y)) = state.surface_scene_origin(popup_surface) else {
            continue;
        };
        refresh_surface_tree_outputs(client, state, dispatcher, popup_surface, popup_x, popup_y);
    }
}

fn clear_surface_tree_outputs(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    surface: Resolved<WlSurfaceId>,
) {
    let (stack, delta) = {
        let Some(surface_obj) = surface.try_ref_mut(state) else {
            return;
        };
        let delta = surface_obj.update_output_membership(Vec::new());
        (surface_obj.current_stack().to_vec(), delta)
    };
    if let Some(window) = state.window_for_root(surface) {
        crate::capture::sync_toplevel_outputs(state, dispatcher, window);
    }

    for output_id in delta.left {
        for output in client.output_object_ids_for_output(state, output_id) {
            client.send_surface_output_membership_event(state, dispatcher, surface, output, false);
        }
    }
    surface.send_preferred_color_description(state, dispatcher);

    for entry in stack {
        if let crate::wayland_objects::wl_surface::StackEntry::Child(child_surface) = entry {
            clear_surface_tree_outputs(client, state, dispatcher, child_surface);
        }
    }
    for popup_surface in state.popup_child_surfaces(surface) {
        clear_surface_tree_outputs(client, state, dispatcher, popup_surface);
    }
}

/// Ordered outputs (primary first) that `root`'s own bounds overlap when
/// placed at `base`. Same ordering as `surface_intersecting_outputs`, so it
/// matches what `refresh_surface_tree_outputs` stores for the root.
pub(crate) fn root_surface_outputs_at(
    state: &State,
    root: Resolved<WlSurfaceId>,
    base_x: i32,
    base_y: i32,
) -> Vec<OutputId> {
    let Some(surface) = root.try_ref(state) else {
        return Vec::new();
    };
    let Some(render_state) = surface.render_state_at(base_x, base_y) else {
        return Vec::new();
    };
    surface_intersecting_outputs(state, &render_state)
}

pub(crate) fn active_cursor_surface_refresh_params(
    state: &State,
    seat: crate::seats::SeatId,
    client_id: ClientId,
) -> Option<(Resolved<WlSurfaceId>, i32, i32)> {
    let (pointer_x, pointer_y) = state.seats[seat].pointer_position();
    let crate::cursor::CursorSourceRef::Surface { cursor } =
        state.seats[seat].visible_cursor_source()?
    else {
        return None;
    };
    if cursor.surface.client_id() != client_id {
        return None;
    }
    let surface = cursor.surface.try_ref(state)?;
    let (root_x, root_y) = surface.root_position();
    let base_x = pointer_x.round() as i32 - cursor.hotspot_x - root_x;
    let base_y = pointer_y.round() as i32 - cursor.hotspot_y - root_y;
    Some((cursor.surface, base_x, base_y))
}

pub(crate) fn active_dnd_icon_surface_refresh_params(
    state: &State,
    seat: crate::seats::SeatId,
    client_id: ClientId,
) -> Option<(Resolved<WlSurfaceId>, i32, i32)> {
    let drag = state.seats[seat].active_drag()?;
    if drag.source.initiator_client_id() != client_id {
        return None;
    }
    let icon_surface = drag.icon_surface?;
    let surface = icon_surface.try_ref(state)?;
    let (pointer_x, pointer_y) = state.seats[seat].pointer_position();
    let (root_x, root_y) = surface.root_position();
    Some((icon_surface, pointer_x.round() as i32 - root_x, pointer_y.round() as i32 - root_y))
}

/// Cursor surfaces of `client_id` shown by any live seat.
pub(crate) fn all_active_cursor_surfaces(
    state: &State,
    client_id: ClientId,
) -> Vec<(Resolved<WlSurfaceId>, i32, i32)> {
    state
        .seats
        .iter()
        .filter_map(|(seat, _)| active_cursor_surface_refresh_params(state, seat, client_id))
        .collect()
}

/// Drag icons of `client_id` shown by any live seat.
pub(crate) fn all_active_dnd_icon_surfaces(
    state: &State,
    client_id: ClientId,
) -> Vec<(Resolved<WlSurfaceId>, i32, i32)> {
    state
        .seats
        .iter()
        .filter_map(|(seat, _)| active_dnd_icon_surface_refresh_params(state, seat, client_id))
        .collect()
}

/// A specialized `Dispatcher`
///
/// Difference is that this one queues events onto the client's outbox so we can send events.
#[derive(derive_more::Deref, derive_more::DerefMut)]
pub struct ClientDispatcher<'a> {
    #[deref]
    #[deref_mut]
    dispatcher: &'a mut Dispatcher,
    outbox: Rc<RefCell<ClientOutbox>>,
    #[cfg(test)]
    dummy_fd: bool,
    client_id: ClientId,
    /// The client's `dead` flag.
    client_dead: Rc<Cell<bool>>,
    requester_object_id: Option<WaylandId>,
    command: Option<Rc<ProcessInfo>>,
    /// The client's wire scale, copied here so every send/request handler can read it.
    wire_scale: WireScale,
}

impl<'a> ClientDispatcher<'a> {
    fn make(client: &Client, dispatcher: &'a mut Dispatcher) -> Self {
        let command =
            if log::Level::Trace <= log::max_level() { client.info.clone() } else { None };
        Self {
            dispatcher,
            outbox: Rc::clone(&client.outbox),
            #[cfg(test)]
            dummy_fd: client.dummy_fd,
            client_id: client.id,
            client_dead: Rc::clone(&client.dead),
            requester_object_id: None,
            command,
            wire_scale: client.wire_scale(),
        }
    }

    fn is_dummy_fd(&self) -> bool {
        #[cfg(test)]
        {
            self.dummy_fd
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// The wire scale of the client this dispatcher sends events to.
    pub fn wire_scale(&self) -> WireScale {
        self.wire_scale
    }

    pub(crate) fn requester_object_id(&self) -> Option<WaylandId> {
        self.requester_object_id
    }

    #[cfg(test)]
    pub fn set_requester_object_id_for_tests(&mut self, id: WaylandId) {
        self.requester_object_id = Some(id);
    }

    /// `wl_display` singleton id is always `1` in this compositor.
    ///
    /// `wl_display.error` is fatal in Wayland: the client stops using the connection, so
    /// it is disconnected once the error is out.
    pub fn send_wl_display_error(
        &mut self,
        object_id: WaylandId,
        code: u32,
        message: impl AsRef<str>,
    ) {
        // The raw event skips `EventWriter::send_event`, so the error would otherwise
        // never show up in the client trace.
        let (proc, pid) = match self.command.as_ref() {
            Some(info) => (&*info.command, info.cred.pid),
            None => ("UNKNOWN", 0),
        };
        let target = format!("out {:?}-{}-{}", proc, pid, self.client_id.0);
        log::warn!(
            target: &target,
            "[1] wl_display::Error {{ object_id: WaylandId({}), code: {}, message: {:?} }}",
            u32::from(object_id),
            code,
            message.as_ref()
        );
        let mut raw = RawEvent::new(WaylandId::from(1u32), 0, 3);
        raw.id(object_id);
        raw.uint(code);
        raw.string(message.as_ref().to_string());
        self.send_event(raw);
        self.disconnect_client(self.client_id);
    }

    pub fn disconnect_client(&mut self, client_id: ClientId) {
        if client_id == self.client_id {
            if self.client_dead.replace(true) {
                return;
            }
        }
        self.dispatch(ClientManagerAction::Close { id: client_id });
    }

    pub fn send_event(&mut self, mut event: RawEvent) {
        let schedule_flush = {
            let mut outbox = self.outbox.borrow_mut();
            if outbox.closing {
                return;
            }
            let fds = event.take_fds();
            #[cfg(test)]
            let fd_count = fds.len();
            let buffer = event.into_bytes();
            match outbox.push(&buffer, fds) {
                Err(reason) => {
                    log::warn!(
                        "client {:?} outgoing backlog exceeded ({reason:?}), disconnecting",
                        self.client_id
                    );
                    outbox.closing = true;
                    outbox.clear();
                    drop(outbox);
                    self.disconnect_client(self.client_id);
                    return;
                }
                Ok(()) => {
                    #[cfg(test)]
                    self.dispatcher
                        .test_record_sent_event(crate::runner::SentClientEvent {
                            buffer,
                            fd_count,
                        });
                    if !self.is_dummy_fd() && !outbox.flush_scheduled {
                        outbox.flush_scheduled = true;
                        true
                    } else {
                        false
                    }
                }
            }
        };
        if schedule_flush {
            let client_id = self.client_id;
            self.dispatch_to(client_id, ClientAction::Flush);
        }
    }
}

impl Client {
    fn dispatch_object_request(
        &mut self,
        state: &mut State,
        wid: WaylandId,
        entry: ClientObjectEntry,
        request: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        if !state.objects.contains(entry.object_id) {
            return Err(AbortRequest::InvalidObject);
        }
        (entry.on_fn)(self.client_id(), wid, entry.object_id, self, state, request, dispatcher)
    }

    fn dispatch_object_disconnect(
        &mut self,
        state: &mut State,
        wid: WaylandId,
        entry: ClientObjectEntry,
        dispatcher: &mut ClientDispatcher,
    ) {
        if !state.objects.contains(entry.object_id) {
            return;
        }
        (entry.disconnect_fn)(self.client_id(), wid, entry.object_id, self, state, dispatcher);
    }

    fn flush_outbox(&mut self, dispatcher: &mut ClientDispatcher) {
        if self.is_dummy_fd() {
            return;
        }
        let result = self.outbox.borrow_mut().flush(self.fd.as_raw_fd());
        match result {
            FlushResult::Drained => {}
            FlushResult::WouldBlock => {
                if !self.dead.get() && self.poll_out_op_id.is_none() {
                    let poll_id = RingId::fresh();
                    self.poll_out_op_id = Some(poll_id);
                    dispatcher.dispatch(IoUringAction::PollOut {
                        id: Some(poll_id),
                        fd: self.fd.as_raw_fd(),
                        dispatch_to: Redispatcher::to_instance(self.id, ClientAction::Writable),
                    });
                }
            }
            FlushResult::Error(error) => {
                log::debug!("client {:?} sendmsg failed ({error}), disconnecting", self.id);
                dispatcher.disconnect_client(self.id);
            }
        }
    }
}

#[cfg(test)]
impl Client {
    pub(crate) fn test_dispatcher<'a>(
        &self,
        dispatcher: &'a mut Dispatcher,
    ) -> ClientDispatcher<'a> {
        ClientDispatcher::make(self, dispatcher)
    }

    pub(crate) fn dispatch_request_for_tests<K>(
        &mut self,
        id: K,
        state: &mut State,
        request: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult
    where
        K: Into<WaylandId>,
    {
        let wid: WaylandId = id.into();
        let entry = self.objects[&wid];
        self.dispatch_object_request(state, wid, entry, request, dispatcher)
    }

    pub(crate) fn dispatch_disconnect_for_tests<K>(
        &mut self,
        id: K,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) where
        K: Into<WaylandId>,
    {
        let wid: WaylandId = id.into();
        let entry = self.objects[&wid];
        self.dispatch_object_disconnect(state, wid, entry, dispatcher);
    }
}

impl Model for Client {
    type State = State;
    type Action = ClientAction;
    const START: Option<Self::Action> = Some(Self::Action::Start);
    const STOP: Option<Self::Action> = Some(Self::Action::Close);

    fn process(
        &mut self,
        state: &mut State,
        action: ClientAction,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        use ClientAction::*;

        // A client that was sent a fatal error, or is otherwise being disconnected, stays
        // loaded until its `Close` runs: what it sent after that point is not executed.
        if self.dead.get() && matches!(action, MsgReceived { .. } | FdsReceived { .. }) {
            return Ok(());
        }

        let mut dispatcher = ClientDispatcher::make(self, dispatcher);

        match action {
            SetWireScale { scale } => {
                self.apply_changed_wire_scale(state, &mut dispatcher, scale);
            }
            Start => {
                self.read_process_info();
                state.set_client_process_info(self.id, self.info.clone());
                state.set_client_security_context(self.id, self.security_context.clone());
                log::info!(
                    "new client_id={:?} command={:?} xwayland={} sandbox={:?}",
                    self.id,
                    self.info.as_ref().map(|p| &p.command),
                    self.xwayland,
                    self.security_context.as_deref()
                );

                let display: WlDisplay = WlDisplay::default();
                let _ = self.insert_object(state, display);

                let (client_reader_id, client_reader) =
                    ClientReader::new(self.fd.as_raw_fd(), self.id);
                self.reader_id = Some(client_reader_id);
                dispatcher.start_model(client_reader_id, client_reader);
            }
            FdsReceived { fds } => {
                if self.pending_fds.len() + fds.len() > MAX_PENDING_FDS {
                    // Dropping `fds` closes them; so does the disconnection for the rest.
                    self.protocol_violation_disconnect(
                        &mut dispatcher,
                        WaylandId::from(1u32),
                        wl_display::Error::NoMemory as u32,
                        "too many file descriptors queued",
                    );
                    return Ok(());
                }
                self.pending_fds.extend(fds);
            }
            SeatEvent { seat, event } => {
                self.handle_seat_event(state, &mut dispatcher, seat, event);
            }
            TextInputEvent { text_input, event } => {
                crate::input::ime::deliver_text_input_event(
                    state,
                    &mut dispatcher,
                    text_input,
                    event,
                );
            }
            InputMethodEvent { input_method, events } => {
                crate::input::ime::deliver_input_method_event(
                    state,
                    &mut dispatcher,
                    input_method,
                    events,
                );
            }
            InputMethodUnavailable { input_method } => {
                if let Some(object) = input_method.try_ref_mut(state) {
                    object.make_inert();
                    object.send_unavailable(&mut dispatcher);
                }
            }
            FinishSeatDataControlDevices { seat } => {
                self.finish_seat_data_control_devices(state, &mut dispatcher, seat);
            }
            KeyboardGrabEvent { grab, event } => {
                crate::wayland_objects::zwp_input_method_keyboard_grab_v2::deliver_keyboard_grab_event(
                    state,
                    &mut dispatcher,
                    grab,
                    event,
                );
            }
            InputPopupEvent { popup, cursor } => {
                crate::wayland_objects::zwp_input_popup_surface_v2::deliver_input_popup_event(
                    state,
                    &mut dispatcher,
                    popup,
                    cursor,
                );
            }
            RequestToplevelClose { toplevel } => {
                if let Some(toplevel) = toplevel.try_ref(state) {
                    toplevel.send_close(&mut dispatcher);
                }
            }
            SendWmBasePing { wm_base, serial } => {
                if let Some(wm_base) = wm_base.try_ref(state) {
                    wm_base.send_event(xdg_wm_base::Event::Ping { serial }, &mut dispatcher);
                }
            }
            RefreshDataDeviceSelection { seat } => {
                self.refresh_data_device_selection(state, &mut dispatcher, seat);
            }
            RefreshDataControlSelection { seat } => {
                self.refresh_data_control_selection(state, &mut dispatcher, seat);
            }
            RefreshDataControlPrimarySelection { seat } => {
                self.refresh_data_control_primary_selection(state, &mut dispatcher, seat);
            }
            RefreshExtDataControlSelection { seat } => {
                self.refresh_ext_data_control_selection(state, &mut dispatcher, seat);
            }
            RefreshExtDataControlPrimarySelection { seat } => {
                self.refresh_ext_data_control_primary_selection(state, &mut dispatcher, seat);
            }
            DataControlSourceEvent { source, event } => {
                self.handle_data_control_source_event(state, &mut dispatcher, source, event);
            }
            ExtDataControlSourceEvent { source, event } => {
                self.handle_ext_data_control_source_event(state, &mut dispatcher, source, event);
            }
            RefreshPrimarySelection { seat } => {
                self.refresh_primary_selection(state, &mut dispatcher, seat);
            }
            PrimarySelectionSourceEvent { source, event } => {
                self.handle_primary_selection_source_event(state, &mut dispatcher, source, event);
            }
            DataDeviceDragEnter { seat, serial, surface, x, y, source } => {
                self.handle_data_device_drag_enter(
                    state,
                    &mut dispatcher,
                    seat,
                    serial,
                    surface,
                    x,
                    y,
                    source,
                );
            }
            DataDeviceDragLeave { seat } => {
                self.handle_data_device_drag_leave(state, &mut dispatcher, seat);
            }
            DataDeviceDragMotion { seat, time, x, y } => {
                self.handle_data_device_drag_motion(state, &mut dispatcher, seat, time, x, y);
            }
            DataDeviceDragDrop { seat } => {
                self.handle_data_device_drag_drop(state, &mut dispatcher, seat);
            }
            DataSourceEvent { source, event } => {
                self.handle_data_source_event(state, &mut dispatcher, source, event);
            }
            RegistryGlobalAdded { name, interface, version } => {
                self.handle_registry_global_added(state, &mut dispatcher, name, interface, version);
            }
            RegistryGlobalRemoved { name, registries } => {
                self.handle_registry_global_removed(state, &mut dispatcher, name, registries);
            }
            OutputStateChanged { output_id } => {
                self.handle_output_state_changed(state, &mut dispatcher, output_id);
                self.refresh_surface_outputs(state, &mut dispatcher);
                self.refresh_workspace_protocols(state, &mut dispatcher);
                self.reconfigure_mapped_toplevels(state, &mut dispatcher);
                relayout_client_layer_surfaces(self, state, &mut dispatcher);
                self.refresh_output_managers(state, &mut dispatcher);
            }
            OutputRemoved { output_id } => {
                self.handle_output_removed(state, &mut dispatcher, output_id);
                self.refresh_workspace_protocols(state, &mut dispatcher);
                self.refresh_output_managers(state, &mut dispatcher);
            }
            OutputHeadsChanged => self.refresh_output_managers(state, &mut dispatcher),
            OutputColorDescriptionChanged { output_id } => {
                self.notify_output_color_description(state, &mut dispatcher, output_id);
            }
            BackgroundEffectCapabilitiesChanged => {
                self.send_background_effect_capabilities(state, &mut dispatcher);
            }
            InvalidateGammaControl { control, request_output: reschedule } => {
                let output_id = control
                    .try_ref(state)
                    .and_then(|control| control.output_id());
                if let Some(output_id) = output_id {
                    control.invalidate(state, &mut dispatcher);
                    if reschedule && state.outputs.try_get(output_id).is_some() {
                        request_output(state, output_id, &mut dispatcher);
                    }
                }
            }
            OutputPowerChanged { output_id, powered } => {
                self.send_output_power_mode(state, &mut dispatcher, output_id, powered);
            }
            ReconcileLayout { workspace, layer_shell } => {
                if layer_shell {
                    relayout_client_layer_surfaces(self, state, &mut dispatcher);
                }
                if workspace || layer_shell {
                    self.reconfigure_mapped_toplevels_for_client(state, &mut dispatcher);
                }
                if workspace {
                    self.refresh_surface_outputs(state, &mut dispatcher);
                    self.refresh_workspace_protocols(state, &mut dispatcher);
                }
            }
            ReconfigureToplevelsForRoots { roots } => {
                self.reconfigure_toplevels_for_roots(state, &mut dispatcher, roots);
            }
            RefreshSurfaceOutputs => {
                self.refresh_surface_outputs(state, &mut dispatcher);
            }
            RefreshSurfaceTreeOutputs { root } => {
                self.refresh_surface_tree_outputs_for_root(state, &mut dispatcher, root);
            }
            ReleaseBuffer { buffer } => {
                let Some(live) = buffer.try_ref_mut(state) else {
                    return Ok(());
                };
                live.send_release(&mut dispatcher);
            }
            CompleteBufferReleaseCallbacks { callbacks } => {
                use crate::wayland_objects::wl_display::WlDisplay;
                let display = WlDisplay::default();
                for callback in callbacks {
                    if !callback.exists(state) {
                        continue;
                    }
                    callback.rref(state).done(0, &mut dispatcher);
                    self.delete_id(&display, state, &mut dispatcher, callback.wayland_id().into());
                }
            }
            CompleteFrameCallbacks { callbacks, time_msec } => {
                use crate::wayland_objects::wl_display::WlDisplay;
                let display = WlDisplay::default();
                for callback in callbacks {
                    if !callback.exists(state) {
                        continue;
                    }
                    callback.rref(state).done(time_msec, &mut dispatcher);
                    self.delete_id(&display, state, &mut dispatcher, callback.wayland_id().into());
                }
            }
            SendSessionLockLocked => {
                if let Some(lock) = state.session_lock.lock() {
                    if lock.client_id() == self.id {
                        if let Some(lock) = lock.try_ref_mut(state) {
                            lock.send_locked(&mut dispatcher);
                        }
                    }
                }
            }
            ReconfigureLockOutput { output_id } => {
                let Some(surface_id) = state.session_lock.surface_for_output(output_id) else {
                    return Ok(());
                };
                if surface_id.client_id() != self.id {
                    return Ok(());
                }
                let Some((width, height)) = state
                    .outputs
                    .try_get(output_id)
                    .map(|output| output.logical_size())
                else {
                    return Ok(());
                };
                let width = u32::try_from(width).unwrap_or(0);
                let height = u32::try_from(height).unwrap_or(0);
                let serial = state.seats.next_serial();
                let Some(surface) = surface_id.try_ref_mut(state) else {
                    return Ok(());
                };
                if surface.is_inert() || surface.configured_size() == Some((width, height)) {
                    return Ok(());
                }
                surface.configure(serial, width, height, &mut dispatcher);
            }
            PresentationFeedbackPresented {
                feedbacks,
                output_id,
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                seq_hi,
                seq_lo,
                flags,
            } => {
                self.present_feedback(
                    state,
                    &mut dispatcher,
                    feedbacks,
                    output_id,
                    tv_sec_hi,
                    tv_sec_lo,
                    tv_nsec,
                    refresh,
                    seq_hi,
                    seq_lo,
                    flags,
                );
            }
            PresentationFeedbackDiscarded { feedbacks } => {
                self.discard_presentation_feedback(state, &mut dispatcher, feedbacks);
            }
            DiscardSurfacePresentationFeedbacksForBackend { drm_id } => {
                self.discard_surface_presentation_feedbacks_for_backend(
                    state,
                    &mut dispatcher,
                    drm_id,
                );
            }
            FlushCommitQueues => {
                crate::wayland_objects::wl_surface::flush_client(self, state, &mut dispatcher);
            }
            IccFileRead { image, op, result } => {
                let outcome = match result {
                    Ok(bytes) => {
                        crate::wayland_objects::wp_image_description_v1::IccReadOutcome::Data(bytes)
                    }
                    Err(error) => {
                        crate::wayland_objects::wp_image_description_v1::IccReadOutcome::Error(
                            error,
                        )
                    }
                };
                image.finish_icc_read(state, &mut dispatcher, op, outcome);
            }
            IccFileTimeout { image, op } => {
                image.finish_icc_read(
                    state,
                    &mut dispatcher,
                    op,
                    crate::wayland_objects::wp_image_description_v1::IccReadOutcome::TimedOut,
                );
            }
            AcquireWaitDone { surface, waiter_id, failed } => {
                if let Some(surface) = surface.try_ref_mut(state) {
                    surface.acquire_wait_done(waiter_id, failed);
                }
                crate::wayland_objects::wl_surface::flush_client(self, state, &mut dispatcher);
            }
            DismissPopupGrab { popups } => {
                self.dismiss_popup_ids(state, &mut dispatcher, popups, None);
            }
            FlushDeferredResizeConfigure { xdg_toplevel } => {
                self.flush_deferred_resize_configure(state, &mut dispatcher, xdg_toplevel);
            }
            InteractiveResizeConfigure { xdg_toplevel, width, height, resizing } => {
                let Some(xdg_surface) = xdg_toplevel
                    .try_ref(state)
                    .map(|toplevel| toplevel.xdg_surface())
                else {
                    return Ok(());
                };
                if !xdg_surface.exists(state) {
                    return Ok(());
                }
                let configure_bounds = {
                    xdg_surface.try_ref(state).and_then(|xdg_surface| {
                        let wl_surface = xdg_surface.wl_surface();
                        state.configure_bounds_for_surface(wl_surface, None)
                    })
                };
                if resizing {
                    xdg_toplevel.send_interactive_resize_configure_throttled(
                        state,
                        configure_bounds,
                        xdg_surface,
                        width,
                        height,
                        std::time::Instant::now(),
                        &mut dispatcher,
                    );
                } else {
                    xdg_toplevel.send_interactive_resize_configure(
                        state,
                        configure_bounds,
                        xdg_surface,
                        width,
                        height,
                        resizing,
                        &mut dispatcher,
                    );
                }
            }
            MsgReceived { mut request } => {
                let requester_object_id = request.object_id();
                let Some(entry) = self
                    .objects
                    .get(&requester_object_id)
                    .copied()
                    .filter(|e| state.objects.contains(e.object_id))
                else {
                    log::warn!(
                        "unknown Wayland object id {:?} from client {:?} (request opcode {})",
                        request.object_id(),
                        self.id,
                        request.request_id
                    );
                    self.protocol_violation_disconnect(
                        &mut dispatcher,
                        request.object_id(),
                        wl_display::Error::InvalidObject as u32,
                        "invalid object id",
                    );
                    return Ok(());
                };

                assert!(dispatcher.requester_object_id.is_none());
                let mut pending_fds = std::mem::take(&mut self.pending_fds);
                request.fds = Some(&mut pending_fds);
                dispatcher.requester_object_id = Some(requester_object_id);

                let _ = self.dispatch_object_request(
                    state,
                    requester_object_id,
                    entry,
                    request,
                    &mut dispatcher,
                );

                dispatcher.requester_object_id = None;
                self.pending_fds = pending_fds;
            }
            IdleNotification { id, notice } => {
                if let Some(notification) = self.resolve(id, state) {
                    notification
                        .rref(state)
                        .send_notice(notice, &mut dispatcher);
                }
            }
            SessionReplaced { session } => {
                crate::wayland_objects::xdg_session_v1::send_replaced(
                    session,
                    state,
                    &mut dispatcher,
                );
            }
            ShortcutsInhibitorState { inhibitor, active } => {
                if let Some(inhibitor) = inhibitor.try_ref(state) {
                    inhibitor.send_state(active, &mut dispatcher);
                }
            }
            XdgImportedDestroyed { imported } => {
                crate::wayland_objects::xdg_foreign::send_destroyed(
                    imported,
                    state,
                    &mut dispatcher,
                );
            }
            DrmLeaseDeviceSync { device, added, removed } => {
                if device.client_id() != self.id {
                    return Ok(());
                }
                let withdrew = WpDrmLeaseDeviceV1::withdraw_connectors(
                    device,
                    state,
                    &removed,
                    &mut dispatcher,
                );
                let announced = WpDrmLeaseDeviceV1::announce_connectors(
                    device,
                    self,
                    state,
                    &added,
                    &mut dispatcher,
                );
                if withdrew || announced {
                    if let Some(dev) = device.try_ref(state) {
                        dev.send_event(wp_drm_lease_device_v1::Event::Done, &mut dispatcher);
                    }
                }
            }
            DrmLeaseFinished { lease } => {
                if lease.client_id() != self.id {
                    return Ok(());
                }
                WpDrmLeaseV1::send_finished(lease, state, &mut dispatcher);
            }
            SendDmabufFeedback { id } => {
                let Some(resolved) = self.resolve(id, state) else {
                    return Ok(());
                };
                if !state
                    .dmabuf_feedbacks
                    .iter()
                    .any(|live| live.object == resolved)
                {
                    return Ok(());
                }
                crate::wayland_objects::zwp_linux_dmabuf_feedback_v1::send_current(
                    resolved,
                    state,
                    &mut dispatcher,
                );
            }
            DeliverCaptureEvents => {
                crate::capture::deliver(self, state, &mut dispatcher);
            }
            Flush => {
                self.outbox.borrow_mut().flush_scheduled = false;
                if self.poll_out_op_id.is_none() {
                    self.flush_outbox(&mut dispatcher);
                }
            }
            Writable(result) => {
                self.poll_out_op_id = None;
                match result {
                    Ok(_) => self.flush_outbox(&mut dispatcher),
                    Err(error) => {
                        log::debug!("client {:?} pollout failed ({error}), disconnecting", self.id);
                        dispatcher.disconnect_client(self.id);
                    }
                }
            }
            Close => {
                self.dead.set(true);
                self.outbox.borrow_mut().closing = true;
                state.commit_queues.remove_client(self.id);
                state.commit_gate.remove_client(self.id);
                state.presentation.remove_client(self.id);
                log::info!("client_id={:?} closed", self.id);
                state.capture.drop_client(self.id);
                if let Some(id) = self.reader_id.take() {
                    dispatcher.stop_model(id);
                };
                state.clear_client_process_info(self.id);
                state.set_client_security_context(self.id, None);
                state.activation_tokens.remove_client(self.id);
                let client_objects: Vec<(WaylandId, ClientObjectEntry)> = self
                    .objects
                    .iter()
                    .map(|(wid, entry)| (*wid, *entry))
                    .collect();
                let had_client_objects = !client_objects.is_empty();
                for &(wid, entry) in &client_objects {
                    self.dispatch_object_disconnect(state, wid, entry, &mut dispatcher);
                }
                for (wid, entry) in client_objects {
                    self.remove_object_entry(wid);
                    let _ = state.remove_object(entry.object_id);
                }
                let removals: Vec<(crate::seats::SeatId, crate::seat::SeatClientRemovalResult)> =
                    state
                        .seats
                        .ids()
                        .into_iter()
                        .map(|seat| (seat, state.seats[seat].remove_client(self.id)))
                        .collect();
                let mut cursor_changed = false;
                let mut interactive_grab_cleared = false;
                for (seat, seat_removal) in removals {
                    cursor_changed |= seat_removal.cursor_changed;
                    interactive_grab_cleared |= seat_removal.interactive_grab_cleared;
                    if seat_removal.selection_cleared {
                        state.seats[seat]
                            .publish_clipboard_selection(&mut dispatcher, Some(self.id));
                    }
                    if seat_removal.primary_selection_cleared {
                        state.seats[seat].publish_primary_selection(&mut dispatcher, Some(self.id));
                    }
                    if seat_removal.interactive_grab_cleared {
                        crate::seat::recover_pointer_after_interactive_grab_loss(
                            state,
                            &mut dispatcher,
                            seat,
                            0,
                        );
                    }
                    if state.seats[seat]
                        .active_drag()
                        .is_some_and(|drag| drag.phase == crate::state::DragPhase::Cancelled)
                    {
                        crate::seat::cancel_active_drag(state, &mut dispatcher, seat, None);
                    }
                    if seat_removal.keyboard_focus_cleared {
                        crate::seat::focus_after_client_disconnect(state, &mut dispatcher, seat);
                    }
                }
                crate::idle_inhibit::refresh(state, &mut dispatcher, std::time::Instant::now());
                self.pending_fds.clear();
                if cursor_changed || interactive_grab_cleared || had_client_objects {
                    request_active_output(state, &mut dispatcher);
                }
                if had_client_objects {
                    state.schedule_workspace_reconcile(&mut dispatcher);
                }
                if let Some(poll_id) = self.poll_out_op_id.take() {
                    dispatcher.dispatch(IoUringAction::PollRemove { target: poll_id });
                }
                if !self.is_dummy_fd() {
                    let _ = self.outbox.borrow_mut().flush(self.fd.as_raw_fd());
                }
                self.outbox.borrow_mut().clear();
            }
        };

        state.drain_pending_buffer_releases(&mut dispatcher);
        Ok(())
    }
}

/// Store and parse clients messages
struct Buffer {
    data: Vec<u8>,
    pos: usize,
}

impl Buffer {
    /// The wire format stores a message's length in 16 bits.
    const MAX_MESSAGE_LEN: usize = u16::MAX as usize;

    /// Room for the unfinished message left by the previous reads, which is shorter than
    /// the longest message, plus one more read.
    const CAPACITY: usize = Self::MAX_MESSAGE_LEN + 1 + crate::io_uring::model::RECVMSG_BUFFER_LEN;

    fn new() -> Self {
        Self { data: vec![0; Self::CAPACITY], pos: 0 }
    }

    /// Add received bytes. `Err` when they do not fit, which cannot happen while the
    /// complete messages are consumed between reads.
    fn append(&mut self, buffer: &[u8]) -> Result<(), ()> {
        let pos = self.pos;
        let end = pos.checked_add(buffer.len()).ok_or(())?;
        self.data
            .get_mut(pos..end)
            .ok_or(())?
            .copy_from_slice(buffer);
        self.pos = end;
        Ok(())
    }

    fn get_header(&self) -> Option<[u32; 2]> {
        if self.pos < 8 {
            return None;
        }

        let object_id = u32::from_ne_bytes(self.data[0..4].try_into().unwrap());
        let word = u32::from_ne_bytes(self.data[4..8].try_into().unwrap());

        // word is 2 u16: [len; request]
        Some([object_id, word])
    }

    /// The length a complete header declares for the message at the start of the buffer.
    /// `Err` when it is not a possible Wayland message length: shorter than the header
    /// itself, or not a whole number of words.
    fn message_len(&self) -> Option<Result<usize, ()>> {
        let [_obj_id, word] = self.get_header()?;
        let len = (word >> 16) as usize;
        if len < 8 || len % 4 != 0 {
            return Some(Err(()));
        }
        Some(Ok(len))
    }

    /// The message at the start of the buffer once all of its bytes were received.
    /// `Ok(None)` means more data is needed; `Err` means the header is malformed.
    fn get_whole_message(&self) -> Result<Option<&[u8]>, ()> {
        let Some(len) = self.message_len() else {
            return Ok(None);
        };
        let len = len?;
        if self.pos < len {
            return Ok(None);
        }
        Ok(Some(&self.data[..len]))
    }

    fn len(&self) -> usize {
        self.pos
    }

    /// Drop the message `get_whole_message` returned.
    fn consume_msg(&mut self) {
        let Ok(Some(len)) = self.get_whole_message().map(|msg| msg.map(<[u8]>::len)) else {
            return;
        };
        self.data.copy_within(len..self.pos, 0);
        self.pos -= len;
    }
}

model_instance_id!(ClientReaderId => ClientReader);

/// Responsible for reading client's fd, parsing the message, and
/// notify `Client`.
struct ClientReader {
    fd: RawFd,
    id: ClientReaderId,
    client_id: ClientId,
    read_buffer: Buffer,
    neof: usize,
    recvmsg_op_id: Option<RingId>,
}

enum ClientReaderAction {
    Start,
    ReadMsg { buffer: Box<[u8]>, fds: Vec<OwnedFd> },
    ErrorOnSocket { error: std::io::Error },
    Stop,
}

impl ModelAction for ClientReaderAction {}

impl ClientReader {
    fn new(fd: RawFd, client_id: ClientId) -> (ClientReaderId, Self) {
        let id = ClientReader::next_id();
        let read_buffer = Buffer::new();
        let neof = 0;
        let this = Self { fd, id, client_id, read_buffer, neof, recvmsg_op_id: None };
        (id, this)
    }

    fn next_id() -> ClientReaderId {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        pub static CLIENT_READER_ID: AtomicU64 = AtomicU64::new(0);
        let id = CLIENT_READER_ID.fetch_add(1, Relaxed);
        ClientReaderId(id)
    }

    fn is_eof(&mut self, buffer: &[u8]) -> bool {
        if !buffer.is_empty() {
            self.neof = 0;
        } else {
            self.neof += 1;
            // Number of EOF (len == 0) received
            // Consider EOF reached after 2
            // https://github.com/facebook/rocksdb/pull/6441#issuecomment-589843435
            if self.neof == 2 {
                return true;
            }
        }
        false
    }

    fn dispatch_recvmsg(&mut self, dispatcher: &mut Dispatcher) {
        let recvmsg_op_id = RingId::fresh();
        self.recvmsg_op_id = Some(recvmsg_op_id);
        dispatcher.dispatch(IoUringAction::Recvmsg {
            id: Some(recvmsg_op_id),
            fd: self.fd,
            dispatch_to: Redispatcher::to_instance(self.id, |result| match result {
                Ok(RecvmsgCompleted { fd: _, buffer, fds }) => {
                    ClientReaderAction::ReadMsg { buffer, fds }
                }
                Err(error) => ClientReaderAction::ErrorOnSocket { error },
            }),
        });
    }

    fn dispatch_close(&self, dispatcher: &mut Dispatcher) {
        dispatcher.dispatch(ClientManagerAction::Close { id: self.client_id });
    }
}

impl Model for ClientReader {
    type State = State;
    type Action = ClientReaderAction;
    const START: Option<Self::Action> = Some(Self::Action::Start);
    const STOP: Option<Self::Action> = Some(Self::Action::Stop);

    fn process(
        &mut self,
        _state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        use ClientReaderAction::*;

        match action {
            Start => {
                self.dispatch_recvmsg(dispatcher);
            }
            ReadMsg { buffer, fds } => {
                self.recvmsg_op_id = None;
                if self.is_eof(&buffer) {
                    self.dispatch_close(dispatcher);
                    return Ok(());
                }
                if !fds.is_empty() {
                    dispatcher.dispatch_to(self.client_id, ClientAction::FdsReceived { fds });
                }
                if self.read_buffer.append(&buffer).is_err() {
                    log::warn!(
                        "client {:?} overflowed its read buffer, disconnecting",
                        self.client_id
                    );
                    self.dispatch_close(dispatcher);
                    return Ok(());
                }
                loop {
                    let msg: &[u8] = match self.read_buffer.get_whole_message() {
                        Ok(Some(msg)) => msg,
                        Ok(None) => {
                            self.dispatch_recvmsg(dispatcher);
                            return Ok(());
                        }
                        Err(()) => {
                            log::warn!(
                                "malformed Wayland message header from client {:?}, disconnecting",
                                self.client_id
                            );
                            self.dispatch_close(dispatcher);
                            return Ok(());
                        }
                    };
                    let request: RawRequest = match msg.try_into() {
                        Ok(request) => request,
                        Err(()) => {
                            log::warn!(
                                "malformed Wayland message from client {:?}, disconnecting",
                                self.client_id
                            );
                            self.dispatch_close(dispatcher);
                            return Ok(());
                        }
                    };
                    dispatcher.dispatch_to(self.client_id, ClientAction::MsgReceived { request });
                    self.read_buffer.consume_msg();
                }
            }
            ErrorOnSocket { error } => {
                self.recvmsg_op_id = None;
                log::error!("An error occured on the socket of {:?}: {:?}", self.client_id, error);
                // Dispatch an action stop our Model
                self.dispatch_close(dispatcher);
            }
            Stop => {
                if let Some(recvmsg_op_id) = self.recvmsg_op_id.take() {
                    dispatcher.dispatch(IoUringAction::Cancel { target: recvmsg_op_id });
                }
            }
        };

        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct RawEvent {
    pub object_id: u32,
    pub request_id: u16,
    pub arguments: Arguments,
    fds: Vec<Rc<OwnedFd>>,
}

pub trait EventWriter: Constants + Sized {
    type Event: 'static + std::fmt::Debug;
    /// Helper method, for loggings
    fn object_id(&self) -> WaylandId;
    fn to_raw_event(&self, event: Self::Event) -> RawEvent;
    fn send_event(&self, event: Self::Event, dispatcher: &mut ClientDispatcher) {
        Client::log_event::<Self>(self, &event, dispatcher);
        dispatcher.send_event(self.to_raw_event(event));
    }
    /// Send `wl_display.error` with this object's id as the source of the error.
    fn send_error(&self, dispatcher: &mut ClientDispatcher, code: u32, message: impl AsRef<str>) {
        dispatcher.send_wl_display_error(self.object_id(), code, message.as_ref());
    }
}

impl RawEvent {
    pub fn new(id: WaylandId, req_id: u16, nargs: usize) -> Self {
        Self {
            object_id: id.into(),
            request_id: req_id,
            arguments: Arguments {
                // + 2 for object_id + (length | req_id) on serialization
                args: VecDeque::with_capacity(nargs + 2),
            },
            fds: Vec::default(),
        }
    }

    fn push(&mut self, value: u32) {
        self.arguments.args.push_back(value);
    }

    pub fn uint(&mut self, uint: u32) {
        self.push(uint);
    }

    pub fn int(&mut self, int: i32) {
        self.push(int as u32);
    }

    pub fn id<I>(&mut self, id: I)
    where
        I: Into<u32>,
    {
        self.push(id.into());
    }

    pub fn new_id_with_interface<I>(&mut self, id: I) -> Result<I, ParserError>
    where
        I: Into<WaylandId> + Copy,
    {
        let w: WaylandId = id.into();
        self.id(w);
        Ok(id)
    }

    /// A null Wayland string. The length word is 0 and no bytes follow.
    pub fn null_string(&mut self) {
        self.push(0);
    }

    pub fn string<S: AsRef<str>>(&mut self, s: S) {
        let s = s.as_ref();
        let len: u32 = s.len().try_into().unwrap();
        self.push(len + 1); // +1 for terminating null byte

        let null_byte = std::iter::once(0);
        let mut iter = s
            .as_bytes()
            .iter()
            .copied()
            .chain(null_byte)
            .array_chunks::<4>();
        for bytes in &mut iter {
            self.push(u32::from_ne_bytes(bytes));
        }
        let remainder = iter.into_remainder();
        let remainder = remainder.as_slice();
        if !remainder.is_empty() {
            let mut bytes = [0u8; 4];
            bytes[..remainder.len()].copy_from_slice(remainder);
            self.push(u32::from_ne_bytes(bytes));
        }
    }

    /// Wayland `fixed` is a signed 24.8 value in the wire format.
    pub fn fixed(&mut self, fixed: f32) {
        let v = (fixed * 256.0).round() as i32;
        self.int(v);
    }

    pub fn array(&mut self, array: Array) {
        let bytes = array.as_bytes();
        let len: u32 = bytes.len().try_into().unwrap();
        self.push(len);
        let mut chunks = bytes.chunks_exact(4);
        for chunk in chunks.by_ref() {
            self.push(u32::from_ne_bytes(chunk.try_into().unwrap()));
        }
        let remainder = chunks.remainder();
        if !remainder.is_empty() {
            let mut padded = [0u8; 4];
            padded[..remainder.len()].copy_from_slice(remainder);
            self.push(u32::from_ne_bytes(padded));
        }
    }

    pub fn fd(&mut self, fd: Rc<OwnedFd>) {
        self.fds.push(fd)
    }

    fn take_fds(&mut self) -> Vec<Rc<OwnedFd>> {
        std::mem::take(&mut self.fds)
    }

    pub fn into_bytes(self) -> Box<[u8]> {
        // let cloned = self.clone();

        let mut words = self.arguments.args;
        let length = words.len() + 2;

        let length: u16 = (length * 4).try_into().unwrap();
        let word = (length as u32) << 16 | self.request_id as u32;

        words.push_front(word);
        words.push_front(self.object_id);

        let bytes: Box<[u8]> = words.into_iter().flat_map(u32::to_ne_bytes).collect();

        // let req: RawRequest = (&*bytes).try_into().unwrap();
        // eprintln!("req parsed =     {:?}", req);
        // assert_eq!(req.arguments, cloned.arguments);
        // assert_eq!(req.object_id, cloned.object_id);
        // assert_eq!(req.request_id, cloned.request_id);

        bytes
    }
}

#[derive(Debug, derive_more::Deref, derive_more::DerefMut)]
pub struct RawRequest<'a> {
    pub object_id: u32,
    pub request_id: u16,
    #[deref]
    #[deref_mut]
    pub arguments: Arguments,
    pub fds: Option<&'a mut VecDeque<OwnedFd>>,
}

impl RawRequest<'_> {
    pub fn object_id(&self) -> WaylandId {
        WaylandId::from(self.object_id)
    }

    pub fn fd(&mut self) -> Result<Rc<OwnedFd>, ParserError> {
        self.fds
            .as_mut()
            .unwrap()
            .pop_front()
            .map(Rc::new)
            .ok_or(ParserError::MissingFileDescriptor)
    }
}

/// Wire request paired with optional validation of `new_id` arguments against a client's
/// live object table.
#[derive(derive_more::Deref, derive_more::DerefMut)]
pub struct RequestDecoder<'a> {
    #[deref]
    #[deref_mut]
    req: RawRequest<'a>,
    live_objects: Option<&'a BTreeMap<WaylandId, ClientObjectEntry>>,
    seen_inline: [u32; 4],
    seen_len: usize,
    seen_overflow: Vec<u32>,
}

impl<'a> RequestDecoder<'a> {
    fn for_client(
        req: RawRequest<'a>,
        live_objects: &'a BTreeMap<WaylandId, ClientObjectEntry>,
    ) -> Self {
        Self {
            req,
            live_objects: Some(live_objects),
            seen_inline: [0; 4],
            seen_len: 0,
            seen_overflow: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn without_client(req: RawRequest<'a>) -> Self {
        Self {
            req,
            live_objects: None,
            seen_inline: [0; 4],
            seen_len: 0,
            seen_overflow: Vec::new(),
        }
    }

    fn validate_new_id(&mut self, id: u32) -> Result<(), ParserError> {
        let Some(live_objects) = self.live_objects else {
            return Ok(());
        };
        if id == 0
            || id >= MIN_SERVER_ID
            || live_objects.contains_key(&WaylandId::from(id))
            || self.seen_inline[..self.seen_len].contains(&id)
            || self.seen_overflow.contains(&id)
        {
            return Err(ParserError::InvalidNewId(id));
        }
        if self.seen_len < self.seen_inline.len() {
            self.seen_inline[self.seen_len] = id;
            self.seen_len += 1;
        } else {
            self.seen_overflow.push(id);
        }
        Ok(())
    }

    /// Pop and validate a typed `new_id` argument.
    pub fn new_id<I: From<u32>>(&mut self) -> Result<I, ParserError> {
        let id = self.req.arguments.uint()?;
        self.validate_new_id(id)?;
        Ok(id.into())
    }

    /// Pop and validate an untyped `new_id` argument (interface string, version, id).
    pub fn new_id_with_interface<I: From<u32>>(&mut self) -> Result<(I, u32), ParserError> {
        let (id, version) = self.req.arguments.new_id_with_interface::<u32>()?;
        self.validate_new_id(id)?;
        Ok((id.into(), version))
    }
}

impl TryFrom<&[u8]> for RawRequest<'static> {
    type Error = ();

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        if value.len() < 8 {
            return Err(());
        }

        let object_id = u32::from_ne_bytes(value[0..4].try_into().unwrap());
        let word = u32::from_ne_bytes(value[4..8].try_into().unwrap());

        let len = (word >> 16) as usize;
        let request_id = (word & 0xFFFF) as u16;

        if len % 4 != 0 {
            return Err(()); // Invalid
        }

        let args = value[8..]
            .iter()
            .copied()
            .array_chunks::<4>()
            .map(u32::from_ne_bytes)
            .collect();

        Ok(Self {
            object_id,
            request_id,
            arguments: Arguments { args },
            fds: None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arguments {
    args: VecDeque<u32>,
}

#[cfg(test)]
impl Arguments {
    pub(crate) fn from_words(args: VecDeque<u32>) -> Self {
        Self { args }
    }
}

impl Arguments {
    fn pop(&mut self) -> Result<u32, ParserError> {
        self.args.pop_front().ok_or(ParserError::Malformed)
    }

    pub fn uint(&mut self) -> Result<u32, ParserError> {
        self.pop()
    }

    pub fn int(&mut self) -> Result<i32, ParserError> {
        self.uint().map(|uint| uint as i32)
    }

    pub fn id<I>(&mut self) -> Result<I, ParserError>
    where
        I: From<u32>,
    {
        self.pop().map(Into::into)
    }

    /// Parses Wayland `new_id` marshalling: interface name, client-requested version, object id.
    pub fn new_id_with_interface<I>(&mut self) -> Result<(I, u32), ParserError>
    where
        I: From<u32>,
    {
        let _interface_name = self.string()?;
        let requested_version = self.uint()?;
        let id = self.id()?;
        Ok((id, requested_version))
    }

    pub fn string(&mut self) -> Result<String, ParserError> {
        let len = self.uint()? as usize;
        if len == 0 {
            return Ok(String::new()); // null string; handlers treat "" as null
        }
        let nwords = len.next_multiple_of(4) / 4;
        let mut bytes = Vec::with_capacity(nwords * 4);
        for _ in 0..nwords {
            bytes.extend(u32::to_ne_bytes(self.pop()?));
        }
        if bytes[len - 1] != 0 || bytes[..len - 1].contains(&0) {
            return Err(ParserError::InvalidString);
        }
        bytes.truncate(len - 1);
        String::from_utf8(bytes).map_err(|_| ParserError::InvalidString)
    }

    pub fn fixed(&mut self) -> Result<f32, ParserError> {
        let v = self.int()?;
        Ok(v as f32 / 256.0)
    }

    /// Wayland array: a byte length, then the contents padded to a 32-bit boundary.
    pub fn array(&mut self) -> Result<Array, ParserError> {
        let len = self.uint()? as usize;
        let nwords = len.next_multiple_of(4) / 4;
        let mut bytes = Vec::with_capacity(nwords * 4);
        for _ in 0..nwords {
            bytes.extend_from_slice(&self.pop()?.to_ne_bytes());
        }
        bytes.truncate(len);
        Ok(Array(bytes))
    }

    pub fn fd(&mut self) -> Result<RawFd, ParserError> {
        // Implemented by `RawRequest`
        Err(ParserError::Malformed)
    }
}

#[cfg(test)]
mod clients_wire_tests {
    use std::{
        collections::VecDeque,
        os::fd::{FromRawFd, IntoRawFd, OwnedFd},
        rc::Rc,
    };

    use {
        super::{Arguments, Buffer, ParserError, RawEvent, RawRequest, RequestDecoder},
        crate::protocol_generated::{Array, WaylandId},
    };

    /// The wire bytes of a message for `object_id` with `opcode` and `args`.
    fn wire_message(object_id: u32, opcode: u16, args: &[u32]) -> Vec<u8> {
        let len = (8 + args.len() * 4) as u32;
        let mut words = vec![object_id, len << 16 | opcode as u32];
        words.extend_from_slice(args);
        words.into_iter().flat_map(u32::to_ne_bytes).collect()
    }

    #[test]
    fn buffer_waits_for_the_rest_of_a_split_message() {
        let mut buffer = Buffer::new();
        // Stale bytes from an earlier, longer message must not be taken for the tail.
        buffer
            .append(&wire_message(9, 9, &[0xdead_beef; 4]))
            .unwrap();
        buffer.consume_msg();
        assert_eq!(buffer.len(), 0);

        let message = wire_message(3, 1, &[11, 22, 33]);
        buffer.append(&message[..12]).unwrap();
        assert_eq!(buffer.get_whole_message(), Ok(None));
        // Nothing to consume yet: this used to abort the compositor.
        buffer.consume_msg();
        assert_eq!(buffer.len(), 12);

        buffer.append(&message[12..]).unwrap();
        assert_eq!(buffer.get_whole_message(), Ok(Some(message.as_slice())));
        let request = RawRequest::try_from(buffer.get_whole_message().unwrap().unwrap()).unwrap();
        assert_eq!(request.arguments, Arguments { args: VecDeque::from([11, 22, 33]) });
        buffer.consume_msg();
        assert_eq!(buffer.len(), 0);
    }

    #[test]
    fn buffer_waits_for_a_split_header() {
        let mut buffer = Buffer::new();
        let message = wire_message(3, 1, &[]);
        buffer.append(&message[..5]).unwrap();
        assert_eq!(buffer.get_whole_message(), Ok(None));
        buffer.append(&message[5..]).unwrap();
        assert_eq!(buffer.get_whole_message(), Ok(Some(message.as_slice())));
    }

    #[test]
    fn buffer_keeps_the_messages_following_a_consumed_one() {
        let mut buffer = Buffer::new();
        let first = wire_message(3, 1, &[1]);
        let second = wire_message(4, 2, &[2, 3]);
        let mut bytes = first.clone();
        bytes.extend_from_slice(&second);
        buffer.append(&bytes[..bytes.len() - 4]).unwrap();
        assert_eq!(buffer.get_whole_message(), Ok(Some(first.as_slice())));
        buffer.consume_msg();
        assert_eq!(buffer.get_whole_message(), Ok(None));
        buffer.append(&bytes[bytes.len() - 4..]).unwrap();
        assert_eq!(buffer.get_whole_message(), Ok(Some(second.as_slice())));
    }

    #[test]
    fn buffer_holds_the_longest_message_after_a_full_read_of_leftovers() {
        use crate::io_uring::model::RECVMSG_BUFFER_LEN;

        // The longest message the header can declare, fed by full-size reads that each
        // leave the buffer one byte short of it or less.
        let args = vec![7u32; (65532 - 8) / 4];
        let message = wire_message(3, 1, &args);
        assert_eq!(message.len(), 65532);
        let mut stream = message.clone();
        stream.extend_from_slice(&message);

        let mut buffer = Buffer::new();
        let mut seen = 0;
        for chunk in stream.chunks(RECVMSG_BUFFER_LEN) {
            buffer.append(chunk).unwrap();
            while let Some(len) = buffer.get_whole_message().unwrap().map(<[u8]>::len) {
                assert_eq!(buffer.get_whole_message(), Ok(Some(message.as_slice())));
                assert_eq!(len, message.len());
                buffer.consume_msg();
                seen += 1;
            }
        }
        assert_eq!(seen, 2);
        assert_eq!(buffer.len(), 0);

        // The worst case: one byte short of the longest message, then a full read.
        buffer.append(&message[..message.len() - 1]).unwrap();
        assert_eq!(buffer.get_whole_message(), Ok(None));
        buffer.append(&vec![0u8; RECVMSG_BUFFER_LEN]).unwrap();
    }

    #[test]
    fn buffer_refuses_bytes_beyond_its_capacity_without_panicking() {
        use crate::io_uring::model::RECVMSG_BUFFER_LEN;

        let mut buffer = Buffer::new();
        let read = vec![0xffu8; RECVMSG_BUFFER_LEN];
        let mut accepted = 0;
        while buffer.append(&read).is_ok() {
            accepted += 1;
            assert!(accepted < 16);
        }
        assert_eq!(buffer.len(), accepted * RECVMSG_BUFFER_LEN);
        assert!(buffer.append(&read).is_err());
    }

    #[test]
    fn buffer_rejects_an_impossible_message_length() {
        for len in [0u32, 4, 7, 10] {
            let mut buffer = Buffer::new();
            let header: Vec<u8> = [1u32, len << 16]
                .into_iter()
                .flat_map(u32::to_ne_bytes)
                .collect();
            buffer.append(&header).unwrap();
            assert_eq!(buffer.get_whole_message(), Err(()), "length {len}");
        }
    }

    #[test]
    fn arguments_array_reads_padded_words() {
        let mut args = VecDeque::new();
        args.push_back(8);
        args.push_back(0x1111);
        args.push_back(0x2222);
        let mut args = Arguments::from_words(args);
        assert_eq!(args.array().unwrap().to_u32s(), vec![0x1111, 0x2222]);

        let mut partial = VecDeque::new();
        partial.push_back(2);
        partial.push_back(u32::from_ne_bytes([1, 2, 0, 0]));
        let mut partial = Arguments::from_words(partial);
        assert_eq!(partial.array().unwrap().as_bytes(), &[1, 2]);
        assert!(partial.uint().is_err());
    }

    fn array_message(payload: &[u8]) -> Box<[u8]> {
        let mut event = RawEvent::new(WaylandId::from(1), 0, 1);
        event.array(Array(payload.to_vec()));
        event.into_bytes()
    }

    #[test]
    fn array_byte_lengths_round_trip_with_zero_padding() {
        for len in [0usize, 2, 4, 6, 8, 9] {
            let payload: Vec<u8> = (0..len)
                .map(|index| (index as u8).wrapping_add(1))
                .collect();
            let bytes = array_message(&payload);
            let declared = u32::from_ne_bytes(bytes[8..12].try_into().unwrap()) as usize;
            assert_eq!(declared, payload.len(), "declared length for {len} bytes");
            let padded = payload.len().next_multiple_of(4);
            let body = &bytes[12..12 + padded];
            assert_eq!(&body[..payload.len()], payload.as_slice());
            assert!(body[payload.len()..].iter().all(|byte| *byte == 0));

            let mut request = RawRequest::try_from(bytes.as_ref()).unwrap();
            assert_eq!(request.array().unwrap().as_bytes(), payload.as_slice());
            assert!(request.uint().is_err());
        }
    }

    #[test]
    fn array_u32_words_keep_their_wire_words() {
        let words = [0x1111u32, 0x2222];
        let mut event = RawEvent::new(WaylandId::from(1), 0, 1);
        event.array(Array::from_u32s(&words));
        let bytes = event.into_bytes();
        let body: Vec<u32> = bytes[8..]
            .chunks_exact(4)
            .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
            .collect();
        assert_eq!(body, vec![8, 0x1111, 0x2222]);
        assert_eq!(Array::from_u32s(&words).to_u32s(), words);
    }

    #[test]
    fn array_u16_indices_pack_without_padding_in_the_length() {
        let indices = [1u16, 2, 3];
        let array = Array::from_u16s(&indices);
        assert_eq!(array.as_bytes().len(), 6);
        let bytes = array_message(array.as_bytes());
        let declared = u32::from_ne_bytes(bytes[8..12].try_into().unwrap());
        assert_eq!(declared, 6);
        let mut packed = Vec::new();
        for index in indices {
            packed.extend_from_slice(&index.to_ne_bytes());
        }
        assert_eq!(&bytes[12..18], packed.as_slice());
        assert_eq!(&bytes[18..20], &[0, 0]);
    }

    #[test]
    #[should_panic(expected = "not a multiple of 4")]
    fn array_to_u32s_rejects_a_partial_word() {
        let _ = Array(vec![1, 2]).to_u32s();
    }

    #[test]
    fn arguments_string_rejects_invalid_utf8() {
        let mut args = VecDeque::new();
        args.push_back(2);
        args.push_back(u32::from_ne_bytes([0xFFu8, 0xFF, 0, 0]));
        let mut a = Arguments { args };
        assert_eq!(a.string(), Err(ParserError::InvalidString));
    }

    #[test]
    fn arguments_null_string_is_empty() {
        let mut args = Arguments { args: VecDeque::from([0]) };
        assert_eq!(args.string().unwrap(), "");
        assert!(args.uint().is_err());
    }

    #[test]
    fn arguments_string_rejects_a_missing_terminator() {
        let mut args = Arguments {
            args: VecDeque::from([2, u32::from_ne_bytes([b'a', b'b', 0, 0])]),
        };
        assert_eq!(args.string(), Err(ParserError::InvalidString));
    }

    #[test]
    fn arguments_string_rejects_an_embedded_nul() {
        let mut args = Arguments {
            args: VecDeque::from([4, u32::from_ne_bytes([b'a', 0, b'b', 0])]),
        };
        assert_eq!(args.string(), Err(ParserError::InvalidString));
    }

    #[test]
    fn arguments_string_round_trips_with_the_writer() {
        let mut event = RawEvent::new(WaylandId::from(1), 0, 1);
        event.string("hello");
        let mut args = Arguments { args: event.arguments.args };
        assert_eq!(args.string().unwrap(), "hello");
        assert!(args.uint().is_err());
    }

    #[test]
    fn arguments_fixed_roundtrip() {
        let v = (1.5f32 * 256.0).round() as i32 as u32;
        let mut a = Arguments { args: VecDeque::from([v]) };
        assert!((a.fixed().unwrap() - 1.5f32).abs() < 0.002);
    }

    #[test]
    fn raw_request_try_from_rejects_short_buffer() {
        assert!(RawRequest::try_from([1u8, 0, 0, 0].as_slice()).is_err());
    }

    #[test]
    fn malformed_opcodes_fail_for_core_shell_buffer_and_extension() {
        use crate::{
            object::Parser,
            wayland_objects::{
                wl_buffer::WlBuffer, wl_registry::WlRegistry, wp_viewporter::WpViewporter,
                xdg_surface::XdgSurface,
            },
        };

        let request = |opcode| RawRequest {
            object_id: 1,
            request_id: opcode,
            arguments: Arguments { args: VecDeque::new() },
            fds: None,
        };
        assert!(WlRegistry::parse_request(RequestDecoder::without_client(request(50))).is_err());
        assert!(XdgSurface::parse_request(RequestDecoder::without_client(request(50))).is_err());
        assert!(WlBuffer::parse_request(RequestDecoder::without_client(request(50))).is_err());
        assert!(WpViewporter::parse_request(RequestDecoder::without_client(request(50))).is_err());
    }

    #[test]
    fn a_malformed_request_disconnects_only_that_client() {
        use crate::{runner::Dispatcher, wayland_objects::wl_display::WlDisplay};

        use super::{Client, ClientId, ClientManagerAction};

        let mut client = Client::new_for_tests(ClientId::from_raw(7));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let request = RawRequest {
            object_id: 5,
            request_id: 50,
            arguments: Arguments { args: VecDeque::new() },
            fds: None,
        };
        assert!(matches!(
            client.parse::<WlDisplay>(request, &mut client_dispatcher),
            Err(crate::object::AbortRequest::Malformed)
        ));
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(7))
        }));
    }

    #[test]
    fn raw_request_fd_consumes_owned_fd_queue() {
        let raw = std::fs::File::open("/dev/null").unwrap().into_raw_fd();
        let mut fds = VecDeque::from([unsafe { OwnedFd::from_raw_fd(raw) }]);
        let mut request = RawRequest {
            object_id: 1,
            request_id: 2,
            arguments: Arguments { args: VecDeque::new() },
            fds: Some(&mut fds),
        };

        let returned = request.fd().unwrap();
        assert_eq!(Rc::strong_count(&returned), 1);
        drop(returned);

        assert!(fds.is_empty());
    }
}

#[cfg(test)]
mod surface_output_refresh_tests {
    use crate::{
        clients::{Client, ClientId, Resolved},
        runner::Dispatcher,
        state::{BackendOutputRef, DrmId, FractionalScale, ObjectId},
        test_support::{state_for_tests, test_output_drm1},
        wayland_objects::{wl_surface::WlSurface, wp_fractional_scale_v1::WpFractionalScaleV1},
    };

    #[test]
    fn refresh_surface_outputs_resends_fractional_scale_when_output_scale_changes() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(9));
        let output_id = state.insert_output(test_output_drm1(0, 0, 200, 120));
        let surface_id = crate::protocol_generated::WlSurfaceId::from(10u32);
        let fractional_id = crate::protocol_generated::WpFractionalScaleV1Id::from(11u32);
        let (surface_resolved, _) =
            client.insert_object(&mut state, WlSurface::new(surface_id, client.client_id(), 6));
        let surface_object_id = surface_resolved.object_id();
        state.register_root_surface(surface_resolved);

        let fractional_object_id = state.insert_object(WpFractionalScaleV1::new(
            fractional_id,
            Resolved::new(client.client_id(), surface_id, surface_object_id),
        ));
        {
            let surface = state
                .objects
                .try_ref_object_mut::<WlSurface>(surface_object_id)
                .unwrap();
            surface
                .set_fractional_scale_object(Resolved::new(
                    client.client_id(),
                    fractional_id,
                    fractional_object_id,
                ))
                .unwrap();
            assert!(surface.assign_xwayland_role());
            surface.set_xwayland_shown(true);
            surface.test_map(ObjectId::from(999usize), 0, 0, 200, 120);
        }

        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client.refresh_surface_outputs(&mut state, &mut client_dispatcher);
        }
        assert!(dispatcher.test_has_sent_event(|_| true));

        state.outputs.try_get_mut(output_id).unwrap().scale = FractionalScale::ONE_POINT_FIVE;
        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client.refresh_surface_outputs(&mut state, &mut client_dispatcher);
        }
        assert!(dispatcher.test_has_sent_event(|_| true));

        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client.refresh_surface_outputs(&mut state, &mut client_dispatcher);
        }
        assert!(!dispatcher.test_has_sent_event(|_| true));
    }

    fn mapped_root(
        client: &mut Client,
        state: &mut crate::state::State,
        surface_id: u32,
        buffer_id: usize,
    ) -> Resolved<crate::protocol_generated::WlSurfaceId> {
        let surface_id = crate::protocol_generated::WlSurfaceId::from(surface_id);
        let (surface, _) =
            client.insert_object(state, WlSurface::new(surface_id, client.client_id(), 6));
        state.register_root_surface(surface);
        crate::test_support::mark_test_xwayland_shown(state, surface);
        surface
            .ref_mut(state)
            .test_map(ObjectId::from(buffer_id), 0, 0, 20, 20);
        surface
    }

    #[test]
    fn targeted_refresh_updates_only_that_root() {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(9));
        let output_id = state.insert_output(test_output_drm1(0, 0, 200, 120));
        let surface_a = mapped_root(&mut client, &mut state, 10, 901);
        let surface_b = mapped_root(&mut client, &mut state, 11, 902);

        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client.refresh_surface_tree_outputs_for_root(
                &mut state,
                &mut client_dispatcher,
                surface_a,
            );
        }
        assert!(surface_a.rref(&state).contains_output(output_id));
        assert!(!surface_b.rref(&state).contains_output(output_id));

        {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            client.refresh_surface_outputs(&mut state, &mut client_dispatcher);
        }
        assert!(surface_b.rref(&state).contains_output(output_id));
    }

    #[test]
    fn targeted_refresh_ignores_other_clients_root() {
        let mut state = state_for_tests();
        let mut owner = Client::new_for_tests(ClientId::from_raw(10));
        let mut other = Client::new_for_tests(ClientId::from_raw(9));
        let output_id = state.insert_output(test_output_drm1(0, 0, 200, 120));
        let surface = mapped_root(&mut owner, &mut state, 10, 903);

        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = other.test_dispatcher(&mut dispatcher);
            other.refresh_surface_tree_outputs_for_root(
                &mut state,
                &mut client_dispatcher,
                surface,
            );
        }
        assert!(!surface.rref(&state).contains_output(output_id));
        assert!(!dispatcher.test_has_sent_event(|_| true));
    }

    #[test]
    fn protocol_visibility_skips_disabled_outputs_without_layout_bounds() {
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let enabled = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 1, 0, 0, 100, 100,
        ));
        let disabled = state.insert_output(crate::test_support::test_output_with_crtc_name(
            backend, 2, 100, 0, 100, 100,
        ));
        state.outputs.try_get_mut(disabled).unwrap().enabled = false;

        let surface_id = crate::protocol_generated::WlSurfaceId::from(12u32);
        let (surface_resolved, _) = Client::new_for_tests(ClientId::from_raw(9))
            .insert_object(&mut state, WlSurface::new(surface_id, ClientId::from_raw(9), 6));
        state.register_root_surface(surface_resolved);
        crate::test_support::mark_test_xwayland_shown(&mut state, surface_resolved);
        state
            .objects
            .get_mut(surface_resolved.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_map(ObjectId::from(998usize), 10, 10, 20, 20);

        assert_eq!(state.output_bounds(enabled).is_some(), true);
        assert!(crate::scene::visibility::root_has_protocol_visibility(&state, surface_resolved));
    }
}

#[cfg(test)]
mod socket_shutdown_tests {
    use std::{cell::RefCell, io::Read, os::unix::net::UnixStream, rc::Rc};

    use {
        super::*,
        crate::{
            runner::{Runner, ShutdownReason},
            test_support::state_for_tests,
        },
    };

    fn temp_socket() -> (crate::test_support::Temp, PathBuf) {
        let dir = crate::test_support::Temp::new_dir().unwrap();
        let path = dir.to_path_buf().join("wayland-test");
        (dir, path)
    }

    fn socket_pair() -> (RawFd, UnixStream) {
        use std::os::fd::IntoRawFd as _;
        let (server, client) = UnixStream::pair().unwrap();
        let server: RawFd = server.into_raw_fd();
        (server, client)
    }

    #[test]
    fn stop_closes_every_client_and_cancels_accept() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        manager
            .process(&mut state, ClientManagerAction::Start, &mut dispatcher)
            .unwrap();
        let (first, _first_peer) = socket_pair();
        let (second, _second_peer) = socket_pair();
        manager
            .process(
                &mut state,
                ClientManagerAction::NewClient { new_client: first },
                &mut dispatcher,
            )
            .unwrap();
        manager
            .process(
                &mut state,
                ClientManagerAction::NewClient { new_client: second },
                &mut dispatcher,
            )
            .unwrap();
        manager
            .process(&mut state, ClientManagerAction::Stop, &mut dispatcher)
            .unwrap();

        assert!(dispatcher.test_stop_queued(ClientId(0)));
        assert!(dispatcher.test_stop_queued(ClientId(1)));
        assert_eq!(
            dispatcher.test_count_queued_action(|action: &IoUringAction| {
                matches!(action, IoUringAction::Cancel { .. })
            }),
            1
        );
        assert!(!path.exists());
    }

    #[test]
    fn repeated_stop_cancels_accept_once() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        manager
            .process(&mut state, ClientManagerAction::Start, &mut dispatcher)
            .unwrap();
        manager
            .process(&mut state, ClientManagerAction::Stop, &mut dispatcher)
            .unwrap();
        manager
            .process(&mut state, ClientManagerAction::Stop, &mut dispatcher)
            .unwrap();
        assert_eq!(
            dispatcher.test_count_queued_action(|action: &IoUringAction| {
                matches!(action, IoUringAction::Cancel { .. })
            }),
            1
        );
    }

    #[test]
    fn shutdown_does_not_accept_a_new_client() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        manager
            .process(&mut state, ClientManagerAction::Start, &mut dispatcher)
            .unwrap();
        manager
            .process(&mut state, ClientManagerAction::Stop, &mut dispatcher)
            .unwrap();
        let accepts = dispatcher.test_count_queued_action(|action: &IoUringAction| {
            matches!(action, IoUringAction::Accept { .. })
        });

        let (server, mut peer) = socket_pair();
        peer.set_nonblocking(true).unwrap();
        manager
            .process(
                &mut state,
                ClientManagerAction::NewClient { new_client: server },
                &mut dispatcher,
            )
            .unwrap();
        manager
            .process(
                &mut state,
                ClientManagerAction::AcceptFailed { errno: Some(libc::ECONNABORTED) },
                &mut dispatcher,
            )
            .unwrap();

        let mut buffer = [0];
        assert_eq!(peer.read(&mut buffer).unwrap(), 0);
        assert!(!dispatcher.test_stop_queued(ClientId(0)));
        assert_eq!(
            dispatcher.test_count_queued_action(|action: &IoUringAction| {
                matches!(action, IoUringAction::Accept { .. })
            }),
            accepts
        );
    }

    #[test]
    fn accept_pauses_on_fd_exhaustion_until_a_client_closes() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let accepts = |dispatcher: &Dispatcher| {
            dispatcher.test_count_queued_action(|action: &IoUringAction| {
                matches!(action, IoUringAction::Accept { .. })
            })
        };
        manager
            .process(&mut state, ClientManagerAction::Start, &mut dispatcher)
            .unwrap();
        let armed = accepts(&dispatcher);
        assert_eq!(armed, 1);

        for errno in [libc::EMFILE, libc::ENFILE] {
            manager
                .process(
                    &mut state,
                    ClientManagerAction::AcceptFailed { errno: Some(errno) },
                    &mut dispatcher,
                )
                .unwrap();
            // Not re-armed: it would fail again at once.
            assert_eq!(accepts(&dispatcher), armed);
        }

        let (server, _peer) = socket_pair();
        manager
            .process(
                &mut state,
                ClientManagerAction::NewClient { new_client: server },
                &mut dispatcher,
            )
            .unwrap();
        manager
            .process(&mut state, ClientManagerAction::Close { id: ClientId(0) }, &mut dispatcher)
            .unwrap();
        assert_eq!(accepts(&dispatcher), armed + 1);
    }

    #[test]
    fn stale_socket_is_replaced_and_drop_unlinks_it() {
        let (_dir, path) = temp_socket();
        std::fs::write(&path, b"stale").unwrap();
        let manager = ClientManager::bind(&path).unwrap();
        UnixStream::connect(&path).unwrap();
        drop(manager);
        assert!(!path.exists());

        std::fs::write(&path, b"stale").unwrap();
        let manager = ClientManager::bind(&path).unwrap();
        UnixStream::connect(&path).unwrap();
        drop(manager);
        assert!(!path.exists());
    }

    #[test]
    fn shutdown_closes_clients_and_unlinks_before_returning() {
        let (_dir, path) = temp_socket();
        let manager = ClientManager::bind(&path).unwrap();
        let mut runner = Runner::with_state(state_for_tests());
        runner.add_model(Box::new(manager));
        let (server, _peer) = socket_pair();
        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(ClientManagerAction::NewClient { new_client: server });
        dispatcher.request_shutdown(ShutdownReason::Quit);
        let outcome = runner.run(dispatcher);

        assert_eq!(outcome.code, 0);
        assert!(!path.exists());
        assert!(!runner.test_has_model::<ClientManager>());
        assert!(!runner.test_has_instance(ClientId(0)));
    }

    #[test]
    fn quit_unlinks_the_socket_and_the_next_session_can_bind_it() {
        let (_dir, path) = temp_socket();
        let manager = ClientManager::bind(&path).unwrap();
        let state = state_for_tests();
        let watcher = crate::config::ConfigWatcher::try_new(&state.config).unwrap();
        let mut runner = Runner::with_state(state);
        runner.add_model(Box::new(manager));
        runner.add_model(Box::new(watcher));
        runner.add_model(Box::new(crate::drm::VisualAnimationPump::new()));
        let mut dispatcher = Dispatcher::default();
        dispatcher.request_shutdown(ShutdownReason::Quit);
        dispatcher
            .request_shutdown(ShutdownReason::Fatal { source: "late", message: "ignored".into() });
        let outcome = runner.run(dispatcher);

        assert_eq!(outcome.code, 0);
        assert_eq!(outcome.reason, ShutdownReason::Quit);
        assert_eq!(outcome.diagnostics, vec!["late: ignored".to_string()]);
        assert!(!path.exists());
        assert!(!runner.test_has_model::<ClientManager>());
        assert!(!runner.test_has_model::<crate::config::ConfigWatcher>());
        assert!(!runner.test_has_model::<crate::drm::VisualAnimationPump>());

        let manager = ClientManager::bind(&path).unwrap();
        UnixStream::connect(&path).unwrap();
        drop(manager);
        assert!(!path.exists());
    }

    #[test]
    fn a_fatal_model_still_unlinks_the_socket() {
        let (_dir, path) = temp_socket();
        let manager = ClientManager::bind(&path).unwrap();
        let mut runner = Runner::with_state(state_for_tests());
        runner.add_model(Box::new(manager));
        runner.add_model(Box::new(Boom));
        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(BoomAction::Fail);
        let outcome = runner.run(dispatcher);

        assert_eq!(outcome.code, 1);
        assert!(!path.exists());
        assert!(!runner.test_has_model::<ClientManager>());
    }

    #[test]
    fn an_unsupported_request_does_not_fail_the_session() {
        use std::collections::VecDeque;

        let mut client = Client::new_for_tests(ClientId::from_raw(7));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let request = RawRequest {
            object_id: 1,
            request_id: 50,
            arguments: Arguments { args: VecDeque::new() },
            fds: None,
        };
        assert!(matches!(
            client.parse::<WlDisplay>(request, &mut client_dispatcher),
            Err(AbortRequest::Malformed)
        ));
        assert!(!dispatcher.shutdown_requested());
        assert!(dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
            matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(7))
        }));
        dispatcher.request_shutdown(ShutdownReason::Quit);
        let outcome = Runner::with_state(state_for_tests()).run(dispatcher);
        assert_eq!(outcome.code, 0);
    }

    #[test]
    fn bind_failure_is_an_error() {
        let (_dir, path) = temp_socket();
        let missing = path.join("nested").join("sock");
        match ClientManager::bind(&missing) {
            Err(error) => assert!(error.to_string().contains("bind Wayland socket")),
            Ok(_manager) => panic!("bind succeeded"),
        }
    }

    fn listening_unix_socket() -> (crate::test_support::Temp, Rc<OwnedFd>) {
        let (dir, path) = temp_socket();
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        (dir, Rc::new(OwnedFd::from(listener)))
    }

    fn close_pair() -> (Rc<OwnedFd>, UnixStream) {
        let (ours, peer) = UnixStream::pair().unwrap();
        (Rc::new(OwnedFd::from(ours)), peer)
    }

    fn metadata() -> Rc<SecurityContextMetadata> {
        Rc::new(SecurityContextMetadata {
            sandbox_engine: Some("org.flatpak".into()),
            app_id: Some("org.example.App".into()),
            instance_id: Some("42".into()),
        })
    }

    fn poll_id_of(actions: &[IoUringAction]) -> RingId {
        actions
            .iter()
            .find_map(|action| match action {
                IoUringAction::Poll { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .expect("a close poll")
    }

    fn accept_id_of(actions: &[IoUringAction]) -> RingId {
        actions
            .iter()
            .find_map(|action| match action {
                IoUringAction::Accept { id: Some(id), .. } => Some(*id),
                _ => None,
            })
            .expect("an accept")
    }

    fn accepts_in(actions: &[IoUringAction]) -> usize {
        actions
            .iter()
            .filter(|action| matches!(action, IoUringAction::Accept { .. }))
            .count()
    }

    #[test]
    fn adding_a_security_listener_polls_close_fd_and_accepts() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (_listen_dir, listen) = listening_unix_socket();
        let (close, _close_peer) = close_pair();
        let (listen_raw, close_raw) = (listen.as_raw_fd(), close.as_raw_fd());

        manager
            .process(
                &mut state,
                ClientManagerAction::AddSecurityListener {
                    listen_fd: listen,
                    close_fd: close,
                    metadata: metadata(),
                },
                &mut dispatcher,
            )
            .unwrap();

        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(actions.len(), 2);
        assert!(matches!(&actions[0], IoUringAction::Poll { fd, .. } if *fd == close_raw));
        assert!(matches!(&actions[1], IoUringAction::Accept { fd, .. } if *fd == listen_raw));
    }

    #[test]
    fn a_security_accept_starts_a_sandboxed_client_and_rearms() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (_listen_dir, listen) = listening_unix_socket();
        let (close, _close_peer) = close_pair();
        manager
            .process(
                &mut state,
                ClientManagerAction::AddSecurityListener {
                    listen_fd: listen,
                    close_fd: close,
                    metadata: metadata(),
                },
                &mut dispatcher,
            )
            .unwrap();
        dispatcher.test_take_queued_actions::<IoUringAction>();

        let (new_client, _peer) = socket_pair();
        manager
            .process(
                &mut state,
                ClientManagerAction::SecurityClientAccepted {
                    listener: SecurityListenerId(0),
                    new_client,
                },
                &mut dispatcher,
            )
            .unwrap();

        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId(0),
            |action| matches!(action, ClientAction::Start)
        ));
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(accepts_in(&actions), 1);
    }

    #[test]
    fn a_security_client_carries_the_metadata() {
        let (socket, _peer) = UnixStream::pair().unwrap();
        let client = client_for_security_context(ClientId::from_raw(5), socket.into(), metadata());

        assert_eq!(client.security_context(), Some(&metadata()));
        assert_eq!(client.global_class(), ClientClass { xwayland: false, sandboxed: true });
    }

    #[test]
    fn closing_the_close_fd_stops_the_listener_and_keeps_its_clients() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (_listen_dir, listen) = listening_unix_socket();
        let (close, _close_peer) = close_pair();
        manager
            .process(
                &mut state,
                ClientManagerAction::AddSecurityListener {
                    listen_fd: listen,
                    close_fd: close,
                    metadata: metadata(),
                },
                &mut dispatcher,
            )
            .unwrap();
        let added = dispatcher.test_take_queued_actions::<IoUringAction>();
        let poll_id = poll_id_of(&added);

        let (first, _first_peer) = socket_pair();
        manager
            .process(
                &mut state,
                ClientManagerAction::SecurityClientAccepted {
                    listener: SecurityListenerId(0),
                    new_client: first,
                },
                &mut dispatcher,
            )
            .unwrap();
        let rearmed = dispatcher.test_take_queued_actions::<IoUringAction>();
        let accept_id = accept_id_of(&rearmed);

        manager
            .process(
                &mut state,
                ClientManagerAction::SecurityListenerClosed { listener: SecurityListenerId(0) },
                &mut dispatcher,
            )
            .unwrap();
        let stopped = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(stopped.len(), 2);
        assert!(matches!(&stopped[0], IoUringAction::Cancel { target } if *target == accept_id));
        assert!(matches!(&stopped[1], IoUringAction::PollRemove { target } if *target == poll_id));

        let (second, mut second_peer) = socket_pair();
        second_peer.set_nonblocking(true).unwrap();
        manager
            .process(
                &mut state,
                ClientManagerAction::SecurityClientAccepted {
                    listener: SecurityListenerId(0),
                    new_client: second,
                },
                &mut dispatcher,
            )
            .unwrap();
        let mut buffer = [0u8; 1];
        assert_eq!(second_peer.read(&mut buffer).unwrap(), 0);
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId(1),
            |action| matches!(action, ClientAction::Start)
        ));
        assert!(!dispatcher.test_stop_queued(ClientId(0)));
    }

    #[test]
    fn fatal_accept_errors_stop_the_listener_others_rearm() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (_listen_dir, listen) = listening_unix_socket();
        let (close, _close_peer) = close_pair();
        manager
            .process(
                &mut state,
                ClientManagerAction::AddSecurityListener {
                    listen_fd: listen,
                    close_fd: close,
                    metadata: metadata(),
                },
                &mut dispatcher,
            )
            .unwrap();
        dispatcher.test_take_queued_actions::<IoUringAction>();

        manager
            .process(
                &mut state,
                ClientManagerAction::SecurityAcceptFailed {
                    listener: SecurityListenerId(0),
                    errno: Some(libc::ECONNABORTED),
                },
                &mut dispatcher,
            )
            .unwrap();
        let rearmed = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(rearmed.len(), 1);
        assert_eq!(accepts_in(&rearmed), 1);

        manager
            .process(
                &mut state,
                ClientManagerAction::SecurityAcceptFailed {
                    listener: SecurityListenerId(0),
                    errno: Some(libc::EINVAL),
                },
                &mut dispatcher,
            )
            .unwrap();
        let removed = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(removed.len(), 1);
        assert!(matches!(&removed[0], IoUringAction::PollRemove { .. }));

        manager
            .process(
                &mut state,
                ClientManagerAction::SecurityListenerClosed { listener: SecurityListenerId(0) },
                &mut dispatcher,
            )
            .unwrap();
        assert!(dispatcher
            .test_take_queued_actions::<IoUringAction>()
            .is_empty());
    }

    #[test]
    fn a_listener_at_its_client_cap_stops_accepting_until_one_closes() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (_listen_dir, listen) = listening_unix_socket();
        let (close, _close_peer) = close_pair();
        manager
            .process(
                &mut state,
                ClientManagerAction::AddSecurityListener {
                    listen_fd: listen,
                    close_fd: close,
                    metadata: metadata(),
                },
                &mut dispatcher,
            )
            .unwrap();
        dispatcher.test_take_queued_actions::<IoUringAction>();

        let mut peers = Vec::new();
        for _ in 0..crate::security_context::MAX_CLIENTS_PER_SECURITY_LISTENER {
            let (new_client, peer) = socket_pair();
            peers.push(peer);
            manager
                .process(
                    &mut state,
                    ClientManagerAction::SecurityClientAccepted {
                        listener: SecurityListenerId(0),
                        new_client,
                    },
                    &mut dispatcher,
                )
                .unwrap();
            let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
            if peers.len() < crate::security_context::MAX_CLIENTS_PER_SECURITY_LISTENER {
                assert_eq!(accepts_in(&actions), 1);
            } else {
                assert_eq!(accepts_in(&actions), 0);
            }
        }

        manager
            .process(&mut state, ClientManagerAction::Close { id: ClientId(0) }, &mut dispatcher)
            .unwrap();
        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert_eq!(accepts_in(&actions), 1);
    }

    #[test]
    fn emfile_pauses_the_listener_until_a_client_closes() {
        for errno in [libc::EMFILE, libc::ENFILE] {
            let (_dir, path) = temp_socket();
            let mut manager = ClientManager::bind(&path).unwrap();
            let mut state = state_for_tests();
            let mut dispatcher = Dispatcher::default();
            let (_listen_dir, listen) = listening_unix_socket();
            let (close, _close_peer) = close_pair();
            manager
                .process(
                    &mut state,
                    ClientManagerAction::AddSecurityListener {
                        listen_fd: listen,
                        close_fd: close,
                        metadata: metadata(),
                    },
                    &mut dispatcher,
                )
                .unwrap();
            dispatcher.test_take_queued_actions::<IoUringAction>();
            let (first, _first_peer) = socket_pair();
            manager
                .process(
                    &mut state,
                    ClientManagerAction::SecurityClientAccepted {
                        listener: SecurityListenerId(0),
                        new_client: first,
                    },
                    &mut dispatcher,
                )
                .unwrap();
            dispatcher.test_take_queued_actions::<IoUringAction>();

            manager
                .process(
                    &mut state,
                    ClientManagerAction::SecurityAcceptFailed {
                        listener: SecurityListenerId(0),
                        errno: Some(errno),
                    },
                    &mut dispatcher,
                )
                .unwrap();
            assert!(dispatcher
                .test_take_queued_actions::<IoUringAction>()
                .is_empty());

            manager
                .process(
                    &mut state,
                    ClientManagerAction::Close { id: ClientId(0) },
                    &mut dispatcher,
                )
                .unwrap();
            let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
            assert_eq!(accepts_in(&actions), 1);
        }
    }

    #[test]
    fn the_listener_limit_drops_extra_contexts() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (_listen_dir, listen) = listening_unix_socket();
        let (close, _close_peer) = close_pair();
        for _ in 0..=crate::security_context::MAX_SECURITY_LISTENERS {
            manager
                .process(
                    &mut state,
                    ClientManagerAction::AddSecurityListener {
                        listen_fd: listen.clone(),
                        close_fd: close.clone(),
                        metadata: metadata(),
                    },
                    &mut dispatcher,
                )
                .unwrap();
        }

        let actions = dispatcher.test_take_queued_actions::<IoUringAction>();
        let polls = actions
            .iter()
            .filter(|action| matches!(action, IoUringAction::Poll { .. }))
            .count();
        assert_eq!(polls, crate::security_context::MAX_SECURITY_LISTENERS);
    }

    #[test]
    fn stopping_the_manager_stops_security_listeners() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (_listen_dir, listen) = listening_unix_socket();
        let (close, _close_peer) = close_pair();
        manager
            .process(
                &mut state,
                ClientManagerAction::AddSecurityListener {
                    listen_fd: listen,
                    close_fd: close,
                    metadata: metadata(),
                },
                &mut dispatcher,
            )
            .unwrap();
        let added = dispatcher.test_take_queued_actions::<IoUringAction>();
        let poll_id = poll_id_of(&added);

        manager
            .process(&mut state, ClientManagerAction::Stop, &mut dispatcher)
            .unwrap();
        let stopped = dispatcher.test_take_queued_actions::<IoUringAction>();
        assert!(stopped.iter().any(
            |action| matches!(action, IoUringAction::PollRemove { target } if *target == poll_id)
        ));

        let (_listen_dir, listen) = listening_unix_socket();
        let (close, _close_peer) = close_pair();
        manager
            .process(
                &mut state,
                ClientManagerAction::AddSecurityListener {
                    listen_fd: listen,
                    close_fd: close,
                    metadata: metadata(),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(dispatcher
            .test_take_queued_actions::<IoUringAction>()
            .is_empty());
    }

    #[test]
    fn client_start_and_close_mirror_the_security_context() {
        let id = ClientId::from_raw(9);
        let mut client = Client::new_sandboxed_for_tests(id, (*metadata()).clone());
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();

        client
            .process(&mut state, ClientAction::Start, &mut dispatcher)
            .unwrap();
        assert_eq!(state.client_security_context(id), Some(&metadata()));

        client
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();
        assert!(state.client_security_context(id).is_none());
    }

    fn record_ids() -> (Rc<RefCell<Vec<ClientId>>>, Redispatcher<ClientId>) {
        let ids = Rc::new(RefCell::new(Vec::new()));
        let recorded = ids.clone();
        let notify = Redispatcher::to_any(move |id| {
            recorded.borrow_mut().push(id);
            crate::runner::AnyAction::empty()
        });
        (ids, notify)
    }

    #[test]
    fn adopting_a_socket_starts_a_client_and_returns_its_id() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (adopted, adopted_notify) = record_ids();
        let (_closed, closed_notify) = record_ids();
        let (socket, _peer) = UnixStream::pair().unwrap();

        manager
            .process(
                &mut state,
                ClientManagerAction::AdoptClient {
                    fd: socket.into(),
                    origin: ClientOrigin { xwayland: true, pid: None },
                    adopted: adopted_notify,
                    closed: closed_notify,
                },
                &mut dispatcher,
            )
            .unwrap();

        let id = adopted.borrow()[0];
        assert_eq!(id, ClientId(0));
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            id,
            |action| matches!(action, ClientAction::Start)
        ));
    }

    #[test]
    fn closing_an_adopted_client_fires_once() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (_adopted, adopted_notify) = record_ids();
        let (closed, closed_notify) = record_ids();
        let (socket, _peer) = UnixStream::pair().unwrap();
        manager
            .process(
                &mut state,
                ClientManagerAction::AdoptClient {
                    fd: socket.into(),
                    origin: ClientOrigin { xwayland: true, pid: None },
                    adopted: adopted_notify,
                    closed: closed_notify,
                },
                &mut dispatcher,
            )
            .unwrap();
        let id = ClientId(0);

        manager
            .process(&mut state, ClientManagerAction::Close { id }, &mut dispatcher)
            .unwrap();
        manager
            .process(&mut state, ClientManagerAction::Close { id }, &mut dispatcher)
            .unwrap();

        assert_eq!(closed.borrow().as_slice(), &[id]);
        assert!(dispatcher.test_stop_queued(id));
    }

    #[test]
    fn tiled_resize_step_reconfigures_only_the_roots_client() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (adopted_a, notify_a) = record_ids();
        let (_closed_a, closed_a) = record_ids();
        let (adopted_b, notify_b) = record_ids();
        let (_closed_b, closed_b) = record_ids();
        let (socket_a, _peer_a) = UnixStream::pair().unwrap();
        let (socket_b, _peer_b) = UnixStream::pair().unwrap();
        manager
            .process(
                &mut state,
                ClientManagerAction::AdoptClient {
                    fd: socket_a.into(),
                    origin: ClientOrigin { xwayland: false, pid: None },
                    adopted: notify_a,
                    closed: closed_a,
                },
                &mut dispatcher,
            )
            .unwrap();
        manager
            .process(
                &mut state,
                ClientManagerAction::AdoptClient {
                    fd: socket_b.into(),
                    origin: ClientOrigin { xwayland: false, pid: None },
                    adopted: notify_b,
                    closed: closed_b,
                },
                &mut dispatcher,
            )
            .unwrap();
        let id_a = adopted_a.borrow()[0];
        let id_b = adopted_b.borrow()[0];
        let root =
            Resolved::new(id_a, WlSurfaceId::from(1u32), crate::state::ObjectId::from(1usize));

        state.pending_tiled_resize_roots.insert(root);
        manager
            .process(&mut state, ClientManagerAction::TiledResizeStep, &mut dispatcher)
            .unwrap();

        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(id_a, |action| {
            matches!(
                action,
                ClientAction::ReconfigureToplevelsForRoots { roots } if roots.as_slice() == [root]
            )
        }));
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            id_b,
            |action| matches!(action, ClientAction::ReconfigureToplevelsForRoots { .. })
        ));
        assert_eq!(
            dispatcher.test_count_queued_action(|action: &crate::xwayland::XwaylandAction| {
                matches!(action, crate::xwayland::XwaylandAction::Reconfigure)
            }),
            1
        );
    }

    #[test]
    fn adopt_after_stop_drops_the_socket() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        manager
            .process(&mut state, ClientManagerAction::Stop, &mut dispatcher)
            .unwrap();
        let (adopted, adopted_notify) = record_ids();
        let (closed, closed_notify) = record_ids();
        let (socket, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();

        manager
            .process(
                &mut state,
                ClientManagerAction::AdoptClient {
                    fd: socket.into(),
                    origin: ClientOrigin { xwayland: false, pid: None },
                    adopted: adopted_notify,
                    closed: closed_notify,
                },
                &mut dispatcher,
            )
            .unwrap();

        let mut buffer = [0u8; 1];
        assert_eq!(peer.read(&mut buffer).unwrap(), 0);
        assert!(adopted.borrow().is_empty());
        assert!(closed.borrow().is_empty());
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId(0),
            |action| matches!(action, ClientAction::Start)
        ));
    }

    #[test]
    fn a_pid_override_reads_that_process_command_line() {
        let pid = std::process::id() as i32;
        let (socket, _peer) = UnixStream::pair().unwrap();
        let mut client = Client::new(
            ClientId::from_raw(3),
            socket.into(),
            ClientOrigin { xwayland: true, pid: Some(pid) },
        );
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        client
            .process(&mut state, ClientAction::Start, &mut dispatcher)
            .unwrap();

        let info = client.info.as_ref().expect("process info");
        assert!(client.is_xwayland());
        assert_eq!(info.cred.pid, pid);
        assert_eq!(info.cred.uid, unsafe { libc::getuid() });
        assert_eq!(info.cred.gid, unsafe { libc::getgid() });
        assert_eq!(info.command(), cmdline_of(pid));
        assert!(!Client::new_for_tests(ClientId::from_raw(1)).is_xwayland());
    }

    fn cmdline_of(pid: i32) -> String {
        let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        bytes
            .split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[cfg(test)]
mod wire_scale_tests {
    use std::{
        os::{fd::IntoRawFd, unix::net::UnixStream},
        path::PathBuf,
    };

    use {super::*, crate::test_support::state_for_tests};

    fn temp_socket() -> (crate::test_support::Temp, PathBuf) {
        let dir = crate::test_support::Temp::new_dir().unwrap();
        let path = dir.to_path_buf().join("wayland-test");
        (dir, path)
    }

    fn no_notify() -> Redispatcher<ClientId> {
        Redispatcher::None
    }

    /// Adopt the Xwayland client (id 0) and accept a normal client (id 1).
    fn adopt_xwayland_and_normal(
        manager: &mut ClientManager,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) {
        let (socket, _peer) = UnixStream::pair().unwrap();
        manager
            .process(
                state,
                ClientManagerAction::AdoptClient {
                    fd: socket.into(),
                    origin: ClientOrigin { xwayland: true, pid: None },
                    adopted: no_notify(),
                    closed: no_notify(),
                },
                dispatcher,
            )
            .unwrap();
        let (socket, _peer) = UnixStream::pair().unwrap();
        manager
            .process(
                state,
                ClientManagerAction::NewClient { new_client: socket.into_raw_fd() },
                dispatcher,
            )
            .unwrap();
    }

    #[test]
    fn normal_clients_always_have_wire_scale_one() {
        assert_eq!(Client::new_for_tests(ClientId::from_raw(1)).wire_scale(), WireScale::ONE);
        assert_eq!(
            Client::new_xwayland_for_tests(ClientId::from_raw(2)).wire_scale(),
            WireScale::ONE,
        );
        let mut state = state_for_tests();
        state.xwayland_wire_scale = WireScale::new(2);
        let (socket, _peer) = UnixStream::pair().unwrap();
        let normal = client_for_adoption(
            ClientId::from_raw(3),
            socket.into(),
            ClientOrigin { xwayland: false, pid: None },
            &state,
        );
        assert_eq!(normal.wire_scale(), WireScale::ONE);
    }

    #[test]
    fn adopted_xwayland_client_gets_the_states_wire_scale() {
        let mut state = state_for_tests();
        // S = 1 leaves the wire untouched.
        let (socket_one, _peer_one) = UnixStream::pair().unwrap();
        let at_one = client_for_adoption(
            ClientId::from_raw(0),
            socket_one.into(),
            ClientOrigin { xwayland: true, pid: None },
            &state,
        );
        assert_eq!(at_one.wire_scale(), WireScale::ONE);

        state.xwayland_wire_scale = WireScale::new(2);
        let (socket_two, _peer_two) = UnixStream::pair().unwrap();
        let at_two = client_for_adoption(
            ClientId::from_raw(1),
            socket_two.into(),
            ClientOrigin { xwayland: true, pid: None },
            &state,
        );
        assert_eq!(at_two.wire_scale(), WireScale::new(2));
    }

    #[test]
    fn a_client_dispatcher_carries_the_clients_wire_scale() {
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        assert_eq!(client.test_dispatcher(&mut dispatcher).wire_scale(), WireScale::ONE);
        client.set_wire_scale_for_tests(WireScale::new(2));
        assert_eq!(client.test_dispatcher(&mut dispatcher).wire_scale(), WireScale::new(2));
    }

    #[test]
    fn applying_a_wire_scale_updates_the_client_and_the_dispatcher_together() {
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        assert_eq!(client_dispatcher.wire_scale(), WireScale::ONE);
        client.apply_wire_scale(&mut client_dispatcher, WireScale::new(2));
        assert_eq!(client.wire_scale(), WireScale::new(2));
        assert_eq!(client_dispatcher.wire_scale(), WireScale::new(2));
    }

    #[test]
    fn set_wire_scale_action_stores_the_value_on_the_client() {
        let mut client = Client::new_for_tests(ClientId::from_raw(3));
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        client
            .process(
                &mut state,
                ClientAction::SetWireScale { scale: WireScale::new(2) },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(client.wire_scale(), WireScale::new(2));
        assert_eq!(client.test_dispatcher(&mut dispatcher).wire_scale(), WireScale::new(2));
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|action| {
                matches!(action, crate::xwayland::XwaylandAction::Reconfigure)
            }),
            1,
        );
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|action| {
                matches!(action, crate::xwayland::XwaylandAction::RefreshHints)
            }),
            1,
        );
        client
            .process(
                &mut state,
                ClientAction::SetWireScale { scale: WireScale::new(2) },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|action| {
                matches!(action, crate::xwayland::XwaylandAction::Reconfigure)
            }),
            1,
        );
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|action| {
                matches!(action, crate::xwayland::XwaylandAction::RefreshHints)
            }),
            1,
        );
    }

    #[test]
    fn adopt_tracks_and_close_clears_only_the_xwayland_client() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        adopt_xwayland_and_normal(&mut manager, &mut state, &mut dispatcher);
        assert_eq!(manager.xwayland_client, Some(ClientId(0)));

        // Closing a normal client leaves the Xwayland tracking intact.
        manager
            .process(&mut state, ClientManagerAction::Close { id: ClientId(1) }, &mut dispatcher)
            .unwrap();
        assert_eq!(manager.xwayland_client, Some(ClientId(0)));

        manager
            .process(&mut state, ClientManagerAction::Close { id: ClientId(0) }, &mut dispatcher)
            .unwrap();
        assert_eq!(manager.xwayland_client, None);
    }

    #[test]
    fn xwayland_wire_scale_changed_queues_set_wire_scale_only_for_the_xwayland_client() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        adopt_xwayland_and_normal(&mut manager, &mut state, &mut dispatcher);

        // The running scale was 2; `default` mode recomputes it to ONE, so a
        // change is detected. Set the running value directly, as the phase rules
        // require, rather than building HiDPI outputs.
        state.xwayland_wire_scale = WireScale::new(2);

        manager
            .process(&mut state, ClientManagerAction::XwaylandWireScaleChanged, &mut dispatcher)
            .unwrap();

        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId(0),
            |action| matches!(action, ClientAction::SetWireScale { scale } if scale.get() == 1),
        ));
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId(1),
            |action| matches!(action, ClientAction::SetWireScale { .. }),
        ));
        assert_eq!(
            dispatcher.test_count_queued_action::<ClientAction>(|action| {
                matches!(action, ClientAction::SetWireScale { .. })
            }),
            1,
        );
        assert_eq!(state.xwayland_wire_scale, WireScale::ONE);
    }

    #[test]
    fn xwayland_wire_scale_changed_is_quiet_when_the_scale_is_unchanged() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        adopt_xwayland_and_normal(&mut manager, &mut state, &mut dispatcher);

        manager
            .process(&mut state, ClientManagerAction::XwaylandWireScaleChanged, &mut dispatcher)
            .unwrap();

        assert_eq!(
            dispatcher.test_count_queued_action::<ClientAction>(|action| {
                matches!(action, ClientAction::SetWireScale { .. })
            }),
            0,
        );
        assert_eq!(state.xwayland_wire_scale, WireScale::ONE);
    }

    fn xwayland_client_marks(dispatcher: &Dispatcher) -> Vec<u32> {
        let mut marks = Vec::new();
        dispatcher.test_matching_actions_for::<ClientAction, ClientId>(ClientId(0), |action| {
            marks.push(match action {
                ClientAction::SetWireScale { scale } => scale.get(),
                ClientAction::OutputStateChanged { .. } => 0,
                ClientAction::RegistryGlobalAdded { .. } => 100,
                _ => 99,
            });
        });
        marks
    }

    #[test]
    fn an_output_scale_change_queues_set_wire_scale_before_output_state() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        state.config.xwayland.scaling_mode = crate::config::XwaylandScalingMode::Downscaled;
        let mut dispatcher = Dispatcher::default();
        adopt_xwayland_and_normal(&mut manager, &mut state, &mut dispatcher);
        let output_id = state.insert_output(crate::test_support::test_output_drm0_wh(800, 600));
        state.outputs.try_get_mut(output_id).unwrap().scale = crate::state::FractionalScale::TWO;
        let _ = dispatcher.test_take_queued_actions::<ClientAction>();

        manager
            .process(
                &mut state,
                ClientManagerAction::OutputStateChanged { output_id },
                &mut dispatcher,
            )
            .unwrap();

        let marks = xwayland_client_marks(&dispatcher);
        let scale_at = marks
            .iter()
            .position(|mark| *mark == 2)
            .expect("set wire scale");
        let output_at = marks
            .iter()
            .position(|mark| *mark == 0)
            .expect("output state");
        assert!(scale_at < output_at);
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId(1),
            |action| matches!(action, ClientAction::OutputStateChanged { .. }),
        ));
        assert!(!dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            ClientId(1),
            |action| matches!(action, ClientAction::SetWireScale { .. }),
        ));

        let queued = dispatcher.test_count_queued_action::<ClientAction>(|action| {
            matches!(action, ClientAction::SetWireScale { .. })
        });
        manager
            .process(
                &mut state,
                ClientManagerAction::OutputStateChanged { output_id },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(
            dispatcher.test_count_queued_action::<ClientAction>(|action| {
                matches!(action, ClientAction::SetWireScale { .. })
            }),
            queued,
        );
    }

    #[test]
    fn adding_a_wl_output_queues_set_wire_scale_before_the_global() {
        let (_dir, path) = temp_socket();
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        state.config.xwayland.scaling_mode = crate::config::XwaylandScalingMode::Downscaled;
        let mut dispatcher = Dispatcher::default();
        adopt_xwayland_and_normal(&mut manager, &mut state, &mut dispatcher);
        let output_id = state.insert_output(crate::test_support::test_output_drm0_wh(800, 600));
        state.outputs.try_get_mut(output_id).unwrap().scale = crate::state::FractionalScale::TWO;
        let _ = dispatcher.test_take_queued_actions::<ClientAction>();

        manager
            .process(
                &mut state,
                ClientManagerAction::RegistryGlobalAdded {
                    name: 7,
                    interface: "wl_output".to_string(),
                    version: 4,
                },
                &mut dispatcher,
            )
            .unwrap();

        let marks = xwayland_client_marks(&dispatcher);
        let scale_at = marks
            .iter()
            .position(|mark| *mark == 2)
            .expect("set wire scale");
        let global_at = marks.iter().position(|mark| *mark == 100).expect("global");
        assert!(scale_at < global_at);
    }
}

#[cfg(test)]
mod pointer_wire_scale_tests {
    use crate::{
        clients::{Client, ClientAction, Resolved},
        protocol_generated::{WlPointerId, WlSurfaceId, ZwpRelativePointerV1Id},
        runner::{Dispatcher, Model},
        seat::{
            InputTime, PointerAxisChange, PointerScrollFrame, PointerScrollSource, SeatClientEvent,
        },
        state::ObjectId,
        test_support::test_client_and_dispatcher,
        wayland_objects::{wl_pointer::WlPointer, zwp_relative_pointer_v1::ZwpRelativePointerV1},
        wire_scale::WireScale,
    };

    fn fixed_bits(value: f32) -> u32 {
        ((value * 256.0).round() as i32) as u32
    }

    fn args(dispatcher: &Dispatcher, object: u32, opcode: u32) -> Vec<Vec<u32>> {
        let mut found = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let words: Vec<u32> = event
                .buffer
                .chunks_exact(4)
                .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                .collect();
            if words.len() >= 2 && words[0] == object && (words[1] & 0xffff) == opcode {
                found.push(words[2..].to_vec());
            }
        });
        found
    }

    fn deliver(scale: WireScale) -> Dispatcher {
        let mut state = crate::test_support::state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(3);
        client.set_wire_scale_for_tests(scale);
        let (warp, _) = client.insert_object(&mut state, WlPointer::new(WlPointerId::from(11), 11));
        let (discrete, _) =
            client.insert_object(&mut state, WlPointer::new(WlPointerId::from(7), 7));
        let (value120, _) =
            client.insert_object(&mut state, WlPointer::new(WlPointerId::from(8), 8));
        state.seats.seat0.register_pointer(warp);
        state.seats.seat0.register_pointer(discrete);
        state.seats.seat0.register_pointer(value120);
        let (relative, _) = client.insert_object(
            &mut state,
            ZwpRelativePointerV1::new(ZwpRelativePointerV1Id::from(12), warp),
        );
        state.seats.seat0.register_relative_pointer(warp, relative);
        let surface =
            Resolved::new(client.client_id(), WlSurfaceId::from(8), ObjectId::from(1usize));

        let send =
            |client: &mut Client, state: &mut crate::State, dispatcher: &mut Dispatcher, event| {
                client
                    .process(
                        state,
                        ClientAction::SeatEvent { seat: crate::seats::SeatId::SEAT0, event },
                        dispatcher,
                    )
                    .unwrap();
            };
        send(
            &mut client,
            &mut state,
            &mut dispatcher,
            SeatClientEvent::PointerEnter { serial: 4, surface, x: 10.5, y: 20.0 },
        );
        send(
            &mut client,
            &mut state,
            &mut dispatcher,
            SeatClientEvent::PointerMotion { time: InputTime::from_msec(9), x: 10.5, y: 20.0 },
        );
        send(
            &mut client,
            &mut state,
            &mut dispatcher,
            SeatClientEvent::PointerWarp { time: InputTime::from_msec(9), x: 10.5, y: 20.0 },
        );
        send(
            &mut client,
            &mut state,
            &mut dispatcher,
            SeatClientEvent::PointerScroll(PointerScrollFrame {
                time: InputTime::from_msec(40),
                source: PointerScrollSource::Wheel,
                vertical: Some(PointerAxisChange::Scroll {
                    value: 1.5,
                    discrete: Some(3),
                    value120: Some(360),
                    relative_direction: None,
                }),
                horizontal: None,
            }),
        );
        send(
            &mut client,
            &mut state,
            &mut dispatcher,
            SeatClientEvent::RelativePointerMotion {
                utime_hi: 1,
                utime_lo: 2,
                dx: 1.5,
                dy: -2.25,
                dx_unaccel: 0.5,
                dy_unaccel: -0.25,
            },
        );
        dispatcher
    }

    fn expect_motion(scale: WireScale, x: f32, y: f32, axis: f32, relative: [f32; 4]) {
        let dispatcher = deliver(scale);
        let xy = [fixed_bits(x), fixed_bits(y)];
        assert_eq!(args(&dispatcher, 11, 0), vec![vec![4, 8, xy[0], xy[1]]], "enter");
        assert_eq!(args(&dispatcher, 11, 2), vec![vec![9, xy[0], xy[1]]], "motion");
        assert_eq!(args(&dispatcher, 11, 11), vec![vec![xy[0], xy[1]]], "warp");
        assert_eq!(args(&dispatcher, 7, 8), vec![vec![0, 3]], "axis_discrete stays in wheel steps");
        assert_eq!(args(&dispatcher, 7, 4), vec![vec![40, 0, fixed_bits(axis)]], "continuous axis");
        assert_eq!(args(&dispatcher, 8, 9), vec![vec![0, 360]], "axis_value120");
        assert_eq!(args(&dispatcher, 8, 4), vec![vec![40, 0, fixed_bits(axis)]]);
        assert_eq!(
            args(&dispatcher, 12, 0),
            vec![vec![
                1,
                2,
                fixed_bits(relative[0]),
                fixed_bits(relative[1]),
                fixed_bits(relative[2]),
                fixed_bits(relative[3]),
            ]]
        );
    }

    #[test]
    fn wire_scale_two_multiplies_pointer_motion_and_keeps_wheel_steps() {
        expect_motion(WireScale::new(2), 21.0, 40.0, 3.0, [3.0, -4.5, 1.0, -0.5]);
    }

    #[test]
    fn wire_scale_one_leaves_pointer_motion_unchanged() {
        expect_motion(WireScale::ONE, 10.5, 20.0, 1.5, [1.5, -2.25, 0.5, -0.25]);
    }
}

#[cfg(test)]
struct Boom;

#[cfg(test)]
enum BoomAction {
    Fail,
    Stop,
}

#[cfg(test)]
impl ModelAction for BoomAction {}

#[cfg(test)]
impl Model for Boom {
    type State = State;
    type Action = BoomAction;
    const STOP: Option<Self::Action> = Some(BoomAction::Stop);

    fn process(
        &mut self,
        _state: &mut State,
        action: Self::Action,
        _dispatcher: &mut Dispatcher,
    ) -> std::result::Result<(), crate::runner::ModelFailure> {
        match action {
            BoomAction::Fail => {
                Err(crate::runner::ModelFailure::Shutdown(crate::runner::ShutdownReason::Fatal {
                    source: "test",
                    message: "injected".into(),
                }))
            }
            BoomAction::Stop => Ok(()),
        }
    }
}

#[cfg(test)]
mod drag_offer_lifetime_tests {
    use {
        super::{Client, ClientId, ClientManagerAction, Resolved},
        crate::{
            protocol_generated::{
                wl_data_device_manager::DndAction, WaylandId, WlDataDeviceId, WlDataOfferId,
                WlDataSourceId, WlSeatId,
            },
            runner::Dispatcher,
            state::{
                DataOfferRole, DragNegotiationState, DragPhase, DragSource, DragState,
                DragTargetState, ObjectId,
            },
            test_support::{state_for_tests, test_resolved_wl_surface},
            wayland_objects::{
                wl_data_device::WlDataDevice,
                wl_data_offer::{
                    tests::{accept_request, destroy_request, finish_request, set_actions_request},
                    WlDataOffer,
                },
            },
        },
    };

    const SERVER_OFFER_ID: u32 = 0xff00_0000;

    struct DragFixture {
        state: crate::state::State,
        client: Client,
        offer: Resolved<WlDataOfferId>,
    }

    fn drag_fixture(
        phase: DragPhase,
        accepted_mime: Option<&str>,
        chosen_action: u32,
    ) -> DragFixture {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(2));
        let source_client_id = ClientId::from_raw(1);
        let source_id = WlDataSourceId::from(10);
        let offer_id = WlDataOfferId::from(SERVER_OFFER_ID);
        let data_device_id = WlDataDeviceId::from(2);
        let (data_device, _) = client
            .insert_object(&mut state, WlDataDevice::new(data_device_id, WlSeatId::from(2), 3));
        state.seats.seat0.register_data_device(data_device);
        let (offer, _) = client.insert_object(
            &mut state,
            WlDataOffer::new(
                offer_id,
                3,
                DataOfferRole::Drag,
                Some(Resolved::new(source_client_id, source_id, ObjectId::from(0usize))),
            ),
        );
        data_device.ref_mut(&mut state).set_drag_offer(Some(offer));
        state.seats.seat0.set_active_drag(DragState {
            source: DragSource::DataSource {
                source: Resolved::new(source_client_id, source_id, ObjectId::from(0usize)),
            },
            origin_surface: test_resolved_wl_surface(source_client_id, 30, ObjectId::from(30usize)),
            icon_surface: None,
            target: Some(DragTargetState {
                surface: test_resolved_wl_surface(client.client_id(), 31, ObjectId::from(0usize)),
            }),
            negotiation: DragNegotiationState {
                offer_ids: vec![offer],
                accepted_mime: accepted_mime.map(str::to_string),
                destination_actions: chosen_action,
                preferred_action: chosen_action,
                compositor_action: 0,
                chosen_action,
                finished: false,
                has_finish_capable_offer: true,
            },
            phase,
        });
        DragFixture { state, client, offer }
    }

    fn client_closed(dispatcher: &Dispatcher, client_id: ClientId) -> bool {
        dispatcher.test_has_queued_action::<ClientManagerAction>(
            |action| matches!(action, ClientManagerAction::Close { id } if *id == client_id),
        )
    }

    fn leave(fixture: &mut DragFixture, dispatcher: &mut Dispatcher) {
        let mut client_dispatcher = fixture.client.test_dispatcher(dispatcher);
        fixture.client.handle_data_device_drag_leave(
            &mut fixture.state,
            &mut client_dispatcher,
            crate::seats::SeatId::SEAT0,
        );
    }

    #[test]
    fn drag_leave_keeps_offer_alive_for_in_flight_requests() {
        let mut fixture = drag_fixture(DragPhase::Dragging, None, 0);
        let offer_id = fixture.offer.wayland_id();
        let client_id = fixture.client.client_id();
        let mut dispatcher = Dispatcher::default();
        leave(&mut fixture, &mut dispatcher);

        assert!(fixture.client.contains_object(offer_id, &fixture.state));
        assert!(fixture
            .client
            .ref_object(offer_id, &fixture.state)
            .is_detached());

        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut dispatcher);
            fixture
                .client
                .dispatch_request_for_tests(
                    offer_id,
                    &mut fixture.state,
                    set_actions_request(offer_id, DndAction::Copy as u32, DndAction::Copy as u32),
                    &mut client_dispatcher,
                )
                .unwrap();
            fixture
                .client
                .dispatch_request_for_tests(
                    offer_id,
                    &mut fixture.state,
                    accept_request(offer_id, 1, "text/plain"),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        assert!(!client_closed(&dispatcher, client_id));
    }

    #[test]
    fn drag_leave_then_client_destroy_removes_offer() {
        let mut fixture = drag_fixture(DragPhase::Dragging, None, 0);
        let offer_id = fixture.offer.wayland_id();
        let client_id = fixture.client.client_id();
        let mut dispatcher = Dispatcher::default();
        leave(&mut fixture, &mut dispatcher);
        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut dispatcher);
            client_dispatcher.set_requester_object_id_for_tests(offer_id.into());
            fixture
                .client
                .dispatch_request_for_tests(
                    offer_id,
                    &mut fixture.state,
                    destroy_request(offer_id),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        assert!(!fixture.client.contains_object(offer_id, &fixture.state));
        assert!(!client_closed(&dispatcher, client_id));
    }

    #[test]
    fn drag_leave_after_finish_keeps_the_offer_until_destroy() {
        let mut fixture =
            drag_fixture(DragPhase::DropSent, Some("text/plain"), DndAction::Copy as u32);
        let offer_id = fixture.offer.wayland_id();
        let client_id = fixture.client.client_id();
        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut dispatcher);
            fixture
                .client
                .dispatch_request_for_tests(
                    offer_id,
                    &mut fixture.state,
                    finish_request(offer_id),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        assert!(fixture.state.seats.seat0.active_drag().is_none());
        assert!(!client_closed(&dispatcher, client_id));

        leave(&mut fixture, &mut dispatcher);
        assert!(fixture.client.contains_object(offer_id, &fixture.state));
        assert!(fixture
            .client
            .ref_object(offer_id, &fixture.state)
            .is_detached());
        assert!(!client_closed(&dispatcher, client_id));

        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut dispatcher);
            client_dispatcher.set_requester_object_id_for_tests(offer_id.into());
            fixture
                .client
                .dispatch_request_for_tests(
                    offer_id,
                    &mut fixture.state,
                    destroy_request(offer_id),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        assert!(!fixture.client.contains_object(offer_id, &fixture.state));
        assert!(!client_closed(&dispatcher, client_id));
    }

    #[test]
    fn drag_enter_detaches_previous_offer_instead_of_deleting_it() {
        let mut fixture = drag_fixture(DragPhase::Dragging, None, 0);
        let previous_id = fixture.offer.wayland_id();
        let client_id = fixture.client.client_id();
        let source_id = WlDataSourceId::from(11);
        let (source, _) = fixture.client.insert_object(
            &mut fixture.state,
            crate::wayland_objects::wl_data_source::WlDataSource::new(
                source_id,
                fixture.client.client_id(),
                3,
            ),
        );
        let mut dispatcher = Dispatcher::default();
        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut dispatcher);
            fixture.client.handle_data_device_drag_enter(
                &mut fixture.state,
                &mut client_dispatcher,
                crate::seats::SeatId::SEAT0,
                1,
                test_resolved_wl_surface(client_id, 31, ObjectId::from(0usize)),
                1.0,
                2.0,
                Some(source),
            );
        }

        assert!(fixture.client.contains_object(previous_id, &fixture.state));
        assert!(fixture
            .client
            .ref_object(previous_id, &fixture.state)
            .is_detached());
        let data_device_id = WlDataDeviceId::from(2);
        let new_offer = fixture
            .client
            .ref_object(data_device_id, &fixture.state)
            .drag_offer()
            .expect("enter creates the next drag offer");
        assert_ne!(new_offer.wayland_id(), previous_id);
        assert!(fixture
            .client
            .contains_object(new_offer.wayland_id(), &fixture.state));

        {
            let mut client_dispatcher = fixture.client.test_dispatcher(&mut dispatcher);
            fixture
                .client
                .dispatch_request_for_tests(
                    previous_id,
                    &mut fixture.state,
                    set_actions_request(
                        previous_id,
                        DndAction::Copy as u32,
                        DndAction::Copy as u32,
                    ),
                    &mut client_dispatcher,
                )
                .unwrap();
        }
        assert!(!client_closed(&dispatcher, client_id));
    }

    #[test]
    fn delete_id_of_server_id_during_its_own_request_does_not_warn() {
        let id = WaylandId::from(0xff00_0000);
        assert!(!super::is_server_side_removal_of_server_id(id, Some(id)));
        assert!(!super::is_server_side_removal_of_server_id(WaylandId::from(20), None));
    }

    #[test]
    fn delete_id_of_server_id_outside_its_request_warns() {
        let id = WaylandId::from(0xff00_0000);
        assert!(super::is_server_side_removal_of_server_id(id, None));
        assert!(super::is_server_side_removal_of_server_id(id, Some(WaylandId::from(1))));
    }
}

#[cfg(test)]
mod seat_event_tests {
    use crate::{
        clients::ClientAction,
        runner::Model,
        seat::SeatClientEvent,
        seats::SeatId,
        test_support::{state_for_tests, test_client_and_dispatcher},
    };

    #[test]
    fn a_seat_event_for_an_unknown_seat_is_dropped() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        client
            .process(
                &mut state,
                ClientAction::SeatEvent {
                    seat: SeatId::from_raw(7),
                    event: SeatClientEvent::PointerFrame,
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(!dispatcher.test_has_sent_event(|_| true));
    }
}

#[cfg(test)]
mod wl_output_index_tests {
    use crate::{
        clients::{ClientAction, WlDisplay},
        protocol_generated::{NewId, WaylandId, WlOutputId},
        runner::Model,
        state::{BackendOutputRef, DrmId, OutputId},
        test_support::{state_for_tests, test_client_and_dispatcher, test_output},
        wayland_objects::wl_output::{WlOutput, WlOutputGlobal},
    };

    fn add_output(state: &mut crate::state::State, crtc: u32) -> OutputId {
        state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(crtc as usize)),
            crtc,
            0,
            0,
            1920,
            1080,
            format!("out-{crtc}"),
        ))
    }

    fn ids(client: &super::Client, state: &crate::state::State, output: OutputId) -> Vec<u32> {
        client
            .output_object_ids_for_output(state, output)
            .into_iter()
            .map(|wl_output| u32::from(WaylandId::from(wl_output.wayland_id())))
            .collect()
    }

    #[test]
    fn wl_outputs_of_an_output_follow_bind_release_and_output_removal() {
        let mut state = state_for_tests();
        let a = add_output(&mut state, 1);
        let b = add_output(&mut state, 2);
        let (mut client, mut dispatcher) = test_client_and_dispatcher(9);
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            // Bound out of order to check the ids stay sorted.
            for (output, id) in [(a, 30u32), (b, 31), (a, 20)] {
                WlOutputGlobal::new(output).bind(
                    &mut client,
                    &mut state,
                    NewId::from(id),
                    4,
                    &mut cd,
                );
            }
        }
        assert_eq!(ids(&client, &state, a), vec![20, 30]);
        assert_eq!(ids(&client, &state, b), vec![31]);
        assert_eq!(
            client.output_resources_for_feedback(&state, a),
            vec![WaylandId::from(20), WaylandId::from(30)]
        );

        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            client.delete_id(&WlDisplay::default(), &mut state, &mut cd, WaylandId::from(20));
        }
        assert_eq!(ids(&client, &state, a), vec![30]);
        assert_eq!(client.output_resources_for_feedback(&state, a), vec![WaylandId::from(30)]);

        client
            .process(&mut state, ClientAction::OutputRemoved { output_id: a }, &mut dispatcher)
            .unwrap();
        assert!(ids(&client, &state, a).is_empty());
        assert!(client.output_resources_for_feedback(&state, a).is_empty());
        assert_eq!(ids(&client, &state, b), vec![31]);
        // The resource is still alive, just detached from its output.
        let wl_output = client.resolve(WlOutputId::from(30), &state).unwrap();
        assert!(wl_output.rref(&state).output_id().is_none());

        // Releasing a detached resource leaves the other outputs alone.
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            client.delete_id(&WlDisplay::default(), &mut state, &mut cd, WaylandId::from(30));
        }
        assert_eq!(ids(&client, &state, b), vec![31]);
    }

    #[test]
    fn a_wl_output_bound_to_a_disabled_output_is_not_listed() {
        let mut state = state_for_tests();
        let a = add_output(&mut state, 1);
        state.outputs.try_get_mut(a).unwrap().enabled = false;
        let (mut client, mut dispatcher) = test_client_and_dispatcher(9);
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            WlOutputGlobal::new(a).bind(&mut client, &mut state, NewId::from(20), 4, &mut cd);
        }
        assert!(ids(&client, &state, a).is_empty());
        assert!(client.output_resources_for_feedback(&state, a).is_empty());
        let wl_output: &WlOutput = client
            .resolve(WlOutputId::from(20), &state)
            .unwrap()
            .rref(&state);
        assert!(wl_output.output_id().is_none());
    }
}

#[cfg(test)]
mod type_index_tests {
    use crate::{
        clients::WlDisplay,
        protocol_generated::{NewId, WaylandId, WlOutputId, WlRegionId},
        state::{BackendOutputRef, DrmId},
        test_support::{state_for_tests, test_client_and_dispatcher, test_output},
        wayland_objects::{wl_output::WlOutputGlobal, wl_region::WlRegion},
    };

    fn wids<K: Into<WaylandId>>(it: impl Iterator<Item = K>) -> Vec<u32> {
        it.map(|id| u32::from(Into::<WaylandId>::into(id)))
            .collect()
    }

    fn delete(
        client: &mut super::Client,
        state: &mut crate::state::State,
        dispatcher: &mut crate::runner::Dispatcher,
        id: u32,
    ) {
        let mut cd = client.test_dispatcher(dispatcher);
        client.delete_id(&WlDisplay::default(), state, &mut cd, WaylandId::from(id));
    }

    /// Whether `client` was sent `wl_display.error` and queued for disconnection.
    fn was_disconnected(dispatcher: &crate::runner::Dispatcher) -> bool {
        use crate::clients::ClientManagerAction;
        dispatcher.test_has_sent_event(|_| true)
            && dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
                matches!(action, ClientManagerAction::Close { .. })
            })
    }

    fn sync_request(callback: u32) -> super::RawRequest<'static> {
        super::RawRequest {
            object_id: 1,
            request_id: 0,
            arguments: super::Arguments::from_words([callback].into()),
            fds: None,
        }
    }

    #[test]
    fn a_protocol_error_disconnects_and_drops_the_requests_that_follow() {
        use crate::{
            clients::{ClientAction, ClientManagerAction},
            runner::Model,
        };

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(9);
        client.insert_object(&mut state, WlDisplay::default());
        {
            let cd = &mut client.test_dispatcher(&mut dispatcher);
            client.send_protocol_error(cd, WaylandId::from(1u32), 0, "fatal");
            // One error, one disconnection, however many errors follow.
            client.send_protocol_error(cd, WaylandId::from(1u32), 0, "fatal again");
        }
        assert_eq!(
            dispatcher.test_count_queued_action(|action: &ClientManagerAction| {
                matches!(action, ClientManagerAction::Close { id } if *id == client.client_id())
            }),
            1
        );

        // A request read in the same batch as the offending one is not executed.
        client
            .process(
                &mut state,
                ClientAction::MsgReceived { request: sync_request(5) },
                &mut dispatcher,
            )
            .unwrap();
        assert!(!client.objects.contains_key(&WaylandId::from(5u32)));
        let fd = std::fs::File::open("/dev/null").unwrap().into();
        client
            .process(&mut state, ClientAction::FdsReceived { fds: vec![fd] }, &mut dispatcher)
            .unwrap();
        assert!(client.pending_fds.is_empty());
    }

    #[test]
    fn fds_no_request_consumes_are_capped_and_disconnect_the_client() {
        use crate::{
            clients::{ClientAction, ClientManagerAction},
            runner::Model,
        };

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(9);
        client.insert_object(&mut state, WlDisplay::default());
        let batch = |count: usize| -> Vec<std::os::fd::OwnedFd> {
            (0..count)
                .map(|_| std::fs::File::open("/dev/null").unwrap().into())
                .collect()
        };
        client
            .process(
                &mut state,
                ClientAction::FdsReceived { fds: batch(super::MAX_PENDING_FDS) },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(client.pending_fds.len(), super::MAX_PENDING_FDS);
        assert!(!was_disconnected(&dispatcher));

        client
            .process(&mut state, ClientAction::FdsReceived { fds: batch(1) }, &mut dispatcher)
            .unwrap();
        assert_eq!(client.pending_fds.len(), super::MAX_PENDING_FDS);
        assert_eq!(
            dispatcher.test_count_queued_action(|action: &ClientManagerAction| {
                matches!(action, ClientManagerAction::Close { id } if *id == client.client_id())
            }),
            1
        );
    }

    #[test]
    fn a_live_client_still_runs_its_requests() {
        use crate::{clients::ClientAction, runner::Model};

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(9);
        client.insert_object(&mut state, WlDisplay::default());
        client
            .process(
                &mut state,
                ClientAction::MsgReceived { request: sync_request(5) },
                &mut dispatcher,
            )
            .unwrap();
        assert!(!was_disconnected(&dispatcher));
    }

    #[test]
    fn type_index_tracks_insert_delete_and_id_reuse() {
        let mut state = state_for_tests();
        let output = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            1920,
            1080,
            "out-1".to_string(),
        ));
        let (mut client, mut dispatcher) = test_client_and_dispatcher(9);
        for id in [9u32, 3, 7] {
            client.insert_object(&mut state, WlRegion::new(WlRegionId::from(id)));
        }
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            for id in [12u32, 5] {
                WlOutputGlobal::new(output).bind(
                    &mut client,
                    &mut state,
                    NewId::from(id),
                    4,
                    &mut cd,
                );
            }
        }
        client.assert_type_index_consistent();
        assert_eq!(
            wids(
                client
                    .iter_resolved_of::<WlRegionId>(&state)
                    .map(|r| r.wayland_id())
            ),
            vec![3, 7, 9]
        );
        assert_eq!(client.count_objects_of::<WlRegionId>(&state), 3);
        assert_eq!(
            wids(
                client
                    .iter_resolved_of::<WlOutputId>(&state)
                    .map(|r| r.wayland_id())
            ),
            vec![5, 12]
        );
        assert_eq!(client.count_objects_of::<WlOutputId>(&state), 2);

        delete(&mut client, &mut state, &mut dispatcher, 7);
        client.assert_type_index_consistent();
        assert_eq!(client.count_objects_of::<WlRegionId>(&state), 2);

        // The same wayland id reused by another type moves between the sets.
        delete(&mut client, &mut state, &mut dispatcher, 9);
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            WlOutputGlobal::new(output).bind(&mut client, &mut state, NewId::from(9), 4, &mut cd);
        }
        client.assert_type_index_consistent();
        assert_eq!(
            wids(
                client
                    .iter_resolved_of::<WlRegionId>(&state)
                    .map(|r| r.wayland_id())
            ),
            vec![3]
        );
        assert_eq!(
            wids(
                client
                    .iter_resolved_of::<WlOutputId>(&state)
                    .map(|r| r.wayland_id())
            ),
            vec![5, 9, 12]
        );

        // Empty sets are dropped.
        delete(&mut client, &mut state, &mut dispatcher, 3);
        client.assert_type_index_consistent();
        assert_eq!(client.count_objects_of::<WlRegionId>(&state), 0);
        assert_eq!(client.iter_resolved_of::<WlRegionId>(&state).count(), 0);
        assert_eq!(client.objects_by_type.len(), 1);
    }

    fn has_wl_display_invalid_object_error(dispatcher: &crate::runner::Dispatcher) -> bool {
        use crate::protocol_generated::wl_display;
        let expected_code = wl_display::Error::InvalidObject as u32;
        let mut found = false;
        dispatcher.test_for_each_sent_event(|event| {
            let words: Vec<u32> = event
                .buffer
                .chunks_exact(4)
                .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                .collect();
            if words.len() >= 4
                && words[0] == 1
                && (words[1] & 0xffff) == 0
                && words[2] == 1
                && words[3] == expected_code
            {
                found = true;
            }
        });
        found
    }

    #[test]
    fn a_new_id_that_is_null_in_use_or_in_the_server_range_is_fatal() {
        use crate::{object::AbortRequest, protocol_generated::wl_display};

        for bad in [0, 1, 3, super::MIN_SERVER_ID, u32::MAX] {
            let mut state = state_for_tests();
            let (mut client, mut dispatcher) = test_client_and_dispatcher(9);
            client.insert_object(&mut state, WlDisplay::default());
            client.insert_object(&mut state, WlRegion::new(WlRegionId::from(3)));

            let result = {
                let mut cd = client.test_dispatcher(&mut dispatcher);
                client.parse::<WlDisplay>(sync_request(bad), &mut cd)
            };
            assert_eq!(
                result.unwrap_err(),
                AbortRequest::InvalidObject,
                "bad new_id {bad} should abort as InvalidObject"
            );
            assert!(was_disconnected(&dispatcher), "bad new_id {bad} should disconnect client");
            assert!(
                has_wl_display_invalid_object_error(&dispatcher),
                "bad new_id {bad} should queue wl_display.error(1, InvalidObject={})",
                wl_display::Error::InvalidObject as u32
            );
            assert!(client.objects.contains_key(&WaylandId::from(3u32)));
            assert!(client.resolve(WlRegionId::from(3), &state).is_some());
            client.assert_type_index_consistent();
        }
    }

    #[test]
    fn a_free_new_id_is_accepted_again_after_delete_id() {
        use crate::protocol_generated::wl_display;

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(9);
        client.insert_object(&mut state, WlDisplay::default());
        client.insert_object(&mut state, WlRegion::new(WlRegionId::from(3)));

        for valid in [2, super::MIN_SERVER_ID - 1] {
            let parsed = {
                let mut cd = client.test_dispatcher(&mut dispatcher);
                client.parse::<WlDisplay>(sync_request(valid), &mut cd)
            };
            assert!(matches!(
                parsed,
                Ok(wl_display::Request::Sync { callback })
                    if u32::from(WaylandId::from(callback)) == valid
            ));
        }

        delete(&mut client, &mut state, &mut dispatcher, 3);
        let reused = {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            client.parse::<WlDisplay>(sync_request(3), &mut cd)
        };
        assert!(matches!(
            reused,
            Ok(wl_display::Request::Sync { callback })
                if u32::from(WaylandId::from(callback)) == 3
        ));
        assert!(!was_disconnected(&dispatcher));
    }

    #[test]
    fn a_registry_bind_to_an_id_in_use_is_fatal() {
        use crate::{
            object::AbortRequest, protocol_generated::WlRegistryId,
            wayland_objects::wl_registry::WlRegistry,
        };

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(9);
        client.insert_object(&mut state, WlDisplay::default());
        client.insert_object(&mut state, WlRegistry::new(WlRegistryId::from(2)));

        let mut raw = super::RawEvent::new(WaylandId::from(2u32), 0, 5);
        raw.uint(1);
        raw.string("wl_compositor");
        raw.uint(4);
        raw.uint(1); // id 1 is already in use by WlDisplay
        let bytes = raw.into_bytes();
        let req = super::RawRequest::try_from(&*bytes).unwrap();

        let result = {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            client.parse::<WlRegistry>(req, &mut cd)
        };
        assert_eq!(result.unwrap_err(), AbortRequest::InvalidObject);
        assert!(was_disconnected(&dispatcher));
        assert!(has_wl_display_invalid_object_error(&dispatcher));
    }

    #[test]
    fn duplicate_new_ids_within_one_decoder_are_rejected() {
        use std::collections::BTreeMap;

        use crate::object::ParserError;

        let live = BTreeMap::new();

        // Duplicate matching an id stored in `seen_inline`.
        let req_inline = super::RawRequest {
            object_id: 1,
            request_id: 0,
            arguments: super::Arguments::from_words([4, 5, 6, 7, 8, 4].into()),
            fds: None,
        };
        let mut decoder = super::RequestDecoder::for_client(req_inline, &live);
        for expected in [4u32, 5, 6, 7, 8] {
            assert_eq!(decoder.new_id::<WaylandId>(), Ok(WaylandId::from(expected)));
        }
        assert_eq!(decoder.new_id::<WaylandId>(), Err(ParserError::InvalidNewId(4)));

        // Duplicate matching an id stored in `seen_overflow`.
        let req_overflow = super::RawRequest {
            object_id: 1,
            request_id: 0,
            arguments: super::Arguments::from_words([4, 5, 6, 7, 8, 8].into()),
            fds: None,
        };
        let mut decoder = super::RequestDecoder::for_client(req_overflow, &live);
        for expected in [4u32, 5, 6, 7, 8] {
            assert_eq!(decoder.new_id::<WaylandId>(), Ok(WaylandId::from(expected)));
        }
        assert_eq!(decoder.new_id::<WaylandId>(), Err(ParserError::InvalidNewId(8)));
    }
}

#[cfg(test)]
mod targeted_dispatch_tests {
    use {
        super::*,
        crate::{
            capture,
            globals::Global,
            protocol_generated::{NewId, WlRegistryId, ZwlrGammaControlV1Id},
            runner::Model,
            test_support::{state_for_tests, test_output_drm1},
            wayland_objects::{wl_registry::WlRegistry, zwlr_gamma_control_v1::ZwlrGammaControlV1},
        },
    };

    struct PlainGlobal;

    impl Global for PlainGlobal {
        fn interface(&self) -> (&'static str, u32) {
            ("plain-global", 1)
        }

        fn bind(
            &self,
            _client: &mut Client,
            _state: &mut State,
            _id: NewId,
            _version: u32,
            _dispatcher: &mut ClientDispatcher,
        ) {
        }
    }

    fn manager_with_clients(raw: &[u64]) -> ClientManager {
        let dir = crate::test_support::Temp::new_dir().unwrap();
        let mut manager = ClientManager::bind(dir.to_path_buf().join("wayland-test")).unwrap();
        manager
            .set
            .extend(raw.iter().map(|raw| ClientId::from_raw(*raw)));
        manager
    }

    fn global_removed_for(dispatcher: &Dispatcher, client: ClientId, expected: usize) -> bool {
        dispatcher.test_has_queued_action_for(client, |action: &ClientAction| {
            matches!(action, ClientAction::RegistryGlobalRemoved { registries, .. }
                if registries.len() == expected)
        })
    }

    #[test]
    fn global_removal_reaches_only_clients_with_an_offered_registry() {
        let mut state = state_for_tests();
        let name = state.insert_global(Box::new(PlainGlobal));
        let mut a = Client::new_for_tests(ClientId::from_raw(1));
        let mut b = Client::new_for_tests(ClientId::from_raw(2));
        let mut c = Client::new_for_tests(ClientId::from_raw(3));
        let a_offered = a
            .insert_object(&mut state, WlRegistry::new(WlRegistryId::from(2)))
            .0;
        let _a_not_offered = a
            .insert_object(&mut state, WlRegistry::new(WlRegistryId::from(3)))
            .0;
        let b_offered = b
            .insert_object(&mut state, WlRegistry::new(WlRegistryId::from(2)))
            .0;
        let _c_not_offered = c
            .insert_object(&mut state, WlRegistry::new(WlRegistryId::from(2)))
            .0;
        state.globals.note_offer(name, a_offered);
        state.globals.note_offer(name, b_offered);
        // The offers stay until the registries acknowledge the removal.
        assert!(state.remove_global(name).is_none());

        let mut manager = manager_with_clients(&[1, 2, 3]);
        let mut dispatcher = Dispatcher::default();
        manager
            .process(
                &mut state,
                ClientManagerAction::RegistryGlobalRemoved { name: name.as_u32() },
                &mut dispatcher,
            )
            .unwrap();

        assert!(global_removed_for(&dispatcher, ClientId::from_raw(1), 1));
        assert!(global_removed_for(&dispatcher, ClientId::from_raw(2), 1));
        assert!(!dispatcher.test_has_queued_action_for(
            ClientId::from_raw(3),
            |action: &ClientAction| matches!(action, ClientAction::RegistryGlobalRemoved { .. })
        ));
    }

    #[test]
    fn global_remove_is_sent_to_the_listed_registries_only() {
        let mut state = state_for_tests();
        let name = state.insert_global(Box::new(PlainGlobal));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let offered = client
            .insert_object(&mut state, WlRegistry::new(WlRegistryId::from(2)))
            .0;
        client.insert_object(&mut state, WlRegistry::new(WlRegistryId::from(3)));
        state.globals.note_offer(name, offered);
        assert!(state.remove_global(name).is_none());
        let mut dispatcher = Dispatcher::default();
        let registries = state.globals.offered_registries(name);

        client
            .process(
                &mut state,
                ClientAction::RegistryGlobalRemoved { name: name.as_u32(), registries },
                &mut dispatcher,
            )
            .unwrap();

        // `global_remove` is opcode 1 of `wl_registry`.
        assert!(capture::test_sent(&dispatcher, 2, 1));
        assert!(!capture::test_sent(&dispatcher, 3, 1));
    }

    struct GammaFixture {
        state: State,
        output_id: OutputId,
        owner: Client,
        owner_control: Resolved<ZwlrGammaControlV1Id>,
        other: Client,
    }

    fn gamma_fixture() -> GammaFixture {
        let mut state = state_for_tests();
        let mut output = test_output_drm1(0, 0, 100, 100);
        output.gamma_lut_size = 16;
        let output_id = state.insert_output(output);
        let mut owner = Client::new_for_tests(ClientId::from_raw(1));
        let mut other = Client::new_for_tests(ClientId::from_raw(2));
        let (owner_control, control) = owner.insert_object(
            &mut state,
            ZwlrGammaControlV1::new(ZwlrGammaControlV1Id::from(40), Some(output_id), 16),
        );
        control.set_gamma_object(owner_control);
        state
            .set_gamma_control_owner(output_id, owner_control)
            .unwrap();
        // A control created while the output was taken is inert.
        other.insert_object(
            &mut state,
            ZwlrGammaControlV1::new(ZwlrGammaControlV1Id::from(41), None, 0),
        );
        GammaFixture { state, output_id, owner, owner_control, other }
    }

    fn invalidations_for(dispatcher: &Dispatcher, client: u64) -> Vec<bool> {
        let mut found = Vec::new();
        dispatcher.test_matching_actions_for(
            ClientId::from_raw(client),
            |action: &ClientAction| {
                if let ClientAction::InvalidateGammaControl { request_output, .. } = action {
                    found.push(*request_output);
                }
            },
        );
        found
    }

    #[test]
    fn gamma_apply_failure_is_sent_to_the_owner_only() {
        let mut f = gamma_fixture();
        let mut manager = manager_with_clients(&[1, 2]);
        let mut dispatcher = Dispatcher::default();
        manager
            .process(
                &mut f.state,
                ClientManagerAction::GammaControlFailed { output_id: f.output_id },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(invalidations_for(&dispatcher, 1), vec![true]);
        assert!(invalidations_for(&dispatcher, 2).is_empty());

        f.owner
            .process(
                &mut f.state,
                ClientAction::InvalidateGammaControl {
                    control: f.owner_control,
                    request_output: true,
                },
                &mut dispatcher,
            )
            .unwrap();
        // `failed` is opcode 1 of `zwlr_gamma_control_v1`.
        assert!(capture::test_sent(&dispatcher, 40, 1));
        assert!(!capture::test_sent(&dispatcher, 41, 1));
        assert!(f.state.gamma_control_owner(f.output_id).is_none());
    }

    #[test]
    fn gamma_control_of_a_removed_output_fails_only_for_the_owner() {
        let mut f = gamma_fixture();
        let mut dispatcher = Dispatcher::default();
        // The sender reads the owner while the output still exists...
        let control = f.state.gamma_control_owner(f.output_id).unwrap();
        // ...because the record is gone by the time the action runs.
        assert!(f
            .state
            .remove_output(f.output_id, &mut dispatcher)
            .is_some());
        assert!(f.state.gamma_control_owner(f.output_id).is_none());

        let mut manager = manager_with_clients(&[1, 2]);
        manager
            .process(
                &mut f.state,
                ClientManagerAction::InvalidateGammaControl { control },
                &mut dispatcher,
            )
            .unwrap();
        assert_eq!(invalidations_for(&dispatcher, 1), vec![false]);
        assert!(invalidations_for(&dispatcher, 2).is_empty());

        f.owner
            .process(
                &mut f.state,
                ClientAction::InvalidateGammaControl { control, request_output: false },
                &mut dispatcher,
            )
            .unwrap();
        assert!(capture::test_sent(&dispatcher, 40, 1));
        assert!(!capture::test_sent(&dispatcher, 41, 1));

        // The output removal itself no longer scans for gamma controls.
        f.other
            .process(
                &mut f.state,
                ClientAction::OutputRemoved { output_id: f.output_id },
                &mut dispatcher,
            )
            .unwrap();
        assert!(!capture::test_sent(&dispatcher, 41, 1));
    }
}

#[cfg(test)]
mod outbox_tests {
    use std::{
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
            unix::net::UnixStream,
        },
        rc::Rc,
    };

    use {
        super::{
            Client, ClientAction, ClientManagerAction, ClientOrigin, RawEvent, MAX_FDS_PER_SENDMSG,
            MAX_QUEUED_SEND_BYTES, MAX_QUEUED_SEND_FDS,
        },
        crate::{
            clients::ClientId,
            io_uring::{
                model::IoUringAction,
                ring::{PollCompleted, RingId},
            },
            protocol_generated::WaylandId,
            runner::{Dispatcher, Model},
            test_support::state_for_tests,
            wayland_objects::wl_display::WlDisplay,
        },
    };

    fn socket_pair() -> (UnixStream, UnixStream) {
        UnixStream::pair().unwrap()
    }

    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn sample_event(object_id: u32, opcode: u16, word: u32) -> RawEvent {
        let mut raw = RawEvent::new(WaylandId::from(object_id), opcode, 1);
        raw.uint(word);
        raw
    }

    fn fill_socket_send_buffer(fd: RawFd) {
        let chunk = [0xAAu8; 4096];
        loop {
            let sent = unsafe {
                libc::send(
                    fd,
                    chunk.as_ptr().cast(),
                    chunk.len(),
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                )
            };
            if sent < 0 {
                assert_eq!(std::io::Error::last_os_error().kind(), std::io::ErrorKind::WouldBlock);
                break;
            }
        }
    }

    fn recv_with_cmsg(
        fd: RawFd,
        max_fds: usize,
        out_bytes: &mut Vec<u8>,
        out_fds: &mut Vec<OwnedFd>,
    ) -> bool {
        let mut data = [0u8; 64 * 1024];
        let control_len =
            unsafe { libc::CMSG_SPACE((max_fds * std::mem::size_of::<RawFd>()) as u32) as usize };
        let mut control = vec![0u8; control_len];
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
        let mut msg = crate::io_uring::model::empty_msghdr();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = control.len();

        let n = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_DONTWAIT) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
            return false;
        }
        assert_eq!(msg.msg_flags & libc::MSG_CTRUNC, 0, "ancillary data truncated");
        if n == 0 {
            return false;
        }
        out_bytes.extend_from_slice(&data[..n as usize]);

        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let hdr_len = libc::CMSG_LEN(0) as usize;
                    let data_len = ((*cmsg).cmsg_len as usize).saturating_sub(hdr_len);
                    let ptr = libc::CMSG_DATA(cmsg);
                    for i in (0..data_len).step_by(std::mem::size_of::<RawFd>()) {
                        let raw = std::ptr::read_unaligned(ptr.add(i).cast::<RawFd>());
                        out_fds.push(OwnedFd::from_raw_fd(raw));
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        true
    }

    fn drain_all_with_cmsg(
        fd: RawFd,
        max_fds: usize,
        out_bytes: &mut Vec<u8>,
        out_fds: &mut Vec<OwnedFd>,
    ) {
        while recv_with_cmsg(fd, max_fds, out_bytes, out_fds) {}
    }

    fn read_to_eof(fd: RawFd) -> Vec<u8> {
        let mut received = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n == 0 {
                return received;
            }
            assert!(n > 0, "unexpected read error: {}", std::io::Error::last_os_error());
            received.extend_from_slice(&buf[..n as usize]);
        }
    }

    #[test]
    fn multiple_events_coalesce_into_one_flush_in_order() {
        let mut state = state_for_tests();
        let (peer, client_sock) = socket_pair();
        let mut client = Client::new(
            ClientId::from_raw(1),
            client_sock.into(),
            ClientOrigin { xwayland: false, pid: None },
        );
        let mut dispatcher = Dispatcher::default();

        let e1 = sample_event(1, 0, 0x1111_2222);
        let e2 = sample_event(2, 1, 0x3333_4444);
        let e3 = sample_event(3, 2, 0x5555_6666);
        let mut expected = Vec::new();
        expected.extend_from_slice(&sample_event(1, 0, 0x1111_2222).into_bytes());
        expected.extend_from_slice(&sample_event(2, 1, 0x3333_4444).into_bytes());
        expected.extend_from_slice(&sample_event(3, 2, 0x5555_6666).into_bytes());

        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            cd.send_event(e1);
            cd.send_event(e2);
            cd.send_event(e3);
        }

        assert_eq!(
            dispatcher
                .test_count_queued_action(|a: &ClientAction| matches!(a, ClientAction::Flush)),
            1
        );
        assert!(client.outbox.borrow().flush_scheduled);

        client
            .process(&mut state, ClientAction::Flush, &mut dispatcher)
            .unwrap();
        assert!(client.outbox.borrow().is_empty());
        assert!(!client.outbox.borrow().flush_scheduled);

        let mut received = Vec::new();
        let mut fds = Vec::new();
        drain_all_with_cmsg(peer.as_raw_fd(), 8, &mut received, &mut fds);
        assert_eq!(received, expected);
        assert!(fds.is_empty());
    }

    #[test]
    fn partial_send_resumes_at_offset_and_delivers_fds_once() {
        let mut state = state_for_tests();
        let (peer, client_sock) = socket_pair();
        let sndbuf: libc::c_int = 4096;
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    client_sock.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&sndbuf as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            },
            0
        );

        let mut client = Client::new(
            ClientId::from_raw(1),
            client_sock.into(),
            ClientOrigin { xwayland: false, pid: None },
        );
        let mut dispatcher = Dispatcher::default();

        let (pipe_read, pipe_write) = pipe();
        let big_event: Vec<u8> = (0..(300 * 1024)).map(|i| (i % 251) as u8).collect();
        client
            .outbox
            .borrow_mut()
            .push(&big_event, vec![Rc::new(pipe_write)])
            .unwrap();

        let second = sample_event(9, 4, 0xDEAD_BEEF);
        let second_bytes = sample_event(9, 4, 0xDEAD_BEEF).into_bytes();
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            cd.send_event(second);
        }

        let mut expected = big_event;
        expected.extend_from_slice(&second_bytes);

        client
            .process(&mut state, ClientAction::Flush, &mut dispatcher)
            .unwrap();

        let mut received = Vec::new();
        let mut fds = Vec::new();
        for _ in 0..512 {
            drain_all_with_cmsg(peer.as_raw_fd(), 8, &mut received, &mut fds);
            if client.outbox.borrow().is_empty() {
                break;
            }
            assert!(client.poll_out_op_id.is_some());
            client
                .process(&mut state, ClientAction::Writable(Ok(PollCompleted {})), &mut dispatcher)
                .unwrap();
        }
        drain_all_with_cmsg(peer.as_raw_fd(), 8, &mut received, &mut fds);

        assert!(client.outbox.borrow().is_empty());
        assert_eq!(received, expected);
        assert_eq!(fds.len(), 1);

        let received_write = fds.into_iter().next().unwrap();
        let probe = b"clipboard";
        assert_eq!(
            unsafe { libc::write(received_write.as_raw_fd(), probe.as_ptr().cast(), probe.len()) },
            probe.len() as isize
        );
        let mut buf = [0u8; 16];
        assert_eq!(
            unsafe { libc::read(pipe_read.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) },
            probe.len() as isize
        );
        assert_eq!(&buf[..probe.len()], probe);

        // Sole-owner write end inside the compositor was dropped after the first partial send;
        // once the receiver closes its copy, the read end sees EOF immediately.
        drop(received_write);
        let flags = unsafe { libc::fcntl(pipe_read.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(pipe_read.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        assert_eq!(
            unsafe { libc::read(pipe_read.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) },
            0
        );
    }

    #[test]
    fn fd_batches_exceeding_28_are_split_across_sendmsg_calls() {
        let mut state = state_for_tests();
        let (peer, client_sock) = socket_pair();
        let mut client = Client::new(
            ClientId::from_raw(1),
            client_sock.into(),
            ClientOrigin { xwayland: false, pid: None },
        );
        let mut dispatcher = Dispatcher::default();

        let mut expected = Vec::new();
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            for i in 0..35u32 {
                let mut ev = sample_event(10 + i, 0, i);
                let fd: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
                ev.fd(Rc::new(fd));
                expected.extend_from_slice(&sample_event(10 + i, 0, i).into_bytes());
                cd.send_event(ev);
            }
        }

        client
            .process(&mut state, ClientAction::Flush, &mut dispatcher)
            .unwrap();
        assert!(client.outbox.borrow().is_empty());

        let mut received = Vec::new();
        let mut fds = Vec::new();
        drain_all_with_cmsg(peer.as_raw_fd(), MAX_FDS_PER_SENDMSG, &mut received, &mut fds);
        assert_eq!(received, expected);
        assert_eq!(fds.len(), 35);
    }

    #[test]
    fn eagain_arms_one_poll_out_and_writable_drains_the_rest() {
        let mut state = state_for_tests();
        let (peer, client_sock) = socket_pair();
        fill_socket_send_buffer(client_sock.as_raw_fd());

        let mut client = Client::new(
            ClientId::from_raw(1),
            client_sock.into(),
            ClientOrigin { xwayland: false, pid: None },
        );
        let mut dispatcher = Dispatcher::default();

        let mut expected = Vec::new();
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            cd.send_event(sample_event(1, 0, 1));
            cd.send_event(sample_event(1, 0, 2));
        }
        expected.extend_from_slice(&sample_event(1, 0, 1).into_bytes());
        expected.extend_from_slice(&sample_event(1, 0, 2).into_bytes());

        client
            .process(&mut state, ClientAction::Flush, &mut dispatcher)
            .unwrap();
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &IoUringAction| {
                matches!(a, IoUringAction::PollOut { .. })
            }),
            1
        );
        let first_poll_id = client.poll_out_op_id.expect("PollOut must be armed");
        assert!(!client.outbox.borrow().is_empty());

        // Sending another event while PollOut is pending schedules Flush, which must not arm a second PollOut.
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            cd.send_event(sample_event(1, 0, 3));
        }
        expected.extend_from_slice(&sample_event(1, 0, 3).into_bytes());
        client
            .process(&mut state, ClientAction::Flush, &mut dispatcher)
            .unwrap();
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &IoUringAction| {
                matches!(a, IoUringAction::PollOut { .. })
            }),
            1
        );
        assert_eq!(client.poll_out_op_id, Some(first_poll_id));

        // Drain the pre-fill bytes from the peer so the socket is writable again.
        let mut prefill = Vec::new();
        let mut dummy_fds = Vec::new();
        drain_all_with_cmsg(peer.as_raw_fd(), 8, &mut prefill, &mut dummy_fds);

        client
            .process(&mut state, ClientAction::Writable(Ok(PollCompleted {})), &mut dispatcher)
            .unwrap();
        assert!(client.poll_out_op_id.is_none());
        assert!(client.outbox.borrow().is_empty());

        let mut received = Vec::new();
        drain_all_with_cmsg(peer.as_raw_fd(), 8, &mut received, &mut dummy_fds);
        assert_eq!(received, expected);
    }

    #[test]
    fn backlog_exceeding_max_bytes_or_fds_clears_outbox_and_disconnects() {
        // Case 1: byte backlog overflow.
        let (_peer1, sock1) = socket_pair();
        let client = Client::new(
            ClientId::from_raw(1),
            sock1.into(),
            ClientOrigin { xwayland: false, pid: None },
        );
        let mut dispatcher = Dispatcher::default();

        let fill = vec![0x42u8; MAX_QUEUED_SEND_BYTES];
        client.outbox.borrow_mut().push(&fill, Vec::new()).unwrap();
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            cd.send_event(sample_event(5, 0, 99));
        }
        assert!(client.outbox.borrow().is_empty());
        assert!(!dispatcher.test_has_sent_event(|_| true));
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &ClientManagerAction| {
                matches!(a, ClientManagerAction::Close { id } if *id == client.id)
            }),
            1
        );

        // Case 2: fd backlog overflow.
        let (_peer2, sock2) = socket_pair();
        let client = Client::new(
            ClientId::from_raw(2),
            sock2.into(),
            ClientOrigin { xwayland: false, pid: None },
        );
        let mut dispatcher = Dispatcher::default();

        let fds: Vec<Rc<OwnedFd>> = (0..MAX_QUEUED_SEND_FDS)
            .map(|_| Rc::new(std::fs::File::open("/dev/null").unwrap().into()))
            .collect();
        client.outbox.borrow_mut().push(&[0u8; 8], fds).unwrap();
        {
            let mut cd = client.test_dispatcher(&mut dispatcher);
            let mut ev = sample_event(6, 0, 1);
            ev.fd(Rc::new(std::fs::File::open("/dev/null").unwrap().into()));
            cd.send_event(ev);
        }
        assert!(client.outbox.borrow().is_empty());
        assert!(!dispatcher.test_has_sent_event(|_| true));
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &ClientManagerAction| {
                matches!(a, ClientManagerAction::Close { id } if *id == client.id)
            }),
            1
        );
    }

    #[test]
    fn closing_a_client_flushes_fatal_error_cancels_poll_out_and_closes_socket() {
        let mut state = state_for_tests();
        let (peer, client_sock) = socket_pair();
        let mut client = Client::new(
            ClientId::from_raw(9),
            client_sock.into(),
            ClientOrigin { xwayland: false, pid: None },
        );
        let mut dispatcher = Dispatcher::default();
        client.insert_object(&mut state, WlDisplay::default());

        let poll_id = RingId::fresh();
        client.poll_out_op_id = Some(poll_id);
        {
            let cd = &mut client.test_dispatcher(&mut dispatcher);
            client.send_protocol_error(cd, WaylandId::from(1u32), 0, "fatal");
        }
        let mut expected = Vec::new();
        dispatcher.test_for_each_sent_event(|ev| expected.extend_from_slice(&ev.buffer));
        assert!(!expected.is_empty());

        client
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();
        assert!(client.poll_out_op_id.is_none());
        assert!(client.outbox.borrow().is_empty());
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &IoUringAction| {
                matches!(a, IoUringAction::PollRemove { target } if *target == poll_id)
            }),
            1
        );

        drop(client);
        let received = read_to_eof(peer.as_raw_fd());
        assert_eq!(received, expected);
    }

    #[test]
    fn closing_a_client_whose_peer_stopped_reading_does_not_block() {
        let mut state = state_for_tests();
        let (peer, client_sock) = socket_pair();
        fill_socket_send_buffer(client_sock.as_raw_fd());

        let mut client = Client::new(
            ClientId::from_raw(9),
            client_sock.into(),
            ClientOrigin { xwayland: false, pid: None },
        );
        let mut dispatcher = Dispatcher::default();
        client.insert_object(&mut state, WlDisplay::default());
        {
            let cd = &mut client.test_dispatcher(&mut dispatcher);
            client.send_protocol_error(cd, WaylandId::from(1u32), 0, "fatal");
        }
        assert!(!client.outbox.borrow().is_empty());

        // Must return immediately without blocking on the full socket.
        client
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();
        assert!(client.outbox.borrow().is_empty());

        drop(client);
        // Draining the peer reaches EOF immediately once the client socket is dropped.
        let _ = read_to_eof(peer.as_raw_fd());
    }
}

#[cfg(test)]
mod client_object_entry_dispatch_tests {
    use std::collections::VecDeque;

    use {
        super::{Arguments, Client, RawRequest, Resolved},
        crate::{
            idle_inhibit::register_inhibitor,
            protocol_generated::{WlSurfaceId, ZwpIdleInhibitorV1Id},
            runner::Dispatcher,
            state::State,
            test_support::{state_for_tests, test_client_and_dispatcher},
            wayland_objects::{wl_surface::WlSurface, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1},
        },
    };

    fn setup_inhibitor(
    ) -> (State, Client, Dispatcher, Resolved<WlSurfaceId>, Resolved<ZwpIdleInhibitorV1Id>) {
        let mut state = state_for_tests();
        let (mut client, dispatcher) = test_client_and_dispatcher(9);
        let (surface, _) = client
            .insert_object(&mut state, WlSurface::new(WlSurfaceId::from(5), client.client_id(), 6));
        let inhibitor_id = ZwpIdleInhibitorV1Id::from(7);
        let (inhibitor, _) =
            client.insert_object(&mut state, ZwpIdleInhibitorV1::new(inhibitor_id, surface));
        surface.ref_mut(&mut state).add_idle_inhibitor(inhibitor);
        register_inhibitor(&mut state, inhibitor);
        (state, client, dispatcher, surface, inhibitor)
    }

    #[test]
    fn request_dispatches_via_client_object_entry_without_grabbing() {
        let (mut state, mut client, mut dispatcher, surface, inhibitor) = setup_inhibitor();
        let request = RawRequest {
            object_id: u32::from(inhibitor.wayland_id()),
            request_id: 0,
            arguments: Arguments::from_words(VecDeque::new()),
            fds: None,
        };
        let mut cd = client.test_dispatcher(&mut dispatcher);
        cd.set_requester_object_id_for_tests(inhibitor.wayland_id().into());
        client
            .dispatch_request_for_tests(inhibitor.wayland_id(), &mut state, request, &mut cd)
            .unwrap();

        assert!(!client.contains_object(inhibitor.wayland_id(), &state));
        assert!(!inhibitor.exists(&state));
        assert!(surface.rref(&state).idle_inhibitors().is_empty());
        assert!(state.idle_inhibitors.is_empty());
    }

    #[test]
    fn disconnect_dispatches_via_client_object_entry() {
        let (mut state, mut client, mut dispatcher, surface, inhibitor) = setup_inhibitor();
        let mut cd = client.test_dispatcher(&mut dispatcher);
        client.dispatch_disconnect_for_tests(inhibitor.wayland_id(), &mut state, &mut cd);

        assert!(surface.rref(&state).idle_inhibitors().is_empty());
        assert!(state.idle_inhibitors.is_empty());
    }

    #[test]
    fn disconnect_skips_object_already_removed_from_state() {
        let (mut state, mut client, mut dispatcher, surface, inhibitor) = setup_inhibitor();
        assert!(state.remove_object(inhibitor.object_id()).is_some());

        let mut cd = client.test_dispatcher(&mut dispatcher);
        client.dispatch_disconnect_for_tests(inhibitor.wayland_id(), &mut state, &mut cd);

        assert_eq!(surface.rref(&state).idle_inhibitors(), &[inhibitor]);
        assert_eq!(state.idle_inhibitors, vec![inhibitor]);
    }
}

#[cfg(test)]
mod phase_routing_tests {
    use {
        super::{Client, ClientAction, ClientId, ClientManager, ClientManagerAction, Resolved},
        crate::{
            protocol_generated::{WlSurfaceId, XdgToplevelId},
            runner::{Dispatcher, Model as _, Phase},
            scheduler::output_scheduler::{output_scheduler_id, OutputSchedulerAction},
            seat::SeatClientEvent,
            seats::SeatId,
            state::{BackendOutputRef, DrmId, ObjectId, OutputId},
            test_support::{state_for_tests, test_output_with_crtc_name},
        },
        std::os::{fd::IntoRawFd as _, unix::net::UnixStream},
    };

    #[test]
    fn workspace_state_changed_coalesces_in_layout_phase() {
        let mut dispatcher = Dispatcher::default();

        dispatcher.dispatch(ClientManagerAction::ReconcileLayout);
        dispatcher.dispatch(ClientManagerAction::ReconcileLayout);
        dispatcher.dispatch(ClientManagerAction::ReconcileLayout);

        assert_eq!(
            dispatcher.test_count_queued_action::<ClientManagerAction>(|a| {
                matches!(a, ClientManagerAction::ReconcileLayout)
            }),
            1
        );
        assert_eq!(
            dispatcher.test_queued_phase::<ClientManagerAction>(|a| {
                matches!(a, ClientManagerAction::ReconcileLayout)
            }),
            Some(Phase::Layout as usize)
        );
        assert_eq!(
            dispatcher.test_queued_positions::<ClientManagerAction>(|a| {
                matches!(a, ClientManagerAction::ReconcileLayout)
            }),
            vec![0]
        );

        dispatcher.dispatch(ClientManagerAction::TiledResizeStep);
        dispatcher.dispatch(ClientManagerAction::TiledResizeStep);
        dispatcher.dispatch(ClientManagerAction::Close { id: ClientId::from_raw(1) });
        assert_eq!(
            dispatcher.test_queued_phase::<ClientManagerAction>(|a| {
                matches!(a, ClientManagerAction::TiledResizeStep)
            }),
            Some(Phase::Layout as usize)
        );
        assert_eq!(
            dispatcher.test_count_queued_action::<ClientManagerAction>(|a| {
                matches!(a, ClientManagerAction::TiledResizeStep)
            }),
            1
        );
        assert_eq!(
            dispatcher.test_queued_phase::<ClientManagerAction>(|a| {
                matches!(a, ClientManagerAction::Close { .. })
            }),
            Some(Phase::EventHandling as usize)
        );
    }

    #[test]
    fn client_layout_and_flush_actions_route_to_expected_phases() {
        let mut dispatcher = Dispatcher::default();
        let client1 = ClientId::from_raw(1);
        let client2 = ClientId::from_raw(2);
        let root1 = Resolved::new(client1, WlSurfaceId::from(1u32), ObjectId::from(1usize));
        let toplevel1 = Resolved::new(client1, XdgToplevelId::from(2u32), ObjectId::from(2usize));

        dispatcher.dispatch_to(client1, ClientAction::Flush);
        dispatcher.dispatch_to(
            client1,
            ClientAction::ReconcileLayout { workspace: true, layer_shell: true },
        );
        dispatcher.dispatch_to(
            client1,
            ClientAction::ReconcileLayout { workspace: true, layer_shell: true },
        );
        dispatcher.dispatch_to(
            client2,
            ClientAction::ReconcileLayout { workspace: true, layer_shell: true },
        );
        dispatcher.dispatch_to(client1, ClientAction::FlushCommitQueues);
        dispatcher.dispatch_to(client1, ClientAction::FlushCommitQueues);
        dispatcher.dispatch_to(client2, ClientAction::FlushCommitQueues);
        dispatcher.dispatch_to(
            client1,
            ClientAction::ReconfigureToplevelsForRoots { roots: vec![root1] },
        );
        dispatcher.dispatch_to(
            client1,
            ClientAction::FlushDeferredResizeConfigure { xdg_toplevel: toplevel1 },
        );
        dispatcher.dispatch_to(client1, ClientAction::Close);
        dispatcher.dispatch_to(
            client1,
            ClientAction::SeatEvent {
                seat: SeatId::from_raw(1),
                event: SeatClientEvent::PointerFrame,
            },
        );

        assert_eq!(
            dispatcher.test_queued_phase::<ClientAction>(|a| matches!(a, ClientAction::Close)),
            Some(Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<ClientAction>(|a| {
                matches!(a, ClientAction::SeatEvent { .. })
            }),
            Some(Phase::EventHandling as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<ClientAction>(|a| {
                matches!(a, ClientAction::ReconcileLayout { .. })
            }),
            Some(Phase::Layout as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<ClientAction>(|a| {
                matches!(a, ClientAction::FlushCommitQueues)
            }),
            Some(Phase::Layout as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<ClientAction>(|a| {
                matches!(a, ClientAction::ReconfigureToplevelsForRoots { .. })
            }),
            Some(Phase::Layout as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<ClientAction>(|a| {
                matches!(a, ClientAction::FlushDeferredResizeConfigure { .. })
            }),
            Some(Phase::Layout as usize)
        );
        assert_eq!(
            dispatcher.test_queued_phase::<ClientAction>(|a| matches!(a, ClientAction::Flush)),
            Some(Phase::Flush as usize)
        );

        let expected_reconciles = [(client1, 2), (client2, 1)];
        for (client_id, expected_reconcile) in expected_reconciles {
            let mut reconcile = 0;
            let mut commits = 0;
            dispatcher.test_matching_actions_for::<ClientAction, _>(client_id, |a| match a {
                ClientAction::ReconcileLayout { workspace: true, layer_shell: true } => {
                    reconcile += 1;
                }
                ClientAction::FlushCommitQueues => commits += 1,
                _ => {}
            });
            assert_eq!(reconcile, expected_reconcile);
            assert_eq!(commits, 1);
        }
    }

    #[test]
    fn reconcile_layout_coalesces_and_merges_pending_flags() {
        let mut state = crate::test_support::state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let out1 = OutputId::from_parts(1, 0);
        let out2 = OutputId::from_parts(2, 0);

        state.schedule_workspace_reconcile(&mut dispatcher);
        state.schedule_layer_shell_reconcile(&mut dispatcher);
        state.schedule_workspace_publish(&mut dispatcher, [out1, out2, out1]);

        assert_eq!(
            dispatcher.test_count_queued_action::<ClientManagerAction>(|a| {
                matches!(a, ClientManagerAction::ReconcileLayout)
            }),
            1
        );
        assert_eq!(
            dispatcher.test_queued_phase::<ClientManagerAction>(|a| {
                matches!(a, ClientManagerAction::ReconcileLayout)
            }),
            Some(Phase::Layout as usize)
        );
        assert!(state.pending_layout.workspace);
        assert!(state.pending_layout.layer_shell);
        assert!(state.pending_layout.refresh_focus);
        assert_eq!(state.pending_layout.affected_outputs, vec![out1, out2, out1]);

        super::reconcile_layout_for_tests(&mut state, &mut dispatcher);

        assert!(state.pending_layout.is_empty());
        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|a| {
                matches!(a, crate::xwayland::XwaylandAction::Reconfigure)
            }),
            1
        );
    }

    #[test]
    fn reconcile_layout_runs_once_for_combined_workspace_and_layer_changes() {
        let dir = crate::test_support::Temp::new_dir().unwrap();
        let path = dir.to_path_buf().join("wayland-test");
        let mut manager = ClientManager::bind(&path).unwrap();
        let mut state = state_for_tests();
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let out1 = state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100));
        let out2 = state.insert_output(test_output_with_crtc_name(backend, 2, 100, 0, 100, 100));
        let mut dispatcher = Dispatcher::default();

        let (fd1, _peer1) = UnixStream::pair().unwrap();
        let (fd2, _peer2) = UnixStream::pair().unwrap();
        manager
            .process(
                &mut state,
                ClientManagerAction::NewClient { new_client: fd1.into_raw_fd() },
                &mut dispatcher,
            )
            .unwrap();
        manager
            .process(
                &mut state,
                ClientManagerAction::NewClient { new_client: fd2.into_raw_fd() },
                &mut dispatcher,
            )
            .unwrap();

        state.schedule_workspace_reconcile(&mut dispatcher);
        state.schedule_layer_shell_reconcile(&mut dispatcher);
        state.schedule_workspace_publish(&mut dispatcher, [out1, out2, out1]);

        manager
            .process(&mut state, ClientManagerAction::ReconcileLayout, &mut dispatcher)
            .unwrap();

        for client_id in [ClientId(0), ClientId(1)] {
            let mut reconcile_count = 0;
            dispatcher.test_matching_actions_for::<ClientAction, _>(client_id, |a| {
                if matches!(a, ClientAction::ReconcileLayout { workspace: true, layer_shell: true })
                {
                    reconcile_count += 1;
                }
            });
            assert_eq!(reconcile_count, 1);
        }

        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|a| {
                matches!(a, crate::xwayland::XwaylandAction::Reconfigure)
            }),
            1
        );

        for output_id in [out1, out2] {
            let mut frame_requests = 0;
            dispatcher.test_matching_actions_for::<OutputSchedulerAction, _>(
                output_scheduler_id(output_id),
                |a| {
                    if matches!(a, OutputSchedulerAction::RequestFrame { .. }) {
                        frame_requests += 1;
                    }
                },
            );
            assert_eq!(frame_requests, 1);
        }

        assert!(state.pending_layout.is_empty());

        for client_id in [ClientId(0), ClientId(1)] {
            let mut client = Client::new_for_tests(client_id);
            client
                .process(
                    &mut state,
                    ClientAction::ReconcileLayout { workspace: true, layer_shell: true },
                    &mut dispatcher,
                )
                .unwrap();
        }

        assert_eq!(
            dispatcher.test_count_queued_action::<crate::xwayland::XwaylandAction>(|a| {
                matches!(a, crate::xwayland::XwaylandAction::Reconfigure)
            }),
            1
        );
    }
}
