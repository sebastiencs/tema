//! `zwlr_output_configuration_head_v1`: settings for one enabled head of one configuration.
//! Destroyed with its configuration.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    output_management::{HeadSettings, ModeRequest},
    protocol_generated::{
        zwlr_output_configuration_head_v1, WaylandId, ZwlrOutputConfigurationHeadV1Id,
        ZwlrOutputHeadV1Id,
    },
    state::{OutputId, State},
};

use zwlr_output_configuration_head_v1::Error;

#[derive(Debug)]
pub struct ZwlrOutputConfigurationHeadV1 {
    id: ZwlrOutputConfigurationHeadV1Id,
    /// The head this settings object belongs to.
    head: Resolved<ZwlrOutputHeadV1Id>,
    /// `None` when the head was already inert.
    output_id: Option<OutputId>,
    settings: HeadSettings,
}

impl ZwlrOutputConfigurationHeadV1 {
    pub(crate) fn new(
        id: ZwlrOutputConfigurationHeadV1Id,
        head: Resolved<ZwlrOutputHeadV1Id>,
        output_id: Option<OutputId>,
    ) -> Self {
        Self { id, head, output_id, settings: HeadSettings::default() }
    }

    pub(crate) fn settings(&self) -> &HeadSettings {
        &self.settings
    }

    fn fail(
        &self,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
        code: Error,
        message: &str,
    ) {
        client.protocol_violation_disconnect(dispatcher, self.id.into(), code as u32, message);
    }
}

impl WaylandObject for ZwlrOutputConfigurationHeadV1 {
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
        use zwlr_output_configuration_head_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            SetMode { mode } => {
                if this.rref(state).settings.mode.is_some() {
                    this.rref(state).fail(
                        client,
                        dispatcher,
                        Error::AlreadySet,
                        "mode already set",
                    );
                    return Ok(());
                }
                let mode = client.resolve_or_disconnect(mode, state, dispatcher)?;
                let advertised = {
                    let config_head = this.rref(state);
                    let mode = mode.rref(state);
                    if config_head
                        .output_id
                        .is_some_and(|output_id| output_id != mode.output_id())
                        || mode.head().object_id() != config_head.head.object_id()
                    {
                        config_head.fail(
                            client,
                            dispatcher,
                            Error::InvalidMode,
                            "mode belongs to another head",
                        );
                        return Ok(());
                    }
                    mode.mode().clone()
                };
                this.ref_mut(state).settings.mode = Some(ModeRequest::Advertised(advertised));
            }
            SetCustomMode { width, height, refresh } => {
                let config_head = this.ref_mut(state);
                if config_head.settings.mode.is_some() {
                    config_head.fail(client, dispatcher, Error::AlreadySet, "mode already set");
                    return Ok(());
                }
                if width <= 0 || height <= 0 || refresh < 0 {
                    config_head.fail(
                        client,
                        dispatcher,
                        Error::InvalidCustomMode,
                        "invalid custom mode",
                    );
                    return Ok(());
                }
                config_head.settings.mode =
                    Some(ModeRequest::Custom { width, height, refresh_millihz: refresh });
            }
            SetPosition { x, y } => {
                let config_head = this.ref_mut(state);
                if config_head.settings.position.is_some() {
                    config_head.fail(client, dispatcher, Error::AlreadySet, "position already set");
                    return Ok(());
                }
                config_head.settings.position = Some((x, y));
            }
            SetTransform { transform } => {
                let config_head = this.ref_mut(state);
                if config_head.settings.transform.is_some() {
                    config_head.fail(
                        client,
                        dispatcher,
                        Error::AlreadySet,
                        "transform already set",
                    );
                    return Ok(());
                }
                if !(0..=7).contains(&transform) {
                    config_head.fail(
                        client,
                        dispatcher,
                        Error::InvalidTransform,
                        "transform outside wl_output.transform",
                    );
                    return Ok(());
                }
                config_head.settings.transform = Some(transform);
            }
            SetScale { scale } => {
                let config_head = this.ref_mut(state);
                if config_head.settings.scale.is_some() {
                    config_head.fail(client, dispatcher, Error::AlreadySet, "scale already set");
                    return Ok(());
                }
                if !(scale > 0.0) {
                    config_head.fail(
                        client,
                        dispatcher,
                        Error::InvalidScale,
                        "scale must be positive",
                    );
                    return Ok(());
                }
                config_head.settings.scale = Some(f64::from(scale));
            }
            SetAdaptiveSync { state: value } => {
                let config_head = this.ref_mut(state);
                if config_head.settings.adaptive_sync.is_some() {
                    config_head.fail(
                        client,
                        dispatcher,
                        Error::AlreadySet,
                        "adaptive sync already set",
                    );
                    return Ok(());
                }
                let enabled = match value {
                    0 => false,
                    1 => true,
                    _ => {
                        config_head.fail(
                            client,
                            dispatcher,
                            Error::InvalidAdaptiveSyncState,
                            "adaptive sync state outside the enum",
                        );
                        return Ok(());
                    }
                };
                config_head.settings.adaptive_sync = Some(enabled);
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(ZwlrOutputConfigurationHeadV1);
