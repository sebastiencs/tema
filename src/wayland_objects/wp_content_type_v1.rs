//! `wp_content_type_v1`: the double-buffered content type of one surface.
//! See `CONTENT_TYPE_PLAN.md`.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Object, Parser, RequestResult},
    protocol_generated::{
        wl_display, wp_content_type_v1, WaylandId, WlSurfaceId, WpContentTypeV1Id,
    },
    state::{GrabbedObject, State},
    wayland_objects::wl_display::WlDisplay,
};

/// Double-buffered `wp_content_type_v1` type of a surface. `None` is the protocol default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ContentType {
    #[default]
    None,
    Photo,
    Video,
    Game,
}

impl ContentType {
    /// `None` for a value the protocol does not define.
    pub(crate) fn from_wire(value: u32) -> Option<Self> {
        use wp_content_type_v1::Type;
        match value {
            v if v == Type::None as u32 => Some(Self::None),
            v if v == Type::Photo as u32 => Some(Self::Photo),
            v if v == Type::Video as u32 => Some(Self::Video),
            v if v == Type::Game as u32 => Some(Self::Game),
            _ => None,
        }
    }

    /// Lowercase protocol name, used by IPC.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Photo => "photo",
            Self::Video => "video",
            Self::Game => "game",
        }
    }
}

/// One `wp_content_type_v1`. Inert once its surface is destroyed.
#[derive(Debug)]
pub struct WpContentTypeV1 {
    id: WpContentTypeV1Id,
    surface: Resolved<WlSurfaceId>,
}

impl WpContentTypeV1 {
    pub(crate) fn new(id: WpContentTypeV1Id, surface: Resolved<WlSurfaceId>) -> Self {
        Self { id, surface }
    }
}

impl Object for WpContentTypeV1 {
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
        use wp_content_type_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            SetContentType { content_type } => {
                let Some(content_type) = ContentType::from_wire(content_type) else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        self.id.into(),
                        wl_display::Error::InvalidMethod as u32,
                        format!("unknown wp_content_type_v1 content type {content_type}"),
                    );
                    return Ok(());
                };
                // The surface may already be gone. The protocol makes this object inert then.
                let Some(mut surface) = self.surface.try_grab(state) else {
                    return Ok(());
                };
                surface.set_pending_content_type(content_type);
            }
            Destroy => {
                let this = client.resolve(self.id, state).unwrap();
                if let Some(mut surface) = self.surface.try_grab(state) {
                    surface.clear_content_type_object(this);
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        &mut self,
        client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let Some(object) = client.resolve(self.id, state) else {
            return;
        };
        if let Some(mut surface) = self.surface.try_grab(state) {
            surface.clear_content_type_object(object);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ContentType;

    #[test]
    fn from_wire_knows_the_four_protocol_values() {
        assert_eq!(ContentType::from_wire(0), Some(ContentType::None));
        assert_eq!(ContentType::from_wire(1), Some(ContentType::Photo));
        assert_eq!(ContentType::from_wire(2), Some(ContentType::Video));
        assert_eq!(ContentType::from_wire(3), Some(ContentType::Game));
        assert_eq!(ContentType::from_wire(4), None);
        assert_eq!(ContentType::from_wire(u32::MAX), None);
        assert_eq!(ContentType::None.name(), "none");
        assert_eq!(ContentType::Photo.name(), "photo");
        assert_eq!(ContentType::Video.name(), "video");
        assert_eq!(ContentType::Game.name(), "game");
    }
}
