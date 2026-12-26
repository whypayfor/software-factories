//! Test support: isolated databases and minimal fixtures.

use std::{
    cell::RefCell,
    collections::BTreeSet,
    fmt::Display,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
};

use futures::future::join_all;
use sf_core::{
    ids::{NodeId, OrgId, PoolId, ProjectId, SessionId, UserId},
    policy::Policy,
};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, postgres::PgPoolOptions};
use tokio::sync::{OnceCell, oneshot};
use uuid::Uuid;

use crate::pool::{Db, MIGRATOR};

fn unwrap_or_panic<T, E: Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(err) => panic!("{context}: {err}"),
    }
}

/// Prefix of the databases created for single tests, followed by the run and a number.
const TEST_PREFIX: &str = "sf_test_db_";

/// Prefix of the migrated template databases, followed by a digest of the migrations.
const TEMPLATE_PREFIX: &str = "sf_test_template_";

/// Suffix of a template that is still being migrated.
const BUILDING_SUFFIX: &str = "_building";

/// How long a template nobody uses is kept, in seconds.
const TEMPLATE_KEPT_SECS: i64 = 60 * 60;

/// How many databases are dropped at once.
const DROP_CONNECTIONS: usize = 4;

/// How many finished databases may wait to be dropped before tests wait for the janitor.
///
/// Every database holds about 10 MB, often in memory, so they must not pile up.
const DROP_QUEUE: usize = 4;

/// The databases of this process, prepared once by its janitor thread.
static RUN: OnceCell<Run> = OnceCell::const_new();

thread_local! {
    static CREATED: RefCell<CreatedDatabases> = const { RefCell::new(CreatedDatabases(Vec::new())) };
}

/// One test process and the databases it owns.
struct Run {
    id: String,
    template: String,
    next: AtomicU64,
    finished: SyncSender<String>,
}

/// Databases created on one thread, handed to the janitor when the thread ends.
///
/// Every test runs on a thread of its own and drops its runtime before that thread ends, so
/// nothing uses the databases any more.
struct CreatedDatabases(Vec<String>);

impl Drop for CreatedDatabases {
    fn drop(&mut self) {
        if let Some(run) = RUN.get() {
            for name in self.0.drain(..) {
                let _ = run.finished.send(name);
            }
        }
    }
}

/// Creates a fresh migrated database for a test, or returns `None` without `SF_TEST_DATABASE_URL`.
pub async fn test_db() -> Option<Db> {
    Some(connect(&test_database_url().await?).await)
}

/// Creates a fresh migrated database for a test and returns its connection URL.
///
/// The database is a copy of a template that is migrated once, so tests do not wait for each
/// other's migrations. It is dropped when the thread that called this ends, so do not call this
/// from a blocking task.
pub async fn test_database_url() -> Option<String> {
    let base = base_url()?;
    let run = current_run(&base).await;
    Some(create_database(&base, run, &run.template).await)
}

/// Creates a fresh database without any migrations, or returns `None` without `SF_TEST_DATABASE_URL`.
#[cfg(test)]
pub(crate) async fn empty_test_db() -> Option<Db> {
    let base = base_url()?;
    let run = current_run(&base).await;
    Some(connect(&create_database(&base, run, "template0").await).await)
}

/// Reads `SF_TEST_DATABASE_URL`, refusing the development server of `scripts/dev-db`.
fn base_url() -> Option<String> {
    let url = std::env::var("SF_TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.is_empty())?;
    assert!(
        !is_development_server(&url),
        "SF_TEST_DATABASE_URL points at the development server; run scripts/test-db start"
    );
    Some(url)
}

fn is_development_server(url: &str) -> bool {
    url.split(['?', '&'])
        .any(|part| part.trim_end_matches('/') == "host=/tmp/sf-pg")
}

async fn connect(url: &str) -> Db {
    let pool = unwrap_or_panic(
        PgPoolOptions::new().max_connections(3).connect(url).await,
        "failed to connect to test database",
    );
    Db::from_pool(pool)
}

async fn create_database(base: &str, run: &Run, template: &str) -> String {
    let number = run.next.fetch_add(1, Ordering::Relaxed);
    let name = format!("{TEST_PREFIX}{}_{number}", run.id);
    CREATED.with_borrow_mut(|created| created.0.push(name.clone()));
    let mut admin = admin_connection(base).await;
    execute(
        &mut admin,
        format!("CREATE DATABASE \"{name}\" TEMPLATE \"{template}\""),
    )
    .await;
    unwrap_or_panic(admin.close().await, "failed to close admin connection");
    with_database(base, &name)
}

async fn current_run(base: &str) -> &'static Run {
    RUN.get_or_init(|| start_run(base.to_owned())).await
}

/// Starts the janitor thread and waits until its template is ready.
async fn start_run(base: String) -> Run {
    let id = Uuid::now_v7().simple().to_string();
    let (finished, to_drop) = sync_channel(DROP_QUEUE);
    let (ready, template) = oneshot::channel();
    let run = id.clone();
    std::thread::spawn(move || keep_databases(&base, &run, ready, &to_drop));
    Run {
        id,
        template: unwrap_or_panic(template.await, "failed to prepare test databases"),
        next: AtomicU64::new(0),
        finished,
    }
}

/// Prepares the template, deletes what dead runs left and then drops finished databases.
///
/// Its connection holds advisory locks on the run and the template until the process exits,
/// which tells other processes that both are in use.
fn keep_databases(
    base: &str,
    run: &str,
    ready: oneshot::Sender<String>,
    to_drop: &Receiver<String>,
) {
    let runtime = unwrap_or_panic(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
        "failed to build test database runtime",
    );
    let template = template_name();
    let mut admin = runtime.block_on(async {
        let mut admin = admin_connection(base).await;
        lock(&mut admin, "SELECT pg_advisory_lock(hashtext($1))", run).await;
        lock(
            &mut admin,
            "SELECT pg_advisory_lock_shared(hashtext($1))",
            &template,
        )
        .await;
        prepare_template(base, &mut admin, &template).await;
        admin
    });
    let _ = ready.send(template.clone());
    runtime.block_on(delete_abandoned_databases(&mut admin, run, &template));
    let mut connections = runtime.block_on(async {
        let mut connections = Vec::with_capacity(DROP_CONNECTIONS);
        for _ in 0..DROP_CONNECTIONS {
            connections.push(admin_connection(base).await);
        }
        connections
    });
    while let Ok(first) = to_drop.recv() {
        let names = std::iter::once(first).chain(to_drop.try_iter());
        let drops = connections
            .iter_mut()
            .zip(names)
            .map(|(connection, name)| async move { drop_database(connection, &name).await });
        runtime.block_on(join_all(drops));
    }
}

fn template_name() -> String {
    let mut hasher = Sha256::new();
    for migration in MIGRATOR.iter() {
        hasher.update(migration.version.to_be_bytes());
        hasher.update(&migration.checksum);
    }
    let digest = hex::encode(hasher.finalize());
    format!("{TEMPLATE_PREFIX}{}", &digest[..16])
}

async fn prepare_template(base: &str, admin: &mut PgConnection, name: &str) {
    let guard = "sf_test_template";
    lock(admin, "SELECT pg_advisory_lock(hashtext($1))", guard).await;
    let exists: bool = unwrap_or_panic(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
            .bind(name)
            .fetch_one(&mut *admin)
            .await,
        "failed to look up test template",
    );
    if exists {
        mark_used(admin, name).await;
    } else {
        let building = format!("{name}{BUILDING_SUFFIX}");
        execute(
            admin,
            format!("DROP DATABASE IF EXISTS \"{building}\" WITH (FORCE)"),
        )
        .await;
        execute(
            admin,
            format!("CREATE DATABASE \"{building}\" TEMPLATE template0"),
        )
        .await;
        mark_used(admin, &building).await;
        let db = connect(&with_database(base, &building)).await;
        unwrap_or_panic(db.migrate().await, "failed to migrate test template");
        db.pool().close().await;
        execute(
            admin,
            format!("ALTER DATABASE \"{building}\" RENAME TO \"{name}\""),
        )
        .await;
    }
    lock(admin, "SELECT pg_advisory_unlock(hashtext($1))", guard).await;
}

/// Records the current time on a template, as a comment in seconds since 1970.
async fn mark_used(admin: &mut PgConnection, name: &str) {
    let now: i64 = unwrap_or_panic(
        sqlx::query_scalar("SELECT extract(epoch FROM now())::bigint")
            .fetch_one(&mut *admin)
            .await,
        "failed to read the database time",
    );
    execute(admin, format!("COMMENT ON DATABASE \"{name}\" IS '{now}'")).await;
}

/// Deletes databases whose process is gone and templates that are no longer used.
async fn delete_abandoned_databases(admin: &mut PgConnection, run: &str, template: &str) {
    let databases: Vec<(String, Option<i64>)> = unwrap_or_panic(
        sqlx::query_as(
            "SELECT datname::text,
                    extract(epoch FROM now())::bigint
                        - substring(shobj_description(oid, 'pg_database') FROM '^[0-9]+$')::bigint
             FROM pg_database",
        )
        .fetch_all(&mut *admin)
        .await,
        "failed to list test databases",
    );
    let owners: BTreeSet<&str> = databases
        .iter()
        .filter_map(|(name, unused_secs)| owner_of(name, *unused_secs))
        .filter(|owner| *owner != run && *owner != template)
        .collect();
    for owner in owners {
        let abandoned: bool = unwrap_or_panic(
            sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtext($1))")
                .bind(owner)
                .fetch_one(&mut *admin)
                .await,
            "failed to check the owner of a test database",
        );
        if abandoned {
            for (name, unused_secs) in &databases {
                if owner_of(name, *unused_secs) == Some(owner) {
                    drop_database(admin, name).await;
                }
            }
            lock(admin, "SELECT pg_advisory_unlock(hashtext($1))", owner).await;
        }
    }
}

/// Returns the name whose lock protects a deletable database, or `None` for one to leave alone.
fn owner_of(name: &str, unused_secs: Option<i64>) -> Option<&str> {
    if let Some(rest) = name.strip_prefix(TEST_PREFIX) {
        let (run, number) = rest.split_once('_')?;
        return (Uuid::try_parse(run).is_ok() && number.parse::<u64>().is_ok()).then_some(run);
    }
    name.strip_prefix(TEMPLATE_PREFIX)?;
    (unused_secs? > TEMPLATE_KEPT_SECS).then(|| name.strip_suffix(BUILDING_SUFFIX).unwrap_or(name))
}

async fn drop_database(admin: &mut PgConnection, name: &str) {
    let statement = format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)");
    if let Err(error) = sqlx::query(sqlx::AssertSqlSafe(statement))
        .execute(admin)
        .await
    {
        tracing::debug!(database = %name, %error, "failed to drop a test database");
    }
}

async fn lock(admin: &mut PgConnection, statement: &'static str, name: &str) {
    unwrap_or_panic(
        sqlx::query(statement).bind(name).execute(admin).await,
        "failed to change a test database lock",
    );
}

/// Connects to the `postgres` database, because advisory locks only work within one database.
async fn admin_connection(base: &str) -> PgConnection {
    unwrap_or_panic(
        PgConnection::connect(&with_database(base, "postgres")).await,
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
    use std::time::Duration;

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
    fn only_the_development_server_is_refused() {
        assert!(is_development_server("postgres:///sf_test?host=/tmp/sf-pg"));
        assert!(is_development_server(
            "postgres:///a?user=b&host=/tmp/sf-pg/"
        ));
        assert!(!is_development_server(
            "postgres:///sf_test?host=/tmp/sf-test-pg"
        ));
        assert!(!is_development_server(
            "postgres://postgres@localhost:5432/sf_test"
        ));
    }

    const DEAD_RUN: &str = "0190163d86947000800000000000abcd";

    #[test]
    fn only_test_databases_and_unused_templates_have_a_deletable_owner() {
        let database = format!("{TEST_PREFIX}{DEAD_RUN}_7");
        assert_eq!(owner_of(&database, None), Some(DEAD_RUN));
        assert_eq!(owner_of("sf_test_template_ab", Some(3599)), None);
        assert_eq!(owner_of("sf_test_template_ab", None), None);
        assert_eq!(
            owner_of("sf_test_template_ab", Some(3601)),
            Some("sf_test_template_ab")
        );
        assert_eq!(
            owner_of("sf_test_template_ab_building", Some(3601)),
            Some("sf_test_template_ab")
        );
        for kept in [
            "sf_demo",
            "sf",
            "sf_test",
            "sf_test_db_demo",
            "sf_test_db_x_1",
        ] {
            assert_eq!(owner_of(kept, Some(1_000_000)), None, "{kept}");
        }
    }

    async fn exists(admin: &mut PgConnection, name: &str) -> bool {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
            .bind(name)
            .fetch_one(admin)
            .await
            .expect("looks up database")
    }

    #[tokio::test]
    async fn database_is_dropped_when_the_thread_of_its_test_ends() {
        let Some(base) = base_url() else {
            return;
        };
        let name = std::thread::spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("builds runtime")
                .block_on(async {
                    let db = test_db().await.expect("creates database");
                    sqlx::query_scalar::<_, String>("SELECT current_database()::text")
                        .fetch_one(db.pool())
                        .await
                        .expect("reads name")
                })
        })
        .join()
        .expect("test thread ends");
        let mut admin = admin_connection(&base).await;
        for _ in 0..600 {
            if !exists(&mut admin, &name).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{name} was not dropped");
    }

    #[tokio::test]
    async fn only_databases_without_a_living_owner_are_deleted() {
        let Some(base) = base_url() else {
            return;
        };
        let live_run = Uuid::now_v7().simple().to_string();
        let dead_run = Uuid::now_v7().simple().to_string();
        let id = Uuid::now_v7().simple().to_string();
        let live = format!("{TEST_PREFIX}{live_run}_0");
        let dead = format!("{TEST_PREFIX}{dead_run}_0");
        let held_template = format!("{TEMPLATE_PREFIX}held{id}");
        let old_template = format!("{TEMPLATE_PREFIX}old{id}");
        let recent_template = format!("{TEMPLATE_PREFIX}new{id}");

        let mut owner = admin_connection(&base).await;
        for name in [&live_run, &held_template] {
            lock(
                &mut owner,
                "SELECT pg_advisory_lock_shared(hashtext($1))",
                name,
            )
            .await;
        }
        let mut admin = admin_connection(&base).await;
        for name in [
            &live,
            &dead,
            &held_template,
            &old_template,
            &recent_template,
        ] {
            execute(&mut admin, format!("CREATE DATABASE \"{name}\"")).await;
        }
        for name in [&held_template, &old_template] {
            execute(&mut admin, format!("COMMENT ON DATABASE \"{name}\" IS '1'")).await;
        }
        mark_used(&mut admin, &recent_template).await;

        let this_run = current_run(&base).await;
        delete_abandoned_databases(&mut admin, &this_run.id, &this_run.template).await;

        for name in [&dead, &old_template] {
            for _ in 0..600 {
                if !exists(&mut admin, name).await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(!exists(&mut admin, name).await, "{name} was not deleted");
        }
        assert!(exists(&mut admin, &live).await);
        assert!(exists(&mut admin, &held_template).await);
        assert!(exists(&mut admin, &recent_template).await);
        assert!(exists(&mut admin, &this_run.template).await);
        for name in [&live, &held_template, &recent_template] {
            drop_database(&mut admin, name).await;
        }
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
