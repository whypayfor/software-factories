//! Guest agent library: serves exec, terminals, files and TCP relays over the guest link.

mod acp;
mod ca;
mod children;
/// Image configuration defaults and user resolution.
pub mod config;
mod exec;
mod files;
pub mod gateway_proxy;
mod goal_files;
/// PID-1 setup shared by the development image and foreign OCI images.
pub mod init;
mod instructions;
pub mod launch;
mod server;
pub mod sessions;
mod tcp;
mod tool;

/// Build version reported by the guest agent.
pub(crate) const VERSION: &str = env!("SF_BUILD_VERSION");

pub use config::{AgentImage, ImageDefaults, RunUser};
pub use init::setup_init;
pub use launch::{AgentCommand, LaunchError, agent_command, rewrite_gateway_url};
pub use server::{ServeError, serve};
pub use sessions::{SessionHost, SessionHostOptions};
