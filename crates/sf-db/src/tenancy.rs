//! Postgres-backed tenancy repositories.

use sf_core::{
    authz::{BuiltinRole, Principal},
    ids::{OrgId, ProjectId, UserId},
    store::{StoreError, StoreResult},
};
use sqlx::{Row, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    minions::insert_default_minion,
    passwords::{self, PasswordError},
    pool::{Db, store_error},
};

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

trait SlugStoreExt<T> {
    fn store_slug(self) -> StoreResult<T>;
}

impl<T> SlugStoreExt<T> for Result<T, sqlx::Error> {
    fn store_slug(self) -> StoreResult<T> {
        self.map_err(|err| {
            if err.as_database_error().and_then(|db| db.code()).as_deref() == Some("23514") {
                StoreError::Conflict("invalid slug".to_owned())
            } else {
                store_error(err)
            }
        })
    }
}

/// An org row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Org {
    /// The org's typed id.
    pub id: OrgId,
    /// URL-safe unique slug.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// Prepaid balance in micro-dollars.
    pub credit_micros: i64,
}

/// A user row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    /// The user's typed id.
    pub id: UserId,
    /// Email address as stored.
    pub email: String,
    /// Display name.
    pub display_name: String,
    /// Whether the user administers the whole instance.
    pub instance_admin: bool,
}

/// A project row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// The project's typed id.
    pub id: ProjectId,
    /// The org that owns the project.
    pub org_id: OrgId,
    /// URL-safe slug unique within the org.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// When the project was archived, if it has been.
    pub archived_at: Option<OffsetDateTime>,
}

/// The rows created by the first-run bootstrap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bootstrap {
    /// The instance-admin user.
    pub user: User,
    /// The first org.
    pub org: Org,
    /// The first project.
    pub project: Project,
}

/// Error from setting a user's password.
#[derive(Debug, thiserror::Error)]
pub enum SetPasswordError {
    /// The password does not meet the requirements.
    #[error(transparent)]
    Password(#[from] PasswordError),
    /// No user has the requested email address.
    #[error("no user with email {0}")]
    UserNotFound(String),
    /// The storage backend failed.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// A Postgres-backed repository for orgs, users, projects and role bindings.
pub struct Tenancy {
    db: Db,
}

impl Tenancy {
    /// Creates a tenancy repository backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Creates an org with `slug` and `name` and its default minion.
    pub async fn create_org(&self, slug: &str, name: &str) -> StoreResult<Org> {
        let id = OrgId::new();
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "INSERT INTO orgs (id, slug, name)
             VALUES ($1, $2, $3)
             RETURNING id, slug, name, credit_micros",
        )
        .bind(id.as_uuid())
        .bind(slug)
        .bind(name)
        .fetch_one(&mut *tx)
        .await
        .store_slug()?;
        let org = org_from_row(&row)?;
        insert_default_minion(&mut tx, org.id).await?;
        tx.commit().await.store()?;
        Ok(org)
    }

    /// Returns the org with `slug`, if it exists.
    pub async fn get_org_by_slug(&self, slug: &str) -> StoreResult<Option<Org>> {
        let row = sqlx::query(
            "SELECT id, slug, name, credit_micros
             FROM orgs
             WHERE slug = $1",
        )
        .bind(slug)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(org_from_row).transpose()
    }

    /// Adds `delta_micros` to the org's credit balance and returns the new balance.
    pub async fn add_credit(&self, org: OrgId, delta_micros: i64) -> StoreResult<i64> {
        self.add_credit_audited(
            org,
            delta_micros,
            AuditActor::System,
            &AuditContext::default(),
        )
        .await
    }

    /// Adds `delta_micros` to the org's credit balance and records the change.
    pub async fn add_credit_audited(
        &self,
        org: OrgId,
        delta_micros: i64,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<i64> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query("SELECT credit_micros FROM orgs WHERE id = $1 FOR UPDATE")
            .bind(org.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .store()?
            .ok_or(StoreError::NotFound)?;
        let before: i64 = row.try_get("credit_micros").store()?;
        let after = before.saturating_add(delta_micros);
        sqlx::query("UPDATE orgs SET credit_micros = $2 WHERE id = $1")
            .bind(org.as_uuid())
            .bind(after)
            .execute(&mut *tx)
            .await
            .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::CreditGranted,
                &org.to_string(),
                serde_json::json!({
                    "delta_micros": delta_micros,
                    "before_micros": before,
                    "after_micros": after,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(after)
    }

    /// Creates a user.
    pub async fn create_user(
        &self,
        email: &str,
        display_name: &str,
        instance_admin: bool,
    ) -> StoreResult<User> {
        let id = UserId::new();
        let row = sqlx::query(
            "INSERT INTO users (id, email, display_name, instance_admin)
             VALUES ($1, $2, $3, $4)
             RETURNING id, email, display_name, instance_admin",
        )
        .bind(id.as_uuid())
        .bind(email)
        .bind(display_name)
        .bind(instance_admin)
        .fetch_one(self.db.pool())
        .await
        .store()?;
        user_from_row(&row)
    }

    /// Returns the user with `email`, matching case-insensitively.
    pub async fn get_user_by_email(&self, email: &str) -> StoreResult<Option<User>> {
        let row = sqlx::query(
            "SELECT id, email, display_name, instance_admin
             FROM users
             WHERE lower(email) = lower($1)",
        )
        .bind(email)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(user_from_row).transpose()
    }

    /// Sets the password of the user with `email`, matching case-insensitively.
    ///
    /// The password must be at least ten characters long and is stored as an
    /// Argon2id PHC string.
    pub async fn set_password(&self, email: &str, password: &str) -> Result<(), SetPasswordError> {
        self.set_password_audited(
            email,
            password,
            AuditActor::System,
            &AuditContext::default(),
        )
        .await
    }

    /// Sets a user's password and records who changed it.
    pub async fn set_password_audited(
        &self,
        email: &str,
        password: &str,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<(), SetPasswordError> {
        let password = password.to_owned();
        let hash = tokio::task::spawn_blocking(move || passwords::hash_password(&password))
            .await
            .map_err(|error| SetPasswordError::Store(StoreError::Backend(Box::new(error))))??;
        let mut tx = self
            .db
            .pool()
            .begin()
            .await
            .map_err(store_error)
            .map_err(SetPasswordError::Store)?;
        let row = sqlx::query(
            "UPDATE users
             SET password_hash = $1
             WHERE lower(email) = lower($2)
             RETURNING id",
        )
        .bind(hash)
        .bind(email)
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(row) = row else {
            return Err(SetPasswordError::UserNotFound(email.to_owned()));
        };
        let user_id = UserId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
        let org_rows = sqlx::query("SELECT DISTINCT org_id FROM role_bindings WHERE user_id = $1")
            .bind(user_id.as_uuid())
            .fetch_all(&mut *tx)
            .await
            .store()?;
        let org = if org_rows.len() == 1 {
            Some(OrgId::from_uuid(
                org_rows[0].try_get::<Uuid, _>("org_id").store()?,
            ))
        } else {
            None
        };
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                org,
                actor,
                AuditAction::AuthPasswordSet,
                &user_id.to_string(),
                serde_json::json!({"email": email}),
                context,
            )
            .await?;
        tx.commit()
            .await
            .map_err(store_error)
            .map_err(SetPasswordError::Store)?;
        Ok(())
    }

    /// Creates a project inside `org`.
    pub async fn create_project(&self, org: OrgId, slug: &str, name: &str) -> StoreResult<Project> {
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
        .store_slug()?;
        project_from_row(&row)
    }

    /// Returns the project in `org` with `slug`, if it exists.
    pub async fn get_project_by_slug(
        &self,
        org: OrgId,
        slug: &str,
    ) -> StoreResult<Option<Project>> {
        let row = sqlx::query(
            "SELECT id, org_id, slug, name, archived_at
             FROM projects
             WHERE org_id = $1 AND slug = $2",
        )
        .bind(org.as_uuid())
        .bind(slug)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(project_from_row).transpose()
    }

    /// Returns the project in `org` with `id`, if it exists.
    pub async fn get_project(&self, org: OrgId, id: ProjectId) -> StoreResult<Option<Project>> {
        let row = sqlx::query(
            "SELECT id, org_id, slug, name, archived_at
             FROM projects
             WHERE org_id = $1 AND id = $2",
        )
        .bind(org.as_uuid())
        .bind(id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(project_from_row).transpose()
    }

    /// Lists the projects in `org`, ordered by slug.
    pub async fn list_projects(&self, org: OrgId) -> StoreResult<Vec<Project>> {
        let rows = sqlx::query(
            "SELECT id, org_id, slug, name, archived_at
             FROM projects
             WHERE org_id = $1
             ORDER BY slug ASC",
        )
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(project_from_row).collect()
    }

    /// Grants `role` to `principal` at org scope or on `project`, replacing an
    /// existing binding for the same principal at the same scope.
    pub async fn bind_role(
        &self,
        org: OrgId,
        project: Option<ProjectId>,
        principal: Principal,
        role: BuiltinRole,
    ) -> StoreResult<()> {
        let id = Uuid::now_v7();
        let (user_id, service_account_id) = match principal {
            Principal::User(id) => (Some(id.as_uuid()), None),
            Principal::ServiceAccount(id) => (None, Some(id.as_uuid())),
        };
        sqlx::query(
            "INSERT INTO role_bindings
             (id, org_id, project_id, user_id, service_account_id, role)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (org_id, project_id, user_id, team_id, service_account_id)
             DO UPDATE SET role = EXCLUDED.role",
        )
        .bind(id)
        .bind(org.as_uuid())
        .bind(project.map(|id| id.as_uuid()))
        .bind(user_id)
        .bind(service_account_id)
        .bind(role_as_str(role))
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(())
    }

    /// Creates the first instance-admin user, org, project and owner binding.
    ///
    /// Fails with [`StoreError::Conflict`] and changes nothing when any user
    /// already exists.
    pub async fn bootstrap(
        &self,
        admin_email: &str,
        org_slug: &str,
        project_slug: &str,
    ) -> StoreResult<Bootstrap> {
        let mut tx = self.db.pool().begin().await.store()?;
        sqlx::query("LOCK TABLE users IN EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await
            .store()?;
        let has_user: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users)")
            .fetch_one(&mut *tx)
            .await
            .store()?;
        if has_user {
            return Err(StoreError::Conflict("already bootstrapped".to_owned()));
        }

        let user_id = UserId::new();
        let user_row = sqlx::query(
            "INSERT INTO users (id, email, display_name, instance_admin)
             VALUES ($1, $2, $3, true)
             RETURNING id, email, display_name, instance_admin",
        )
        .bind(user_id.as_uuid())
        .bind(admin_email)
        .bind(admin_email)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let user = user_from_row(&user_row)?;

        let org_id = OrgId::new();
        let org_row = sqlx::query(
            "INSERT INTO orgs (id, slug, name)
             VALUES ($1, $2, $3)
             RETURNING id, slug, name, credit_micros",
        )
        .bind(org_id.as_uuid())
        .bind(org_slug)
        .bind(org_slug)
        .fetch_one(&mut *tx)
        .await
        .store_slug()?;
        let org = org_from_row(&org_row)?;
        insert_default_minion(&mut tx, org.id).await?;

        let project_id = ProjectId::new();
        let project_row = sqlx::query(
            "INSERT INTO projects (id, org_id, slug, name)
             VALUES ($1, $2, $3, $4)
             RETURNING id, org_id, slug, name, archived_at",
        )
        .bind(project_id.as_uuid())
        .bind(org.id.as_uuid())
        .bind(project_slug)
        .bind(project_slug)
        .fetch_one(&mut *tx)
        .await
        .store_slug()?;
        let project = project_from_row(&project_row)?;

        sqlx::query(
            "INSERT INTO role_bindings (id, org_id, user_id, role)
             VALUES ($1, $2, $3, 'owner')",
        )
        .bind(Uuid::now_v7())
        .bind(org.id.as_uuid())
        .bind(user.id.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;

        tx.commit().await.store()?;
        Ok(Bootstrap { user, org, project })
    }
}

pub(crate) fn role_as_str(role: BuiltinRole) -> &'static str {
    match role {
        BuiltinRole::Owner => "owner",
        BuiltinRole::Admin => "admin",
        BuiltinRole::Member => "member",
        BuiltinRole::Viewer => "viewer",
    }
}

pub(crate) fn role_from_str(role: &str) -> Option<BuiltinRole> {
    match role {
        "owner" => Some(BuiltinRole::Owner),
        "admin" => Some(BuiltinRole::Admin),
        "member" => Some(BuiltinRole::Member),
        "viewer" => Some(BuiltinRole::Viewer),
        _ => None,
    }
}

fn org_from_row(row: &PgRow) -> StoreResult<Org> {
    Ok(Org {
        id: OrgId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        slug: row.try_get("slug").store()?,
        name: row.try_get("name").store()?,
        credit_micros: row.try_get("credit_micros").store()?,
    })
}

fn user_from_row(row: &PgRow) -> StoreResult<User> {
    Ok(User {
        id: UserId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        email: row.try_get("email").store()?,
        display_name: row.try_get("display_name").store()?,
        instance_admin: row.try_get("instance_admin").store()?,
    })
}

fn project_from_row(row: &PgRow) -> StoreResult<Project> {
    Ok(Project {
        id: ProjectId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        org_id: OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?),
        slug: row.try_get("slug").store()?,
        name: row.try_get("name").store()?,
        archived_at: row.try_get("archived_at").store()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::test_db;

    #[tokio::test]
    async fn create_and_fetch_org_user_and_project() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db);

        let org = tenancy
            .create_org("acme", "Acme Inc")
            .await
            .expect("creates org");
        assert_eq!(org.slug, "acme");
        assert_eq!(org.name, "Acme Inc");
        assert_eq!(org.credit_micros, 0);
        assert_eq!(
            tenancy.get_org_by_slug("acme").await.expect("gets org"),
            Some(org.clone())
        );
        assert_eq!(
            tenancy.get_org_by_slug("missing").await.expect("gets none"),
            None
        );

        let user = tenancy
            .create_user("Alice@Example.com", "Alice", true)
            .await
            .expect("creates user");
        assert_eq!(user.email, "Alice@Example.com");
        assert_eq!(user.display_name, "Alice");
        assert!(user.instance_admin);
        assert_eq!(
            tenancy
                .get_user_by_email("alice@example.COM")
                .await
                .expect("gets user"),
            Some(user)
        );
        assert_eq!(
            tenancy
                .get_user_by_email("nobody@example.com")
                .await
                .expect("gets none"),
            None
        );

        let project = tenancy
            .create_project(org.id, "web", "Web")
            .await
            .expect("creates project");
        assert_eq!(project.org_id, org.id);
        assert_eq!(
            tenancy
                .get_project_by_slug(org.id, "web")
                .await
                .expect("gets project"),
            Some(project.clone())
        );
        let api = tenancy
            .create_project(org.id, "api", "API")
            .await
            .expect("creates second project");
        assert_eq!(
            tenancy.list_projects(org.id).await.expect("lists projects"),
            vec![api, project]
        );
    }

    #[tokio::test]
    async fn add_credit_adds_subtracts_and_rejects_unknown_org() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db);

        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        assert_eq!(
            tenancy
                .add_credit(org.id, 2_500_000)
                .await
                .expect("adds credit"),
            2_500_000
        );
        assert_eq!(
            tenancy
                .add_credit(org.id, -1_000_000)
                .await
                .expect("removes credit"),
            1_500_000
        );
        let stored = tenancy
            .get_org_by_slug("acme")
            .await
            .expect("gets org")
            .expect("org exists");
        assert_eq!(stored.credit_micros, 1_500_000);

        let missing = tenancy
            .add_credit(OrgId::new(), 100)
            .await
            .expect_err("unknown org fails");
        assert!(matches!(missing, StoreError::NotFound));
    }

    #[tokio::test]
    async fn duplicate_org_slug_is_conflict() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db);
        tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates first");
        let result = tenancy.create_org("acme", "Other").await;
        assert!(matches!(result, Err(StoreError::Conflict(_))));
    }

    #[tokio::test]
    async fn duplicate_user_email_ignoring_case_is_conflict() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db);
        tenancy
            .create_user("alice@example.com", "Alice", false)
            .await
            .expect("creates first");
        let result = tenancy
            .create_user("ALICE@EXAMPLE.COM", "Alice Again", false)
            .await;
        assert!(matches!(result, Err(StoreError::Conflict(_))));
    }

    #[tokio::test]
    async fn duplicate_project_slug_is_conflict() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db);
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        tenancy
            .create_project(org.id, "web", "Web")
            .await
            .expect("creates first");
        let result = tenancy.create_project(org.id, "web", "Other").await;
        assert!(matches!(result, Err(StoreError::Conflict(_))));
    }

    #[tokio::test]
    async fn invalid_slug_is_conflict() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db);
        let result = tenancy.create_org("Bad Slug", "Bad").await;
        assert!(matches!(result, Err(StoreError::Conflict(message)) if message == "invalid slug"));

        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let result = tenancy.create_project(org.id, "Bad_Slug", "Bad").await;
        assert!(matches!(result, Err(StoreError::Conflict(message)) if message == "invalid slug"));
    }

    #[tokio::test]
    async fn bind_role_twice_replaces_the_role() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("alice@example.com", "Alice", false)
            .await
            .expect("creates user");

        tenancy
            .bind_role(org.id, None, Principal::User(user.id), BuiltinRole::Owner)
            .await
            .expect("binds owner");
        tenancy
            .bind_role(org.id, None, Principal::User(user.id), BuiltinRole::Viewer)
            .await
            .expect("rebinds viewer");

        let rows = sqlx::query(
            "SELECT role FROM role_bindings
             WHERE org_id = $1 AND user_id = $2 AND project_id IS NULL",
        )
        .bind(org.id.as_uuid())
        .bind(user.id.as_uuid())
        .fetch_all(db.pool())
        .await
        .expect("queries bindings");
        assert_eq!(rows.len(), 1);
        let role: String = rows[0].try_get("role").expect("reads role");
        assert_eq!(role, "viewer");
    }

    #[tokio::test]
    async fn set_password_rejects_short_passwords_and_stores_a_hash() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        tenancy
            .create_user("alice@example.com", "Alice", false)
            .await
            .expect("creates user");

        let error = tenancy
            .set_password("alice@example.com", "short")
            .await
            .expect_err("short password is rejected");
        assert!(matches!(
            error,
            SetPasswordError::Password(PasswordError::TooShort)
        ));
        let stored: Option<String> =
            sqlx::query_scalar("SELECT password_hash FROM users WHERE lower(email) = $1")
                .bind("alice@example.com")
                .fetch_one(db.pool())
                .await
                .expect("reads password hash");
        assert_eq!(stored, None);

        tenancy
            .set_password("ALICE@example.com", "long-enough-password")
            .await
            .expect("sets password");
        let stored: Option<String> =
            sqlx::query_scalar("SELECT password_hash FROM users WHERE lower(email) = $1")
                .bind("alice@example.com")
                .fetch_one(db.pool())
                .await
                .expect("reads password hash");
        let stored = stored.expect("password hash is set");
        assert!(stored.starts_with("$argon2id$"));

        let missing = tenancy
            .set_password("nobody@example.com", "long-enough-password")
            .await
            .expect_err("unknown user is rejected");
        assert!(
            matches!(missing, SetPasswordError::UserNotFound(email) if email == "nobody@example.com")
        );
    }

    #[tokio::test]
    async fn bootstrap_runs_once_and_changes_nothing_afterwards() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());

        let first = tenancy
            .bootstrap("admin@example.com", "acme", "web")
            .await
            .expect("bootstraps");
        assert!(first.user.instance_admin);
        assert_eq!(first.user.email, "admin@example.com");
        assert_eq!(first.org.slug, "acme");
        assert_eq!(first.project.org_id, first.org.id);
        assert_eq!(first.project.slug, "web");

        let role: String = sqlx::query_scalar(
            "SELECT role FROM role_bindings
             WHERE org_id = $1 AND user_id = $2 AND project_id IS NULL",
        )
        .bind(first.org.id.as_uuid())
        .bind(first.user.id.as_uuid())
        .fetch_one(db.pool())
        .await
        .expect("reads owner binding");
        assert_eq!(role, "owner");

        let result = tenancy.bootstrap("other@example.com", "other", "api").await;
        assert!(
            matches!(result, Err(StoreError::Conflict(message)) if message == "already bootstrapped")
        );

        let user_count: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
            .fetch_one(db.pool())
            .await
            .expect("counts users");
        let org_count: i64 = sqlx::query_scalar("SELECT count(*) FROM orgs")
            .fetch_one(db.pool())
            .await
            .expect("counts orgs");
        let project_count: i64 = sqlx::query_scalar("SELECT count(*) FROM projects")
            .fetch_one(db.pool())
            .await
            .expect("counts projects");
        let binding_count: i64 = sqlx::query_scalar("SELECT count(*) FROM role_bindings")
            .fetch_one(db.pool())
            .await
            .expect("counts bindings");
        assert_eq!(user_count, 1);
        assert_eq!(org_count, 1);
        assert_eq!(project_count, 1);
        assert_eq!(binding_count, 1);
    }
}
