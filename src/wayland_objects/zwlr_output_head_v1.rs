//! `zwlr_output_head_v1`: one tema `Output`, enabled or not. Server-created by
//! `ZwlrOutputManagerV1`. Inert (`output_id == None`) after `finished`.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        zwlr_output_head_v1, WaylandId, ZwlrOutputHeadV1Id, ZwlrOutputManagerV1Id,
        ZwlrOutputModeV1Id,
    },
    state::{FractionalScale, OutputId, OutputMode, State},
    wayland_objects::{wl_display::WlDisplay, zwlr_output_mode_v1::ZwlrOutputModeV1},
};

#[derive(Debug)]
struct HeadMode {
    mode: OutputMode,
    /// `None` once the client released the mode object.
    object: Option<Resolved<ZwlrOutputModeV1Id>>,
}

/// Mutable properties last sent to the client.
#[derive(Clone, Debug, PartialEq)]
struct HeadSnapshot {
    enabled: bool,
    current_mode: OutputMode,
    x: i32,
    y: i32,
    transform: i32,
    scale: FractionalScale,
    adaptive_sync: bool,
}

impl HeadSnapshot {
    fn of(state: &State, output_id: OutputId) -> Option<Self> {
        let output = state.outputs.try_get(output_id)?;
        Some(Self {
            enabled: output.enabled,
            current_mode: output.current_mode.clone(),
            x: output.x,
            y: output.y,
            transform: output.transform,
            scale: output.scale,
            adaptive_sync: crate::output_management::adaptive_sync_reported(state, output_id),
        })
    }
}

#[derive(Debug)]
pub struct ZwlrOutputHeadV1 {
    id: ZwlrOutputHeadV1Id,
    version: u32,
    manager: Resolved<ZwlrOutputManagerV1Id>,
    output_id: Option<OutputId>,
    modes: Vec<HeadMode>,
    sent: Option<HeadSnapshot>,
}

impl ZwlrOutputHeadV1 {
    pub(crate) fn new(
        id: ZwlrOutputHeadV1Id,
        version: u32,
        manager: Resolved<ZwlrOutputManagerV1Id>,
        output_id: OutputId,
    ) -> Self {
        Self {
            id,
            version,
            manager,
            output_id: Some(output_id),
            modes: Vec::new(),
            sent: None,
        }
    }

    pub(crate) fn output_id(&self) -> Option<OutputId> {
        self.output_id
    }

    pub(crate) fn manager(&self) -> Resolved<ZwlrOutputManagerV1Id> {
        self.manager
    }

    pub(crate) fn forget_mode(&mut self, mode: ZwlrOutputModeV1Id) {
        for slot in &mut self.modes {
            if slot
                .object
                .is_some_and(|object| object.wayland_id() == mode)
            {
                slot.object = None;
            }
        }
    }

    /// Name, description, physical size, make, model and serial. Sent once at
    /// announce time; the identity fields are not resent when they change.
    pub(crate) fn send_static(&self, state: &State, dispatcher: &mut ClientDispatcher) {
        let Some(output) = self.output_id.and_then(|id| state.outputs.try_get(id)) else {
            return;
        };
        self.send_event(zwlr_output_head_v1::Event::Name { name: output.name.clone() }, dispatcher);
        self.send_event(
            zwlr_output_head_v1::Event::Description { description: output.description.clone() },
            dispatcher,
        );
        if output.physical_width > 0 && output.physical_height > 0 {
            self.send_event(
                zwlr_output_head_v1::Event::PhysicalSize {
                    width: output.physical_width,
                    height: output.physical_height,
                },
                dispatcher,
            );
        }
        if self.version >= zwlr_output_head_v1::MAKE_SINCE && !output.make.is_empty() {
            self.send_event(
                zwlr_output_head_v1::Event::Make { make: output.make.clone() },
                dispatcher,
            );
        }
        if self.version >= zwlr_output_head_v1::MODEL_SINCE && !output.model.is_empty() {
            self.send_event(
                zwlr_output_head_v1::Event::Model { model: output.model.clone() },
                dispatcher,
            );
        }
        if self.version >= zwlr_output_head_v1::SERIAL_NUMBER_SINCE
            && !output.management.serial_number.is_empty()
        {
            self.send_event(
                zwlr_output_head_v1::Event::SerialNumber {
                    serial_number: output.management.serial_number.clone(),
                },
                dispatcher,
            );
        }
    }

    /// Send what changed since the last call. Returns `true` when anything was sent.
    pub(crate) fn sync(
        id: Resolved<ZwlrOutputHeadV1Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) -> bool {
        let Some(output_id) = id.try_ref(state).and_then(|head| head.output_id) else {
            return false;
        };
        let Some(snapshot) = HeadSnapshot::of(state, output_id) else {
            return false;
        };
        let (wanted, preferred) = {
            let output = &state.outputs[output_id];
            (output.management.modes.clone(), output.preferred_mode.clone())
        };
        let mut changed = false;

        let old_modes = std::mem::take(&mut id.ref_mut(state).modes);
        let mut kept = Vec::new();
        for slot in old_modes {
            if wanted.contains(&slot.mode) {
                kept.push(slot);
                continue;
            }
            if let Some(mode) = slot.object.and_then(|object| object.try_ref_mut(state)) {
                mode.finish(dispatcher);
            }
            changed = true;
        }
        id.ref_mut(state).modes = kept;

        for mode in &wanted {
            if id.rref(state).modes.iter().any(|slot| slot.mode == *mode) {
                continue;
            }
            let mode_id = client.allocate_server_object_id::<ZwlrOutputModeV1Id>();
            let (resolved, _) = client
                .insert_object(state, ZwlrOutputModeV1::new(mode_id, id, output_id, mode.clone()));
            id.rref(state)
                .send_event(zwlr_output_head_v1::Event::Mode { mode: mode_id }, dispatcher);
            resolved
                .rref(state)
                .send_properties(preferred.as_ref() == Some(mode), dispatcher);
            id.ref_mut(state)
                .modes
                .push(HeadMode { mode: mode.clone(), object: Some(resolved) });
            changed = true;
        }

        let head = id.ref_mut(state);
        let previous = head.sent.replace(snapshot.clone());
        // Stays true unless the current mode has no live object yet; then the
        // old `current_mode` is kept in `sent` so the next sync retries.
        let mut current_mode_sent = true;
        let enabled_changed = previous.as_ref().map(|sent| sent.enabled) != Some(snapshot.enabled);
        if enabled_changed {
            head.send_event(
                zwlr_output_head_v1::Event::Enabled { enabled: i32::from(snapshot.enabled) },
                dispatcher,
            );
            changed = true;
        }
        if snapshot.enabled {
            // Re-enabled: every enabled-only property is sent again.
            let all = enabled_changed;
            if all
                || previous.as_ref().map(|sent| &sent.current_mode) != Some(&snapshot.current_mode)
            {
                if let Some(object) = head
                    .modes
                    .iter()
                    .find(|slot| slot.mode == snapshot.current_mode)
                    .and_then(|slot| slot.object)
                {
                    head.send_event(
                        zwlr_output_head_v1::Event::CurrentMode { mode: object.wayland_id() },
                        dispatcher,
                    );
                    changed = true;
                } else {
                    current_mode_sent = false;
                }
            }
            if all
                || previous.as_ref().map(|sent| (sent.x, sent.y)) != Some((snapshot.x, snapshot.y))
            {
                head.send_event(
                    zwlr_output_head_v1::Event::Position { x: snapshot.x, y: snapshot.y },
                    dispatcher,
                );
                changed = true;
            }
            if all || previous.as_ref().map(|sent| sent.transform) != Some(snapshot.transform) {
                head.send_event(
                    zwlr_output_head_v1::Event::Transform { transform: snapshot.transform },
                    dispatcher,
                );
                changed = true;
            }
            if all || previous.as_ref().map(|sent| sent.scale) != Some(snapshot.scale) {
                head.send_event(
                    zwlr_output_head_v1::Event::Scale { scale: snapshot.scale.as_f64() as f32 },
                    dispatcher,
                );
                changed = true;
            }
        }
        if !current_mode_sent {
            if let Some(sent) = head.sent.as_mut() {
                sent.current_mode = previous
                    .as_ref()
                    .map(|old| old.current_mode.clone())
                    .unwrap_or(OutputMode { width: 0, height: 0, refresh_millihz: 0 });
            }
        }
        if head.version >= zwlr_output_head_v1::ADAPTIVE_SYNC_SINCE
            && previous.as_ref().map(|sent| sent.adaptive_sync) != Some(snapshot.adaptive_sync)
        {
            let state_value = if snapshot.adaptive_sync {
                zwlr_output_head_v1::AdaptiveSyncState::Enabled
            } else {
                zwlr_output_head_v1::AdaptiveSyncState::Disabled
            };
            head.send_event(
                zwlr_output_head_v1::Event::AdaptiveSync { state: state_value as u32 },
                dispatcher,
            );
            changed = true;
        }
        changed
    }

    /// The output is gone: finish every live mode, then the head. The head becomes inert.
    pub(crate) fn finish(
        id: Resolved<ZwlrOutputHeadV1Id>,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let Some(modes) = id
            .try_ref_mut(state)
            .map(|head| std::mem::take(&mut head.modes))
        else {
            return;
        };
        for slot in modes {
            if let Some(mode) = slot.object.and_then(|object| object.try_ref_mut(state)) {
                mode.finish(dispatcher);
            }
        }
        let head = id.ref_mut(state);
        if head.output_id.take().is_some() {
            head.send_event(zwlr_output_head_v1::Event::Finished, dispatcher);
        }
    }
}

impl WaylandObject for ZwlrOutputHeadV1 {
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
        use zwlr_output_head_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Release => {
                let (output_id, manager) = {
                    let head = this.rref(state);
                    (head.output_id, head.manager)
                };
                if let (Some(output_id), Some(manager)) = (output_id, manager.try_ref_mut(state)) {
                    manager.forget_head(output_id);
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

crate::object::impl_object_for_wayland!(ZwlrOutputHeadV1);
