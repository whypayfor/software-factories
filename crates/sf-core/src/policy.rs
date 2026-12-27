//! Agent policy: what an agent may use and do.
//!
//! One optional [`Policy`] document exists per level (instance, org, project,
//! session). They are merged top-down with [`Policy::narrow`]; a lower level
//! can only tighten what it inherits. The merged result is frozen on the
//! session when it starts.

use serde::{Deserialize, Serialize};

use crate::{
    compute::{EgressDefault, EgressPolicy, IsolationLevel, Resources},
    protected_paths::ProtectedPaths,
};

/// A decision for an action that has side effects outside the sandbox.
/// Ordered loosest to strictest, so merging takes the maximum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Proceed without asking.
    Allow,
    /// Pause the session and ask a human.
    #[default]
    Ask,
    /// Refuse.
    Deny,
}

/// The boundary actions that can require approval. Commands run inside the
/// agent's own computer are never gated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BoundaryRules {
    /// Pushing commits or opening pull requests.
    pub git_push: Decision,
    /// Non-read HTTP requests to hosts where the proxy injects a credential.
    pub credentialed_write: Decision,
    /// Calling an MCP tool that is not marked read-only.
    pub mcp_write: Decision,
}

impl BoundaryRules {
    fn narrow(self, child: Self) -> Self {
        Self {
            git_push: self.git_push.max(child.git_push),
            credentialed_write: self.credentialed_write.max(child.credentialed_write),
            mcp_write: self.mcp_write.max(child.mcp_write),
        }
    }
}

/// Agent policy at one level. `None` fields inherit from the parent.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Policy {
    /// Model ids agents may use, as `provider/model`. `None` means no
    /// restriction at this level.
    #[serde(default)]
    pub allowed_models: Option<Vec<String>>,
    /// ACP agents that may be launched, e.g. `opencode`. `None` means no
    /// restriction at this level.
    #[serde(default)]
    pub allowed_agents: Option<Vec<String>>,
    /// Outbound network rules.
    #[serde(default)]
    pub egress: Option<EgressPolicy>,
    /// Approval rules for boundary actions.
    #[serde(default)]
    pub boundary: Option<BoundaryRules>,
    /// Largest computer a session may request.
    #[serde(default)]
    pub max_resources: Option<Resources>,
    /// Weakest isolation a session may run on.
    #[serde(default)]
    pub min_isolation: Option<IsolationLevel>,
    /// Spend cap per session, in micro-dollars.
    #[serde(default)]
    pub max_session_cost_micros: Option<u64>,
    /// Files an agent's pull request may not change without a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_paths: Option<ProtectedPaths>,
}

fn intersect(parent: Option<Vec<String>>, child: Option<Vec<String>>) -> Option<Vec<String>> {
    match (parent, child) {
        (Some(p), Some(c)) => Some(p.into_iter().filter(|m| c.contains(m)).collect()),
        (p, c) => p.or(c),
    }
}

fn min_opt<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Narrows two egress policies: both allowlists intersect, and a single allowlist wins.
fn narrow_egress(parent: EgressPolicy, child: EgressPolicy) -> EgressPolicy {
    let mut deny_hosts = parent.deny_hosts;
    for host in child.deny_hosts {
        if !deny_hosts.contains(&host) {
            deny_hosts.push(host);
        }
    }
    match (parent.default, child.default) {
        (EgressDefault::Deny, EgressDefault::Deny) => EgressPolicy {
            default: EgressDefault::Deny,
            allow_hosts: parent
                .allow_hosts
                .into_iter()
                .filter(|h| child.allow_hosts.contains(h))
                .collect(),
            deny_hosts,
        },
        (EgressDefault::Deny, EgressDefault::Allow) => EgressPolicy {
            default: EgressDefault::Deny,
            allow_hosts: parent.allow_hosts,
            deny_hosts,
        },
        (EgressDefault::Allow, EgressDefault::Deny) => EgressPolicy {
            default: EgressDefault::Deny,
            allow_hosts: child.allow_hosts,
            deny_hosts,
        },
        (EgressDefault::Allow, EgressDefault::Allow) => EgressPolicy {
            default: EgressDefault::Allow,
            allow_hosts: Vec::new(),
            deny_hosts,
        },
    }
}

impl Policy {
    /// Merges a lower-level policy into this one. The result is never looser
    /// than `self` in any field.
    #[must_use]
    pub fn narrow(self, child: Self) -> Self {
        Self {
            allowed_models: intersect(self.allowed_models, child.allowed_models),
            allowed_agents: intersect(self.allowed_agents, child.allowed_agents),
            egress: match (self.egress, child.egress) {
                (Some(p), Some(c)) => Some(narrow_egress(p, c)),
                (p, c) => p.or(c),
            },
            boundary: match (self.boundary, child.boundary) {
                (Some(p), Some(c)) => Some(p.narrow(c)),
                (p, c) => p.or(c),
            },
            max_resources: match (self.max_resources, child.max_resources) {
                (Some(p), Some(c)) => Some(Resources {
                    vcpus: p.vcpus.min(c.vcpus),
                    memory_mib: p.memory_mib.min(c.memory_mib),
                    disk_gib: p.disk_gib.min(c.disk_gib),
                }),
                (p, c) => p.or(c),
            },
            min_isolation: match (self.min_isolation, child.min_isolation) {
                (Some(p), Some(c)) => Some(p.max(c)),
                (p, c) => p.or(c),
            },
            max_session_cost_micros: min_opt(
                self.max_session_cost_micros,
                child.max_session_cost_micros,
            ),
            protected_paths: match (self.protected_paths, child.protected_paths) {
                (Some(p), Some(c)) => Some(p.narrow(c)),
                (p, c) => p.or(c),
            },
        }
    }

    /// Merges policies from the outermost level to the innermost.
    #[must_use]
    pub fn resolve(levels: impl IntoIterator<Item = Self>) -> Self {
        levels.into_iter().fold(Self::default(), Self::narrow)
    }

    /// Whether `model` (as `provider/model`) may be used.
    #[must_use]
    pub fn allows_model(&self, model: &str) -> bool {
        self.allowed_models
            .as_ref()
            .is_none_or(|list| list.iter().any(|m| m == model))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models(list: &[&str]) -> Option<Vec<String>> {
        Some(list.iter().map(|s| (*s).to_owned()).collect())
    }

    #[test]
    fn child_cannot_add_models_the_parent_did_not_allow() {
        let org = Policy {
            allowed_models: models(&["a/x", "a/y"]),
            ..Policy::default()
        };
        let project = Policy {
            allowed_models: models(&["a/y", "b/z"]),
            ..Policy::default()
        };
        let merged = org.narrow(project);
        assert_eq!(merged.allowed_models, models(&["a/y"]));
        assert!(merged.allows_model("a/y"));
        assert!(!merged.allows_model("b/z"));
    }

    #[test]
    fn unset_child_field_inherits_parent() {
        let org = Policy {
            max_session_cost_micros: Some(5_000_000),
            ..Policy::default()
        };
        let merged = org.narrow(Policy::default());
        assert_eq!(merged.max_session_cost_micros, Some(5_000_000));
    }

    #[test]
    fn stricter_decision_and_isolation_win_in_either_order() {
        let strict = Policy {
            boundary: Some(BoundaryRules {
                git_push: Decision::Deny,
                ..BoundaryRules::default()
            }),
            min_isolation: Some(IsolationLevel::MicroVm),
            ..Policy::default()
        };
        let loose = Policy {
            boundary: Some(BoundaryRules {
                git_push: Decision::Allow,
                credentialed_write: Decision::Allow,
                mcp_write: Decision::Allow,
            }),
            min_isolation: Some(IsolationLevel::Container),
            ..Policy::default()
        };
        for merged in [strict.clone().narrow(loose.clone()), loose.narrow(strict)] {
            let boundary = merged.boundary.expect("set by both");
            assert_eq!(boundary.git_push, Decision::Deny);
            assert_eq!(boundary.credentialed_write, Decision::Ask);
            assert_eq!(merged.min_isolation, Some(IsolationLevel::MicroVm));
        }
    }

    #[test]
    fn child_open_egress_cannot_widen_parent_allowlist() {
        let org = Policy {
            egress: Some(EgressPolicy {
                default: EgressDefault::Deny,
                allow_hosts: vec!["github.com".into()],
                deny_hosts: vec![],
            }),
            ..Policy::default()
        };
        let project = Policy {
            egress: Some(EgressPolicy {
                default: EgressDefault::Allow,
                allow_hosts: vec![],
                deny_hosts: vec!["evil.example".into()],
            }),
            ..Policy::default()
        };
        let egress = org.narrow(project).egress.expect("set by both");
        assert_eq!(egress.default, EgressDefault::Deny);
        assert_eq!(egress.allow_hosts, vec!["github.com".to_owned()]);
        assert_eq!(egress.deny_hosts, vec!["evil.example".to_owned()]);
    }
}
