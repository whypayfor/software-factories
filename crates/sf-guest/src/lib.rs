//! Guest agent library: serves exec, terminals, files and TCP relays over the guest link.

mod exec;
mod files;
mod server;
mod tcp;

pub use server::{ServeError, serve};
