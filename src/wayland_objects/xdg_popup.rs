use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    input::SurfaceFocus,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        xdg_popup, xdg_wm_base, WaylandId, XdgPopupId, XdgSurfaceId, ZwlrLayerSurfaceV1Id,
    },
    region::RectI,
    state::State,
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
                let bounds = constraint_bounds_for_parent(state, parent_wl, parent_geometry);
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
                let parent_wl = parent_layer_surface.surface();
                let bounds = constraint_bounds_for_parent(state, parent_wl, parent_geometry);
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

    pub fn dismiss(&mut self, dispatcher: &mut ClientDispatcher) {
        self.map_requested = false;
        self.explicit_grab = false;
        self.send_event(xdg_popup::Event::PopupDone, dispatcher);
    }
}

/// Output logical bounds expressed in the parent's window-geometry-local
/// coordinate system (falling back to `parent_geometry` when no output exists).
fn constraint_bounds_for_parent(
    state: &State,
    parent_wl: Resolved<crate::protocol_generated::WlSurfaceId>,
    parent_geometry: RectI,
) -> RectI {
    let fallback = RectI {
        x: 0,
        y: 0,
        width: parent_geometry.width,
        height: parent_geometry.height,
    };
    let Some(parent_origin) = state.surface_scene_origin(parent_wl) else {
        return fallback;
    };
    let parent_global_x = parent_origin.0.saturating_add(parent_geometry.x);
    let parent_global_y = parent_origin.1.saturating_add(parent_geometry.y);
    let parent_global_rect = RectI {
        x: parent_global_x,
        y: parent_global_y,
        width: parent_geometry.width,
        height: parent_geometry.height,
    };
    let output_id = state
        .primary_output_for_rect(parent_global_rect, None)
        .or_else(|| state.output_at_point(parent_global_x, parent_global_y))
        .or_else(|| state.active_output_id());
    let Some(output_bounds) = output_id.and_then(|id| {
        state
            .outputs
            .try_get(id)
            .and_then(|output| output.logical_bounds())
    }) else {
        return fallback;
    };
    if output_bounds.is_empty() {
        return fallback;
    }
    RectI {
        x: output_bounds.x.saturating_sub(parent_global_x),
        y: output_bounds.y.saturating_sub(parent_global_y),
        width: output_bounds.width,
        height: output_bounds.height,
    }
}

impl Resolved<XdgPopupId> {
    fn send_configure_sequence(
        self,
        xdg_surface: Resolved<XdgSurfaceId>,
        client: &Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let geometry = self.rref(state).computed_geometry(client, state);
        {
            let popup = self.ref_mut(state);
            if let Some(token) = popup.pending_reposition_token.take() {
                if popup.wm_base_version >= xdg_popup::REPOSITIONED_SINCE {
                    popup.send_event(xdg_popup::Event::Repositioned { token }, dispatcher);
                }
            }
            popup.send_event(
                xdg_popup::Event::Configure {
                    x: geometry.x,
                    y: geometry.y,
                    width: geometry.width,
                    height: geometry.height,
                },
                dispatcher,
            );
        }
        xdg_surface
            .ref_mut(state)
            .queue_popup_configure(geometry, dispatcher);
    }

    pub fn send_initial_configure(
        self,
        xdg_surface: Resolved<XdgSurfaceId>,
        client: &Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_configure_sequence(xdg_surface, client, state, dispatcher);
    }
}

impl WaylandObject for XdgPopup {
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
        use xdg_popup::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            request
                if this
                    .rref(state)
                    .xdg_surface
                    .try_ref(state)
                    .is_some_and(|xdg_surface| xdg_surface.surface_gone(state))
                    && !matches!(request, Destroy) => {}
            Destroy => {
                let mut fallback_focus = None;
                let (xdg_surface, live_parent) = {
                    let popup = this.rref(state);
                    (popup.xdg_surface, popup.live_parent(state))
                };
                match live_parent {
                    PopupParent::XdgSurface(parent_surface_id) => {
                        let not_topmost = {
                            let parent_surface = parent_surface_id.rref(state);
                            parent_surface.has_popup_child(this)
                                && !parent_surface.is_topmost_popup(this)
                        };
                        if not_topmost {
                            let popup = this.rref(state);
                            popup.send_wm_base_error(
                                xdg_surface.rref(state),
                                client,
                                dispatcher,
                                xdg_wm_base::Error::NotTheTopmostPopup,
                                "xdg_popup.destroy requires the topmost popup",
                            );
                            return Ok(());
                        }
                    }
                    PopupParent::LayerSurface(parent_surface_id) => {
                        let not_topmost = {
                            let parent_surface = parent_surface_id.rref(state);
                            parent_surface.has_popup_child(this)
                                && !parent_surface.is_topmost_popup(this)
                        };
                        if not_topmost {
                            this.rref(state).send_error(
                                client,
                                dispatcher,
                                xdg_popup::Error::InvalidGrab,
                                "xdg_popup.destroy requires the topmost popup",
                            );
                            return Ok(());
                        }
                    }
                    PopupParent::None | PopupParent::Gone => {}
                }
                let popup_wl = xdg_surface
                    .try_ref(state)
                    .map(|surface| surface.wl_surface());
                let (old_bounds, output_membership) = if let Some(wl) = popup_wl {
                    state.mark_root_geometry_dirty_for_surface(wl);
                    let bounds = state.surface_scene_bounds(wl);
                    let outputs = wl
                        .try_ref(state)
                        .map(|surface| surface.output_membership_ids())
                        .unwrap_or_default();
                    (bounds, outputs)
                } else {
                    (None, Vec::new())
                };
                match live_parent {
                    PopupParent::XdgSurface(parent_surface_id) => {
                        let parent_surface = parent_surface_id.ref_mut(state);
                        fallback_focus = Some(SurfaceFocus::new(parent_surface.wl_surface()));
                        parent_surface.remove_popup_child(this);
                    }
                    PopupParent::LayerSurface(parent_surface_id) => {
                        let parent_surface = parent_surface_id.ref_mut(state);
                        fallback_focus = Some(SurfaceFocus::new(parent_surface.surface()));
                        parent_surface.remove_popup_child(this);
                    }
                    PopupParent::None | PopupParent::Gone => {}
                }
                crate::seat::remove_popup_grab(state, dispatcher, this, fallback_focus);
                if xdg_surface.exists(state) {
                    xdg_surface.destroy_popup_role(state, this);
                }
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
                crate::drm::request_outputs(state, output_membership, dispatcher);
                if let Some(bounds) = old_bounds {
                    crate::drm::request_outputs_for_rect(state, bounds, dispatcher);
                } else {
                    crate::drm::request_active_output(state, dispatcher);
                }
            }
            Grab { seat, serial } => {
                if this.rref(state).map_requested {
                    this.rref(state).send_error(
                        client,
                        dispatcher,
                        xdg_popup::Error::InvalidGrab,
                        "xdg_popup.grab must happen before the popup is mapped",
                    );
                    return Ok(());
                }
                let parent = this.rref(state).live_parent(state);
                if parent == PopupParent::Gone {
                    // Destroying the parent dismissed this popup: no grab.
                    this.ref_mut(state).dismiss(dispatcher);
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
                        this.rref(state).send_wm_base_error(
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
                        this.rref(state).send_error(
                            client,
                            dispatcher,
                            xdg_popup::Error::InvalidGrab,
                            "xdg_popup.grab requires a parent surface",
                        );
                        return Ok(());
                    }
                };
                let xdg_surface = {
                    let popup = this.ref_mut(state);
                    popup.explicit_grab = true;
                    popup.xdg_surface
                };
                let popup_surface = xdg_surface.rref(state).wl_surface();
                if !crate::seat::request_popup_grab(
                    state,
                    dispatcher,
                    seat,
                    client.client_id(),
                    parent_wl_surface,
                    serial,
                    this,
                    popup_surface,
                ) {
                    match parent {
                        PopupParent::XdgSurface(parent_surface_id) => {
                            if let Some(parent_surface) = parent_surface_id.try_ref_mut(state) {
                                parent_surface.remove_popup_child(this);
                            }
                        }
                        PopupParent::LayerSurface(parent_surface_id) => {
                            if let Some(parent_surface) = parent_surface_id.try_ref_mut(state) {
                                parent_surface.remove_popup_child(this);
                            }
                        }
                        PopupParent::None | PopupParent::Gone => {}
                    }
                    if let Some(popup) = this.try_ref_mut(state) {
                        popup.explicit_grab = false;
                        popup.dismiss(dispatcher);
                    }
                }
            }
            Reposition { positioner, token } => {
                let positioner = client.resolve_or_disconnect(positioner, state, dispatcher)?;
                let positioner = positioner.rref(state).snapshot();
                if !positioner.is_complete() {
                    let popup = this.rref(state);
                    let xdg_surface = popup.xdg_surface.rref(state);
                    popup.send_wm_base_error(
                        xdg_surface,
                        client,
                        dispatcher,
                        xdg_wm_base::Error::InvalidPositioner,
                        "xdg_popup.reposition requires a complete xdg_positioner",
                    );
                    return Ok(());
                }
                let xdg_surface = {
                    let popup = this.ref_mut(state);
                    popup.positioner = positioner;
                    popup.pending_reposition_token = Some(token);
                    popup.xdg_surface
                };
                this.send_configure_sequence(xdg_surface, client, state, dispatcher);
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(XdgPopup);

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
        let popup_object = state.insert_object(crate::wayland_objects::wl_surface::WlSurface::new(
            WlSurfaceId::from(4),
            client_id,
            6,
        ));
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

    #[test]
    fn nested_popup_flips_left_against_output_bounds_at_right_edge() {
        use std::collections::VecDeque;

        use {
            super::RectI,
            crate::{
                clients::{Arguments, Client, RawRequest},
                protocol_generated::{xdg_positioner, XdgPositionerId, XdgSurfaceId, XdgWmBaseId},
                test_support::test_output_drm0_wh,
                wayland_objects::{
                    wl_surface::WlSurface,
                    xdg_positioner::{PositionerState, XdgPositioner},
                    xdg_surface::XdgSurface,
                },
            },
        };

        let mut state = state_for_tests();
        state.insert_output(test_output_drm0_wh(2560, 1440));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();

        // Root toplevel at (0, 0).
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
        root_wl.ref_mut(&mut state).set_xdg_surface_impl(root_xdg);

        // Parent popup (320x600) pinned to the right edge of the 2560px output (x = 2230).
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
        popup1_wl
            .ref_mut(&mut state)
            .set_xdg_surface_impl(popup1_xdg);
        let (positioner, _) =
            client.insert_object(&mut state, XdgPositioner::new(XdgPositionerId::from(20)));

        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        // Assign toplevel role to root_xdg.
        client_dispatcher.set_requester_object_id_for_tests(11.into());
        client
            .dispatch_request_for_tests(
                root_xdg.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 11,
                    request_id: 1,
                    arguments: Arguments::from_words(VecDeque::from([29])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        // Complete positioner for popup1.
        client_dispatcher.set_requester_object_id_for_tests(20.into());
        client
            .dispatch_request_for_tests(
                positioner.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 20,
                    request_id: 1,
                    arguments: Arguments::from_words(VecDeque::from([320, 600])),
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
                    arguments: Arguments::from_words(VecDeque::from([2230, 60, 1, 1])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        // Create popup1 (id 30) parented to root_xdg (11).
        client_dispatcher.set_requester_object_id_for_tests(13.into());
        client
            .dispatch_request_for_tests(
                popup1_xdg.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 13,
                    request_id: 2,
                    arguments: Arguments::from_words(VecDeque::from([30, 11, 20])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        drop(client_dispatcher);

        let popup1_id = client.resolve(XdgPopupId::from(30), &state).unwrap();
        popup1_id
            .ref_mut(&mut state)
            .apply_acked_configure(RectI::new(2230, 60, 320, 600).unwrap());
        popup1_xdg
            .ref_mut(&mut state)
            .test_set_current_window_geometry(Some(RectI::new(0, 0, 320, 600).unwrap()));

        // Nested submenu (260x300) anchored on the right of popup1 with FlipX.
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
        let popup2_pos = PositionerState {
            size: Some((260, 300)),
            anchor_rect: Some(RectI::new(0, 200, 320, 32).unwrap()),
            anchor: xdg_positioner::Anchor::TopRight,
            gravity: xdg_positioner::Gravity::BottomRight,
            constraint_adjustment: xdg_positioner::ConstraintAdjustment::FlipX as u32,
            offset: (0, 0),
            reactive: false,
            parent_size: None,
            parent_configure: None,
        };
        let popup2 =
            super::XdgPopup::new(XdgPopupId::from(31), popup2_xdg, Some(popup1_xdg), popup2_pos, 7);

        let geometry = popup2.computed_geometry(&client, &state);
        assert_eq!(geometry, RectI::new(-260, 200, 260, 300).unwrap());
    }

    #[test]
    fn destroy_popup_requests_output_redraw() {
        use std::collections::VecDeque;

        use crate::{
            clients::{Arguments, Client, RawRequest},
            protocol_generated::{XdgPositionerId, XdgSurfaceId, XdgWmBaseId},
            scheduler::OutputSchedulerAction,
            test_support::test_output_drm0_wh,
            wayland_objects::{
                wl_surface::WlSurface, xdg_positioner::XdgPositioner, xdg_surface::XdgSurface,
            },
        };

        let mut state = state_for_tests();
        state.insert_output(test_output_drm0_wh(2560, 1440));
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let mut dispatcher = Dispatcher::default();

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
        root_wl.ref_mut(&mut state).set_xdg_surface_impl(root_xdg);

        let (popup_wl, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(12), client.client_id(), 6),
        );
        let (popup_xdg, _) = client.insert_object(
            &mut state,
            XdgSurface::new(
                XdgSurfaceId::from(13),
                Resolved::new(client.client_id(), XdgWmBaseId::from(2), ObjectId::from(2usize)),
                popup_wl,
                7,
            ),
        );
        popup_wl.ref_mut(&mut state).set_xdg_surface_impl(popup_xdg);
        let (positioner, _) =
            client.insert_object(&mut state, XdgPositioner::new(XdgPositionerId::from(20)));

        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(11.into());
        client
            .dispatch_request_for_tests(
                root_xdg.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 11,
                    request_id: 1,
                    arguments: Arguments::from_words(VecDeque::from([29])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        client_dispatcher.set_requester_object_id_for_tests(20.into());
        client
            .dispatch_request_for_tests(
                positioner.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 20,
                    request_id: 1,
                    arguments: Arguments::from_words(VecDeque::from([200, 100])),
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
                    arguments: Arguments::from_words(VecDeque::from([100, 100, 10, 10])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        client_dispatcher.set_requester_object_id_for_tests(13.into());
        client
            .dispatch_request_for_tests(
                popup_xdg.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 13,
                    request_id: 2,
                    arguments: Arguments::from_words(VecDeque::from([30, 11, 20])),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        drop(client_dispatcher);

        // Fresh dispatcher so we only observe actions queued by xdg_popup.destroy.
        let mut destroy_dispatcher = Dispatcher::default();
        let mut client_dispatcher = client.test_dispatcher(&mut destroy_dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(30.into());
        let popup_id = client.resolve(XdgPopupId::from(30), &state).unwrap();
        client
            .dispatch_request_for_tests(
                popup_id.wayland_id(),
                &mut state,
                RawRequest {
                    object_id: 30,
                    request_id: 0,
                    arguments: Arguments::from_words(VecDeque::new()),
                    fds: None,
                },
                &mut client_dispatcher,
            )
            .unwrap();
        drop(client_dispatcher);

        assert!(
            destroy_dispatcher.test_count_queued_action::<OutputSchedulerAction>(
                |action| matches!(action, OutputSchedulerAction::RequestFrame { .. })
            ) > 0,
            "xdg_popup.destroy must request an output redraw"
        );
    }
}
