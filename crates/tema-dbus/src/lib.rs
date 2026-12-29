#![forbid(unsafe_code)]

pub mod address;
pub mod blocking;
pub mod bridge;
pub mod bus;
pub mod connection;
pub mod handshake;
pub(crate) mod io;
pub mod server;
pub mod wire;

pub use blocking::{DbusError, ReceivedMessage};
