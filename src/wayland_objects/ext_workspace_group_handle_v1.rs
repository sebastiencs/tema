use std::collections::{BTreeMap, BTreeSet};

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        ext_workspace_group_handle_v1, ExtWorkspaceGroupHandleV1Id, ExtWorkspaceHandleV1Id,
        ExtWorkspaceManagerV1Id, WaylandId, WlOutputId,
    },
    state::{State, WorkspaceGroupId, WorkspaceId},
    wayland_objects::{ext_workspace_manager_v1::PendingWorkspaceRequest, wl_display::WlDisplay},
};

#[derive(Debug)]
pub struct ExtWorkspaceGroupHandleV1 {
    id: ExtWorkspaceGroupHandleV1Id,
    manager: Resolved<ExtWorkspaceManagerV1Id>,
    group_id: WorkspaceGroupId,
    version: u32,
    known_output_objects: BTreeSet<Resolved<WlOutputId>>,
    known_workspaces: BTreeSet<WorkspaceId>,
    sent_capabilities: Option<u32>,
    removed: bool,
}

impl ExtWorkspaceGroupHandleV1 {
    pub fn new(
        id: ExtWorkspaceGroupHandleV1Id,
        manager: Resolved<ExtWorkspaceManagerV1Id>,
        group_id: WorkspaceGroupId,
        version: u32,
    ) -> Self {
        Self {
            id,
            manager,
            group_id,
            version,
            known_output_objects: BTreeSet::new(),
            known_workspaces: BTreeSet::new(),
            sent_capabilities: None,
            removed: false,
        }
    }

    pub fn group_id(&self) -> WorkspaceGroupId {
        self.group_id
    }

    fn capability_bits(&self, state: &State) -> Option<u32> {
        state
            .workspace_groups
            .try_get(self.group_id)
            .map(|_| ext_workspace_group_handle_v1::GroupCapabilities::CreateWorkspace as u32)
    }

    pub(crate) fn sync(
        id: Resolved<ExtWorkspaceGroupHandleV1Id>,
        client: &Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        workspace_handles: &BTreeMap<WorkspaceId, Resolved<ExtWorkspaceHandleV1Id>>,
    ) {
        let Some((group_id, removed)) = id.try_ref(state).map(|h| (h.group_id, h.removed)) else {
            return;
        };
        let Some(group) = state.workspace_groups.try_get(group_id) else {
            if !removed {
                let handle = id.ref_mut(state);
                let known_workspaces = std::mem::take(&mut handle.known_workspaces);
                for workspace_id in known_workspaces {
                    if let Some(handle_id) = workspace_handles.get(&workspace_id).copied() {
                        handle.send_event(
                            ext_workspace_group_handle_v1::Event::WorkspaceLeave {
                                workspace: handle_id.wayland_id(),
                            },
                            dispatcher,
                        );
                    }
                }
                handle.known_output_objects.clear();
                handle.send_event(ext_workspace_group_handle_v1::Event::Removed, dispatcher);
                handle.removed = true;
            }
            return;
        };

        if removed {
            return;
        }

        let capabilities = id.rref(state).capability_bits(state).unwrap_or(0);
        let stale_outputs: Vec<Resolved<WlOutputId>> = id
            .rref(state)
            .known_output_objects
            .iter()
            .copied()
            .filter(|output| !output.exists(state))
            .collect();
        let current_output_objects = group
            .outputs
            .iter()
            .flat_map(|output_id| client.output_object_ids_for_output(state, *output_id))
            .collect::<BTreeSet<_>>();
        let current_workspaces = group.workspaces.iter().copied().collect::<BTreeSet<_>>();

        let handle = id.ref_mut(state);
        if handle.sent_capabilities != Some(capabilities) {
            handle.send_event(
                ext_workspace_group_handle_v1::Event::Capabilities { capabilities },
                dispatcher,
            );
            handle.sent_capabilities = Some(capabilities);
        }

        for output in stale_outputs {
            handle.known_output_objects.remove(&output);
        }
        for output in current_output_objects.difference(&handle.known_output_objects) {
            handle.send_event(
                ext_workspace_group_handle_v1::Event::OutputEnter { output: output.wayland_id() },
                dispatcher,
            );
        }
        for output in handle
            .known_output_objects
            .difference(&current_output_objects)
        {
            handle.send_event(
                ext_workspace_group_handle_v1::Event::OutputLeave { output: output.wayland_id() },
                dispatcher,
            );
        }
        handle.known_output_objects = current_output_objects;

        for workspace_id in current_workspaces.difference(&handle.known_workspaces) {
            let Some(handle_id) = workspace_handles.get(workspace_id).copied() else {
                continue;
            };
            handle.send_event(
                ext_workspace_group_handle_v1::Event::WorkspaceEnter {
                    workspace: handle_id.wayland_id(),
                },
                dispatcher,
            );
        }
        for workspace_id in handle.known_workspaces.difference(&current_workspaces) {
            let Some(handle_id) = workspace_handles.get(workspace_id).copied() else {
                continue;
            };
            handle.send_event(
                ext_workspace_group_handle_v1::Event::WorkspaceLeave {
                    workspace: handle_id.wayland_id(),
                },
                dispatcher,
            );
        }
        handle.known_workspaces = current_workspaces;
    }
}

impl WaylandObject for ExtWorkspaceGroupHandleV1 {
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
        use ext_workspace_group_handle_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            CreateWorkspace { workspace } => {
                let (removed, manager, group_id) = {
                    let handle = this.rref(state);
                    (handle.removed, handle.manager, handle.group_id)
                };
                if removed {
                    return Ok(());
                }
                let Some(manager) = manager.try_ref_mut(state) else {
                    return Ok(());
                };
                manager.queue_request(PendingWorkspaceRequest::CreateWorkspace {
                    group_id,
                    name: workspace,
                });
            }
            Destroy => {
                let (manager, group_id) = {
                    let handle = this.rref(state);
                    (handle.manager, handle.group_id)
                };
                if let Some(manager) = manager.try_ref_mut(state) {
                    manager.release_group_handle(group_id);
                }
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(ExtWorkspaceGroupHandleV1);
