//! Who is acting, and what they may do.
//!
//! Every API action checks one [`Permission`]. Roles are named bundles of
//! permissions bound to a principal at org or project scope. API keys carry a
//! subset of their owner's permissions.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::ids::{OrgId, ProjectId, ServiceAccountId, UserId};

/// The authenticated actor behind a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Principal {
    /// A human account.
    User(UserId),
    /// A non-human account owned by an org.
    ServiceAccount(ServiceAccountId),
}

/// Where a role binding, policy or budget applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Scope {
    /// The whole deployment.
    Instance,
    /// One org and everything inside it.
    Org(OrgId),
    /// One project.
    Project(ProjectId),
}

macro_rules! permissions {
    ($($(#[$meta:meta])* $variant:ident => $name:literal,)+) => {
        /// One checkable action. The string form (`resource.action`) is what
        /// is stored in roles and API keys.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[non_exhaustive]
        pub enum Permission {
            $($(#[$meta])* #[serde(rename = $name)] $variant,)+
        }

        impl Permission {
            /// Every permission, in declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// The stored string form, e.g. `sessions.create`.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name,)+ }
            }
        }

        impl std::str::FromStr for Permission {
            type Err = UnknownPermission;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($name => Ok(Self::$variant),)+
                    _ => Err(UnknownPermission(s.to_owned())),
                }
            }
        }
    };
}

/// Error for a permission string that this build does not know.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown permission: {0:?}")]
pub struct UnknownPermission(pub String);

permissions! {
    /// Manage the deployment itself (instance admins only).
    InstanceManage => "instance.manage",
    /// Create orgs.
    OrgsCreate => "orgs.create",
    /// Change org settings.
    OrgSettingsManage => "org.settings.manage",
    /// List members.
    MembersView => "members.view",
    /// Invite, remove and re-role members; manage teams.
    MembersManage => "members.manage",
    /// Manage service accounts.
    ServiceAccountsManage => "service_accounts.manage",
    /// Manage one's own API keys.
    ApiKeysManageOwn => "api_keys.manage_own",
    /// Manage any API key in the org.
    ApiKeysManageAll => "api_keys.manage_all",
    /// Create projects.
    ProjectsCreate => "projects.create",
    /// Change or delete a project.
    ProjectsManage => "projects.manage",
    /// See environments.
    EnvironmentsView => "environments.view",
    /// Create, change and build environments.
    EnvironmentsManage => "environments.manage",
    /// See pools and nodes.
    PoolsView => "pools.view",
    /// Create pools, issue join tokens, drain nodes.
    PoolsManage => "pools.manage",
    /// See computers.
    ComputersView => "computers.view",
    /// Create, stop, snapshot and destroy computers.
    ComputersManage => "computers.manage",
    /// Open a terminal or port forward into a computer.
    ComputersAttach => "computers.attach",
    /// Start sessions.
    SessionsCreate => "sessions.create",
    /// See one's own sessions.
    SessionsViewOwn => "sessions.view_own",
    /// See every session in scope.
    SessionsViewAll => "sessions.view_all",
    /// Send prompts to, or cancel, other people's sessions.
    SessionsManageAll => "sessions.manage_all",
    /// Manage secrets.
    SecretsManage => "secrets.manage",
    /// Manage model providers and their credentials.
    ProvidersManage => "providers.manage",
    /// Read policy.
    PolicyView => "policy.view",
    /// Change policy.
    PolicyManage => "policy.manage",
    /// See one's own usage.
    UsageViewOwn => "usage.view_own",
    /// See all usage in scope.
    UsageViewAll => "usage.view_all",
    /// Create and change budgets; top up credit.
    BudgetsManage => "budgets.manage",
    /// Decide approval requests raised by other people's sessions.
    ApprovalsDecide => "approvals.decide",
    /// Link and unlink the organisation's GitHub App installation.
    GithubManage => "github.manage",
    /// Read the audit log.
    AuditView => "audit.view",
    /// Create goals.
    GoalsCreate => "goals.create",
    /// See every shared goal in scope.
    GoalsViewAll => "goals.view_all",
    /// Change any goal in scope.
    GoalsManageAll => "goals.manage_all",
    /// Read one's own and the organisation's agent memories.
    MemoriesView => "memories.view",
    /// Create, change and delete one's own agent memories.
    MemoriesManageOwn => "memories.manage_own",
    /// Create, change and delete the organisation's agent memories.
    MemoriesManageAll => "memories.manage_all",
}

/// The four built-in roles. Custom roles can be added later as rows of
/// permission strings without changing this model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinRole {
    /// Everything in the org.
    Owner,
    /// Everything except budgets and org-level settings.
    Admin,
    /// Can start and see their own sessions.
    Member,
    /// Read-only.
    Viewer,
}

impl BuiltinRole {
    /// The permissions this role grants.
    #[must_use]
    pub fn permissions(self) -> BTreeSet<Permission> {
        use Permission as P;
        let member = [
            P::ApiKeysManageOwn,
            P::EnvironmentsView,
            P::PoolsView,
            P::ComputersView,
            P::ComputersManage,
            P::ComputersAttach,
            P::SessionsCreate,
            P::SessionsViewOwn,
            P::PolicyView,
            P::UsageViewOwn,
            P::GoalsCreate,
            P::MemoriesView,
            P::MemoriesManageOwn,
        ];
        let viewer = [
            P::MembersView,
            P::EnvironmentsView,
            P::PoolsView,
            P::ComputersView,
            P::SessionsViewOwn,
            P::SessionsViewAll,
            P::PolicyView,
            P::UsageViewOwn,
            P::GoalsViewAll,
            P::MemoriesView,
        ];
        match self {
            Self::Owner => P::ALL
                .iter()
                .copied()
                .filter(|p| !matches!(p, P::InstanceManage | P::OrgsCreate))
                .collect(),
            Self::Admin => P::ALL
                .iter()
                .copied()
                .filter(|p| {
                    !matches!(
                        p,
                        P::InstanceManage
                            | P::OrgsCreate
                            | P::OrgSettingsManage
                            | P::BudgetsManage
                            | P::AuditView
                    )
                })
                .collect(),
            Self::Member => member.into_iter().collect(),
            Self::Viewer => viewer.into_iter().collect(),
        }
    }
}

/// The resolved identity of a request, produced by the auth layer and passed
/// to every handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthContext {
    /// Who is acting.
    pub principal: Principal,
    /// The org the request is scoped to, if any.
    pub org: Option<OrgId>,
    /// Whether the principal is an instance admin.
    pub instance_admin: bool,
    /// Permissions granted at org scope (already intersected with the API
    /// key's scopes, if the request used one).
    pub org_permissions: BTreeSet<Permission>,
    /// Extra permissions granted on individual projects.
    pub project_permissions: Vec<(ProjectId, BTreeSet<Permission>)>,
}

impl AuthContext {
    /// Whether the principal may perform `permission` on `project` (or at org
    /// scope when `project` is `None`).
    #[must_use]
    pub fn can(&self, permission: Permission, project: Option<ProjectId>) -> bool {
        if self.instance_admin || self.org_permissions.contains(&permission) {
            return true;
        }
        project.is_some_and(|wanted| {
            self.project_permissions
                .iter()
                .any(|(id, perms)| *id == wanted && perms.contains(&permission))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_string_round_trips_for_every_variant() {
        for p in Permission::ALL {
            assert_eq!(p.as_str().parse::<Permission>(), Ok(*p));
            let json = serde_json::to_string(p).expect("serializes");
            assert_eq!(json, format!("\"{}\"", p.as_str()));
        }
    }

    #[test]
    fn roles_are_ordered_by_power() {
        let owner = BuiltinRole::Owner.permissions();
        let admin = BuiltinRole::Admin.permissions();
        let member = BuiltinRole::Member.permissions();
        assert!(admin.is_subset(&owner));
        assert!(member.is_subset(&admin));
        assert!(!owner.contains(&Permission::InstanceManage));
        assert!(!admin.contains(&Permission::BudgetsManage));
        assert!(!admin.contains(&Permission::AuditView));
        assert!(owner.contains(&Permission::AuditView));
        assert!(
            !BuiltinRole::Viewer
                .permissions()
                .contains(&Permission::SessionsCreate)
        );
    }

    #[test]
    fn memories_permissions_follow_builtin_roles() {
        let owner = BuiltinRole::Owner.permissions();
        let admin = BuiltinRole::Admin.permissions();
        let member = BuiltinRole::Member.permissions();
        let viewer = BuiltinRole::Viewer.permissions();
        for role in [&owner, &admin, &member, &viewer] {
            assert!(role.contains(&Permission::MemoriesView));
        }
        for role in [&owner, &admin, &member] {
            assert!(role.contains(&Permission::MemoriesManageOwn));
        }
        assert!(!viewer.contains(&Permission::MemoriesManageOwn));
        for role in [&owner, &admin] {
            assert!(role.contains(&Permission::MemoriesManageAll));
        }
        assert!(!member.contains(&Permission::MemoriesManageAll));
        assert!(!viewer.contains(&Permission::MemoriesManageAll));
    }

    #[test]
    fn project_grant_applies_only_to_that_project() {
        let project = ProjectId::new();
        let ctx = AuthContext {
            principal: Principal::User(UserId::new()),
            org: Some(OrgId::new()),
            instance_admin: false,
            org_permissions: BTreeSet::new(),
            project_permissions: vec![(project, BTreeSet::from([Permission::SessionsCreate]))],
        };
        assert!(ctx.can(Permission::SessionsCreate, Some(project)));
        assert!(!ctx.can(Permission::SessionsCreate, Some(ProjectId::new())));
        assert!(!ctx.can(Permission::SessionsCreate, None));
    }
}
