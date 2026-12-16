//! Postgres-backed organisation management: members, invites, teams, role
//! bindings, projects, service accounts and effective access.

use std::{fmt, str::FromStr};

use rand::{TryRng, rngs::SysRng};
use sf_core::{
    authz::{BuiltinRole, Permission, Principal},
    ids::{ApiKeyId, OrgId, ProjectId, ServiceAccountId, TeamId, UserId},
    store::StoreError,
};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    api_keys::ApiKeys,
    passwords::{MIN_PASSWORD_LEN, hash_password, verify_password},
    pool::{Db, store_error},
    tenancy::{Project, role_as_str, role_from_str},
};

const INVITE_TOKEN_PREFIX: &str = "sfi_";
const TOKEN_BYTES: usize = 32;
const INVITE_TTL: time::Duration = time::Duration::days(7);
const MAX_NAME_LEN: usize = 200;
const MAX_EMAIL_LEN: usize = 320;

trait StoreExt<T> {
    fn store(self) -> Result<T, OrgError>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> Result<T, OrgError> {
        self.map_err(OrgError::from_sqlx)
    }
}

/// Errors from organisation management operations.
#[derive(Debug, thiserror::Error)]
pub enum OrgError {
    /// The requested resource does not exist in the caller's org.
    #[error("not found")]
    NotFound,
    /// The action conflicts with current state.
    #[error("conflict: {0}")]
    Conflict(String),
    /// The request is invalid.
    #[error("bad request: {0}")]
    BadRequest(String),
    /// The caller may not perform this action.
    #[error("forbidden")]
    Forbidden,
    /// The storage backend failed.
    #[error(transparent)]
    Store(StoreError),
}

impl OrgError {
    fn from_sqlx(error: sqlx::Error) -> Self {
        match store_error(error) {
            StoreError::NotFound => Self::NotFound,
            StoreError::Conflict(message) => Self::Conflict(message),
            other => Self::Store(other),
        }
    }
}

impl From<StoreError> for OrgError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => Self::NotFound,
            StoreError::Conflict(message) => Self::Conflict(message),
            other => Self::Store(other),
        }
    }
}

/// An invite identifier with the `inv_` string prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InviteId(Uuid);

impl InviteId {
    /// Generates a new time-ordered invite id.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Wraps a raw UUID read from the database.
    #[must_use]
    pub const fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// Returns the raw UUID.
    #[must_use]
    pub const fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl Default for InviteId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for InviteId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "inv_{}", self.0.simple())
    }
}

impl FromStr for InviteId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let rest = value
            .strip_prefix("inv_")
            .ok_or_else(|| format!("invalid invite id: {value}"))?;
        Uuid::try_parse(rest)
            .map(Self)
            .map_err(|_| format!("invalid invite id: {value}"))
    }
}

/// A role binding identifier with the `rb_` string prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RoleBindingId(Uuid);

impl RoleBindingId {
    /// Generates a new time-ordered binding id.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Wraps a raw UUID read from the database.
    #[must_use]
    pub const fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// Returns the raw UUID.
    #[must_use]
    pub const fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl Default for RoleBindingId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for RoleBindingId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "rb_{}", self.0.simple())
    }
}

/// The authenticated actor performing an organisation mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Actor {
    /// Acting principal.
    pub principal: Principal,
    /// Whether the actor is an instance administrator.
    pub instance_admin: bool,
}

impl Actor {
    /// Creates an actor from a principal and instance-admin flag.
    #[must_use]
    pub const fn new(principal: Principal, instance_admin: bool) -> Self {
        Self {
            principal,
            instance_admin,
        }
    }
}

/// Who a role binding applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingSubject {
    /// A human user.
    User(UserId),
    /// A team.
    Team(TeamId),
    /// A service account.
    ServiceAccount(ServiceAccountId),
}

/// Where a role binding applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingScope {
    /// Organisation scope.
    Org,
    /// One project in the organisation.
    Project(ProjectId),
}

/// A team reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamRef {
    /// Team id.
    pub id: TeamId,
    /// Team name.
    pub name: String,
}

/// One member of an organisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberRecord {
    /// User id.
    pub user: UserId,
    /// Email address.
    pub email: String,
    /// Display name.
    pub display_name: String,
    /// Highest organisation-scope role, if any.
    pub org_role: Option<BuiltinRole>,
    /// Teams the user belongs to in this org.
    pub teams: Vec<TeamRef>,
    /// Most recent API key or login token use in this org.
    pub last_active: Option<OffsetDateTime>,
}

/// The previous and new organisation role after a member role change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleChange {
    /// Previous effective org role.
    pub previous: Option<BuiltinRole>,
    /// New effective org role.
    pub role: Option<BuiltinRole>,
}

/// A team in an organisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamRecord {
    /// Team id.
    pub id: TeamId,
    /// Team name.
    pub name: String,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// User ids currently in the team.
    pub members: Vec<UserId>,
}

/// A pending invite without its token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteRecord {
    /// Invite id.
    pub id: InviteId,
    /// Invited email address.
    pub email: String,
    /// Role applied on acceptance.
    pub role: BuiltinRole,
    /// Teams joined on acceptance.
    pub teams: Vec<TeamRef>,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// Expiry time.
    pub expires_at: OffsetDateTime,
}

/// A newly created invite with its one-time token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedInvite {
    /// Invite details.
    pub invite: InviteRecord,
    /// Raw single-use token returned only once.
    pub token: String,
}

/// The result of accepting an invite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedInvite {
    /// The invite that was accepted.
    pub invite_id: InviteId,
    /// Org joined.
    pub org_id: OrgId,
    /// Joined or linked user.
    pub user: UserId,
    /// Email address.
    pub email: String,
    /// Display name.
    pub display_name: String,
    /// Role applied at org scope.
    pub role: BuiltinRole,
    /// Teams joined.
    pub teams: Vec<TeamRef>,
}

/// A role binding row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleBindingRecord {
    /// Binding id.
    pub id: RoleBindingId,
    /// Subject.
    pub subject: BindingSubject,
    /// Scope.
    pub scope: BindingScope,
    /// Role.
    pub role: BuiltinRole,
}

/// A service account row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceAccountRecord {
    /// Service account id.
    pub id: ServiceAccountId,
    /// Service account name.
    pub name: String,
    /// Creation time.
    pub created_at: OffsetDateTime,
}

/// An API key row without its secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiKeyRecord {
    /// Key id.
    pub id: ApiKeyId,
    /// Key name.
    pub name: String,
    /// Public key prefix.
    pub prefix: String,
    /// Permission scopes, or `None` for all owner permissions.
    pub scopes: Option<Vec<String>>,
    /// Expiry time.
    pub expires_at: Option<OffsetDateTime>,
    /// Last use time.
    pub last_used_at: Option<OffsetDateTime>,
    /// Creation time.
    pub created_at: OffsetDateTime,
}

/// A newly created API key with its one-time secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedApiKey {
    /// Key metadata.
    pub record: ApiKeyRecord,
    /// Full key string returned only once.
    pub key: String,
}

/// Where an effective project role comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessSource {
    /// The user's organisation role.
    OrgRole,
    /// A direct project role binding.
    ProjectBinding,
    /// A team binding.
    Team {
        /// Team id.
        id: TeamId,
        /// Team name.
        name: String,
    },
}

/// Effective access on one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectAccess {
    /// Project id.
    pub project_id: ProjectId,
    /// Project slug.
    pub slug: String,
    /// Project name.
    pub name: String,
    /// Effective role, if any.
    pub role: Option<BuiltinRole>,
    /// Where the role comes from.
    pub source: Option<AccessSource>,
}

/// Effective access for one user across the organisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveAccess {
    /// User id.
    pub user: UserId,
    /// Effective organisation role, if any.
    pub org_role: Option<BuiltinRole>,
    /// Effective access per project.
    pub projects: Vec<ProjectAccess>,
}

/// The outcome of archiving a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveResult {
    /// The project after the archive call.
    pub project: Project,
    /// Whether the project changed from active to archived.
    pub changed: bool,
}

/// Postgres-backed organisation management repository.
pub struct OrgStore {
    db: Db,
}

impl OrgStore {
    /// Creates an org management repository backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Lists members of `org`, ordered by email.
    pub async fn list_members(&self, org: OrgId) -> Result<Vec<MemberRecord>, OrgError> {
        let rows = sqlx::query(
            "SELECT DISTINCT u.id, u.email, u.display_name
             FROM users u
             WHERE EXISTS (
                 SELECT 1
                 FROM role_bindings rb
                 WHERE rb.org_id = $1
                   AND (rb.user_id = u.id
                        OR rb.team_id IN (
                            SELECT tm.team_id
                            FROM team_members tm
                            WHERE tm.user_id = u.id
                        ))
             )
             OR EXISTS (
                 SELECT 1
                 FROM team_members tm
                 JOIN teams t ON t.id = tm.team_id
                 WHERE t.org_id = $1 AND tm.user_id = u.id
             )
             ORDER BY u.email",
        )
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut members = Vec::with_capacity(rows.len());
        for row in rows {
            members.push(self.member_from_row(org, &row).await?);
        }
        Ok(members)
    }

    async fn member_from_row(&self, org: OrgId, row: &PgRow) -> Result<MemberRecord, OrgError> {
        let user = UserId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
        let email: String = row.try_get("email").store()?;
        let display_name: String = row.try_get("display_name").store()?;
        let org_role = self.effective_org_role(org, user).await?;
        let teams = self.teams_for_user(org, user).await?;
        let last_active = self.last_active(org, user).await?;
        Ok(MemberRecord {
            user,
            email,
            display_name,
            org_role,
            teams,
            last_active,
        })
    }

    /// Returns one member of `org`, or `NotFound` when not a member.
    pub async fn get_member(&self, org: OrgId, user: UserId) -> Result<MemberRecord, OrgError> {
        let row = sqlx::query(
            "SELECT id, email, display_name
             FROM users
             WHERE id = $1",
        )
        .bind(user.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?
        .ok_or(OrgError::NotFound)?;
        let is_member: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                 FROM role_bindings rb
                 WHERE rb.org_id = $1
                   AND (rb.user_id = $2
                        OR rb.team_id IN (
                            SELECT tm.team_id
                            FROM team_members tm
                            WHERE tm.user_id = $2
                        ))
             )
             OR EXISTS (
                 SELECT 1
                 FROM team_members tm
                 JOIN teams t ON t.id = tm.team_id
                 WHERE t.org_id = $1 AND tm.user_id = $2
             )",
        )
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .fetch_one(self.db.pool())
        .await
        .store()?;
        if !is_member {
            return Err(OrgError::NotFound);
        }
        self.member_from_row(org, &row).await
    }

    async fn effective_org_role(
        &self,
        org: OrgId,
        user: UserId,
    ) -> Result<Option<BuiltinRole>, OrgError> {
        let rows = sqlx::query(
            "SELECT rb.role
             FROM role_bindings rb
             WHERE rb.org_id = $1
               AND rb.project_id IS NULL
               AND (rb.user_id = $2
                    OR rb.team_id IN (
                        SELECT tm.team_id
                        FROM team_members tm
                        WHERE tm.user_id = $2
                    ))",
        )
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut best = None;
        for row in rows {
            let name: String = row.try_get("role").store()?;
            let role = parse_role(&name)?;
            best = pick_higher(best, role);
        }
        Ok(best)
    }

    async fn teams_for_user(&self, org: OrgId, user: UserId) -> Result<Vec<TeamRef>, OrgError> {
        let rows = sqlx::query(
            "SELECT t.id, t.name
             FROM teams t
             JOIN team_members tm ON tm.team_id = t.id
             WHERE t.org_id = $1 AND tm.user_id = $2
             ORDER BY t.name",
        )
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter()
            .map(|row| {
                Ok(TeamRef {
                    id: TeamId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
                    name: row.try_get("name").store()?,
                })
            })
            .collect()
    }

    async fn last_active(
        &self,
        org: OrgId,
        user: UserId,
    ) -> Result<Option<OffsetDateTime>, OrgError> {
        let value: Option<OffsetDateTime> = sqlx::query_scalar(
            "SELECT max(last_used)
             FROM (
                 SELECT max(last_used_at) AS last_used
                 FROM api_keys
                 WHERE org_id = $1 AND user_id = $2
                 UNION ALL
                 SELECT max(last_used_at) AS last_used
                 FROM login_tokens
                 WHERE org_id = $1 AND user_id = $2
             ) uses",
        )
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .fetch_one(self.db.pool())
        .await
        .store()?;
        Ok(value)
    }

    /// Sets the direct org-scope role for `user` in `org`.
    pub async fn set_member_role(
        &self,
        org: OrgId,
        actor: Actor,
        user: UserId,
        role: BuiltinRole,
    ) -> Result<RoleChange, OrgError> {
        let mut tx = self.db.pool().begin().await.store()?;
        lock_org(&mut tx, org).await?;
        ensure_member(&mut tx, org, user).await?;
        let actor_role = actor_org_role(&mut tx, org, actor).await?;
        let previous = effective_org_role_for_user(&mut tx, org, user).await?;
        if (role == BuiltinRole::Owner || previous == Some(BuiltinRole::Owner))
            && actor_role != Some(BuiltinRole::Owner)
        {
            return Err(OrgError::Forbidden);
        }
        if actor.principal == Principal::User(user)
            && role_rank(role) > previous.map_or(0, role_rank)
        {
            return Err(OrgError::Forbidden);
        }
        upsert_role_binding(&mut tx, org, None, BindingSubject::User(user), role).await?;
        ensure_org_has_owner(&mut tx, org).await?;
        tx.commit().await.store()?;
        Ok(RoleChange {
            previous,
            role: Some(role),
        })
    }

    /// Removes `user` from `org`, revoking their keys and tokens for this org.
    pub async fn remove_member(
        &self,
        org: OrgId,
        actor: Actor,
        user: UserId,
    ) -> Result<(), OrgError> {
        let mut tx = self.db.pool().begin().await.store()?;
        lock_org(&mut tx, org).await?;
        ensure_member(&mut tx, org, user).await?;
        let actor_role = actor_org_role(&mut tx, org, actor).await?;
        let target_role = effective_org_role_for_user(&mut tx, org, user).await?;
        if target_role == Some(BuiltinRole::Owner) && actor_role != Some(BuiltinRole::Owner) {
            return Err(OrgError::Forbidden);
        }
        sqlx::query(
            "DELETE FROM role_bindings
             WHERE org_id = $1 AND user_id = $2",
        )
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        sqlx::query(
            "DELETE FROM team_members
             WHERE user_id = $1
               AND team_id IN (SELECT id FROM teams WHERE org_id = $2)",
        )
        .bind(user.as_uuid())
        .bind(org.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        sqlx::query(
            "UPDATE api_keys
             SET revoked_at = now()
             WHERE org_id = $1 AND user_id = $2 AND revoked_at IS NULL",
        )
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        sqlx::query(
            "UPDATE login_tokens
             SET revoked_at = now()
             WHERE org_id = $1 AND user_id = $2 AND revoked_at IS NULL",
        )
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        ensure_org_has_owner(&mut tx, org).await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Creates a pending invite and returns its one-time token.
    pub async fn create_invite(
        &self,
        org: OrgId,
        actor: Actor,
        email: &str,
        role: BuiltinRole,
        team_ids: &[TeamId],
    ) -> Result<CreatedInvite, OrgError> {
        let email = email.trim();
        if email.is_empty() || !email.contains('@') || email.len() > MAX_EMAIL_LEN {
            return Err(OrgError::BadRequest("invalid email".to_owned()));
        }
        let mut tx = self.db.pool().begin().await.store()?;
        lock_org(&mut tx, org).await?;
        let actor_role = actor_org_role(&mut tx, org, actor).await?;
        if role == BuiltinRole::Owner && actor_role != Some(BuiltinRole::Owner) {
            return Err(OrgError::Forbidden);
        }
        if let Principal::User(actor_user) = actor.principal {
            let actor_email: Option<String> =
                sqlx::query_scalar("SELECT email FROM users WHERE id = $1")
                    .bind(actor_user.as_uuid())
                    .fetch_optional(&mut *tx)
                    .await
                    .store()?;
            if actor_email.is_some_and(|value| value.eq_ignore_ascii_case(email))
                && role_rank(role) > actor_role.map_or(0, role_rank)
            {
                return Err(OrgError::Forbidden);
            }
        }
        let mut unique_teams = Vec::new();
        for team_id in team_ids {
            if !unique_teams.contains(team_id) {
                unique_teams.push(*team_id);
            }
        }
        for team_id in &unique_teams {
            ensure_team_in_org(&mut tx, org, *team_id).await?;
        }
        let id = InviteId::new();
        let token = generate_invite_token()?;
        let expires_at = OffsetDateTime::now_utc() + INVITE_TTL;
        let row = sqlx::query(
            "INSERT INTO invites (id, org_id, email, role, token_sha256, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6)
             RETURNING created_at",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(email)
        .bind(role_as_str(role))
        .bind(token_hash(&token))
        .bind(expires_at)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let created_at: OffsetDateTime = row.try_get("created_at").store()?;
        for team_id in &unique_teams {
            sqlx::query(
                "INSERT INTO invite_teams (invite_id, team_id)
                 VALUES ($1, $2)",
            )
            .bind(id.as_uuid())
            .bind(team_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        }
        let teams = team_refs(&mut tx, org, &unique_teams).await?;
        tx.commit().await.store()?;
        Ok(CreatedInvite {
            invite: InviteRecord {
                id,
                email: email.to_owned(),
                role,
                teams,
                created_at,
                expires_at,
            },
            token,
        })
    }

    /// Lists pending, unexpired invites for `org`.
    pub async fn list_invites(&self, org: OrgId) -> Result<Vec<InviteRecord>, OrgError> {
        let rows = sqlx::query(
            "SELECT id, email, role, created_at, expires_at
             FROM invites
             WHERE org_id = $1
               AND accepted_at IS NULL
               AND revoked_at IS NULL
               AND expires_at > now()
             ORDER BY created_at",
        )
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut invites = Vec::with_capacity(rows.len());
        for row in rows {
            let id = InviteId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
            let role_name: String = row.try_get("role").store()?;
            let teams = self.invite_teams(org, id).await?;
            invites.push(InviteRecord {
                id,
                email: row.try_get("email").store()?,
                role: parse_role(&role_name)?,
                teams,
                created_at: row.try_get("created_at").store()?,
                expires_at: row.try_get("expires_at").store()?,
            });
        }
        Ok(invites)
    }

    async fn invite_teams(&self, org: OrgId, invite: InviteId) -> Result<Vec<TeamRef>, OrgError> {
        let rows = sqlx::query(
            "SELECT t.id, t.name
             FROM invite_teams it
             JOIN teams t ON t.id = it.team_id
             WHERE it.invite_id = $1 AND t.org_id = $2
             ORDER BY t.name",
        )
        .bind(invite.as_uuid())
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter()
            .map(|row| {
                Ok(TeamRef {
                    id: TeamId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
                    name: row.try_get("name").store()?,
                })
            })
            .collect()
    }

    /// Revokes a pending invite.
    pub async fn revoke_invite(&self, org: OrgId, invite: InviteId) -> Result<(), OrgError> {
        let result = sqlx::query(
            "UPDATE invites
             SET revoked_at = now()
             WHERE id = $1
               AND org_id = $2
               AND accepted_at IS NULL
               AND revoked_at IS NULL",
        )
        .bind(invite.as_uuid())
        .bind(org.as_uuid())
        .execute(self.db.pool())
        .await
        .store()?;
        if result.rows_affected() == 0 {
            return Err(OrgError::NotFound);
        }
        Ok(())
    }

    /// Accepts a single-use invite, creating or linking the user.
    pub async fn accept_invite(
        &self,
        token: &str,
        display_name: Option<&str>,
        password: Option<&str>,
        signed_in_user: Option<UserId>,
    ) -> Result<AcceptedInvite, OrgError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT id, org_id, email, role, expires_at, accepted_at, revoked_at
             FROM invites
             WHERE token_sha256 = $1
             FOR UPDATE",
        )
        .bind(token_hash(token))
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or_else(|| OrgError::BadRequest("invalid invite token".to_owned()))?;
        let accepted_at: Option<OffsetDateTime> = row.try_get("accepted_at").store()?;
        let revoked_at: Option<OffsetDateTime> = row.try_get("revoked_at").store()?;
        let expires_at: OffsetDateTime = row.try_get("expires_at").store()?;
        if accepted_at.is_some() || revoked_at.is_some() {
            return Err(OrgError::BadRequest("invalid invite token".to_owned()));
        }
        if expires_at <= OffsetDateTime::now_utc() {
            return Err(OrgError::BadRequest("invite has expired".to_owned()));
        }
        let invite_id = InviteId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
        let org = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
        let email: String = row.try_get("email").store()?;
        let role_name: String = row.try_get("role").store()?;
        let role = parse_role(&role_name)?;
        lock_org(&mut tx, org).await?;

        let existing = sqlx::query(
            "SELECT id, display_name, password_hash
             FROM users
             WHERE lower(email) = lower($1)",
        )
        .bind(&email)
        .fetch_optional(&mut *tx)
        .await
        .store()?;

        let (user_id, final_display_name) = if let Some(existing) = existing {
            let existing_id = UserId::from_uuid(existing.try_get::<Uuid, _>("id").store()?);
            let existing_name: String = existing.try_get("display_name").store()?;
            if signed_in_user != Some(existing_id) {
                let Some(password) = password else {
                    return Err(OrgError::BadRequest(
                        "password is required for an existing account".to_owned(),
                    ));
                };
                let hash: Option<String> = existing.try_get("password_hash").store()?;
                let Some(hash) = hash else {
                    return Err(OrgError::Forbidden);
                };
                let password = password.to_owned();
                let valid = tokio::task::spawn_blocking(move || verify_password(&password, &hash))
                    .await
                    .map_err(|error| OrgError::Store(StoreError::Backend(Box::new(error))))?;
                if !valid {
                    return Err(OrgError::Forbidden);
                }
            }
            (existing_id, existing_name)
        } else {
            let Some(display_name) = display_name.map(str::trim).filter(|name| !name.is_empty())
            else {
                return Err(OrgError::BadRequest("display_name is required".to_owned()));
            };
            if display_name.len() > MAX_NAME_LEN {
                return Err(OrgError::BadRequest("display_name is too long".to_owned()));
            }
            let Some(password) = password else {
                return Err(OrgError::BadRequest("password is required".to_owned()));
            };
            if password.chars().count() < MIN_PASSWORD_LEN {
                return Err(OrgError::BadRequest(
                    "password must be at least 10 characters".to_owned(),
                ));
            }
            let password = password.to_owned();
            let hash = tokio::task::spawn_blocking(move || hash_password(&password))
                .await
                .map_err(|error| OrgError::Store(StoreError::Backend(Box::new(error))))?
                .map_err(|error| OrgError::BadRequest(error.to_string()))?;
            let id = UserId::new();
            sqlx::query(
                "INSERT INTO users (id, email, display_name, password_hash)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(id.as_uuid())
            .bind(&email)
            .bind(display_name)
            .bind(hash)
            .execute(&mut *tx)
            .await
            .store()?;
            (id, display_name.to_owned())
        };

        let previous_role = effective_org_role_for_user(&mut tx, org, user_id).await?;
        upsert_role_binding(&mut tx, org, None, BindingSubject::User(user_id), role).await?;
        let team_rows = sqlx::query(
            "SELECT team_id
             FROM invite_teams
             WHERE invite_id = $1",
        )
        .bind(invite_id.as_uuid())
        .fetch_all(&mut *tx)
        .await
        .store()?;
        let mut team_ids = Vec::with_capacity(team_rows.len());
        for row in team_rows {
            let team_id = TeamId::from_uuid(row.try_get::<Uuid, _>("team_id").store()?);
            sqlx::query(
                "INSERT INTO team_members (team_id, user_id)
                 VALUES ($1, $2)
                 ON CONFLICT DO NOTHING",
            )
            .bind(team_id.as_uuid())
            .bind(user_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
            team_ids.push(team_id);
        }
        if previous_role == Some(BuiltinRole::Owner) && role != BuiltinRole::Owner {
            ensure_org_has_owner(&mut tx, org).await?;
        }
        sqlx::query("UPDATE invites SET accepted_at = now() WHERE id = $1")
            .bind(invite_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        let teams = team_refs(&mut tx, org, &team_ids).await?;
        tx.commit().await.store()?;
        Ok(AcceptedInvite {
            invite_id,
            org_id: org,
            user: user_id,
            email,
            display_name: final_display_name,
            role,
            teams,
        })
    }

    /// Lists teams in `org` ordered by name.
    pub async fn list_teams(&self, org: OrgId) -> Result<Vec<TeamRecord>, OrgError> {
        let rows = sqlx::query(
            "SELECT id, name, created_at
             FROM teams
             WHERE org_id = $1
             ORDER BY name",
        )
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut teams = Vec::with_capacity(rows.len());
        for row in rows {
            teams.push(self.team_from_row(&row).await?);
        }
        Ok(teams)
    }

    async fn team_from_row(&self, row: &PgRow) -> Result<TeamRecord, OrgError> {
        let id = TeamId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
        let members = sqlx::query_scalar::<_, Uuid>(
            "SELECT user_id
             FROM team_members
             WHERE team_id = $1
             ORDER BY user_id",
        )
        .bind(id.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?
        .into_iter()
        .map(UserId::from_uuid)
        .collect();
        Ok(TeamRecord {
            id,
            name: row.try_get("name").store()?,
            created_at: row.try_get("created_at").store()?,
            members,
        })
    }

    /// Creates a team in `org`.
    pub async fn create_team(&self, org: OrgId, name: &str) -> Result<TeamRecord, OrgError> {
        let name = validate_name(name, "team name")?;
        let id = TeamId::new();
        let row = sqlx::query(
            "INSERT INTO teams (id, org_id, name)
             VALUES ($1, $2, $3)
             RETURNING id, name, created_at",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(name)
        .fetch_one(self.db.pool())
        .await
        .store()?;
        Ok(TeamRecord {
            id,
            name: row.try_get("name").store()?,
            created_at: row.try_get("created_at").store()?,
            members: Vec::new(),
        })
    }

    /// Renames a team in `org`.
    pub async fn rename_team(
        &self,
        org: OrgId,
        team: TeamId,
        name: &str,
    ) -> Result<TeamRecord, OrgError> {
        let name = validate_name(name, "team name")?;
        let row = sqlx::query(
            "UPDATE teams
             SET name = $3
             WHERE id = $1 AND org_id = $2
             RETURNING id, name, created_at",
        )
        .bind(team.as_uuid())
        .bind(org.as_uuid())
        .bind(name)
        .fetch_optional(self.db.pool())
        .await
        .store()?
        .ok_or(OrgError::NotFound)?;
        self.team_from_row(&row).await
    }

    /// Deletes a team in `org`.
    pub async fn delete_team(
        &self,
        org: OrgId,
        actor: Actor,
        team: TeamId,
    ) -> Result<(), OrgError> {
        let mut tx = self.db.pool().begin().await.store()?;
        lock_org(&mut tx, org).await?;
        ensure_team_in_org(&mut tx, org, team).await?;
        let actor_role = actor_org_role(&mut tx, org, actor).await?;
        if team_grants_owner(&mut tx, org, team).await? && actor_role != Some(BuiltinRole::Owner) {
            return Err(OrgError::Forbidden);
        }
        sqlx::query("DELETE FROM teams WHERE id = $1 AND org_id = $2")
            .bind(team.as_uuid())
            .bind(org.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        ensure_org_has_owner(&mut tx, org).await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Adds a user to a team. Returns whether the membership was new.
    pub async fn add_team_member(
        &self,
        org: OrgId,
        actor: Actor,
        team: TeamId,
        user: UserId,
    ) -> Result<bool, OrgError> {
        let mut tx = self.db.pool().begin().await.store()?;
        lock_org(&mut tx, org).await?;
        ensure_team_in_org(&mut tx, org, team).await?;
        ensure_member(&mut tx, org, user).await?;
        let actor_role = actor_org_role(&mut tx, org, actor).await?;
        if team_grants_owner(&mut tx, org, team).await? && actor_role != Some(BuiltinRole::Owner) {
            return Err(OrgError::Forbidden);
        }
        if actor.principal == Principal::User(user) {
            let team_roles = team_binding_roles(&mut tx, org, team).await?;
            let current_org = effective_org_role_for_user(&mut tx, org, user).await?;
            for binding in team_roles {
                let current = match binding.1 {
                    Some(project) => {
                        effective_project_role_for_user(&mut tx, org, project, user).await?
                    }
                    None => current_org,
                };
                if role_rank(binding.0) > current.map_or(0, role_rank) {
                    return Err(OrgError::Forbidden);
                }
            }
        }
        let result = sqlx::query(
            "INSERT INTO team_members (team_id, user_id)
             VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(team.as_uuid())
        .bind(user.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        tx.commit().await.store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Removes a user from a team.
    pub async fn remove_team_member(
        &self,
        org: OrgId,
        actor: Actor,
        team: TeamId,
        user: UserId,
    ) -> Result<(), OrgError> {
        let mut tx = self.db.pool().begin().await.store()?;
        lock_org(&mut tx, org).await?;
        ensure_team_in_org(&mut tx, org, team).await?;
        let actor_role = actor_org_role(&mut tx, org, actor).await?;
        if team_grants_owner(&mut tx, org, team).await? && actor_role != Some(BuiltinRole::Owner) {
            return Err(OrgError::Forbidden);
        }
        let target_role = effective_org_role_for_user(&mut tx, org, user).await?;
        if target_role == Some(BuiltinRole::Owner) && actor_role != Some(BuiltinRole::Owner) {
            return Err(OrgError::Forbidden);
        }
        let result = sqlx::query(
            "DELETE FROM team_members
             WHERE team_id = $1 AND user_id = $2",
        )
        .bind(team.as_uuid())
        .bind(user.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        if result.rows_affected() == 0 {
            return Err(OrgError::NotFound);
        }
        ensure_org_has_owner(&mut tx, org).await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Lists role bindings in `org`, optionally only for one project.
    pub async fn list_role_bindings(
        &self,
        org: OrgId,
        project: Option<ProjectId>,
    ) -> Result<Vec<RoleBindingRecord>, OrgError> {
        let rows = if let Some(project) = project {
            sqlx::query(
                "SELECT id, project_id, user_id, team_id, service_account_id, role
                 FROM role_bindings
                 WHERE org_id = $1 AND project_id = $2
                 ORDER BY created_at, id",
            )
            .bind(org.as_uuid())
            .bind(project.as_uuid())
            .fetch_all(self.db.pool())
            .await
            .store()?
        } else {
            sqlx::query(
                "SELECT id, project_id, user_id, team_id, service_account_id, role
                 FROM role_bindings
                 WHERE org_id = $1
                 ORDER BY created_at, id",
            )
            .bind(org.as_uuid())
            .fetch_all(self.db.pool())
            .await
            .store()?
        };
        rows.iter().map(role_binding_from_row).collect()
    }

    /// Creates or updates a role binding.
    pub async fn set_role_binding(
        &self,
        org: OrgId,
        actor: Actor,
        subject: BindingSubject,
        scope: BindingScope,
        role: BuiltinRole,
    ) -> Result<RoleBindingRecord, OrgError> {
        let mut tx = self.db.pool().begin().await.store()?;
        lock_org(&mut tx, org).await?;
        let project = validate_binding_scope(&mut tx, org, scope).await?;
        validate_subject(&mut tx, org, subject).await?;
        let actor_role = actor_org_role(&mut tx, org, actor).await?;
        let existing = find_role_binding(&mut tx, org, project, subject).await?;
        if (role == BuiltinRole::Owner
            || existing
                .as_ref()
                .is_some_and(|binding| binding.role == BuiltinRole::Owner))
            && actor_role != Some(BuiltinRole::Owner)
        {
            return Err(OrgError::Forbidden);
        }
        if let BindingSubject::User(user) = subject
            && effective_org_role_for_user(&mut tx, org, user).await? == Some(BuiltinRole::Owner)
            && actor_role != Some(BuiltinRole::Owner)
        {
            return Err(OrgError::Forbidden);
        }
        check_self_raise(&mut tx, org, actor, subject, project, role).await?;
        let record = upsert_role_binding(&mut tx, org, project, subject, role).await?;
        if project.is_none() {
            ensure_org_has_owner(&mut tx, org).await?;
        }
        tx.commit().await.store()?;
        Ok(record)
    }

    /// Deletes a role binding.
    pub async fn remove_role_binding(
        &self,
        org: OrgId,
        actor: Actor,
        subject: BindingSubject,
        scope: BindingScope,
        role: Option<BuiltinRole>,
    ) -> Result<RoleBindingRecord, OrgError> {
        let mut tx = self.db.pool().begin().await.store()?;
        lock_org(&mut tx, org).await?;
        let project = validate_binding_scope(&mut tx, org, scope).await?;
        let existing = find_role_binding(&mut tx, org, project, subject)
            .await?
            .ok_or(OrgError::NotFound)?;
        if let Some(expected) = role
            && existing.role != expected
        {
            return Err(OrgError::Conflict(
                "role does not match the binding".to_owned(),
            ));
        }
        let actor_role = actor_org_role(&mut tx, org, actor).await?;
        if existing.role == BuiltinRole::Owner && actor_role != Some(BuiltinRole::Owner) {
            return Err(OrgError::Forbidden);
        }
        if let BindingSubject::User(user) = subject
            && effective_org_role_for_user(&mut tx, org, user).await? == Some(BuiltinRole::Owner)
            && actor_role != Some(BuiltinRole::Owner)
        {
            return Err(OrgError::Forbidden);
        }
        sqlx::query("DELETE FROM role_bindings WHERE id = $1")
            .bind(existing.id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        if project.is_none() {
            ensure_org_has_owner(&mut tx, org).await?;
        }
        tx.commit().await.store()?;
        Ok(existing)
    }

    /// Computes effective access for `user` in `org`.
    pub async fn effective_access(
        &self,
        org: OrgId,
        user: UserId,
    ) -> Result<EffectiveAccess, OrgError> {
        ensure_member_pool(&self.db, org, user).await?;
        let org_candidate = user_scope_candidate(&self.db, org, None, user).await?;
        let projects = sqlx::query(
            "SELECT id, slug, name
             FROM projects
             WHERE org_id = $1
             ORDER BY slug",
        )
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut accesses = Vec::with_capacity(projects.len());
        for row in projects {
            let project_id = ProjectId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
            let project_candidate =
                user_scope_candidate(&self.db, org, Some(project_id), user).await?;
            let (role, source) = if let Some(candidate) = project_candidate {
                (Some(candidate.role), Some(candidate.source))
            } else if let Some(candidate) = &org_candidate {
                (Some(candidate.role), Some(candidate.source.clone()))
            } else {
                (None, None)
            };
            accesses.push(ProjectAccess {
                project_id,
                slug: row.try_get("slug").store()?,
                name: row.try_get("name").store()?,
                role,
                source,
            });
        }
        Ok(EffectiveAccess {
            user,
            org_role: org_candidate.map(|candidate| candidate.role),
            projects: accesses,
        })
    }

    /// Creates a project in `org`.
    pub async fn create_project(
        &self,
        org: OrgId,
        slug: &str,
        name: &str,
    ) -> Result<Project, OrgError> {
        validate_slug(slug)?;
        let name = validate_name(name, "project name")?;
        let id = ProjectId::new();
        let row = sqlx::query(
            "INSERT INTO projects (id, org_id, slug, name)
             VALUES ($1, $2, $3, $4)
             RETURNING id, org_id, slug, name, archived_at",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(slug)
        .bind(name)
        .fetch_one(self.db.pool())
        .await
        .map_err(map_slug_error)?;
        project_from_row(&row)
    }

    /// Renames a project in `org`.
    pub async fn rename_project(
        &self,
        org: OrgId,
        slug: &str,
        name: &str,
    ) -> Result<Project, OrgError> {
        let name = validate_name(name, "project name")?;
        let row = sqlx::query(
            "UPDATE projects
             SET name = $3
             WHERE org_id = $1 AND slug = $2
             RETURNING id, org_id, slug, name, archived_at",
        )
        .bind(org.as_uuid())
        .bind(slug)
        .bind(name)
        .fetch_optional(self.db.pool())
        .await
        .store()?
        .ok_or(OrgError::NotFound)?;
        project_from_row(&row)
    }

    /// Archives a project in `org`.
    pub async fn archive_project(&self, org: OrgId, slug: &str) -> Result<ArchiveResult, OrgError> {
        let updated = sqlx::query(
            "UPDATE projects
             SET archived_at = now()
             WHERE org_id = $1 AND slug = $2 AND archived_at IS NULL
             RETURNING id, org_id, slug, name, archived_at",
        )
        .bind(org.as_uuid())
        .bind(slug)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        if let Some(row) = updated {
            return Ok(ArchiveResult {
                project: project_from_row(&row)?,
                changed: true,
            });
        }
        let row = sqlx::query(
            "SELECT id, org_id, slug, name, archived_at
             FROM projects
             WHERE org_id = $1 AND slug = $2",
        )
        .bind(org.as_uuid())
        .bind(slug)
        .fetch_optional(self.db.pool())
        .await
        .store()?
        .ok_or(OrgError::NotFound)?;
        Ok(ArchiveResult {
            project: project_from_row(&row)?,
            changed: false,
        })
    }

    /// Lists service accounts in `org` ordered by name.
    pub async fn list_service_accounts(
        &self,
        org: OrgId,
    ) -> Result<Vec<ServiceAccountRecord>, OrgError> {
        let rows = sqlx::query(
            "SELECT id, name, created_at
             FROM service_accounts
             WHERE org_id = $1
             ORDER BY name",
        )
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(service_account_from_row).collect()
    }

    /// Creates a service account in `org`.
    pub async fn create_service_account(
        &self,
        org: OrgId,
        name: &str,
    ) -> Result<ServiceAccountRecord, OrgError> {
        let name = validate_name(name, "service account name")?;
        let id = ServiceAccountId::new();
        let row = sqlx::query(
            "INSERT INTO service_accounts (id, org_id, name)
             VALUES ($1, $2, $3)
             RETURNING id, name, created_at",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(name)
        .fetch_one(self.db.pool())
        .await
        .store()?;
        service_account_from_row(&row)
    }

    /// Renames a service account in `org`.
    pub async fn rename_service_account(
        &self,
        org: OrgId,
        id: ServiceAccountId,
        name: &str,
    ) -> Result<ServiceAccountRecord, OrgError> {
        let name = validate_name(name, "service account name")?;
        let row = sqlx::query(
            "UPDATE service_accounts
             SET name = $3
             WHERE id = $1 AND org_id = $2
             RETURNING id, name, created_at",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(name)
        .fetch_optional(self.db.pool())
        .await
        .store()?
        .ok_or(OrgError::NotFound)?;
        service_account_from_row(&row)
    }

    /// Deletes a service account in `org`.
    pub async fn delete_service_account(
        &self,
        org: OrgId,
        id: ServiceAccountId,
    ) -> Result<(), OrgError> {
        let result = sqlx::query(
            "DELETE FROM service_accounts
             WHERE id = $1 AND org_id = $2",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .execute(self.db.pool())
        .await
        .store()?;
        if result.rows_affected() == 0 {
            return Err(OrgError::NotFound);
        }
        Ok(())
    }

    /// Lists active API keys for a service account in `org`.
    pub async fn list_service_account_keys(
        &self,
        org: OrgId,
        account: ServiceAccountId,
    ) -> Result<Vec<ApiKeyRecord>, OrgError> {
        ensure_service_account(&self.db, org, account).await?;
        let rows = sqlx::query(
            "SELECT id, name, prefix, scopes, expires_at, last_used_at, created_at
             FROM api_keys
             WHERE org_id = $1
               AND service_account_id = $2
               AND revoked_at IS NULL
             ORDER BY created_at DESC",
        )
        .bind(org.as_uuid())
        .bind(account.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(api_key_from_row).collect()
    }

    /// Creates an API key for a service account in `org`.
    pub async fn create_service_account_key(
        &self,
        org: OrgId,
        account: ServiceAccountId,
        name: &str,
        scopes: Option<Vec<Permission>>,
        expires_at: Option<OffsetDateTime>,
    ) -> Result<CreatedApiKey, OrgError> {
        let name = validate_name(name, "key name")?;
        ensure_service_account(&self.db, org, account).await?;
        let keys = ApiKeys::new(self.db.clone());
        let (id, key) = keys
            .create(
                org,
                Principal::ServiceAccount(account),
                name,
                scopes,
                expires_at,
            )
            .await?;
        let row = sqlx::query(
            "SELECT id, name, prefix, scopes, expires_at, last_used_at, created_at
             FROM api_keys
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .fetch_one(self.db.pool())
        .await
        .store()?;
        Ok(CreatedApiKey {
            record: api_key_from_row(&row)?,
            key,
        })
    }

    /// Revokes an API key belonging to a service account in `org`.
    pub async fn revoke_service_account_key(
        &self,
        org: OrgId,
        account: ServiceAccountId,
        key: ApiKeyId,
    ) -> Result<(), OrgError> {
        ensure_service_account(&self.db, org, account).await?;
        let result = sqlx::query(
            "UPDATE api_keys
             SET revoked_at = now()
             WHERE id = $1
               AND org_id = $2
               AND service_account_id = $3
               AND revoked_at IS NULL",
        )
        .bind(key.as_uuid())
        .bind(org.as_uuid())
        .bind(account.as_uuid())
        .execute(self.db.pool())
        .await
        .store()?;
        if result.rows_affected() == 0 {
            return Err(OrgError::NotFound);
        }
        Ok(())
    }
}

fn role_rank(role: BuiltinRole) -> u8 {
    match role {
        BuiltinRole::Viewer => 1,
        BuiltinRole::Member => 2,
        BuiltinRole::Admin => 3,
        BuiltinRole::Owner => 4,
    }
}

fn pick_higher(current: Option<BuiltinRole>, candidate: BuiltinRole) -> Option<BuiltinRole> {
    match current {
        Some(existing) if role_rank(existing) >= role_rank(candidate) => Some(existing),
        _ => Some(candidate),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown role: {0}")]
struct UnknownRole(String);

#[derive(Debug, thiserror::Error)]
#[error("role binding has an invalid subject")]
struct InvalidBindingSubject;

fn parse_role(name: &str) -> Result<BuiltinRole, OrgError> {
    role_from_str(name)
        .ok_or_else(|| OrgError::Store(StoreError::Backend(Box::new(UnknownRole(name.to_owned())))))
}

fn validate_slug(slug: &str) -> Result<(), OrgError> {
    let bytes = slug.as_bytes();
    let valid = bytes.len() <= 63
        && bytes
            .first()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-');
    if !valid {
        return Err(OrgError::BadRequest(
            "slug must match ^[a-z0-9][a-z0-9-]{0,62}$".to_owned(),
        ));
    }
    Ok(())
}

fn validate_name<'a>(name: &'a str, field: &str) -> Result<&'a str, OrgError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(OrgError::BadRequest(format!("{field} must not be empty")));
    }
    if trimmed.len() > MAX_NAME_LEN {
        return Err(OrgError::BadRequest(format!("{field} is too long")));
    }
    Ok(trimmed)
}

fn map_slug_error(error: sqlx::Error) -> OrgError {
    if error
        .as_database_error()
        .and_then(|db| db.code())
        .as_deref()
        == Some("23514")
    {
        return OrgError::Conflict("invalid slug".to_owned());
    }
    OrgError::from_sqlx(error)
}

fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

fn generate_invite_token() -> Result<String, OrgError> {
    let mut bytes = [0_u8; TOKEN_BYTES];
    let mut rng = SysRng;
    rng.try_fill_bytes(&mut bytes)
        .map_err(|error| OrgError::Store(StoreError::Backend(Box::new(error))))?;
    Ok(format!("{INVITE_TOKEN_PREFIX}{}", hex::encode(bytes)))
}

async fn lock_org(tx: &mut Transaction<'_, Postgres>, org: OrgId) -> Result<(), OrgError> {
    let row = sqlx::query("SELECT id FROM orgs WHERE id = $1 FOR UPDATE")
        .bind(org.as_uuid())
        .fetch_optional(&mut **tx)
        .await
        .store()?;
    if row.is_none() {
        return Err(OrgError::NotFound);
    }
    Ok(())
}

async fn actor_org_role(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    actor: Actor,
) -> Result<Option<BuiltinRole>, OrgError> {
    if actor.instance_admin {
        return Ok(Some(BuiltinRole::Owner));
    }
    let rows = match actor.principal {
        Principal::User(user) => sqlx::query(
            "SELECT rb.role
             FROM role_bindings rb
             WHERE rb.org_id = $1
               AND rb.project_id IS NULL
               AND (rb.user_id = $2
                    OR rb.team_id IN (
                        SELECT tm.team_id
                        FROM team_members tm
                        WHERE tm.user_id = $2
                    ))",
        )
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .fetch_all(&mut **tx)
        .await
        .store()?,
        Principal::ServiceAccount(account) => sqlx::query(
            "SELECT rb.role
             FROM role_bindings rb
             WHERE rb.org_id = $1
               AND rb.project_id IS NULL
               AND rb.service_account_id = $2",
        )
        .bind(org.as_uuid())
        .bind(account.as_uuid())
        .fetch_all(&mut **tx)
        .await
        .store()?,
    };
    let mut best = None;
    for row in rows {
        let name: String = row.try_get("role").store()?;
        best = pick_higher(best, parse_role(&name)?);
    }
    Ok(best)
}

async fn effective_org_role_for_user(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    user: UserId,
) -> Result<Option<BuiltinRole>, OrgError> {
    let rows = sqlx::query(
        "SELECT rb.role
         FROM role_bindings rb
         WHERE rb.org_id = $1
           AND rb.project_id IS NULL
           AND (rb.user_id = $2
                OR rb.team_id IN (
                    SELECT tm.team_id
                    FROM team_members tm
                    WHERE tm.user_id = $2
                ))",
    )
    .bind(org.as_uuid())
    .bind(user.as_uuid())
    .fetch_all(&mut **tx)
    .await
    .store()?;
    let mut best = None;
    for row in rows {
        let name: String = row.try_get("role").store()?;
        best = pick_higher(best, parse_role(&name)?);
    }
    Ok(best)
}

async fn effective_project_role_for_user(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    project: ProjectId,
    user: UserId,
) -> Result<Option<BuiltinRole>, OrgError> {
    let rows = sqlx::query(
        "SELECT rb.role
         FROM role_bindings rb
         WHERE rb.org_id = $1
           AND rb.project_id = $2
           AND (rb.user_id = $3
                OR rb.team_id IN (
                    SELECT tm.team_id
                    FROM team_members tm
                    WHERE tm.user_id = $3
                ))",
    )
    .bind(org.as_uuid())
    .bind(project.as_uuid())
    .bind(user.as_uuid())
    .fetch_all(&mut **tx)
    .await
    .store()?;
    let mut best = None;
    for row in rows {
        let name: String = row.try_get("role").store()?;
        best = pick_higher(best, parse_role(&name)?);
    }
    if best.is_some() {
        return Ok(best);
    }
    effective_org_role_for_user(tx, org, user).await
}

async fn count_org_owners(tx: &mut Transaction<'_, Postgres>, org: OrgId) -> Result<i64, OrgError> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT owner_id)
         FROM (
             SELECT rb.user_id AS owner_id
             FROM role_bindings rb
             WHERE rb.org_id = $1
               AND rb.project_id IS NULL
               AND rb.role = 'owner'
               AND rb.user_id IS NOT NULL
             UNION
             SELECT tm.user_id AS owner_id
             FROM role_bindings rb
             JOIN team_members tm ON tm.team_id = rb.team_id
             WHERE rb.org_id = $1
               AND rb.project_id IS NULL
               AND rb.role = 'owner'
         ) owners",
    )
    .bind(org.as_uuid())
    .fetch_one(&mut **tx)
    .await
    .store()?;
    Ok(count)
}

async fn ensure_org_has_owner(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
) -> Result<(), OrgError> {
    if count_org_owners(tx, org).await? == 0 {
        return Err(OrgError::Conflict(
            "organisation must keep at least one owner".to_owned(),
        ));
    }
    Ok(())
}

async fn ensure_member(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    user: UserId,
) -> Result<(), OrgError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM role_bindings rb
             WHERE rb.org_id = $1
               AND (rb.user_id = $2
                    OR rb.team_id IN (
                        SELECT tm.team_id
                        FROM team_members tm
                        WHERE tm.user_id = $2
                    ))
         )
         OR EXISTS (
             SELECT 1
             FROM team_members tm
             JOIN teams t ON t.id = tm.team_id
             WHERE t.org_id = $1 AND tm.user_id = $2
         )",
    )
    .bind(org.as_uuid())
    .bind(user.as_uuid())
    .fetch_one(&mut **tx)
    .await
    .store()?;
    if !exists {
        return Err(OrgError::NotFound);
    }
    Ok(())
}

async fn ensure_member_pool(db: &Db, org: OrgId, user: UserId) -> Result<(), OrgError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM role_bindings rb
             WHERE rb.org_id = $1
               AND (rb.user_id = $2
                    OR rb.team_id IN (
                        SELECT tm.team_id
                        FROM team_members tm
                        WHERE tm.user_id = $2
                    ))
         )
         OR EXISTS (
             SELECT 1
             FROM team_members tm
             JOIN teams t ON t.id = tm.team_id
             WHERE t.org_id = $1 AND tm.user_id = $2
         )",
    )
    .bind(org.as_uuid())
    .bind(user.as_uuid())
    .fetch_one(db.pool())
    .await
    .store()?;
    if !exists {
        return Err(OrgError::NotFound);
    }
    Ok(())
}

async fn ensure_team_in_org(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    team: TeamId,
) -> Result<(), OrgError> {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM teams WHERE id = $1 AND org_id = $2)")
            .bind(team.as_uuid())
            .bind(org.as_uuid())
            .fetch_one(&mut **tx)
            .await
            .store()?;
    if !exists {
        return Err(OrgError::NotFound);
    }
    Ok(())
}

async fn ensure_service_account(
    db: &Db,
    org: OrgId,
    account: ServiceAccountId,
) -> Result<(), OrgError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM service_accounts WHERE id = $1 AND org_id = $2
         )",
    )
    .bind(account.as_uuid())
    .bind(org.as_uuid())
    .fetch_one(db.pool())
    .await
    .store()?;
    if !exists {
        return Err(OrgError::NotFound);
    }
    Ok(())
}

async fn team_grants_owner(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    team: TeamId,
) -> Result<bool, OrgError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM role_bindings
             WHERE org_id = $1
               AND project_id IS NULL
               AND team_id = $2
               AND role = 'owner'
         )",
    )
    .bind(org.as_uuid())
    .bind(team.as_uuid())
    .fetch_one(&mut **tx)
    .await
    .store()?;
    Ok(exists)
}

async fn team_binding_roles(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    team: TeamId,
) -> Result<Vec<(BuiltinRole, Option<ProjectId>)>, OrgError> {
    let rows = sqlx::query(
        "SELECT role, project_id
         FROM role_bindings
         WHERE org_id = $1 AND team_id = $2",
    )
    .bind(org.as_uuid())
    .bind(team.as_uuid())
    .fetch_all(&mut **tx)
    .await
    .store()?;
    let mut roles = Vec::with_capacity(rows.len());
    for row in rows {
        let name: String = row.try_get("role").store()?;
        let project = row
            .try_get::<Option<Uuid>, _>("project_id")
            .store()?
            .map(ProjectId::from_uuid);
        roles.push((parse_role(&name)?, project));
    }
    Ok(roles)
}

async fn check_self_raise(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    actor: Actor,
    subject: BindingSubject,
    project: Option<ProjectId>,
    role: BuiltinRole,
) -> Result<(), OrgError> {
    let actor_user = match actor.principal {
        Principal::User(user) => user,
        Principal::ServiceAccount(account) => {
            if subject == BindingSubject::ServiceAccount(account) {
                let current = actor_org_role(tx, org, actor).await?;
                if role_rank(role) > current.map_or(0, role_rank) {
                    return Err(OrgError::Forbidden);
                }
            }
            return Ok(());
        }
    };
    let affects_actor = match subject {
        BindingSubject::User(user) => user == actor_user,
        BindingSubject::Team(team) => {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM team_members WHERE team_id = $1 AND user_id = $2
                 )",
            )
            .bind(team.as_uuid())
            .bind(actor_user.as_uuid())
            .fetch_one(&mut **tx)
            .await
            .store()?;
            exists
        }
        BindingSubject::ServiceAccount(_) => false,
    };
    if !affects_actor {
        return Ok(());
    }
    let current = match project {
        Some(project) => effective_project_role_for_user(tx, org, project, actor_user).await?,
        None => effective_org_role_for_user(tx, org, actor_user).await?,
    };
    if role_rank(role) > current.map_or(0, role_rank) {
        return Err(OrgError::Forbidden);
    }
    Ok(())
}

async fn validate_binding_scope(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    scope: BindingScope,
) -> Result<Option<ProjectId>, OrgError> {
    match scope {
        BindingScope::Org => Ok(None),
        BindingScope::Project(project) => {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM projects WHERE id = $1 AND org_id = $2
                 )",
            )
            .bind(project.as_uuid())
            .bind(org.as_uuid())
            .fetch_one(&mut **tx)
            .await
            .store()?;
            if !exists {
                return Err(OrgError::NotFound);
            }
            Ok(Some(project))
        }
    }
}

async fn validate_subject(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    subject: BindingSubject,
) -> Result<(), OrgError> {
    match subject {
        BindingSubject::User(user) => ensure_member(tx, org, user).await,
        BindingSubject::Team(team) => ensure_team_in_org(tx, org, team).await,
        BindingSubject::ServiceAccount(account) => {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM service_accounts WHERE id = $1 AND org_id = $2
                 )",
            )
            .bind(account.as_uuid())
            .bind(org.as_uuid())
            .fetch_one(&mut **tx)
            .await
            .store()?;
            if !exists {
                return Err(OrgError::NotFound);
            }
            Ok(())
        }
    }
}

async fn find_role_binding(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    project: Option<ProjectId>,
    subject: BindingSubject,
) -> Result<Option<RoleBindingRecord>, OrgError> {
    let row = match subject {
        BindingSubject::User(user) => sqlx::query(
            "SELECT id, project_id, user_id, team_id, service_account_id, role
             FROM role_bindings
             WHERE org_id = $1
               AND project_id IS NOT DISTINCT FROM $2
               AND user_id = $3",
        )
        .bind(org.as_uuid())
        .bind(project.map(|id| id.as_uuid()))
        .bind(user.as_uuid())
        .fetch_optional(&mut **tx)
        .await
        .store()?,
        BindingSubject::Team(team) => sqlx::query(
            "SELECT id, project_id, user_id, team_id, service_account_id, role
             FROM role_bindings
             WHERE org_id = $1
               AND project_id IS NOT DISTINCT FROM $2
               AND team_id = $3",
        )
        .bind(org.as_uuid())
        .bind(project.map(|id| id.as_uuid()))
        .bind(team.as_uuid())
        .fetch_optional(&mut **tx)
        .await
        .store()?,
        BindingSubject::ServiceAccount(account) => sqlx::query(
            "SELECT id, project_id, user_id, team_id, service_account_id, role
             FROM role_bindings
             WHERE org_id = $1
               AND project_id IS NOT DISTINCT FROM $2
               AND service_account_id = $3",
        )
        .bind(org.as_uuid())
        .bind(project.map(|id| id.as_uuid()))
        .bind(account.as_uuid())
        .fetch_optional(&mut **tx)
        .await
        .store()?,
    };
    row.as_ref().map(role_binding_from_row).transpose()
}

async fn upsert_role_binding(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    project: Option<ProjectId>,
    subject: BindingSubject,
    role: BuiltinRole,
) -> Result<RoleBindingRecord, OrgError> {
    let id = RoleBindingId::new();
    let (user_id, team_id, service_account_id) = match subject {
        BindingSubject::User(user) => (Some(user.as_uuid()), None, None),
        BindingSubject::Team(team) => (None, Some(team.as_uuid()), None),
        BindingSubject::ServiceAccount(account) => (None, None, Some(account.as_uuid())),
    };
    let row = sqlx::query(
        "INSERT INTO role_bindings
         (id, org_id, project_id, user_id, team_id, service_account_id, role)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (org_id, project_id, user_id, team_id, service_account_id)
         DO UPDATE SET role = EXCLUDED.role
         RETURNING id, project_id, user_id, team_id, service_account_id, role",
    )
    .bind(id.as_uuid())
    .bind(org.as_uuid())
    .bind(project.map(|id| id.as_uuid()))
    .bind(user_id)
    .bind(team_id)
    .bind(service_account_id)
    .bind(role_as_str(role))
    .fetch_one(&mut **tx)
    .await
    .store()?;
    role_binding_from_row(&row)
}

fn role_binding_from_row(row: &PgRow) -> Result<RoleBindingRecord, OrgError> {
    let id = RoleBindingId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
    let project = row
        .try_get::<Option<Uuid>, _>("project_id")
        .store()?
        .map(ProjectId::from_uuid);
    let user = row.try_get::<Option<Uuid>, _>("user_id").store()?;
    let team = row.try_get::<Option<Uuid>, _>("team_id").store()?;
    let account = row
        .try_get::<Option<Uuid>, _>("service_account_id")
        .store()?;
    let subject = match (user, team, account) {
        (Some(user), None, None) => BindingSubject::User(UserId::from_uuid(user)),
        (None, Some(team), None) => BindingSubject::Team(TeamId::from_uuid(team)),
        (None, None, Some(account)) => {
            BindingSubject::ServiceAccount(ServiceAccountId::from_uuid(account))
        }
        _ => {
            return Err(OrgError::Store(StoreError::Backend(Box::new(
                InvalidBindingSubject,
            ))));
        }
    };
    let role_name: String = row.try_get("role").store()?;
    Ok(RoleBindingRecord {
        id,
        subject,
        scope: project.map_or(BindingScope::Org, BindingScope::Project),
        role: parse_role(&role_name)?,
    })
}

struct ScopeCandidate {
    role: BuiltinRole,
    source: AccessSource,
}

async fn user_scope_candidate(
    db: &Db,
    org: OrgId,
    project: Option<ProjectId>,
    user: UserId,
) -> Result<Option<ScopeCandidate>, OrgError> {
    let rows = sqlx::query(
        "SELECT rb.role, rb.user_id IS NOT NULL AS direct, t.id AS team_id, t.name AS team_name
         FROM role_bindings rb
         LEFT JOIN teams t ON t.id = rb.team_id
         WHERE rb.org_id = $1
           AND rb.project_id IS NOT DISTINCT FROM $2
           AND (rb.user_id = $3
                OR rb.team_id IN (
                    SELECT tm.team_id
                    FROM team_members tm
                    WHERE tm.user_id = $3
                ))
         ORDER BY t.name NULLS FIRST, rb.id",
    )
    .bind(org.as_uuid())
    .bind(project.map(|id| id.as_uuid()))
    .bind(user.as_uuid())
    .fetch_all(db.pool())
    .await
    .store()?;
    let mut best: Option<(ScopeCandidate, bool)> = None;
    for row in rows {
        let name: String = row.try_get("role").store()?;
        let role = parse_role(&name)?;
        let direct: bool = row.try_get("direct").store()?;
        let source = if direct {
            if project.is_some() {
                AccessSource::ProjectBinding
            } else {
                AccessSource::OrgRole
            }
        } else {
            let team_id: Option<Uuid> = row.try_get("team_id").store()?;
            let team_name: Option<String> = row.try_get("team_name").store()?;
            match (team_id, team_name) {
                (Some(id), Some(name)) => AccessSource::Team {
                    id: TeamId::from_uuid(id),
                    name,
                },
                _ => AccessSource::OrgRole,
            }
        };
        let candidate = ScopeCandidate { role, source };
        let replace = match &best {
            None => true,
            Some((current, current_direct)) => {
                role_rank(role) > role_rank(current.role)
                    || (role_rank(role) == role_rank(current.role) && direct && !current_direct)
            }
        };
        if replace {
            best = Some((candidate, direct));
        }
    }
    Ok(best.map(|(candidate, _)| candidate))
}

async fn team_refs(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    team_ids: &[TeamId],
) -> Result<Vec<TeamRef>, OrgError> {
    if team_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT id, name
         FROM teams
         WHERE org_id = $1 AND id = ANY($2)
         ORDER BY name",
    )
    .bind(org.as_uuid())
    .bind(team_ids.iter().map(|id| id.as_uuid()).collect::<Vec<_>>())
    .fetch_all(&mut **tx)
    .await
    .store()?;
    rows.iter()
        .map(|row| {
            Ok(TeamRef {
                id: TeamId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
                name: row.try_get("name").store()?,
            })
        })
        .collect()
}

fn service_account_from_row(row: &PgRow) -> Result<ServiceAccountRecord, OrgError> {
    Ok(ServiceAccountRecord {
        id: ServiceAccountId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        name: row.try_get("name").store()?,
        created_at: row.try_get("created_at").store()?,
    })
}

fn api_key_from_row(row: &PgRow) -> Result<ApiKeyRecord, OrgError> {
    Ok(ApiKeyRecord {
        id: ApiKeyId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        name: row.try_get("name").store()?,
        prefix: row.try_get("prefix").store()?,
        scopes: row.try_get("scopes").store()?,
        expires_at: row.try_get("expires_at").store()?,
        last_used_at: row.try_get("last_used_at").store()?,
        created_at: row.try_get("created_at").store()?,
    })
}

fn project_from_row(row: &PgRow) -> Result<Project, OrgError> {
    Ok(Project {
        id: ProjectId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        org_id: OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?),
        slug: row.try_get("slug").store()?,
        name: row.try_get("name").store()?,
        archived_at: row.try_get("archived_at").store()?,
    })
}
