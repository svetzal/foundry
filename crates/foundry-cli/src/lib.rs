//! Foundry CLI — library interface.
//!
//! This crate is primarily the `foundry` binary.  The library target exists
//! solely to expose internal types for integration testing.  Application code
//! should not depend on this crate as a library in production.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod campaign_commands;
pub mod commands;
pub mod daemon;
pub mod event_commands;
pub mod initiative_commands;
pub mod origin;
pub mod pacing_commands;
pub mod queue_commands;
pub mod recovery_commands;
pub mod registry_commands;
pub mod render;
pub mod sentinel_commands;
pub mod workflow_commands;

/// Generated gRPC bindings (tonic / prost).
pub mod proto {
    #![allow(clippy::all, clippy::pedantic)]
    tonic::include_proto!("foundry");
}
