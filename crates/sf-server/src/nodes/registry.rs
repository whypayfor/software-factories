//! Node registration storage.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use async_trait::async_trait;
use serde::Serialize;
use sf_core::{
    compute::BackendCapabilities,
    ids::{NodeId, PoolId, UserId},
    store::StoreResult,
};
use sf_proto::node::Capacity;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

/// Connection status of a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    /// A node link is connected.
    Online,
    /// No node link is connected.
    Offline,
    /// The node is online but should not receive new computers.
    Draining,
}

impl NodeStatus {
    /// Parses the stored status name.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "online" => Some(Self::Online),
            "offline" => Some(Self::Offline),
            "draining" => Some(Self::Draining),
            _ => None,
        }
    }
}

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
    /// Owner of the node's personal pool, when it is a personal node.
    pub owner_user_id: Option<UserId>,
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

    /// Returns whether personal nodes are enabled on this instance.
    async fn personal_nodes_enabled(&self) -> StoreResult<bool> {
        Ok(true)
    }

    /// Returns whether `token` is a valid join token for a personal pool.
    async fn join_token_is_personal(&self, _token: &str) -> StoreResult<bool> {
        Ok(false)
    }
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

struct RegistryState {
    join_tokens: HashMap<[u8; 32], JoinToken>,
    nodes: HashMap<NodeId, StoredNode>,
    personal_nodes_enabled: bool,
}

impl Default for RegistryState {
    fn default() -> Self {
        Self {
            join_tokens: HashMap::new(),
            nodes: HashMap::new(),
            personal_nodes_enabled: true,
        }
    }
}

struct JoinToken {
    pool_id: PoolId,
    owner_user_id: Option<UserId>,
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
    /// Adds a one-time join token for a shared pool.
    pub fn add_join_token(&self, token: &str, pool: PoolId, expires_at: OffsetDateTime) {
        let token_sha256 = sha256_bytes(token);
        lock(&self.state).join_tokens.insert(
            token_sha256,
            JoinToken {
                pool_id: pool,
                owner_user_id: None,
                expires_at,
                used: false,
            },
        );
    }

    /// Adds a one-time join token for `owner`'s personal pool.
    pub fn add_personal_join_token(
        &self,
        token: &str,
        pool: PoolId,
        owner: UserId,
        expires_at: OffsetDateTime,
    ) {
        let token_sha256 = sha256_bytes(token);
        lock(&self.state).join_tokens.insert(
            token_sha256,
            JoinToken {
                pool_id: pool,
                owner_user_id: Some(owner),
                expires_at,
                used: false,
            },
        );
    }

    /// Sets whether personal nodes may register and connect.
    pub fn set_personal_nodes_enabled(&self, enabled: bool) {
        lock(&self.state).personal_nodes_enabled = enabled;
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
        let personal_enabled = state.personal_nodes_enabled;
        let Some(join_token) = state.join_tokens.get_mut(&token_sha256) else {
            return Ok(None);
        };
        if join_token.used || join_token.expires_at <= now {
            return Ok(None);
        }
        if join_token.owner_user_id.is_some() && !personal_enabled {
            return Ok(None);
        }
        join_token.used = true;
        let pool_id = join_token.pool_id;
        let owner_user_id = join_token.owner_user_id;

        let node_id = NodeId::new();
        let record = NodeRecord {
            node_id,
            pool_id,
            owner_user_id,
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

    async fn personal_nodes_enabled(&self) -> StoreResult<bool> {
        Ok(lock(&self.state).personal_nodes_enabled)
    }

    async fn join_token_is_personal(&self, token: &str) -> StoreResult<bool> {
        let token_sha256 = sha256_bytes(token);
        let now = OffsetDateTime::now_utc();
        let state = lock(&self.state);
        Ok(state
            .join_tokens
            .get(&token_sha256)
            .is_some_and(|join_token| {
                !join_token.used
                    && join_token.expires_at > now
                    && join_token.owner_user_id.is_some()
            }))
    }
}
