//! Test support: isolated databases and minimal fixtures.

use std::{
    fmt::Display,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures::future::join_all;
use sf_core::{
    ids::{NodeId, OrgId, PoolId, ProjectId, SessionId, UserId},
    policy::Policy,
};
use sha2::{Digest, Sha256};
use sqlx::{
    Connection, PgConnection,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::sync::OnceCell;
use uuid::Uuid;

use crate::pool::{Db, MIGRATOR};

fn unwrap_or_panic<T, E: Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(err) => panic!("{context}: {err}"),
    }
}

/// How old an unused test database must be before a later run deletes it.
const STALE_AFTER: Duration = Duration::from_secs(5 * 60);

/// How many databases are deleted at once; concurrent deletions share one Postgres checkpoint.
const CLEANUP_CONNECTIONS: usize = 16;

/// Prefix of the databases created for single tests.
const TEST_PREFIX: &str = "sf_test_db_";

/// Name of the migrated template database, prepared once per process.
static TEMPLATE: OnceCell<String> = OnceCell::const_new();

/// Creates a fresh migrated database for a test, or returns `None` without `SF_TEST_DATABASE_URL`.
pub async fn test_db() -> Option<Db> {
    Some(connect(&test_database_url().await?).await)
}

/// Creates a fresh migrated database for a test and returns its connection URL.
///
/// The database is a copy of a template that is migrated once, so tests do not wait for each
/// other's migrations. Databases left behind by earlier runs are deleted.
pub async fn test_database_url() -> Option<String> {
    let base = base_url()?;
    let template = TEMPLATE
        .get_or_init(|| async { prepare_template(&base).await })
        .await;
    Some(create_database(&base, Some(template)).await)
}

/// Creates a fresh database without any migrations, or returns `None` without `SF_TEST_DATABASE_URL`.
#[cfg(test)]
pub(crate) async fn empty_test_db() -> Option<Db> {
    Some(connect(&create_database(&base_url()?, None).await).await)
}

fn base_url() -> Option<String> {
    std::env::var("SF_TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.is_empty())
}

/// Opens a small pool whose idle connections Postgres closes after a second.
///
/// Server state built by tests can outlive them, and would keep these connections until the
/// process exits. The pool checks a connection before reusing it, so a closed one is replaced.
async fn connect(url: &str) -> Db {
    let options = unwrap_or_panic(
        url.parse::<PgConnectOptions>(),
        "failed to parse test database url",
    )
    .options([("idle_session_timeout", "1000")]);
    let pool = unwrap_or_panic(
        PgPoolOptions::new()
            .max_connections(3)
            .connect_with(options)
            .await,
        "failed to connect to test database",
    );
    Db::from_pool(pool)
}

async fn create_database(base: &str, template: Option<&str>) -> String {
    let name = format!("{TEST_PREFIX}{}", Uuid::now_v7().simple());
    let mut admin = admin_connection(base).await;
    let template = template.unwrap_or("template0");
    execute(
        &mut admin,
        format!("CREATE DATABASE \"{name}\" TEMPLATE \"{template}\""),
    )
    .await;
    unwrap_or_panic(admin.close().await, "failed to close admin connection");
    with_database(base, &name)
}

async fn prepare_template(base: &str) -> String {
    let mut hasher = Sha256::new();
    for migration in MIGRATOR.iter() {
        hasher.update(migration.version.to_be_bytes());
        hasher.update(&migration.checksum);
    }
    let digest = hex::encode(hasher.finalize());
    let name = format!("sf_test_template_{}", &digest[..16]);

    let mut admin = admin_connection(base).await;
    execute(
        &mut admin,
        "SELECT pg_advisory_lock(hashtext('sf_test_template'))".to_owned(),
    )
    .await;
    let exists: bool = unwrap_or_panic(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
            .bind(&name)
            .fetch_one(&mut admin)
            .await,
        "failed to look up test template",
    );
    if !exists {
        let building = format!("{name}_building");
        execute(
            &mut admin,
            format!("DROP DATABASE IF EXISTS \"{building}\" WITH (FORCE)"),
        )
        .await;
        execute(
            &mut admin,
            format!("CREATE DATABASE \"{building}\" TEMPLATE template0"),
        )
        .await;
        let db = connect(&with_database(base, &building)).await;
        unwrap_or_panic(db.migrate().await, "failed to migrate test template");
        db.pool().close().await;
        execute(
            &mut admin,
            format!("ALTER DATABASE \"{building}\" RENAME TO \"{name}\""),
        )
        .await;
    }
    unwrap_or_panic(admin.close().await, "failed to close admin connection");
    delete_stale_databases_in_background(base.to_owned());
    name
}

/// Deletes old test databases on a thread of its own, so no test waits for it.
///
/// The process may exit before it is done; the next run continues where it stopped.
fn delete_stale_databases_in_background(base: String) {
    std::thread::spawn(move || {
        let runtime = unwrap_or_panic(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build(),
            "failed to build cleanup runtime",
        );
        runtime.block_on(async {
            let mut admin = admin_connection(&base).await;
            let only_cleaner: bool = unwrap_or_panic(
                sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtext('sf_test_cleanup'))")
                    .fetch_one(&mut admin)
                    .await,
                "failed to lock test database cleanup",
            );
            if only_cleaner {
                delete_stale_databases(&base, &mut admin).await;
            }
        });
    });
}

async fn delete_stale_databases(base: &str, admin: &mut PgConnection) {
    let names: Vec<String> = unwrap_or_panic(
        sqlx::query_scalar("SELECT datname::text FROM pg_database WHERE starts_with(datname, $1)")
            .bind(TEST_PREFIX)
            .fetch_all(&mut *admin)
            .await,
        "failed to list test databases",
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let stale: Vec<String> = names
        .into_iter()
        .filter(|name| is_stale(name, now))
        .collect();
    let share = stale.len().div_ceil(CLEANUP_CONNECTIONS).max(1);
    join_all(stale.chunks(share).map(|names| async move {
        let mut connection = admin_connection(base).await;
        for name in names {
            let statement = format!("DROP DATABASE IF EXISTS \"{name}\"");
            if let Err(error) = sqlx::query(sqlx::AssertSqlSafe(statement))
                .execute(&mut connection)
                .await
            {
                tracing::debug!(database = %name, %error, "kept a test database still in use");
            }
        }
    }))
    .await;
}

fn is_stale(name: &str, now: Duration) -> bool {
    name.strip_prefix(TEST_PREFIX)
        .and_then(|id| Uuid::try_parse(id).ok())
        .and_then(|id| id.get_timestamp())
        .is_some_and(|created| {
            let (secs, nanos) = created.to_unix();
            now.saturating_sub(Duration::new(secs, nanos)) > STALE_AFTER
        })
}

async fn admin_connection(base: &str) -> PgConnection {
    unwrap_or_panic(
        PgConnection::connect(base).await,
        "failed to connect to test database",
    )
}

async fn execute(connection: &mut PgConnection, statement: String) {
    unwrap_or_panic(
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(connection)
            .await,
        "failed to prepare test database",
    );
}

/// Returns `base` with its database name replaced by `name`.
#[must_use]
pub fn with_database(base: &str, name: &str) -> String {
    let (location, query) = match base.split_once('?') {
        Some((location, query)) => (location, Some(query)),
        None => (base, None),
    };
    let authority = location.find("://").map_or(0, |at| at + 3);
    let server = location[authority..]
        .find('/')
        .map_or(location, |at| &location[..authority + at]);
    match query {
        Some(query) => format!("{server}/{name}?{query}"),
        None => format!("{server}/{name}"),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_name_is_replaced_in_socket_and_tcp_urls() {
        assert_eq!(
            with_database("postgres:///sf_test?host=/tmp/sf-pg", "copy"),
            "postgres:///copy?host=/tmp/sf-pg"
        );
        assert_eq!(
            with_database("postgres://user:pw@localhost:5432/sf_test", "copy"),
            "postgres://user:pw@localhost:5432/copy"
        );
        assert_eq!(
            with_database("postgres://localhost", "copy"),
            "postgres://localhost/copy"
        );
    }

    #[test]
    fn only_old_test_databases_are_stale() {
        let name = "sf_test_db_0190163d86947000800000000000abcd";
        let created = Duration::from_millis(0x0190_163d_8694);
        assert!(!is_stale(name, created + Duration::from_secs(4 * 60)));
        assert!(is_stale(name, created + Duration::from_secs(6 * 60)));
        assert!(!is_stale("sf_test_db_demo", created + STALE_AFTER * 2));
        assert!(!is_stale("sf_demo", created + STALE_AFTER * 2));
    }

    #[tokio::test]
    async fn test_databases_are_migrated_and_isolated() {
        let Some(first) = test_db().await else {
            return;
        };
        let Some(second) = test_db().await else {
            return;
        };
        insert_test_session(&first).await;
        let count = "SELECT count(*) FROM sessions";
        let in_first: i64 = sqlx::query_scalar(count)
            .fetch_one(first.pool())
            .await
            .expect("counts sessions");
        let in_second: i64 = sqlx::query_scalar(count)
            .fetch_one(second.pool())
            .await
            .expect("counts sessions");
        assert_eq!((in_first, in_second), (1, 0));
    }
}
