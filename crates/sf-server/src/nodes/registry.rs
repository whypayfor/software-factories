//! Node registration storage.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use async_trait::async_trait;
use sf_core::{
    compute::BackendCapabilities,
    ids::{NodeId, PoolId},
    store::StoreResult,
};
use sf_proto::node::Capacity;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

/// What a node reports about itself when it connects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeHello {
    /// Node agent build version.
    pub agent_version: String,
    /// What the node's backend can do.
    pub capabilities: BackendCapabilities,
    /// Current capacity.
    pub capacity: Capacity,
    /// Free-form labels for scheduling.
    pub labels: BTreeMap<String, String>,
}

/// A registered node as seen by the control plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRecord {
    /// Identity.
    pub node_id: NodeId,
    /// Pool the node belongs to.
    pub pool_id: PoolId,
    /// Node agent build version.
    pub agent_version: String,
    /// What the node's backend can do.
    pub capabilities: BackendCapabilities,
    /// Current capacity.
    pub capacity: Capacity,
    /// Free-form labels for scheduling.
    pub labels: BTreeMap<String, String>,
    /// Whether a node link is currently connected.
    pub online: bool,
    /// When the last heartbeat was received.
    pub last_heartbeat_at: Option<OffsetDateTime>,
}

/// Storage for node registration and connection state.
#[async_trait]
pub trait NodeRegistry: Send + Sync + 'static {
    /// Redeems a one-time join token and registers a new node.
    ///
    /// Returns `None` when the token is unknown, already used or expired.
    async fn redeem_join_token(
        &self,
        token: &str,
        secret_sha256: [u8; 32],
        hello: &NodeHello,
    ) -> StoreResult<Option<NodeRecord>>;

    /// Authenticates an existing node and updates its reported state.
    ///
    /// Returns `None` when the node is unknown or the secret is wrong.
    async fn authenticate(
        &self,
        node_id: NodeId,
        secret_sha256: [u8; 32],
        hello: &NodeHello,
    ) -> StoreResult<Option<NodeRecord>>;

    /// Marks a node as online or offline.
    async fn set_online(&self, node_id: NodeId, online: bool) -> StoreResult<()>;

    /// Records a heartbeat and the node's current capacity.
    async fn heartbeat(&self, node_id: NodeId, capacity: Capacity) -> StoreResult<()>;

    /// Lists all registered nodes.
    async fn list(&self) -> StoreResult<Vec<NodeRecord>>;
}

/// Computes the SHA-256 of a token or secret.
pub(crate) fn sha256_bytes(value: &str) -> [u8; 32] {
    let digest = Sha256::digest(value.as_bytes());
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&digest);
    hash
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct RegistryState {
    join_tokens: HashMap<[u8; 32], JoinToken>,
    nodes: HashMap<NodeId, StoredNode>,
}

struct JoinToken {
    pool_id: PoolId,
    expires_at: OffsetDateTime,
    used: bool,
}

struct StoredNode {
    record: NodeRecord,
    secret_sha256: [u8; 32],
}

/// An in-memory [`NodeRegistry`].
///
/// Only hashes of join tokens and node secrets are stored.
#[derive(Clone, Default)]
pub struct MemoryNodeRegistry {
    state: Arc<Mutex<RegistryState>>,
}

impl MemoryNodeRegistry {
    /// Adds a one-time join token for a pool.
    pub fn add_join_token(&self, token: &str, pool: PoolId, expires_at: OffsetDateTime) {
        let token_sha256 = sha256_bytes(token);
        lock(&self.state).join_tokens.insert(
            token_sha256,
            JoinToken {
                pool_id: pool,
                expires_at,
                used: false,
            },
        );
    }
}

#[async_trait]
impl NodeRegistry for MemoryNodeRegistry {
    async fn redeem_join_token(
        &self,
        token: &str,
        secret_sha256: [u8; 32],
        hello: &NodeHello,
    ) -> StoreResult<Option<NodeRecord>> {
        let token_sha256 = sha256_bytes(token);
        let now = OffsetDateTime::now_utc();
        let mut state = lock(&self.state);
        let Some(join_token) = state.join_tokens.get_mut(&token_sha256) else {
            return Ok(None);
        };
        if join_token.used || join_token.expires_at <= now {
            return Ok(None);
        }
        join_token.used = true;
        let pool_id = join_token.pool_id;

        let node_id = NodeId::new();
        let record = NodeRecord {
            node_id,
            pool_id,
            agent_version: hello.agent_version.clone(),
            capabilities: hello.capabilities.clone(),
            capacity: hello.capacity,
            labels: hello.labels.clone(),
            online: false,
            last_heartbeat_at: None,
        };
        state.nodes.insert(
            node_id,
            StoredNode {
                record: record.clone(),
                secret_sha256,
            },
        );
        Ok(Some(record))
    }

    async fn authenticate(
        &self,
        node_id: NodeId,
        secret_sha256: [u8; 32],
        hello: &NodeHello,
    ) -> StoreResult<Option<NodeRecord>> {
        let mut state = lock(&self.state);
        let Some(stored) = state.nodes.get_mut(&node_id) else {
            return Ok(None);
        };
        if stored.secret_sha256 != secret_sha256 {
            return Ok(None);
        }
        stored.record.agent_version = hello.agent_version.clone();
        stored.record.capabilities = hello.capabilities.clone();
        stored.record.capacity = hello.capacity;
        stored.record.labels = hello.labels.clone();
        Ok(Some(stored.record.clone()))
    }

    async fn set_online(&self, node_id: NodeId, online: bool) -> StoreResult<()> {
        if let Some(stored) = lock(&self.state).nodes.get_mut(&node_id) {
            stored.record.online = online;
        }
        Ok(())
    }

    async fn heartbeat(&self, node_id: NodeId, capacity: Capacity) -> StoreResult<()> {
        if let Some(stored) = lock(&self.state).nodes.get_mut(&node_id) {
            stored.record.capacity = capacity;
            stored.record.last_heartbeat_at = Some(OffsetDateTime::now_utc());
        }
        Ok(())
    }

    async fn list(&self) -> StoreResult<Vec<NodeRecord>> {
        let state = lock(&self.state);
        let mut records: Vec<NodeRecord> = state
            .nodes
            .values()
            .map(|stored| stored.record.clone())
            .collect();
        records.sort_by_key(|record| record.node_id);
        Ok(records)
    }
}
