//! Pool lookup helpers.

use sf_core::{
    ids::{OrgId, PoolId, UserId},
    store::StoreResult,
};
use uuid::Uuid;

use crate::pool::{Db, store_error};

/// A user's personal pool in one organisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersonalPool {
    /// Pool identity.
    pub pool_id: PoolId,
    /// Whether the owner prefers this pool over shared capacity.
    pub preferred: bool,
}

/// Returns whether an online shared node exists in a pool `org` can use.
pub async fn has_online_node_for_org(db: &Db, org: OrgId) -> StoreResult<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1
             FROM nodes n
             JOIN pools p ON p.id = n.pool_id
             WHERE n.status = 'online'
               AND p.owner_user_id IS NULL
               AND (p.org_id = $1 OR p.org_id IS NULL)
         )",
    )
    .bind(org.as_uuid())
    .fetch_one(db.pool())
    .await
    .map_err(store_error)
}

/// Returns the personal pool owned by `owner` in `org`, when one exists.
pub async fn personal_pool(
    db: &Db,
    org: OrgId,
    owner: UserId,
) -> StoreResult<Option<PersonalPool>> {
    let row: Option<(Uuid, bool)> = sqlx::query_as(
        "SELECT id, preferred
         FROM pools
         WHERE org_id = $1 AND owner_user_id = $2",
    )
    .bind(org.as_uuid())
    .bind(owner.as_uuid())
    .fetch_optional(db.pool())
    .await
    .map_err(store_error)?;
    Ok(row.map(|(id, preferred)| PersonalPool {
        pool_id: PoolId::from_uuid(id),
        preferred,
    }))
}

/// Returns the id of the pool named `name`, owned by `org` or instance-level
/// when `org` is `None`.
pub async fn find_pool(db: &Db, org: Option<OrgId>, name: &str) -> StoreResult<Option<PoolId>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM pools
         WHERE org_id IS NOT DISTINCT FROM $1 AND name = $2",
    )
    .bind(org.map(|id| id.as_uuid()))
    .bind(name)
    .fetch_optional(db.pool())
    .await
    .map_err(store_error)?;
    Ok(id.map(PoolId::from_uuid))
}

#[cfg(test)]
mod tests {
    use sf_core::ids::PoolId;

    use super::{find_pool, has_online_node_for_org, personal_pool};
    use crate::{Tenancy, test_db};

    #[tokio::test]
    async fn find_pool_matches_name_and_scope() {
        let Some(db) = test_db().await else { return };
        let org = Tenancy::new(db.clone())
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let instance_pool = PoolId::new();
        let org_pool = PoolId::new();
        sqlx::query("INSERT INTO pools (id, org_id, name) VALUES ($1, NULL, 'default')")
            .bind(instance_pool.as_uuid())
            .execute(db.pool())
            .await
            .expect("inserts instance pool");
        sqlx::query("INSERT INTO pools (id, org_id, name) VALUES ($1, $2, 'default')")
            .bind(org_pool.as_uuid())
            .bind(org.id.as_uuid())
            .execute(db.pool())
            .await
            .expect("inserts org pool");

        assert_eq!(
            find_pool(&db, None, "default").await.expect("looks up"),
            Some(instance_pool)
        );
        assert_eq!(
            find_pool(&db, Some(org.id), "default")
                .await
                .expect("looks up"),
            Some(org_pool)
        );
        assert_eq!(
            find_pool(&db, None, "missing").await.expect("looks up"),
            None
        );
        assert_eq!(
            find_pool(&db, Some(org.id), "missing")
                .await
                .expect("looks up"),
            None
        );
    }

    #[tokio::test]
    async fn personal_pool_lookup_and_setup_node_check_ignore_personal_nodes() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("personal-pool@example.com", "Personal", false)
            .await
            .expect("creates user");
        let pool = PoolId::new();
        sqlx::query(
            "INSERT INTO pools (id, org_id, name, owner_user_id, preferred)
             VALUES ($1, $2, $3, $4, true)",
        )
        .bind(pool.as_uuid())
        .bind(org.id.as_uuid())
        .bind(format!("personal-{}", user.id))
        .bind(user.id.as_uuid())
        .execute(db.pool())
        .await
        .expect("inserts personal pool");
        let shared_pool = PoolId::new();
        sqlx::query("INSERT INTO pools (id, org_id, name) VALUES ($1, $2, 'shared')")
            .bind(shared_pool.as_uuid())
            .bind(org.id.as_uuid())
            .execute(db.pool())
            .await
            .expect("inserts shared pool");
        let node_id = sf_core::ids::NodeId::new();
        sqlx::query(
            "INSERT INTO nodes
             (id, pool_id, secret_sha256, agent_version, capabilities, capacity, status)
             VALUES ($1, $2, $3, 'test', '{}'::jsonb, '{}'::jsonb, 'online')",
        )
        .bind(node_id.as_uuid())
        .bind(pool.as_uuid())
        .bind(Vec::<u8>::new())
        .execute(db.pool())
        .await
        .expect("inserts personal node");

        let found = personal_pool(&db, org.id, user.id)
            .await
            .expect("reads personal pool")
            .expect("personal pool exists");
        assert_eq!(found.pool_id, pool);
        assert!(found.preferred);
        assert!(
            !has_online_node_for_org(&db, org.id)
                .await
                .expect("checks online nodes")
        );

        let shared_node = sf_core::ids::NodeId::new();
        sqlx::query(
            "INSERT INTO nodes
             (id, pool_id, secret_sha256, agent_version, capabilities, capacity, status)
             VALUES ($1, $2, $3, 'test', '{}'::jsonb, '{}'::jsonb, 'online')",
        )
        .bind(shared_node.as_uuid())
        .bind(shared_pool.as_uuid())
        .bind(Vec::<u8>::new())
        .execute(db.pool())
        .await
        .expect("inserts shared node");
        assert!(
            has_online_node_for_org(&db, org.id)
                .await
                .expect("checks online nodes")
        );
    }
}
