use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        ext_workspace_handle_v1, Array, ExtWorkspaceHandleV1Id, ExtWorkspaceManagerV1Id, WaylandId,
    },
    state::{State, WorkspaceId},
    wayland_objects::ext_workspace_manager_v1::PendingWorkspaceRequest,
};

#[derive(Debug)]
pub struct ExtWorkspaceHandleV1 {
    id: ExtWorkspaceHandleV1Id,
    manager: Resolved<ExtWorkspaceManagerV1Id>,
    workspace_id: WorkspaceId,
    version: u32,
    sent_id: Option<String>,
    sent_name: Option<String>,
    sent_coordinates: Option<Vec<u32>>,
    sent_state: Option<u32>,
    sent_capabilities: Option<u32>,
    removed: bool,
}

impl ExtWorkspaceHandleV1 {
    pub fn new(
        id: ExtWorkspaceHandleV1Id,
        manager: Resolved<ExtWorkspaceManagerV1Id>,
        workspace_id: WorkspaceId,
        version: u32,
    ) -> Self {
        Self {
            id,
            manager,
            workspace_id,
            version,
            sent_id: None,
            sent_name: None,
            sent_coordinates: None,
            sent_state: None,
            sent_capabilities: None,
            removed: false,
        }
    }

    pub fn workspace_id(&self) -> WorkspaceId {
        self.workspace_id
    }

    fn state_bits(&self, state: &State) -> Option<u32> {
        state.workspaces.try_get(self.workspace_id).map(|_| {
            let mut bits = 0;
            if state.workspace_is_active(self.workspace_id) {
                bits |= ext_workspace_handle_v1::State::Active as u32;
            }
            if state.workspace_is_urgent(self.workspace_id) {
                bits |= ext_workspace_handle_v1::State::Urgent as u32;
            }
            bits
        })
    }

    fn capability_bits(&self, state: &State) -> Option<u32> {
        state
            .workspaces
            .try_get(self.workspace_id)
            .map(|workspace| {
                let mut bits = ext_workspace_handle_v1::WorkspaceCapabilities::Assign as u32;
                if workspace.group.is_some() && !state.workspace_is_active(self.workspace_id) {
                    bits |= ext_workspace_handle_v1::WorkspaceCapabilities::Activate as u32;
                }
                if state.can_remove_workspace(self.workspace_id) {
                    bits |= ext_workspace_handle_v1::WorkspaceCapabilities::Remove as u32;
                }
                bits
            })
    }

    pub(crate) fn sync(
        id: Resolved<ExtWorkspaceHandleV1Id>,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let Some((workspace_id, removed)) = id.try_ref(state).map(|h| (h.workspace_id, h.removed))
        else {
            return;
        };
        let Some(workspace) = state.workspaces.try_get(workspace_id) else {
            if !removed {
                let handle = id.ref_mut(state);
                handle.send_event(ext_workspace_handle_v1::Event::Removed, dispatcher);
                handle.removed = true;
            }
            return;
        };

        if removed {
            return;
        }

        let stable_id = workspace.stable_id.clone();
        let name = workspace.name.clone();
        let coordinates = workspace.coordinates.clone();
        let (state_bits, capabilities) = {
            let handle = id.rref(state);
            (handle.state_bits(state).unwrap_or(0), handle.capability_bits(state).unwrap_or(0))
        };

        let handle = id.ref_mut(state);
        if handle.sent_id.as_ref() != Some(&stable_id) {
            handle.send_event(
                ext_workspace_handle_v1::Event::Id { id: stable_id.clone() },
                dispatcher,
            );
            handle.sent_id = Some(stable_id);
        }

        if handle.sent_name.as_ref() != Some(&name) {
            handle.send_event(
                ext_workspace_handle_v1::Event::Name { name: name.clone() },
                dispatcher,
            );
            handle.sent_name = Some(name);
        }

        if handle.sent_coordinates.as_ref() != Some(&coordinates) {
            handle.send_event(
                ext_workspace_handle_v1::Event::Coordinates {
                    coordinates: Array::from_u32s(&coordinates),
                },
                dispatcher,
            );
            handle.sent_coordinates = Some(coordinates);
        }

        if handle.sent_state != Some(state_bits) {
            handle.send_event(
                ext_workspace_handle_v1::Event::State { state: state_bits },
                dispatcher,
            );
            handle.sent_state = Some(state_bits);
        }

        if handle.sent_capabilities != Some(capabilities) {
            handle.send_event(
                ext_workspace_handle_v1::Event::Capabilities { capabilities },
                dispatcher,
            );
            handle.sent_capabilities = Some(capabilities);
        }
    }
}

impl WaylandObject for ExtWorkspaceHandleV1 {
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
        use ext_workspace_handle_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                let (manager, workspace_id) = {
                    let handle = this.rref(state);
                    (handle.manager, handle.workspace_id)
                };
                if let Some(manager) = manager.try_ref_mut(state) {
                    manager.release_workspace_handle(workspace_id);
                }
                client.delete_id(
                    &crate::wayland_objects::wl_display::WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            Activate => {
                let (removed, manager, workspace_id) = {
                    let handle = this.rref(state);
                    (handle.removed, handle.manager, handle.workspace_id)
                };
                if removed {
                    return Ok(());
                }
                let Some(manager) = manager.try_ref_mut(state) else {
                    return Ok(());
                };
                manager.queue_request(PendingWorkspaceRequest::Activate { workspace_id });
            }
            Deactivate => {}
            Assign { workspace_group } => {
                let (removed, manager, workspace_id) = {
                    let handle = this.rref(state);
                    (handle.removed, handle.manager, handle.workspace_id)
                };
                if removed || manager.try_ref(state).is_none() {
                    return Ok(());
                }
                let group_id = client
                    .resolve_or_disconnect(workspace_group, state, dispatcher)?
                    .rref(state)
                    .group_id();
                let Some(manager) = manager.try_ref_mut(state) else {
                    return Ok(());
                };
                manager.queue_request(PendingWorkspaceRequest::Assign { workspace_id, group_id });
            }
            Remove => {
                let (removed, manager, workspace_id) = {
                    let handle = this.rref(state);
                    (handle.removed, handle.manager, handle.workspace_id)
                };
                if removed {
                    return Ok(());
                }
                let Some(manager) = manager.try_ref_mut(state) else {
                    return Ok(());
                };
                manager.queue_request(PendingWorkspaceRequest::Remove { workspace_id });
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(ExtWorkspaceHandleV1);
