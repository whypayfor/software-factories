//! Postgres-backed implementations of control plane storage traits.

pub mod authenticator;
pub mod node_registry;

pub use authenticator::PgAuthenticator;
pub use node_registry::PgNodeRegistry;
