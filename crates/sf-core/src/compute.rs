//! Vocabulary for computers: what one is, what a node can offer, and the
//! states a computer moves through. The `ComputeBackend` trait itself lives in
//! the `sf-compute` crate.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ids::SnapshotId;

/// CPU architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    /// 64-bit x86.
    X86_64,
    /// 64-bit ARM.
    Aarch64,
}

/// How strongly a computer is separated from its host and its neighbours.
/// Ordered weakest to strongest, so `a >= b` means "at least as isolated".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationLevel {
    /// Shared host kernel (namespaces and cgroups only).
    Container,
    /// Syscalls served by a userspace kernel such as gVisor.
    UserspaceKernel,
    /// Hardware-virtualised guest with its own kernel, such as Firecracker.
    MicroVm,
}

/// CPU, memory and disk for one computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resources {
    /// Virtual CPUs.
    pub vcpus: u16,
    /// Memory in MiB.
    pub memory_mib: u32,
    /// Writable disk in GiB.
    pub disk_gib: u32,
}

/// What happens to a computer when its last session ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Retention {
    /// Destroyed when the session that created it ends, or after `ttl_secs`.
    Ephemeral {
        /// Hard upper bound on lifetime, in seconds.
        ttl_secs: u64,
    },
    /// Kept until explicitly destroyed; suspended after `idle_suspend_secs`
    /// without activity.
    Persistent {
        /// Idle time before automatic suspend, in seconds.
        idle_suspend_secs: u64,
    },
}

/// What a computer boots from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BootSource {
    /// A snapshot produced by an environment build or by snapshotting a
    /// computer.
    Snapshot {
        /// The snapshot to restore.
        id: SnapshotId,
    },
    /// An OCI image pinned by digest, converted to a root filesystem on first
    /// use and cached per node.
    Oci {
        /// Image reference, e.g. `ghcr.io/acme/dev`.
        reference: String,
        /// Content digest, e.g. `sha256:…`.
        digest: String,
    },
}

/// Outbound network rules for a computer. All traffic goes through the node's
/// egress proxy, which enforces this and injects credentials.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EgressPolicy {
    /// What to do with destinations that match no rule.
    pub default: EgressDefault,
    /// Hostnames that are allowed; a leading `*.` matches any subdomain.
    #[serde(default)]
    pub allow_hosts: Vec<String>,
    /// Hostnames that are always refused, even when `default` is `Allow`.
    #[serde(default)]
    pub deny_hosts: Vec<String>,
}

/// Fallback egress decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressDefault {
    /// Refuse anything not explicitly allowed.
    #[default]
    Deny,
    /// Allow anything not explicitly denied.
    Allow,
}

/// Everything a backend needs to create one computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputerSpec {
    /// What to boot from.
    pub boot: BootSource,
    /// Size.
    pub resources: Resources,
    /// Lifetime rules.
    pub retention: Retention,
    /// Outbound network rules.
    pub egress: EgressPolicy,
    /// Environment variables visible to processes in the guest. Never put
    /// secrets here; they are injected by the egress proxy.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The scheduler refuses nodes that offer less isolation than this.
    pub min_isolation: IsolationLevel,
    /// Required architecture, or any when `None`.
    pub arch: Option<Arch>,
    /// Labels a node must carry, e.g. `region=eu-west-1`.
    #[serde(default)]
    pub node_selector: BTreeMap<String, String>,
}

/// What a node's backend can do. The scheduler and product features check
/// these flags; nothing matches on backend names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendCapabilities {
    /// Backend name, e.g. `firecracker`, `gvisor`, `fake`.
    pub backend: String,
    /// Isolation every computer on this backend gets.
    pub isolation: IsolationLevel,
    /// Architecture of the host.
    pub arch: Arch,
    /// Can snapshot disk state.
    pub disk_snapshot: bool,
    /// Can snapshot memory, enabling suspend and fast resume.
    pub memory_snapshot: bool,
    /// Can pause vCPUs in place.
    pub pause: bool,
    /// Can start several computers from one snapshot of a running machine.
    pub fork: bool,
    /// Docker (or another container runtime) works inside the guest.
    pub docker_in_guest: bool,
}

/// Lifecycle state of a computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ComputerState {
    /// Waiting for a node to claim it.
    Pending,
    /// Claimed; the node is allocating resources or booting.
    Creating,
    /// Booted and the guest agent is reachable.
    Running,
    /// vCPUs halted, memory still resident.
    Paused,
    /// Memory and disk saved; no host resources held.
    Suspended,
    /// Shut down; only the disk remains.
    Stopped,
    /// Gone for good.
    Destroyed,
    /// Unrecoverable error.
    Failed {
        /// Human-readable cause.
        reason: String,
    },
    /// The process is gone, the disk is intact, and the computer can be started
    /// again.
    Crashed {
        /// Human-readable cause.
        reason: String,
    },
}

/// How to stop a running computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopMode {
    /// Halt vCPUs, keep memory resident. Fastest resume, still holds RAM.
    Pause,
    /// Snapshot memory and disk, then release host resources.
    Suspend,
    /// Clean guest shutdown; only the disk survives.
    Shutdown,
    /// Immediate termination.
    Kill,
}

/// Metadata the scheduler needs to place a restore on a compatible node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotInfo {
    /// Snapshot identity.
    pub id: SnapshotId,
    /// Backend that produced it.
    pub backend: String,
    /// Engine version; memory snapshots restore only on the same version.
    pub engine_version: String,
    /// Architecture it was taken on.
    pub arch: Arch,
    /// Whether it contains memory state (resume) or disk only (cold boot).
    pub has_memory: bool,
    /// Snapshot this one is a diff against, if any.
    pub parent: Option<SnapshotId>,
    /// Total stored size in bytes.
    pub size_bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolation_levels_order_weakest_to_strongest() {
        assert!(IsolationLevel::MicroVm > IsolationLevel::UserspaceKernel);
        assert!(IsolationLevel::UserspaceKernel > IsolationLevel::Container);
    }

    #[test]
    fn computer_state_serializes_with_state_tag() {
        let json = serde_json::to_value(ComputerState::Failed {
            reason: "oom".into(),
        })
        .expect("serializes");
        assert_eq!(
            json,
            serde_json::json!({"state": "failed", "reason": "oom"})
        );
    }

    #[test]
    fn crashed_state_round_trips() {
        let state = ComputerState::Crashed {
            reason: "firecracker exited unexpectedly".into(),
        };
        let json = serde_json::to_value(&state).expect("serializes");
        assert_eq!(
            json,
            serde_json::json!({
                "state": "crashed",
                "reason": "firecracker exited unexpectedly"
            })
        );
        let back: ComputerState = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, state);
    }
}
