//! Guest agent library: serves exec, terminals, files and TCP relays over the guest link.

mod acp;
mod exec;
mod files;
pub mod gateway_proxy;
pub mod launch;
mod server;
pub mod sessions;
mod tcp;

/// Build version reported by the guest agent.
pub(crate) const VERSION: &str = env!("SF_BUILD_VERSION");

pub use launch::{AgentCommand, LaunchError, agent_command, rewrite_gateway_url};
pub use server::{ServeError, serve};
pub use sessions::{SessionHost, SessionHostOptions};
