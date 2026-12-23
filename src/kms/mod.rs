#![allow(dead_code)] // Removed in M3 once all callers migrate from drm-rs.

pub(crate) mod abi;
pub mod atomic;
pub mod event;
pub mod types;

#[allow(unused_imports)] // Removed in M3 once callers use crate::kms re-exports.
pub use {atomic::*, event::*, types::*};
