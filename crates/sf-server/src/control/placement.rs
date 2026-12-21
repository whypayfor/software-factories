//! Pure placement logic for choosing a node for a computer.

use sf_core::{
    compute::{BootSource, ComputerSpec},
    ids::{PoolId, UserId},
};

use crate::nodes::NodeRecord;

/// A computer creator's personal pool in the computer's organisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersonalPool {
    /// Personal pool identity.
    pub pool_id: PoolId,
    /// Whether the owner prefers this pool over shared capacity.
    pub preferred: bool,
}

/// Inputs for choosing a node for a pending computer.
#[derive(Debug, Clone, Copy)]
pub struct PlacementRequest<'a> {
    /// What the computer needs.
    pub spec: &'a ComputerSpec,
    /// Shared pool the computer belongs to.
    pub pool_id: PoolId,
    /// Person who created the computer, when a person created it.
    pub owner: Option<UserId>,
    /// The creator's personal pool in the computer's organisation.
    pub personal_pool: Option<PersonalPool>,
    /// Whether personal nodes are enabled on the instance.
    pub personal_nodes_enabled: bool,
}

/// Picks the best node for `spec` from `pool`, or `None` when none qualifies.
///
/// A node must be online, in the pool, not be a personal node, offer enough
/// isolation and the right architecture, carry every selector label, support
/// disk snapshots when the spec boots from a snapshot, and have enough free
/// capacity. Among qualifying nodes the one with the most free memory wins;
/// ties go to the lower node id.
#[must_use]
pub fn pick_node<'a>(
    spec: &ComputerSpec,
    pool: PoolId,
    nodes: &'a [NodeRecord],
) -> Option<&'a NodeRecord> {
    pick_in_pool(spec, pool, None, false, nodes)
}

/// Picks the owner's personal node first when allowed, else the shared pool.
///
/// A personal node is chosen only when personal nodes are enabled, the
/// computer has a person owner, the owner's personal pool is preferred, and
/// the node qualifies for the spec. Otherwise the computer is placed in its
/// own pool exactly as [`pick_node`] places it.
#[must_use]
pub fn place_computer<'a>(
    request: &PlacementRequest<'_>,
    nodes: &'a [NodeRecord],
) -> Option<&'a NodeRecord> {
    if request.personal_nodes_enabled
        && let Some(owner) = request.owner
        && let Some(personal) = request.personal_pool
        && personal.preferred
        && let Some(node) = pick_in_pool(
            request.spec,
            personal.pool_id,
            Some(owner),
            request.personal_nodes_enabled,
            nodes,
        )
    {
        return Some(node);
    }
    pick_in_pool(
        request.spec,
        request.pool_id,
        request.owner,
        request.personal_nodes_enabled,
        nodes,
    )
}

fn pick_in_pool<'a>(
    spec: &ComputerSpec,
    pool: PoolId,
    owner: Option<UserId>,
    personal_nodes_enabled: bool,
    nodes: &'a [NodeRecord],
) -> Option<&'a NodeRecord> {
    nodes
        .iter()
        .filter(|node| qualifies(spec, pool, owner, personal_nodes_enabled, node))
        .max_by(|left, right| {
            left.capacity
                .memory_mib_free
                .cmp(&right.capacity.memory_mib_free)
                .then_with(|| right.node_id.cmp(&left.node_id))
        })
}

fn qualifies(
    spec: &ComputerSpec,
    pool: PoolId,
    owner: Option<UserId>,
    personal_nodes_enabled: bool,
    node: &NodeRecord,
) -> bool {
    if let Some(pool_owner) = node.owner_user_id
        && (!personal_nodes_enabled || owner != Some(pool_owner))
    {
        return false;
    }
    node.online
        && node.pool_id == pool
        && node.capabilities.isolation >= spec.min_isolation
        && spec.arch.is_none_or(|arch| node.capabilities.arch == arch)
        && spec
            .node_selector
            .iter()
            .all(|(key, value)| node.labels.get(key) == Some(value))
        && (!matches!(&spec.boot, BootSource::Snapshot { .. }) || node.capabilities.disk_snapshot)
        && node.capacity.vcpus_free >= u32::from(spec.resources.vcpus)
        && node.capacity.memory_mib_free >= u64::from(spec.resources.memory_mib)
        && node.capacity.disk_gib_free >= u64::from(spec.resources.disk_gib)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sf_core::{
        compute::{
            Arch, BackendCapabilities, BootSource, ComputerSpec, EgressPolicy, IsolationLevel,
            Resources, Retention,
        },
        ids::{NodeId, PoolId, SnapshotId, UserId},
    };
    use sf_proto::node::Capacity;

    use super::{PersonalPool, PlacementRequest, pick_node, place_computer};
    use crate::nodes::NodeRecord;

    fn base_node(id: NodeId, pool: PoolId) -> NodeRecord {
        NodeRecord {
            node_id: id,
            pool_id: pool,
            owner_user_id: None,
            agent_version: "0.1.0".to_owned(),
            capabilities: BackendCapabilities {
                backend: "fake".to_owned(),
                isolation: IsolationLevel::MicroVm,
                arch: Arch::X86_64,
                disk_snapshot: true,
                memory_snapshot: true,
                pause: true,
                fork: false,
                docker_in_guest: false,
            },
            capacity: Capacity {
                vcpus_total: 8,
                vcpus_free: 8,
                memory_mib_total: 16384,
                memory_mib_free: 8192,
                disk_gib_total: 100,
                disk_gib_free: 80,
            },
            labels: BTreeMap::from([("region".to_owned(), "eu-west-1".to_owned())]),
            online: true,
            last_heartbeat_at: None,
        }
    }

    fn base_spec() -> ComputerSpec {
        ComputerSpec {
            boot: BootSource::Oci {
                reference: "ghcr.io/acme/dev".to_owned(),
                digest: "sha256:abc".to_owned(),
            },
            resources: Resources {
                vcpus: 2,
                memory_mib: 1024,
                disk_gib: 10,
            },
            retention: Retention::Ephemeral { ttl_secs: 3600 },
            egress: EgressPolicy::default(),
            env: BTreeMap::new(),
            min_isolation: IsolationLevel::MicroVm,
            arch: Some(Arch::X86_64),
            node_selector: BTreeMap::from([("region".to_owned(), "eu-west-1".to_owned())]),
        }
    }

    #[test]
    fn qualifying_node_is_picked() {
        let pool = PoolId::new();
        let node = base_node(NodeId::new(), pool);
        let picked = pick_node(&base_spec(), pool, std::slice::from_ref(&node));
        assert_eq!(picked, Some(&node));
    }

    #[test]
    fn offline_node_is_not_picked() {
        let pool = PoolId::new();
        let mut node = base_node(NodeId::new(), pool);
        node.online = false;
        assert_eq!(pick_node(&base_spec(), pool, &[node]), None);
    }

    #[test]
    fn node_in_another_pool_is_not_picked() {
        let pool = PoolId::new();
        let node = base_node(NodeId::new(), PoolId::new());
        assert_eq!(pick_node(&base_spec(), pool, &[node]), None);
    }

    #[test]
    fn node_with_less_isolation_is_not_picked() {
        let pool = PoolId::new();
        let mut node = base_node(NodeId::new(), pool);
        node.capabilities.isolation = IsolationLevel::Container;
        assert_eq!(pick_node(&base_spec(), pool, &[node]), None);
    }

    #[test]
    fn node_with_wrong_arch_is_not_picked() {
        let pool = PoolId::new();
        let mut node = base_node(NodeId::new(), pool);
        node.capabilities.arch = Arch::Aarch64;
        assert_eq!(pick_node(&base_spec(), pool, &[node.clone()]), None);

        let mut any_arch = base_spec();
        any_arch.arch = None;
        assert_eq!(pick_node(&any_arch, pool, &[node.clone()]), Some(&node));
    }

    #[test]
    fn node_without_matching_label_is_not_picked() {
        let pool = PoolId::new();
        let node = base_node(NodeId::new(), pool);
        let mut missing = base_spec();
        missing
            .node_selector
            .insert("zone".to_owned(), "a".to_owned());
        assert_eq!(pick_node(&missing, pool, std::slice::from_ref(&node)), None);

        let mut different = base_spec();
        different
            .node_selector
            .insert("region".to_owned(), "us-east-1".to_owned());
        assert_eq!(
            pick_node(&different, pool, std::slice::from_ref(&node)),
            None
        );
    }

    #[test]
    fn snapshot_boot_requires_disk_snapshot_capability() {
        let pool = PoolId::new();
        let mut node = base_node(NodeId::new(), pool);
        node.capabilities.disk_snapshot = false;

        let mut snapshot_spec = base_spec();
        snapshot_spec.boot = BootSource::Snapshot {
            id: SnapshotId::new(),
        };
        assert_eq!(
            pick_node(&snapshot_spec, pool, std::slice::from_ref(&node)),
            None
        );
        assert_eq!(
            pick_node(&base_spec(), pool, std::slice::from_ref(&node)),
            Some(&node)
        );
    }

    #[test]
    fn node_without_enough_free_capacity_is_not_picked() {
        let pool = PoolId::new();
        let spec = base_spec();

        let mut low_vcpus = base_node(NodeId::new(), pool);
        low_vcpus.capacity.vcpus_free = 1;
        assert_eq!(pick_node(&spec, pool, &[low_vcpus]), None);

        let mut low_memory = base_node(NodeId::new(), pool);
        low_memory.capacity.memory_mib_free = 512;
        assert_eq!(pick_node(&spec, pool, &[low_memory]), None);

        let mut low_disk = base_node(NodeId::new(), pool);
        low_disk.capacity.disk_gib_free = 5;
        assert_eq!(pick_node(&spec, pool, &[low_disk]), None);
    }

    #[test]
    fn node_with_most_free_memory_wins() {
        let pool = PoolId::new();
        let mut small = base_node(NodeId::new(), pool);
        small.capacity.memory_mib_free = 8192;
        let mut large = base_node(NodeId::new(), pool);
        large.capacity.memory_mib_free = 16384;

        let nodes = [small, large.clone()];
        let picked = pick_node(&base_spec(), pool, &nodes);
        assert_eq!(picked, Some(&large));
    }

    #[test]
    fn ties_break_on_lower_node_id() {
        let pool = PoolId::new();
        let first_id = NodeId::new();
        let second_id = NodeId::new();
        let lower = first_id.min(second_id);
        let first = base_node(first_id, pool);
        let second = base_node(second_id, pool);

        let nodes = [second.clone(), first.clone()];
        let picked = pick_node(&base_spec(), pool, &nodes);
        assert_eq!(picked.map(|node| node.node_id), Some(lower));

        let nodes = [first, second];
        let picked = pick_node(&base_spec(), pool, &nodes);
        assert_eq!(picked.map(|node| node.node_id), Some(lower));
    }

    #[test]
    fn no_nodes_returns_none() {
        assert_eq!(pick_node(&base_spec(), PoolId::new(), &[]), None);
    }

    fn personal_node(id: NodeId, pool: PoolId, owner: UserId) -> NodeRecord {
        let mut node = base_node(id, pool);
        node.owner_user_id = Some(owner);
        node
    }

    fn request<'a>(
        spec: &'a ComputerSpec,
        pool: PoolId,
        owner: Option<UserId>,
        personal_pool: Option<PersonalPool>,
        personal_nodes_enabled: bool,
    ) -> PlacementRequest<'a> {
        PlacementRequest {
            spec,
            pool_id: pool,
            owner,
            personal_pool,
            personal_nodes_enabled,
        }
    }

    #[test]
    fn owners_online_personal_node_is_preferred_over_shared_node() {
        let spec = base_spec();
        let shared_pool = PoolId::new();
        let personal_pool = PoolId::new();
        let owner = UserId::new();
        let shared = base_node(NodeId::new(), shared_pool);
        let mut personal = personal_node(NodeId::new(), personal_pool, owner);
        personal.capacity.memory_mib_free = 4096;
        let nodes = [shared, personal.clone()];
        let placed = place_computer(
            &request(
                &spec,
                shared_pool,
                Some(owner),
                Some(PersonalPool {
                    pool_id: personal_pool,
                    preferred: true,
                }),
                true,
            ),
            &nodes,
        );
        assert_eq!(placed, Some(&personal));
    }

    #[test]
    fn personal_node_falls_back_to_shared_pool_when_unfit() {
        let spec = base_spec();
        let shared_pool = PoolId::new();
        let personal_pool = PoolId::new();
        let owner = UserId::new();
        let shared = base_node(NodeId::new(), shared_pool);

        let mut offline = personal_node(NodeId::new(), personal_pool, owner);
        offline.online = false;
        let mut full = personal_node(NodeId::new(), personal_pool, owner);
        full.capacity.memory_mib_free = 512;
        let mut weak = personal_node(NodeId::new(), personal_pool, owner);
        weak.capabilities.isolation = IsolationLevel::Container;
        let mut wrong_arch = personal_node(NodeId::new(), personal_pool, owner);
        wrong_arch.capabilities.arch = Arch::Aarch64;

        for node in [offline, full, weak, wrong_arch] {
            let nodes = [shared.clone(), node];
            let placed = place_computer(
                &request(
                    &spec,
                    shared_pool,
                    Some(owner),
                    Some(PersonalPool {
                        pool_id: personal_pool,
                        preferred: true,
                    }),
                    true,
                ),
                &nodes,
            );
            assert_eq!(placed, Some(&shared));
        }
    }

    #[test]
    fn personal_node_is_skipped_when_preferred_is_false_or_switch_is_off() {
        let spec = base_spec();
        let shared_pool = PoolId::new();
        let personal_pool = PoolId::new();
        let owner = UserId::new();
        let shared = base_node(NodeId::new(), shared_pool);
        let personal = personal_node(NodeId::new(), personal_pool, owner);
        let nodes = [shared.clone(), personal];

        let not_preferred = place_computer(
            &request(
                &spec,
                shared_pool,
                Some(owner),
                Some(PersonalPool {
                    pool_id: personal_pool,
                    preferred: false,
                }),
                true,
            ),
            &nodes,
        );
        assert_eq!(not_preferred, Some(&shared));

        let disabled = place_computer(
            &request(
                &spec,
                shared_pool,
                Some(owner),
                Some(PersonalPool {
                    pool_id: personal_pool,
                    preferred: true,
                }),
                false,
            ),
            &nodes,
        );
        assert_eq!(disabled, Some(&shared));
    }

    #[test]
    fn personal_node_is_never_used_for_another_user_or_no_user() {
        let spec = base_spec();
        let shared_pool = PoolId::new();
        let personal_pool = PoolId::new();
        let owner = UserId::new();
        let other = UserId::new();
        let personal = personal_node(NodeId::new(), personal_pool, owner);
        let nodes = [personal];

        let other_user = place_computer(
            &request(
                &spec,
                shared_pool,
                Some(other),
                Some(PersonalPool {
                    pool_id: personal_pool,
                    preferred: true,
                }),
                true,
            ),
            &nodes,
        );
        assert_eq!(other_user, None);

        let no_user = place_computer(
            &request(
                &spec,
                shared_pool,
                None,
                Some(PersonalPool {
                    pool_id: personal_pool,
                    preferred: true,
                }),
                true,
            ),
            &nodes,
        );
        assert_eq!(no_user, None);

        let own_pool_for_other = place_computer(
            &request(&spec, personal_pool, Some(other), None, true),
            &nodes,
        );
        assert_eq!(own_pool_for_other, None);
    }

    #[test]
    fn pick_node_never_picks_a_personal_node() {
        let pool = PoolId::new();
        let node = personal_node(NodeId::new(), pool, UserId::new());
        assert_eq!(pick_node(&base_spec(), pool, &[node]), None);
    }
}
