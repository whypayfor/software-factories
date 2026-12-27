//! `ComputeBackend` implementation that drives Firecracker and jailer.

/// Typed client for the Firecracker API socket.
pub mod api;

mod backend;
mod disk;
mod guest_memory;
mod image;
mod record;
mod sparse;
#[cfg(test)]
#[path = "../tests/support/swap.rs"]
mod swap;
mod vm;

pub use backend::{FirecrackerBackend, FirecrackerConfig};
pub use image::ImageTools;
