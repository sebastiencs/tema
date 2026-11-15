use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    input::SurfaceFocus,
    object::{Object, Parser, PostAction, RequestResult},
    protocol_generated::{
        xdg_popup, xdg_wm_base, WaylandId, WlSeatId, WlSurfaceId, XdgPopupId, XdgSurfaceId,
        ZwlrLayerSurfaceV1Id,
    },
    region::RectI,
    state::{GrabbedObject, State},
    wayland_objects::{
        wl_display::WlDisplay, xdg_positioner::PositionerState, xdg_surface::XdgSurface,
        zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PopupParent {
    None,
    XdgSurface(Resolved<XdgSurfaceId>),
    LayerSurface(Resolved<ZwlrLayerSurfaceV1Id>),
    /// The parent object was destroyed, which dismissed this popup. The dead
    /// id is dropped: its slot can be given to another object.
    Gone,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssignLayerParentError {
    AlreadyHasParent,
    AlreadyMapped,
}

#[derive(Debug)]
pub struct XdgPopup {
    id: XdgPopupId,
    xdg_surface: Resolved<XdgSurfaceId>,
    /// `xdg_wm_base` version for this shell (from the factory that created the popup).
    wm_base_version: u32,
    parent: PopupParent,
    positioner: PositionerState,
    current_geometry: RectI,
    pending_reposition_token: Option<u32>,
    explicit_grab: bool,
    /// Set when the popup's map commit is captured (request time).
    map_requested: bool,
}

impl XdgPopup {
    pub fn new(
        id: XdgPopupId,
        xdg_surface: Resolved<XdgSurfaceId>,
        parent_surface: Option<Resolved<XdgSurfaceId>>,
        positioner: PositionerState,
        wm_base_version: u32,
    ) -> Self {
        let current_geometry =
            positioner
                .geometry()
                .unwrap_or(RectI { x: 0, y: 0, width: 0, height: 0 });
        Self {
            id,
            xdg_surface,
            wm_base_version,
            parent: parent_surface
                .map(PopupParent::XdgSurface)
                .unwrap_or(PopupParent::None),
            positioner,
            current_geometry,
            pending_reposition_token: None,
            explicit_grab: false,
            map_requested: false,
        }
    }

    pub fn has_explicit_grab(&self) -> bool {
        self.explicit_grab
    }

    pub fn xdg_surface(&self) -> Resolved<XdgSurfaceId> {
        self.xdg_surface
    }

    pub fn parent_surface(&self) -> Option<Resolved<XdgSurfaceId>> {
        match self.parent {
            PopupParent::XdgSurface(id) => Some(id),
            _ => None,
        }
    }

    pub fn parent_layer_surface(&self) -> Option<Resolved<ZwlrLayerSurfaceV1Id>> {
        match self.parent {
            PopupParent::LayerSurface(layer) => Some(layer),
            _ => None,
        }
    }

    /// The parent object is being destroyed. The caller dismisses the popup.
    pub(crate) fn parent_destroyed(&mut self) {
        self.parent = PopupParent::Gone;
    }

    /// The parent, or `Gone` when its object no longer exists.
    fn live_parent(&self, state: &State) -> PopupParent {
        match self.parent {
            PopupParent::XdgSurface(parent)
                if parent
                    .try_ref(state)
                    .is_none_or(|parent| parent.surface_gone(state)) =>
            {
                PopupParent::Gone
            }
            PopupParent::LayerSurface(parent)
                if parent
                    .try_ref(state)
                    .is_none_or(|parent| parent.surface().try_ref(state).is_none()) =>
            {
                PopupParent::Gone
            }
            parent => parent,
        }
    }

    pub(crate) fn set_map_requested(&mut self, value: bool) {
        self.map_requested = value;
    }

    #[cfg(test)]
    pub(crate) fn test_map_requested(&self) -> bool {
        self.map_requested
    }

    pub fn apply_acked_configure(&mut self, geometry: RectI) {
        self.current_geometry = geometry;
    }

    pub fn current_geometry(&self) -> RectI {
        self.current_geometry
    }

    pub fn send_popup_done(&self, dispatcher: &mut ClientDispatcher) {
        self.send_event(xdg_popup::Event::PopupDone, dispatcher);
    }

    pub fn assign_layer_parent(
        &mut self,
        layer_surface: Resolved<ZwlrLayerSurfaceV1Id>,
    ) -> Result<(), AssignLayerParentError> {
        if !matches!(self.parent, PopupParent::None) {
            return Err(AssignLayerParentError::AlreadyHasParent);
        }
        if self.map_requested {
            return Err(AssignLayerParentError::AlreadyMapped);
        }
        self.parent = PopupParent::LayerSurface(layer_surface);
        Ok(())
    }

    fn send_error(
        &self,
        client: &Client,
        dispatcher: &mut ClientDispatcher,
        code: xdg_popup::Error,
        message: impl AsRef<str>,
    ) {
        client.send_protocol_error(dispatcher, self.id.into(), code as u32, message);
    }

    fn send_wm_base_error(
        &self,
        xdg_surface: &XdgSurface,
        client: &Client,
        dispatcher: &mut ClientDispatcher,
        code: xdg_wm_base::Error,
        message: impl AsRef<str>,
    ) {
        client.send_protocol_error(
            dispatcher,
            xdg_surface.xdg_wm_base().wayland_id().into(),
            code as u32,
            message,
        );
    }

    fn computed_geometry(&self, client: &Client, state: &State) -> RectI {
        match self.parent {
            PopupParent::XdgSurface(parent_surface_id) => {
                if !parent_surface_id.exists(state) {
                    return self.positioner.geometry().unwrap_or(self.current_geometry);
                }
                let parent_surface = parent_surface_id.rref(state);
                let parent_geometry = parent_surface.parent_geometry(client, state);
                let parent_wl = parent_surface.wl_surface();
                let parent_wl_root = parent_wl
                    .try_ref(state)
                    .map(|s| s.root_position())
                    .unwrap_or((0, 0));
                let bounds = RectI {
                    x: 0,
                    y: 0,
                    width: parent_geometry.width,
                    height: parent_geometry.height,
                };
                let Some(mut geometry) = self.positioner.geometry_in_bounds(bounds) else {
                    return self.current_geometry;
                };
                geometry.x += parent_geometry.x;
                geometry.y += parent_geometry.y;
                geometry
            }
            PopupParent::LayerSurface(parent_layer_surface_id) => {
                let Some(parent_layer_surface) = parent_layer_surface_id.try_ref(state) else {
                    return self.positioner.geometry().unwrap_or(self.current_geometry);
                };
                let parent_geometry = parent_layer_surface.popup_anchor_geometry(state);
                let bounds = RectI {
                    x: 0,
                    y: 0,
                    width: parent_geometry.width,
                    height: parent_geometry.height,
                };
                let Some(mut geometry) = self.positioner.geometry_in_bounds(bounds) else {
                    return self.current_geometry;
                };
                geometry.x += parent_geometry.x;
                geometry.y += parent_geometry.y;
                geometry
            }
            PopupParent::None | PopupParent::Gone => {
                self.positioner.geometry().unwrap_or(self.current_geometry)
            }
        }
    }

    fn send_configure_sequence(
        &mut self,
        xdg_surface: &mut XdgSurface,
        client: &Client,
        state: &State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let geometry = self.computed_geometry(client, state);
        if let Some(token) = self.pending_reposition_token.take() {
            if self.wm_base_version >= xdg_popup::REPOSITIONED_SINCE {
                self.send_event(xdg_popup::Event::Repositioned { token }, dispatcher);
            }
        }
        self.send_event(
            xdg_popup::Event::Configure {
                x: geometry.x,
                y: geometry.y,
                width: geometry.width,
                height: geometry.height,
            },
            dispatcher,
        );
        xdg_surface.queue_popup_configure(geometry, dispatcher);
    }

    pub fn send_initial_configure(
        &mut self,
        xdg_surface: &mut XdgSurface,
        client: &Client,
        state: &State,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_configure_sequence(xdg_surface, client, state, dispatcher);
    }

    pub fn dismiss(&mut self, dispatcher: &mut ClientDispatcher) {
        self.map_requested = false;
        self.explicit_grab = false;
        self.send_event(xdg_popup::Event::PopupDone, dispatcher);
    }
}

impl Object for XdgPopup {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use xdg_popup::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            request
                if self
                    .xdg_surface
                    .try_ref(state)
                    .is_some_and(|xdg_surface| xdg_surface.surface_gone(state))
                    && !matches!(request, Destroy) => {}
            Destroy => {
                let mut fallback_focus = None;
                let popup = client.resolve(self.id, state).unwrap();
                match self.live_parent(state) {
                    PopupParent::XdgSurface(parent_surface_id) => {
                        let parent_surface = parent_surface_id.rref(state);
                        let not_topmost = parent_surface.has_popup_child(popup)
                            && !parent_surface.is_topmost_popup(popup);
                        if not_topmost {
                            self.send_wm_base_error(
                                self.xdg_surface.rref(state),
                                client,
                                dispatcher,
                                xdg_wm_base::Error::NotTheTopmostPopup,
                                "xdg_popup.destroy requires the topmost popup",
                            );
                            return Ok(());
                        }
                        let parent_surface = parent_surface_id.ref_mut(state);
                        fallback_focus = Some(SurfaceFocus::new(parent_surface.wl_surface()));
                        parent_surface.remove_popup_child(popup);
                    }
                    PopupParent::LayerSurface(parent_surface_id) => {
                        let parent_surface = parent_surface_id.rref(state);
                        let not_topmost = parent_surface.has_popup_child(popup)
                            && !parent_surface.is_topmost_popup(popup);
                        if not_topmost {
                            self.send_error(
                                client,
                                dispatcher,
                                xdg_popup::Error::InvalidGrab,
                                "xdg_popup.destroy requires the topmost popup",
                            );
                            return Ok(());
                        }
                        let parent_surface = parent_surface_id.ref_mut(state);
                        fallback_focus = Some(SurfaceFocus::new(parent_surface.surface()));
                        parent_surface.remove_popup_child(popup);
                    }
                    PopupParent::None | PopupParent::Gone => {}
                }
                dispatcher.dispatch_post_action(PostXdgPopup::DestroyPopup {
                    popup,
                    xdg_surface: self.xdg_surface,
                    fallback_focus,
                });
            }
            Grab { seat, serial } => {
                if self.map_requested {
                    self.send_error(
                        client,
                        dispatcher,
                        xdg_popup::Error::InvalidGrab,
                        "xdg_popup.grab must happen before the popup is mapped",
                    );
                    return Ok(());
                }
                let parent = self.live_parent(state);
                if parent == PopupParent::Gone {
                    // Destroying the parent dismissed this popup: no grab.
                    self.dismiss(dispatcher);
                    return Ok(());
                }
                if let PopupParent::XdgSurface(parent_surface_id) = parent {
                    let invalid_parent = {
                        let parent_surface = parent_surface_id.rref(state);
                        parent_surface.is_popup_parent()
                            && !parent_surface.popup_has_explicit_grab(client, state)
                    };
                    if invalid_parent {
                        let parent_surface = parent_surface_id.rref(state);
                        self.send_wm_base_error(
                            parent_surface,
                            client,
                            dispatcher,
                            xdg_wm_base::Error::InvalidPopupParent,
                            "nested grabbing popups require a grabbing popup parent",
                        );
                        return Ok(());
                    }
                }
                let seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
                // Keep a removed seat's id: request_popup_grab rejects it (failure path).
                let seat = seat
                    .try_ref(state)
                    .map(|seat| seat.seat())
                    .unwrap_or(crate::seats::SeatId::TOMBSTONE);
                let parent_wl_surface = match parent {
                    PopupParent::XdgSurface(parent_surface_id) => {
                        parent_surface_id.rref(state).wl_surface()
                    }
                    PopupParent::LayerSurface(parent_surface_id) => {
                        parent_surface_id.rref(state).surface()
                    }
                    PopupParent::None | PopupParent::Gone => {
                        self.send_error(
                            client,
                            dispatcher,
                            xdg_popup::Error::InvalidGrab,
                            "xdg_popup.grab requires a parent surface",
                        );
                        return Ok(());
                    }
                };
                self.explicit_grab = true;
                let popup = client.resolve(self.id, state).unwrap();
                let popup_surface = self.xdg_surface.rref(state).wl_surface();
                dispatcher.dispatch_post_action(PostXdgPopup::RequestPopupGrab {
                    popup,
                    client_id: client.client_id(),
                    seat,
                    parent_wl_surface,
                    serial,
                    popup_surface,
                });
            }
            Reposition { positioner, token } => {
                let positioner = client.resolve_or_disconnect(positioner, state, dispatcher)?;
                let positioner = positioner.rref(state).snapshot();
                if !positioner.is_complete() {
                    let xdg_surface = self.xdg_surface.rref(state);
                    self.send_wm_base_error(
                        xdg_surface,
                        client,
                        dispatcher,
                        xdg_wm_base::Error::InvalidPositioner,
                        "xdg_popup.reposition requires a complete xdg_positioner",
                    );
                    return Ok(());
                }
                self.positioner = positioner;
                self.pending_reposition_token = Some(token);
                let mut xdg_surface = self.xdg_surface.grab(state);
                self.send_configure_sequence(&mut xdg_surface, client, state, dispatcher);
            }
        }
        Ok(())
    }
}

enum PostXdgPopup {
    DestroyPopup {
        popup: Resolved<XdgPopupId>,
        xdg_surface: Resolved<XdgSurfaceId>,
        fallback_focus: Option<crate::input::SurfaceFocus>,
    },
    RequestPopupGrab {
        popup: Resolved<XdgPopupId>,
        client_id: crate::clients::ClientId,
        seat: crate::seats::SeatId,
        parent_wl_surface: Resolved<WlSurfaceId>,
        serial: u32,
        popup_surface: Resolved<WlSurfaceId>,
    },
}

impl PostAction for PostXdgPopup {
    fn execute(
        self: Box<Self>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        match *self {
            PostXdgPopup::DestroyPopup { popup, xdg_surface, fallback_focus } => {
                if popup.exists(state) {
                    crate::seat::remove_popup_grab(state, dispatcher, popup, fallback_focus);
                }
                if xdg_surface.exists(state) {
                    let mut xdg_surface = xdg_surface.grab(state);
                    xdg_surface.destroy_popup_role(state, popup);
                }
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    popup.wayland_id().into(),
                );
            }
            PostXdgPopup::RequestPopupGrab {
                popup,
                client_id,
                seat,
                parent_wl_surface,
                serial,
                popup_surface,
            } => {
                if !popup.exists(state) {
                    return;
                }
                let Some(popup_parent) = popup.try_ref(state).map(|p| p.parent) else {
                    return;
                };

                if crate::seat::request_popup_grab(
                    state,
                    dispatcher,
                    seat,
                    client_id,
                    parent_wl_surface,
                    serial,
                    popup,
                    popup_surface,
                ) {
                    return;
                }

                match popup_parent {
                    PopupParent::XdgSurface(parent_surface_id) => {
                        if parent_surface_id.exists(state) {
                            let mut parent_surface = parent_surface_id.ref_mut(state);
                            parent_surface.remove_popup_child(popup);
                        }
                    }
                    PopupParent::LayerSurface(parent_surface_id) => {
                        if parent_surface_id.exists(state) {
                            let mut parent_surface = parent_surface_id.ref_mut(state);
                            parent_surface.remove_popup_child(popup);
                        }
                    }
                    PopupParent::None | PopupParent::Gone => {}
                }

                if popup.exists(state) {
                    let mut popup = popup.ref_mut(state);
                    popup.explicit_grab = false;
                    popup.dismiss(dispatcher);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        clients::{ClientId, Resolved},
        protocol_generated::{WlSurfaceId, XdgPopupId},
        runner::Dispatcher,
        seats::SeatId,
        state::ObjectId,
        test_support::state_for_tests,
    };

    #[test]
    fn grab_on_a_removed_seat_is_ignored() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let client_id = ClientId::from_raw(1);
        let parent = Resolved::new(client_id, WlSurfaceId::from(2), ObjectId::from(2usize));
        let popup = Resolved::new(client_id, XdgPopupId::from(3), ObjectId::from(3usize));
        // A real surface of the requesting client: only the seat guard stops the grab.
        let (_, popup_object) = state.insert_object(
            crate::wayland_objects::wl_surface::WlSurface::new(WlSurfaceId::from(4), client_id, 6),
        );
        let popup_surface = Resolved::new(client_id, WlSurfaceId::from(4), popup_object);
        let granted = crate::seat::request_popup_grab(
            &mut state,
            &mut dispatcher,
            SeatId::TOMBSTONE,
            client_id,
            parent,
            1,
            popup,
            popup_surface,
        );
        assert!(!granted);
        assert!(state.seats.seat0.popup_grab_client().is_none());
        assert!(state.seats.tombstone_is_pristine());
    }
}
