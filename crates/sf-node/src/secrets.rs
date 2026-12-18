//! Secret injection rules held in memory by the node agent.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use sf_core::ids::ComputerId;
use sf_proto::node::{SecretRule, SecretUse};

use crate::egress::host_matches;

/// How long a computer's secret uses wait before they are reported.
pub const REPORT_INTERVAL: Duration = Duration::from_secs(5);

static DEFAULT_SECRET_STORE: LazyLock<Arc<SecretStore>> =
    LazyLock::new(|| Arc::new(SecretStore::new()));

/// Returns the secret store shared by the node link and the egress proxy.
pub fn default_secret_store() -> Arc<SecretStore> {
    Arc::clone(&DEFAULT_SECRET_STORE)
}

/// Returns the first rule in `rules` whose hosts match `host`.
///
/// Stores keep rules sorted by name, so when several rules match one host the
/// first by name order wins and the others are not sent.
pub(crate) fn first_matching_rule<'a>(
    rules: &'a [SecretRule],
    host: &str,
) -> Option<&'a SecretRule> {
    rules
        .iter()
        .find(|rule| rule.hosts.iter().any(|pattern| host_matches(pattern, host)))
}

/// Stores each computer's secret injection rules and unreported uses in memory.
pub struct SecretStore {
    computers: Mutex<HashMap<ComputerId, ComputerSecrets>>,
}

struct ComputerSecrets {
    rules: Vec<SecretRule>,
    uses: BTreeMap<(String, String), u64>,
    last_report: Instant,
}

impl Default for SecretStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretStore {
    /// Creates an empty secret store.
    pub fn new() -> Self {
        Self {
            computers: Mutex::new(HashMap::new()),
        }
    }

    /// Replaces the rules for `computer`, keeping them only in memory.
    pub(crate) fn set_rules(&self, computer: ComputerId, mut rules: Vec<SecretRule>) {
        rules.sort_by(|left, right| left.name.cmp(&right.name));
        let mut computers = self
            .computers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = computers
            .entry(computer)
            .or_insert_with(|| ComputerSecrets {
                rules: Vec::new(),
                uses: BTreeMap::new(),
                last_report: Instant::now(),
            });
        entry.rules = rules;
    }

    /// Returns the rules for `computer` in name order.
    #[cfg(test)]
    pub(crate) fn rules(&self, computer: ComputerId) -> Vec<SecretRule> {
        self.computers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&computer)
            .map(|entry| entry.rules.clone())
            .unwrap_or_default()
    }

    /// Returns the first rule by name order that matches `host` for `computer`.
    pub(crate) fn matching_rule(&self, computer: ComputerId, host: &str) -> Option<SecretRule> {
        let computers = self
            .computers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = computers.get(&computer)?;
        first_matching_rule(&entry.rules, host).cloned()
    }

    /// Records that one request to `host` carried `name`.
    pub(crate) fn record_use(&self, computer: ComputerId, name: &str, host: &str) {
        let mut computers = self
            .computers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = computers.get_mut(&computer) else {
            return;
        };
        let count = entry
            .uses
            .entry((name.to_owned(), host.to_owned()))
            .or_insert(0);
        *count = count.saturating_add(1);
    }

    /// Takes every recorded use for matching computers, regardless of the report interval.
    pub(crate) fn take_uses_matching(
        &self,
        mut include: impl FnMut(ComputerId) -> bool,
    ) -> Vec<(ComputerId, Vec<SecretUse>)> {
        let mut computers = self
            .computers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut selected = Vec::new();
        let now = Instant::now();
        for (computer, entry) in computers.iter_mut() {
            if entry.uses.is_empty() || !include(*computer) {
                continue;
            }
            entry.last_report = now;
            selected.push((*computer, drain_uses(&mut entry.uses)));
        }
        selected.sort_by_key(|(computer, _)| *computer);
        selected
    }

    /// Takes every use for `computer` that is due at `now`.
    pub(crate) fn take_due_uses(&self, now: Instant) -> Vec<(ComputerId, Vec<SecretUse>)> {
        let mut computers = self
            .computers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut due = Vec::new();
        for (computer, entry) in computers.iter_mut() {
            if entry.uses.is_empty()
                || now.saturating_duration_since(entry.last_report) < REPORT_INTERVAL
            {
                continue;
            }
            entry.last_report = now;
            due.push((*computer, drain_uses(&mut entry.uses)));
        }
        due.sort_by_key(|(computer, _)| *computer);
        due
    }

    /// Returns whether `computer` has an entry in the store.
    #[cfg(test)]
    pub(crate) fn contains(&self, computer: ComputerId) -> bool {
        self.computers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&computer)
    }

    /// Removes `computer` and returns all remaining uses for its final report.
    pub(crate) fn remove(&self, computer: ComputerId) -> Vec<SecretUse> {
        let mut computers = self
            .computers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(mut entry) = computers.remove(&computer) else {
            return Vec::new();
        };
        drain_uses(&mut entry.uses)
    }
}

fn drain_uses(uses: &mut BTreeMap<(String, String), u64>) -> Vec<SecretUse> {
    std::mem::take(uses)
        .into_iter()
        .map(|((name, host), count)| SecretUse { name, host, count })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sf_proto::node::SecretInjection;

    fn rule(name: &str, host: &str, value: &str) -> SecretRule {
        SecretRule {
            name: name.to_owned(),
            hosts: vec![host.to_owned()],
            inject: SecretInjection::Header {
                header: "authorization".to_owned(),
                prefix: "Bearer ".to_owned(),
            },
            value: value.to_owned(),
        }
    }

    #[test]
    fn first_matching_rule_wins_by_name_order() {
        let store = SecretStore::new();
        let computer = ComputerId::new();
        store.set_rules(
            computer,
            vec![
                rule("zeta", "*.example.com", "z"),
                rule("alpha", "api.example.com", "a"),
            ],
        );
        let chosen = store
            .matching_rule(computer, "api.example.com")
            .expect("rule matches");
        assert_eq!(chosen.name, "alpha");
        assert_eq!(chosen.value, "a");
    }

    #[test]
    fn set_rules_replaces_existing_rules_and_empty_list_clears_them() {
        let store = SecretStore::new();
        let computer = ComputerId::new();
        store.set_rules(computer, vec![rule("one", "one.test", "v")]);
        store.set_rules(computer, vec![rule("two", "two.test", "v")]);
        assert!(store.matching_rule(computer, "one.test").is_none());
        assert_eq!(
            store
                .matching_rule(computer, "two.test")
                .expect("replacement matches")
                .name,
            "two"
        );
        store.set_rules(computer, Vec::new());
        assert!(store.matching_rule(computer, "two.test").is_none());
    }

    #[test]
    fn uses_are_counted_per_secret_and_host_and_drained() {
        let store = SecretStore::new();
        let computer = ComputerId::new();
        store.set_rules(computer, vec![rule("token", "api.example.com", "v")]);
        store.record_use(computer, "token", "api.example.com");
        store.record_use(computer, "token", "api.example.com");
        store.record_use(computer, "token", "other.example.com");
        let uses = store.remove(computer);
        assert_eq!(
            uses,
            vec![
                SecretUse {
                    name: "token".to_owned(),
                    host: "api.example.com".to_owned(),
                    count: 2,
                },
                SecretUse {
                    name: "token".to_owned(),
                    host: "other.example.com".to_owned(),
                    count: 1,
                },
            ]
        );
        assert!(store.matching_rule(computer, "api.example.com").is_none());
        assert!(store.remove(computer).is_empty());
    }

    #[test]
    fn due_uses_wait_for_the_report_interval() {
        let store = SecretStore::new();
        let computer = ComputerId::new();
        store.set_rules(computer, vec![rule("token", "api.example.com", "v")]);
        store.record_use(computer, "token", "api.example.com");
        let start = Instant::now();
        assert!(store.take_due_uses(start).is_empty());
        let due = store.take_due_uses(start + REPORT_INTERVAL);
        assert_eq!(
            due,
            vec![(
                computer,
                vec![SecretUse {
                    name: "token".to_owned(),
                    host: "api.example.com".to_owned(),
                    count: 1,
                }]
            )]
        );
        assert!(store.take_due_uses(start + REPORT_INTERVAL).is_empty());
    }
}
