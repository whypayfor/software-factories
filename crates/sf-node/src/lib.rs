//! Node agent library: identity, command dispatch, guest links, tunnels and the control plane link.

pub mod ca;
pub mod cpu_time;
pub mod dispatch;
pub mod egress;
pub mod environment;
pub mod goal_files;
pub mod guest;
pub mod identity;
pub mod link;
pub mod secrets;
mod tunnels;

/// Build version reported by the node agent.
pub(crate) const VERSION: &str = env!("SF_BUILD_VERSION");
