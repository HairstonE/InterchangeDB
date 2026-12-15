//! Common types and utilities shared across InterchangeDB.
//!
//! This module contains fundamental primitives used throughout the codebase:
//! - Configuration constants
//! - Error types
//! - Identifiers (PageId, FrameId)

pub mod config;
pub mod error;
pub mod fatal;
mod frame_id;
pub mod fs;
mod page_id;
mod sim_fs;

pub mod ids;

pub use error::{ConstraintRule, Error, Result};
pub use frame_id::FrameId;
pub use page_id::PageId;
