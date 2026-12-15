//! `ComputeBackend` implementation that drives Firecracker and jailer.

/// Typed client for the Firecracker API socket.
pub mod api;

mod backend;
mod vm;

pub use backend::{FirecrackerBackend, FirecrackerConfig};
