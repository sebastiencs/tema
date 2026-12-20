use std::collections::{BTreeMap, BTreeSet};

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    drm::request_outputs,
    globals::Global,
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        hyprland_ctm_control_manager_v1, wl_display, Constants, HyprlandCtmControlManagerV1Id,
        NewId, WaylandId,
    },
    state::{ColorTransformMatrix, OutputId, State},
    wayland_objects::{wl_display::WlDisplay, wl_output::WlOutput},
};

#[derive(Debug)]
pub struct HyprlandCtmControlManagerV1Global;

impl HyprlandCtmControlManagerV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for HyprlandCtmControlManagerV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (
            HyprlandCtmControlManagerV1::INTERFACE_NAME,
            HyprlandCtmControlManagerV1::INTERFACE_VERSION,
        )
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        version: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        if !state.client_allows_ctm_control(client) {
            client.protocol_violation_disconnect(
                dispatcher,
                WaylandId::from(1u32),
                wl_display::Error::InvalidObject as u32,
                "client is not allowed to bind hyprland_ctm_control_manager_v1",
            );
            return;
        }
        let id = HyprlandCtmControlManagerV1Id::from(id);
        state.sanitize_ctm_control_owner();
        let blocked = state.ctm_control_owner.is_some();
        let (resolved, manager) =
            client.insert_object(state, HyprlandCtmControlManagerV1::new(id, version, blocked));
        if blocked {
            manager.send_blocked(dispatcher);
        } else {
            state.ctm_control_owner = Some(resolved);
        }
    }
}

#[derive(Debug)]
pub struct HyprlandCtmControlManagerV1 {
    id: HyprlandCtmControlManagerV1Id,
    version: u32,
    blocked: bool,
    pending_ctms: BTreeMap<OutputId, ColorTransformMatrix>,
    current_ctms: BTreeMap<OutputId, ColorTransformMatrix>,
    applied_outputs: BTreeSet<OutputId>,
}

impl HyprlandCtmControlManagerV1 {
    pub fn new(id: HyprlandCtmControlManagerV1Id, version: u32, blocked: bool) -> Self {
        Self {
            id,
            version,
            blocked,
            pending_ctms: BTreeMap::new(),
            current_ctms: BTreeMap::new(),
            applied_outputs: BTreeSet::new(),
        }
    }

    pub fn is_blocked(&self) -> bool {
        self.blocked
    }

    pub fn send_blocked(&self, dispatcher: &mut ClientDispatcher) {
        if self.version >= hyprland_ctm_control_manager_v1::BLOCKED_SINCE {
            self.send_event(hyprland_ctm_control_manager_v1::Event::Blocked, dispatcher);
        }
    }

    fn validate_matrix(
        this: Resolved<HyprlandCtmControlManagerV1Id>,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
        values: [f32; 9],
    ) -> Option<ColorTransformMatrix> {
        if values
            .into_iter()
            .all(|value| value.is_finite() && value >= 0.0)
        {
            return Some(ColorTransformMatrix { values });
        }
        client.protocol_violation_disconnect(
            dispatcher,
            this.wayland_id().into(),
            hyprland_ctm_control_manager_v1::Error::InvalidMatrix as u32,
            "CTM entries must be finite and non-negative",
        );
        None
    }

    fn resolve_output_id(
        this: Resolved<HyprlandCtmControlManagerV1Id>,
        client: &mut Client,
        state: &State,
        output: crate::protocol_generated::WlOutputId,
        dispatcher: &mut ClientDispatcher,
    ) -> Result<OutputId, crate::object::AbortRequest> {
        let output = client.resolve_or_disconnect(output, state, dispatcher)?;
        let wl_output = output.rref(state);
        let Some(output_id) = wl_output.output_id() else {
            client.protocol_violation_disconnect(
                dispatcher,
                this.wayland_id().into(),
                wl_display::Error::InvalidObject as u32,
                "CTM target output has been removed",
            );
            return Err(crate::object::AbortRequest::InvalidObject);
        };
        if !state.output_supports_ctm_control(output_id) {
            client.protocol_violation_disconnect(
                dispatcher,
                this.wayland_id().into(),
                wl_display::Error::InvalidObject as u32,
                "target output does not support CTM",
            );
            return Err(crate::object::AbortRequest::InvalidObject);
        }
        Ok(output_id)
    }

    fn apply_pending(
        this: Resolved<HyprlandCtmControlManagerV1Id>,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        {
            let mgr = this.ref_mut(state);
            if mgr.blocked {
                return;
            }
            // Match Hyprland's commit semantics: each commit replaces the whole
            // active CTM set, so outputs omitted from the pending state reset.
            mgr.current_ctms = std::mem::take(&mut mgr.pending_ctms);
        }

        let supported_outputs = state
            .outputs
            .iter()
            .filter_map(|(output_id, output)| output.enabled.then_some((output_id, output)))
            .filter_map(|(output_id, output)| output.ctm_supported.then_some(output_id))
            .collect::<Vec<_>>();

        for output_id in &supported_outputs {
            let desired = this.rref(state).current_ctms.get(output_id).copied();
            let _ = state.set_output_ctm(*output_id, desired);
        }
        request_outputs(state, supported_outputs.iter().copied(), dispatcher);
        this.ref_mut(state).applied_outputs = supported_outputs.into_iter().collect();
    }

    fn reset_applied_outputs(
        this: Resolved<HyprlandCtmControlManagerV1Id>,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let output_ids = {
            let mgr = this.ref_mut(state);
            if mgr.blocked {
                mgr.pending_ctms.clear();
                mgr.current_ctms.clear();
                mgr.applied_outputs.clear();
                return;
            }
            mgr.applied_outputs.iter().copied().collect::<Vec<_>>()
        };
        for output_id in &output_ids {
            let _ = state.set_output_ctm(*output_id, None);
        }
        request_outputs(state, output_ids, dispatcher);
        let mgr = this.ref_mut(state);
        mgr.applied_outputs.clear();
        mgr.pending_ctms.clear();
        mgr.current_ctms.clear();
    }

    pub fn forget_output(&mut self, output_id: OutputId) {
        self.pending_ctms.remove(&output_id);
        self.current_ctms.remove(&output_id);
        self.applied_outputs.remove(&output_id);
    }
}

impl WaylandObject for HyprlandCtmControlManagerV1 {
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
        use hyprland_ctm_control_manager_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                Self::reset_applied_outputs(this, state, dispatcher);
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            Commit => Self::apply_pending(this, state, dispatcher),
            SetCtmForOutput { output, mat0, mat1, mat2, mat3, mat4, mat5, mat6, mat7, mat8 } => {
                if this.rref(state).blocked {
                    return Ok(());
                }
                let output_id = Self::resolve_output_id(this, client, state, output, dispatcher)?;
                let Some(matrix) = Self::validate_matrix(
                    this,
                    client,
                    dispatcher,
                    [mat0, mat1, mat2, mat3, mat4, mat5, mat6, mat7, mat8],
                ) else {
                    return Ok(());
                };
                this.ref_mut(state).pending_ctms.insert(output_id, matrix);
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        id: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        Self::reset_applied_outputs(id, state, dispatcher);
        state.clear_ctm_control_owner_if_matches(id);
    }
}

crate::object::impl_object_for_wayland!(HyprlandCtmControlManagerV1);

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            state::{BackendOutputRef, DrmId},
            test_support::{state_for_tests, test_client_and_dispatcher, test_output},
        },
    };

    #[test]
    fn ctm_forget_output_clears_only_that_output_on_owner() {
        let mut state = state_for_tests();
        let kept = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(1usize)),
            1,
            0,
            0,
            1920,
            1080,
            "kept",
        ));
        let forgotten = state.insert_output(test_output(
            BackendOutputRef::new(DrmId::from(2usize)),
            2,
            1920,
            0,
            1920,
            1080,
            "forgotten",
        ));
        let (mut client, _dispatcher) = test_client_and_dispatcher(1);
        let matrix = ColorTransformMatrix::identity();
        let owner = {
            let (owner, manager) = client.insert_object(
                &mut state,
                HyprlandCtmControlManagerV1::new(
                    HyprlandCtmControlManagerV1Id::from(5u32),
                    1,
                    false,
                ),
            );
            manager.pending_ctms.insert(forgotten, matrix);
            manager.current_ctms.insert(forgotten, matrix);
            manager.applied_outputs.insert(forgotten);
            manager.current_ctms.insert(kept, matrix);
            manager.applied_outputs.insert(kept);
            owner
        };
        state.ctm_control_owner = Some(owner);

        state.forget_ctm_output(forgotten);

        let manager = owner.rref(&state);
        assert!(!manager.pending_ctms.contains_key(&forgotten));
        assert!(!manager.current_ctms.contains_key(&forgotten));
        assert!(!manager.applied_outputs.contains(&forgotten));
        assert_eq!(manager.current_ctms.get(&kept), Some(&matrix));
        assert!(manager.applied_outputs.contains(&kept));
    }
}
