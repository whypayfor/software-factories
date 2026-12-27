//! Shared vocabulary for Software Factories.
//!
//! This crate holds the types and traits every other crate agrees on: typed
//! ids, principals and permissions, agent policy, computer and session
//! models, and the storage traits. It does no I/O.

pub mod authz;
pub mod compute;
pub mod ids;
pub mod memory;
pub mod net;
pub mod policy;
pub mod protected_paths;
pub mod session;
pub mod store;
