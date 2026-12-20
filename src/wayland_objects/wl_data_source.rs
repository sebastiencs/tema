use std::{os::fd::OwnedFd, rc::Rc};

use crate::{
    clients::{
        Client, ClientAction, ClientDispatcher, DataSourceClientEvent, EventWriter, RawRequest,
        Resolved,
    },
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wl_data_device_manager, wl_data_source, WaylandId, WlDataSourceId},
    runner::Dispatcher,
    seat,
    state::{SelectionSourceState, State},
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceUse {
    Unused,
    Selection,
    Drag,
}

#[derive(Debug)]
pub struct WlDataSource {
    id: WlDataSourceId,
    client_id: crate::clients::ClientId,
    version: u32,
    mime_types: Vec<String>,
    dnd_actions: u32,
    used: SourceUse,
    toplevel_drag: Option<Resolved<crate::protocol_generated::XdgToplevelDragV1Id>>,
}

impl WlDataSource {
    pub fn new(id: WlDataSourceId, client_id: crate::clients::ClientId, version: u32) -> Self {
        Self {
            id,
            client_id,
            version,
            mime_types: Vec::new(),
            dnd_actions: 0,
            used: SourceUse::Unused,
            toplevel_drag: None,
        }
    }

    pub fn wl_data_source_id(&self) -> WlDataSourceId {
        self.id
    }

    pub fn owner_client_id(&self) -> crate::clients::ClientId {
        self.client_id
    }

    pub fn mime_types(&self) -> &[String] {
        &self.mime_types
    }

    pub(crate) fn offer(&mut self, mime_type: String) {
        if !self.mime_types.contains(&mime_type) {
            self.mime_types.push(mime_type);
        }
    }

    pub fn dnd_actions(&self) -> u32 {
        self.dnd_actions
    }

    pub fn effective_dnd_actions(&self) -> u32 {
        if self.version < wl_data_source::ACTION_SINCE {
            wl_data_device_manager::DndAction::Copy as u32
        } else {
            self.dnd_actions
        }
    }

    pub fn used(&self) -> SourceUse {
        self.used
    }

    pub(crate) fn toplevel_drag(
        &self,
    ) -> Option<Resolved<crate::protocol_generated::XdgToplevelDragV1Id>> {
        self.toplevel_drag
    }

    pub(crate) fn set_toplevel_drag(
        &mut self,
        drag: Option<Resolved<crate::protocol_generated::XdgToplevelDragV1Id>>,
    ) {
        self.toplevel_drag = drag;
    }

    pub fn set_used(&mut self, used: SourceUse) {
        // The protocol models wl_data_source as single-use, but some real-world
        // clients recycle one source object across multiple clipboard or DnD
        // operations. We keep tracking the latest role for local bookkeeping
        // while remaining permissive for compatibility.
        self.used = used;
    }

    pub fn send_target(&self, mime_type: Option<String>, dispatcher: &mut ClientDispatcher) {
        self.send_event(
            wl_data_source::Event::Target { mime_type: mime_type.unwrap_or_default() },
            dispatcher,
        );
    }

    pub fn send_send(&self, mime_type: String, fd: Rc<OwnedFd>, dispatcher: &mut ClientDispatcher) {
        self.send_event(wl_data_source::Event::Send { mime_type, fd }, dispatcher);
    }

    pub fn send_cancelled(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(wl_data_source::Event::Cancelled, dispatcher);
    }

    pub fn send_dnd_drop_performed(&self, dispatcher: &mut ClientDispatcher) {
        if self.version < wl_data_source::DND_DROP_PERFORMED_SINCE {
            return;
        }
        self.send_event(wl_data_source::Event::DndDropPerformed, dispatcher);
    }

    pub fn send_dnd_finished(&self, dispatcher: &mut ClientDispatcher) {
        if self.version < wl_data_source::DND_FINISHED_SINCE {
            return;
        }
        self.send_event(wl_data_source::Event::DndFinished, dispatcher);
    }

    pub fn send_action(&self, dnd_action: u32, dispatcher: &mut ClientDispatcher) {
        if self.version < wl_data_source::ACTION_SINCE {
            return;
        }
        self.send_event(wl_data_source::Event::Action { dnd_action }, dispatcher);
    }
}

impl WaylandObject for WlDataSource {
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
        use wl_data_source::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Offer { mime_type } => this.ref_mut(state).offer(mime_type),
            Destroy => {
                let drag = this.rref(state).toplevel_drag();
                destroy_source(client, state, dispatcher, this.wayland_id())?;
                clear_drag_source(state, drag);
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetActions { dnd_actions } => {
                const VALID_MASK: u32 = wl_data_device_manager::DndAction::Copy as u32
                    | wl_data_device_manager::DndAction::Move as u32
                    | wl_data_device_manager::DndAction::Ask as u32;
                if dnd_actions & !VALID_MASK != 0 {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_data_source::Error::InvalidActionMask as u32,
                        "invalid drag-and-drop action mask",
                    );
                    return Ok(());
                }
                let (used, current_actions) = {
                    let source = this.rref(state);
                    (source.used, source.dnd_actions)
                };
                if used != SourceUse::Unused || current_actions != 0 {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_data_source::Error::InvalidSource as u32,
                        "wl_data_source.set_actions must happen exactly once before start_drag",
                    );
                    return Ok(());
                }
                this.ref_mut(state).dnd_actions = dnd_actions;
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
        let drag = this.rref(state).toplevel_drag();
        let _ = clear_selection_source(
            client,
            state,
            dispatcher,
            this.wayland_id(),
            Some(client.client_id()),
        );
        clear_drag_source(state, drag);
    }
}

crate::object::impl_object_for_wayland!(WlDataSource);

fn clear_drag_source(
    state: &mut State,
    drag: Option<Resolved<crate::protocol_generated::XdgToplevelDragV1Id>>,
) {
    let Some(drag) = drag else {
        return;
    };
    let pending = drag.try_ref_mut(state).and_then(|mut drag| {
        drag.clear_source();
        drag.take_pending()
    });
    // `end` already dropped an attached toplevel. A drag that never started still
    // holds the toplevel link on `pending`.
    let Some((toplevel, _)) = pending else {
        return;
    };
    if let Some(mut toplevel) = toplevel.try_ref_mut(state) {
        if toplevel.toplevel_drag() == Some(drag) {
            toplevel.set_toplevel_drag(None);
        }
    }
}

fn destroy_source(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    source_id: WlDataSourceId,
) -> RequestResult {
    clear_selection_source(client, state, dispatcher, source_id, None)
}

fn clear_selection_source(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    source_id: WlDataSourceId,
    skip_client: Option<crate::clients::ClientId>,
) -> RequestResult {
    let source = client.resolve_or_disconnect(source_id, state, dispatcher)?;

    let offer_ids = state.take_data_offers_for_source(source.object_id());
    for offer in offer_ids {
        if let Some(offer_obj) = offer.try_ref_mut(state) {
            offer_obj.clear_source();
        }
    }

    for seat in state.seats.ids() {
        if state.seats[seat]
            .selection_source()
            .is_some_and(|selection| selection.object_id() == source.object_id())
        {
            let serial = state.seats[seat].selection_serial();
            state.seats[seat].replace_selection_source(None, serial);
            state.seats[seat].publish_clipboard_selection(dispatcher, skip_client);
        }
    }

    if let Some(seat) = crate::seats::seat_with_drag_source(state, source.object_id()) {
        seat::cancel_active_drag(state, dispatcher, seat, Some(source));
    }

    Ok(())
}

impl SelectionSourceState {
    /// `None` when the backing object is already gone, so offer creation can skip it.
    pub fn mime_types(self, state: &State) -> Option<Vec<String>> {
        match self {
            Self::WlData(source) => source
                .try_ref(state)
                .map(|source| source.mime_types().to_vec()),
            Self::DataControl(source) => source
                .try_ref(state)
                .map(|source| source.mime_types().to_vec()),
            Self::Ext(source) => source
                .try_ref(state)
                .map(|source| source.mime_types().to_vec()),
            Self::Xwayland(source) => state
                .objects
                .try_get(source.object)
                .and_then(|object| object.downcast_ref::<crate::xwayland::XSelectionSourceObject>())
                .map(|object| object.mime_types().to_vec()),
        }
    }

    pub fn send(self, mime_type: String, fd: Rc<OwnedFd>, dispatcher: &mut Dispatcher) {
        match self {
            Self::WlData(source) => {
                dispatcher.dispatch_to(
                    source.client_id(),
                    ClientAction::DataSourceEvent {
                        source,
                        event: DataSourceClientEvent::Send { mime_type, fd },
                    },
                );
            }
            Self::DataControl(source) => {
                dispatcher.dispatch_to(
                    source.client_id(),
                    ClientAction::DataControlSourceEvent {
                        source,
                        event: crate::clients::DataControlSourceEvent::Send { mime_type, fd },
                    },
                );
            }
            Self::Ext(source) => {
                dispatcher.dispatch_to(
                    source.client_id(),
                    ClientAction::ExtDataControlSourceEvent {
                        source,
                        event: crate::clients::ExtDataControlSourceEvent::Send { mime_type, fd },
                    },
                );
            }
            Self::Xwayland(source) => {
                dispatcher.dispatch(crate::xwayland::XwaylandAction::SelectionSend {
                    source: source.object,
                    mime_type,
                    fd,
                });
            }
        }
    }

    pub fn cancelled(self, dispatcher: &mut crate::runner::Dispatcher) {
        match self {
            Self::WlData(source) => {
                dispatcher.dispatch_to(
                    source.client_id(),
                    ClientAction::DataSourceEvent {
                        source,
                        event: DataSourceClientEvent::Cancelled,
                    },
                );
            }
            Self::DataControl(source) => {
                dispatcher.dispatch_to(
                    source.client_id(),
                    ClientAction::DataControlSourceEvent {
                        source,
                        event: crate::clients::DataControlSourceEvent::Cancelled,
                    },
                );
            }
            Self::Ext(source) => {
                dispatcher.dispatch_to(
                    source.client_id(),
                    ClientAction::ExtDataControlSourceEvent {
                        source,
                        event: crate::clients::ExtDataControlSourceEvent::Cancelled,
                    },
                );
            }
            Self::Xwayland(source) => {
                dispatcher.dispatch(crate::xwayland::XwaylandAction::SelectionCancelled {
                    source: source.object,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{destroy_source, WlDataSource},
        crate::{
            clients::{Client, ClientAction, ClientId, DataSourceClientEvent, Resolved},
            protocol_generated::{WlDataSourceId, WlSurfaceId},
            runner::Dispatcher,
            seat::{set_keyboard_focus_from_surface, SurfaceFocus},
            state::{
                DragPhase, DragSource, DragState, DragTargetState, ObjectId, SelectionSourceState,
                State,
            },
            test_support::{state_for_tests, test_resolved_wl_surface},
            wayland_objects::wl_surface::WlSurface,
        },
    };

    fn insert_surface(state: &mut State, client_id: ClientId, surface_id: u32) {
        let _ = state.insert_object(WlSurface::new(surface_id.into(), client_id, 6));
    }

    #[test]
    fn source_disconnect_clears_selection_and_refreshes_focused_client() {
        let mut state = state_for_tests();
        let mut owner = Client::new_for_tests(ClientId::from_raw(1));
        let focused_client_id = ClientId::from_raw(2);
        let owner_client_id = owner.client_id();
        let source_id = WlDataSourceId::from(10);
        let (source_resolved, _) =
            owner.insert_object(&mut state, WlDataSource::new(source_id, owner_client_id, 3));
        let source_object_id = source_resolved.object_id();
        insert_surface(&mut state, focused_client_id, 55);

        {
            let mut setup_dispatcher = Dispatcher::default();
            let mut setup_client_dispatcher = owner.test_dispatcher(&mut setup_dispatcher);
            let focus_object_id = state
                .surface_object_id_for_client(focused_client_id, 55u32.into())
                .unwrap();
            set_keyboard_focus_from_surface(
                &mut state,
                &mut setup_client_dispatcher,
                crate::seats::SeatId::SEAT0,
                Some(SurfaceFocus::new(Resolved::new(
                    focused_client_id,
                    55u32.into(),
                    focus_object_id,
                ))),
            );
        }
        state.seats.seat0.replace_selection_source(
            Some(SelectionSourceState::WlData(Resolved::new(
                owner_client_id,
                source_id,
                source_object_id,
            ))),
            1,
        );

        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = owner.test_dispatcher(&mut dispatcher);
        destroy_source(&mut owner, &mut state, &mut client_dispatcher, source_id);

        assert!(state.seats.seat0.selection_source().is_none());
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            focused_client_id,
            |action| {
                matches!(
                    action,
                    ClientAction::RefreshDataDeviceSelection { seat: crate::seats::SeatId::SEAT0 }
                )
            }
        ));
    }

    #[test]
    fn source_disconnect_cancels_active_drag_and_notifies_target() {
        let mut state = state_for_tests();
        let mut owner = Client::new_for_tests(ClientId::from_raw(1));
        let target_client_id = ClientId::from_raw(2);
        let owner_client_id = owner.client_id();
        let source_id = WlDataSourceId::from(10);
        let (source_resolved, _) =
            owner.insert_object(&mut state, WlDataSource::new(source_id, owner_client_id, 3));
        let source_object_id = source_resolved.object_id();

        state.seats.seat0.set_active_drag(DragState {
            source: DragSource::DataSource {
                source: Resolved::new(owner.client_id(), source_id, source_object_id),
            },
            origin_surface: test_resolved_wl_surface(
                owner.client_id(),
                20,
                ObjectId::from(20usize),
            ),
            icon_surface: None,
            target: Some(DragTargetState {
                surface: test_resolved_wl_surface(target_client_id, 21, ObjectId::from(0usize)),
            }),
            negotiation: Default::default(),
            phase: DragPhase::Dragging,
        });

        let mut dispatcher = Dispatcher::default();
        let mut client_dispatcher = owner.test_dispatcher(&mut dispatcher);
        destroy_source(&mut owner, &mut state, &mut client_dispatcher, source_id);

        assert!(state.seats.seat0.active_drag().is_none());
        assert!(dispatcher
            .test_has_queued_action_for::<ClientAction, ClientId>(target_client_id, |action| {
                matches!(action, ClientAction::DataDeviceDragLeave { .. })
            }));
        assert!(dispatcher.test_has_queued_action_for::<ClientAction, ClientId>(
            owner_client_id,
            |action| {
                matches!(
                    action,
                    ClientAction::DataSourceEvent {
                        source: queued_source,
                        event: DataSourceClientEvent::Cancelled,
                    } if queued_source.wayland_id() == source_id
                )
            }
        ));
    }
}
