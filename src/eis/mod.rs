//! Native EIS (`libei`) server support and `InputCapture` barriers.

pub mod barriers;
pub mod client;
pub mod control;

use serde::{Deserialize, Serialize};

/// Whether an EIS session injects input into `tema` or captures input from `tema`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EisSessionMode {
    /// EI client sends emulated input to tema (RemoteDesktop).
    Sender,
    /// EI client receives captured input from tema (InputCapture).
    Receiver,
}

/// Screen-edge barrier line segment registered for an `InputCapture` EIS session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarrierSpec {
    pub id: u32,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}
