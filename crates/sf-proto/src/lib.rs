//! Wire protocols between the three processes that make up a deployment.
//!
//! ```text
//! control plane  <── node link (WebSocket, dialled by the node) ──>  node agent
//! node agent     <── guest link (framed stream over vsock) ──────>  guest agent
//! ```
//!
//! Both links are versioned by [`PROTOCOL_VERSION`]. A peer that receives a
//! hello with a different major version closes the connection.

pub mod codec;
pub mod files;
pub mod frame;
pub mod goal_files;
pub mod guest;
pub mod node;

/// Version of both links. Bump when a message changes incompatibly.
pub const PROTOCOL_VERSION: u32 = 1;

/// Vsock port the guest agent listens on inside every computer.
pub const GUEST_VSOCK_PORT: u32 = 52;

/// Port a computer dials on its node to reach the inference gateway. The node
/// relays the connection to the control plane.
pub const GATEWAY_VSOCK_PORT: u32 = 53;

/// Port a computer dials on its node to reach the egress proxy. The node
/// answers as an HTTP forward proxy (`CONNECT` and absolute-form requests)
/// and applies the computer's `EgressPolicy`.
pub const EGRESS_VSOCK_PORT: u32 = 54;

/// Port a computer dials on its node to serve its goal file mount.
pub const GOAL_FILES_VSOCK_PORT: u32 = 55;

/// Which inference API an agent must speak to the gateway. It follows from
/// the kind of provider behind the session's model: the gateway forwards a
/// request only to a provider that speaks the same API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayApi {
    /// OpenAI Chat Completions, under `<gateway>/openai/v1`.
    #[default]
    OpenAiChat,
    /// Anthropic Messages, under `<gateway>/anthropic`.
    AnthropicMessages,
}
