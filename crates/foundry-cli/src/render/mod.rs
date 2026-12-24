//! Pure rendering functions — no I/O.
//!
//! Every function in this tree is pure: it takes data (proto types, SDK types,
//! parsed payloads) and returns/appends `String`.  No `println!`, no I/O, no
//! gRPC, no filesystem.  Command modules fetch data, call these, and `print!`
//! once.
#![deny(clippy::print_stdout, clippy::print_stderr)]

pub mod campaign;
pub mod capture;
pub mod dependencies;
pub mod event;
pub mod pacing;
pub mod queue;
pub mod registry;
pub mod sentinel;
pub mod stopped;
pub mod trace_tree;
pub mod workflow;

pub mod initiative;

pub mod readiness;
pub mod recovery;
