pub mod eis_client;
pub mod global_shortcuts;
pub mod inhibit;
pub mod input_capture;
pub mod pipewire_stream;
pub mod remote_desktop;
pub mod request;
pub mod screencast;
pub mod screenshot;
pub mod server;
pub mod settings;
pub mod wayland_worker;

use {std::collections::HashMap, zbus::OwnedVariant};

pub const PORTAL_BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.tema";
pub const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
pub const FRONTEND_BUS_NAME: &str = "org.freedesktop.portal.Desktop";

pub const RESPONSE_SUCCESS: u32 = 0;
pub const RESPONSE_CANCELLED: u32 = 1;
pub const RESPONSE_OTHER: u32 = 2;

pub type PortalResults = HashMap<String, OwnedVariant>;
pub type PortalResponse = (u32, PortalResults);
