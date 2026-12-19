//! Test support: isolated schemas and minimal fixtures.

use std::fmt::Display;

use sf_core::{
    ids::{NodeId, OrgId, PoolId, ProjectId, SessionId, UserId},
    policy::Policy,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use crate::pool::Db;

fn unwrap_or_panic<T, E: Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(err) => panic!("{context}: {err}"),
    }
}

/// Creates a fresh migrated schema for a test, or returns `None` without `SF_TEST_DATABASE_URL`.
pub async fn test_db() -> Option<Db> {
    let url = std::env::var("SF_TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.is_empty())?;
    let schema = format!("sf_test_{}", Uuid::now_v7().simple());

    let admin = unwrap_or_panic(
        PgPoolOptions::new().max_connections(1).connect(&url).await,
        "failed to connect to test database",
    );
    unwrap_or_panic(
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
            .execute(&admin)
            .await,
        "failed to create test schema",
    );
    admin.close().await;

    let options: PgConnectOptions = unwrap_or_panic(
        url.parse::<PgConnectOptions>(),
        "failed to parse test database url",
    )
    .options([
        ("search_path", schema.as_str()),
        ("idle_session_timeout", "5000"),
    ]);
    let pool = unwrap_or_panic(
        PgPoolOptions::new()
            .max_connections(3)
            .connect_with(options)
            .await,
        "failed to connect to test schema",
    );
    let db = Db::from_pool(pool);
    unwrap_or_panic(db.migrate().await, "failed to migrate test schema");
    Some(db)
}

/// Inserts the minimum org, user, project and session rows and returns the session id.
pub async fn insert_test_session(db: &Db) -> SessionId {
    let org_id = OrgId::new();
    let user_id = UserId::new();
    let project_id = ProjectId::new();
    let session_id = SessionId::new();

    let org_slug = format!("test-org-{}", org_id.as_uuid().simple());
    let email = format!("user-{}@example.test", user_id.as_uuid().simple());
    let project_slug = format!("test-prj-{}", project_id.as_uuid().simple());
    let policy = unwrap_or_panic(
        serde_json::to_value(Policy::default()),
        "failed to serialize default policy",
    );

    unwrap_or_panic(
        sqlx::query("INSERT INTO orgs (id, slug, name) VALUES ($1, $2, $3)")
            .bind(org_id.as_uuid())
            .bind(org_slug)
            .bind("Test Org")
            .execute(db.pool())
            .await,
        "failed to insert test org",
    );
    unwrap_or_panic(
        sqlx::query("INSERT INTO users (id, email, display_name) VALUES ($1, $2, $3)")
            .bind(user_id.as_uuid())
            .bind(email)
            .bind("Test User")
            .execute(db.pool())
            .await,
        "failed to insert test user",
    );
    unwrap_or_panic(
        sqlx::query("INSERT INTO projects (id, org_id, slug, name) VALUES ($1, $2, $3, $4)")
            .bind(project_id.as_uuid())
            .bind(org_id.as_uuid())
            .bind(project_slug)
            .bind("Test Project")
            .execute(db.pool())
            .await,
        "failed to insert test project",
    );
    unwrap_or_panic(
        sqlx::query(
            "INSERT INTO sessions
             (id, org_id, project_id, created_by_user_id, agent, model, policy, title)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(session_id.as_uuid())
        .bind(org_id.as_uuid())
        .bind(project_id.as_uuid())
        .bind(user_id.as_uuid())
        .bind("opencode")
        .bind("test/model")
        .bind(policy)
        .bind("Test session")
        .execute(db.pool())
        .await,
        "failed to insert test session",
    );

    session_id
}

/// Inserts a test pool, optionally owned by `org_id`, and returns its id.
pub async fn insert_test_pool(db: &Db, org_id: Option<OrgId>) -> PoolId {
    let pool_id = PoolId::new();
    let name = format!("test-pool-{}", pool_id.as_uuid().simple());
    unwrap_or_panic(
        sqlx::query("INSERT INTO pools (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(pool_id.as_uuid())
            .bind(org_id.map(|id| id.as_uuid()))
            .bind(name)
            .execute(db.pool())
            .await,
        "failed to insert test pool",
    );
    pool_id
}

/// Inserts a test node in `pool_id` and returns its id.
pub async fn insert_test_node(db: &Db, pool_id: PoolId) -> NodeId {
    let node_id = NodeId::new();
    let capabilities = serde_json::json!({
        "backend": "fake",
        "isolation": "micro_vm",
        "arch": "x86_64",
        "disk_snapshot": false,
        "memory_snapshot": false,
        "pause": false,
        "fork": false,
        "docker_in_guest": false,
    });
    let capacity = serde_json::json!({
        "vcpus_total": 4,
        "vcpus_free": 4,
        "memory_mib_total": 4096,
        "memory_mib_free": 4096,
        "disk_gib_total": 20,
        "disk_gib_free": 20,
    });
    unwrap_or_panic(
        sqlx::query(
            "INSERT INTO nodes
             (id, pool_id, secret_sha256, agent_version, capabilities, capacity)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(node_id.as_uuid())
        .bind(pool_id.as_uuid())
        .bind(Vec::<u8>::new())
        .bind("test")
        .bind(capabilities)
        .bind(capacity)
        .execute(db.pool())
        .await,
        "failed to insert test node",
    );
    node_id
}
