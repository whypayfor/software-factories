//! Pure placement logic for choosing a node for a computer.

use sf_core::{
    compute::{BootSource, ComputerSpec},
    ids::PoolId,
};

use crate::nodes::NodeRecord;

/// Picks the best node for `spec` from `pool`, or `None` when none qualifies.
///
/// A node must be online, in the pool, offer enough isolation and the right
/// architecture, carry every selector label, support disk snapshots when the
/// spec boots from a snapshot, and have enough free capacity. Among qualifying
/// nodes the one with the most free memory wins; ties go to the lower node id.
#[must_use]
pub fn pick_node<'a>(
    spec: &ComputerSpec,
    pool: PoolId,
    nodes: &'a [NodeRecord],
) -> Option<&'a NodeRecord> {
    nodes
        .iter()
        .filter(|node| qualifies(spec, pool, node))
        .max_by(|left, right| {
            left.capacity
                .memory_mib_free
                .cmp(&right.capacity.memory_mib_free)
                .then_with(|| right.node_id.cmp(&left.node_id))
        })
}

fn qualifies(spec: &ComputerSpec, pool: PoolId, node: &NodeRecord) -> bool {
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
        ids::{NodeId, PoolId, SnapshotId},
    };
    use sf_proto::node::Capacity;

    use super::pick_node;
    use crate::nodes::NodeRecord;

    fn base_node(id: NodeId, pool: PoolId) -> NodeRecord {
        NodeRecord {
            node_id: id,
            pool_id: pool,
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
}
