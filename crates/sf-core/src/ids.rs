//! Typed identifiers.
//!
//! Every id is a UUIDv7 (time-ordered) wrapped in its own type, so a
//! `SessionId` can never be passed where a `ComputerId` is expected. On the
//! wire and in logs an id is a prefixed string such as `ses_0193e5c2…`; in
//! Postgres it is a plain `uuid` column.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// Error returned when a string is not a valid id of the expected type.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {expected} id: {input:?}")]
pub struct ParseIdError {
    /// Prefix that was expected, e.g. `ses`.
    pub expected: &'static str,
    /// The rejected input.
    pub input: String,
}

macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident, $prefix:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Uuid);

        impl $name {
            /// Prefix used in the string form.
            pub const PREFIX: &'static str = $prefix;

            /// Generates a new time-ordered id.
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            /// Wraps a raw UUID, e.g. one read from the database.
            #[must_use]
            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            /// Returns the raw UUID, e.g. to bind as a query parameter.
            #[must_use]
            pub const fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}_{}", $prefix, self.0.simple())
            }
        }

        impl FromStr for $name {
            type Err = ParseIdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                let err = || ParseIdError { expected: $prefix, input: s.to_owned() };
                let rest = s
                    .strip_prefix($prefix)
                    .and_then(|r| r.strip_prefix('_'))
                    .ok_or_else(err)?;
                Uuid::try_parse(rest).map(Self).map_err(|_| err())
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

define_id!(
    /// A tenant: the billing and policy boundary.
    OrgId, "org"
);
define_id!(
    /// A project inside an org; owns environments, secrets and sessions.
    ProjectId, "prj"
);
define_id!(
    /// A human account. One user can be a member of many orgs.
    UserId, "usr"
);
define_id!(
    /// A group of members inside an org, used for role bindings and budgets.
    TeamId, "team"
);
define_id!(
    /// A non-human principal inside an org.
    ServiceAccountId, "sa"
);
define_id!(
    /// An API key belonging to a user or service account.
    ApiKeyId, "key"
);
define_id!(
    /// A configured model provider credential (BYOK or platform-owned).
    ProviderId, "prov"
);
define_id!(
    /// A named group of nodes that computers can be scheduled onto.
    PoolId, "pool"
);
define_id!(
    /// One registered host running the node agent.
    NodeId, "node"
);
define_id!(
    /// An environment definition (base + setup script).
    EnvironmentId, "env"
);
define_id!(
    /// An immutable snapshot of a computer or of an environment build.
    SnapshotId, "snap"
);
define_id!(
    /// A computer: one sandbox (microVM or lower-isolation equivalent).
    ComputerId, "cmp"
);
define_id!(
    /// A session: one agent conversation attached to a computer.
    SessionId, "ses"
);
define_id!(
    /// A run: one prompt turn inside a session.
    RunId, "run"
);
define_id!(
    /// A file, diff, PR link or other output produced by a session.
    ArtifactId, "art"
);
define_id!(
    /// A stored secret.
    SecretId, "sec"
);
define_id!(
    /// A pending or resolved approval request.
    ApprovalId, "apr"
);
define_id!(
    /// A background job in the job queue.
    JobId, "job"
);
define_id!(
    /// A budget node in the budget tree.
    BudgetId, "bud"
);
define_id!(
    /// A goal: shared outcome-level work with tasks and agents.
    GoalId, "goal"
);
define_id!(
    /// A task on a goal board.
    GoalTaskId, "gtask"
);
define_id!(
    /// One run of a goal, opened by a delivered firing.
    GoalRunId, "grun"
);
define_id!(
    /// An immutable object holding one version of a goal file.
    GoalFileObjectId, "gfo"
);
define_id!(
    /// One in-progress upload of a goal file.
    GoalUploadId, "gup"
);
define_id!(
    /// A pull request on a goal board.
    PullRequestId, "gpr"
);
define_id!(
    /// A stored agent memory.
    MemoryId, "mem"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_then_parse_round_trips() {
        let id = SessionId::new();
        let parsed: SessionId = id.to_string().parse().expect("own output parses");
        assert_eq!(id, parsed);
        assert!(id.to_string().starts_with("ses_"));
    }

    #[test]
    fn parse_rejects_wrong_prefix() {
        let other = ComputerId::new().to_string();
        assert!(other.parse::<SessionId>().is_err());
    }

    #[test]
    fn serde_uses_prefixed_string() {
        let id = OrgId::new();
        let json = serde_json::to_string(&id).expect("serializes");
        assert_eq!(json, format!("\"{id}\""));
        let back: OrgId = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(id, back);
    }
}
