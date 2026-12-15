//! Postgres-backed usage ledger.

use async_trait::async_trait;
use sf_core::{
    authz::Principal,
    ids::{OrgId, SessionId},
    store::{StoreError, StoreResult, UsageKind, UsageLedger, UsageRecord},
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::pool::{Db, store_error};

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

fn to_u64(value: i64) -> StoreResult<u64> {
    u64::try_from(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

fn to_i64(value: u64) -> StoreResult<i64> {
    i64::try_from(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

/// A Postgres implementation of [`UsageLedger`].
pub struct PgUsageLedger {
    db: Db,
}

impl PgUsageLedger {
    /// Creates a usage ledger backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

struct Batch {
    org_ids: Vec<Uuid>,
    project_ids: Vec<Uuid>,
    user_ids: Vec<Option<Uuid>>,
    service_account_ids: Vec<Option<Uuid>>,
    session_ids: Vec<Option<Uuid>>,
    kinds: Vec<String>,
    details: Vec<serde_json::Value>,
    costs: Vec<i64>,
    timestamps: Vec<OffsetDateTime>,
}

fn prepare(records: &[UsageRecord]) -> StoreResult<Batch> {
    let mut batch = Batch {
        org_ids: Vec::with_capacity(records.len()),
        project_ids: Vec::with_capacity(records.len()),
        user_ids: Vec::with_capacity(records.len()),
        service_account_ids: Vec::with_capacity(records.len()),
        session_ids: Vec::with_capacity(records.len()),
        kinds: Vec::with_capacity(records.len()),
        details: Vec::with_capacity(records.len()),
        costs: Vec::with_capacity(records.len()),
        timestamps: Vec::with_capacity(records.len()),
    };
    for record in records {
        let (user_id, service_account_id) = match record.principal {
            Principal::User(id) => (Some(id.as_uuid()), None),
            Principal::ServiceAccount(id) => (None, Some(id.as_uuid())),
        };
        let kind = match &record.kind {
            UsageKind::Model { .. } => "model",
            UsageKind::Compute { .. } => "compute",
        };
        let detail =
            serde_json::to_value(&record.kind).map_err(|err| StoreError::Backend(Box::new(err)))?;
        batch.org_ids.push(record.org_id.as_uuid());
        batch.project_ids.push(record.project_id.as_uuid());
        batch.user_ids.push(user_id);
        batch.service_account_ids.push(service_account_id);
        batch
            .session_ids
            .push(record.session_id.map(|id| id.as_uuid()));
        batch.kinds.push(kind.to_owned());
        batch.details.push(detail);
        batch.costs.push(to_i64(record.cost_micros)?);
        batch.timestamps.push(record.ts);
    }
    Ok(batch)
}

#[async_trait]
impl UsageLedger for PgUsageLedger {
    async fn record(&self, records: Vec<UsageRecord>) -> StoreResult<()> {
        if records.is_empty() {
            return Ok(());
        }
        let batch = prepare(&records)?;
        let session_ids = batch.session_ids.clone();
        let costs = batch.costs.clone();
        let mut tx = self.db.pool().begin().await.store()?;

        sqlx::query(
            "INSERT INTO usage_records
                 (org_id, project_id, user_id, service_account_id, session_id,
                  kind, detail, cost_micros, ts)
             SELECT u.org_id, u.project_id, u.user_id, u.service_account_id,
                    u.session_id, u.kind, u.detail, u.cost_micros, u.ts
             FROM UNNEST(
                 $1::uuid[], $2::uuid[], $3::uuid[], $4::uuid[], $5::uuid[],
                 $6::text[], $7::jsonb[], $8::bigint[], $9::timestamptz[]
             ) AS u(org_id, project_id, user_id, service_account_id, session_id,
                    kind, detail, cost_micros, ts)",
        )
        .bind(batch.org_ids)
        .bind(batch.project_ids)
        .bind(batch.user_ids)
        .bind(batch.service_account_ids)
        .bind(batch.session_ids)
        .bind(batch.kinds)
        .bind(batch.details)
        .bind(batch.costs)
        .bind(batch.timestamps)
        .execute(&mut *tx)
        .await
        .store()?;

        sqlx::query(
            "UPDATE sessions AS s
             SET cost_micros = s.cost_micros + batch.total
             FROM (
                 SELECT u.session_id, SUM(u.cost_micros)::bigint AS total
                 FROM UNNEST($1::uuid[], $2::bigint[]) AS u(session_id, cost_micros)
                 WHERE u.session_id IS NOT NULL
                 GROUP BY u.session_id
             ) AS batch
             WHERE s.id = batch.session_id",
        )
        .bind(session_ids)
        .bind(costs)
        .execute(&mut *tx)
        .await
        .store()?;

        tx.commit().await.store()?;
        Ok(())
    }

    async fn session_cost_micros(&self, session: SessionId) -> StoreResult<u64> {
        let cost: Option<i64> =
            sqlx::query_scalar("SELECT cost_micros FROM sessions WHERE id = $1")
                .bind(session.as_uuid())
                .fetch_optional(self.db.pool())
                .await
                .store()?;
        let cost = cost.ok_or(StoreError::NotFound)?;
        to_u64(cost)
    }

    async fn org_cost_micros(&self, org: OrgId, since: OffsetDateTime) -> StoreResult<u64> {
        let total: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(cost_micros), 0)::bigint
             FROM usage_records
             WHERE org_id = $1 AND ts >= $2",
        )
        .bind(org.as_uuid())
        .bind(since)
        .fetch_one(self.db.pool())
        .await
        .store()?;
        to_u64(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{insert_test_session, test_db};
    use sf_core::{
        authz::Principal,
        ids::{OrgId, ProjectId, ServiceAccountId, UserId},
        session::TokenUsage,
        store::{StoreError, UsageKind, UsageRecord},
    };
    use sqlx::Row;
    use time::Duration;

    async fn session_context(db: &Db, session: SessionId) -> (OrgId, ProjectId, UserId) {
        let row = sqlx::query(
            "SELECT org_id, project_id, created_by_user_id FROM sessions WHERE id = $1",
        )
        .bind(session.as_uuid())
        .fetch_one(db.pool())
        .await
        .expect("session exists");
        (
            OrgId::from_uuid(row.try_get("org_id").expect("org id")),
            ProjectId::from_uuid(row.try_get("project_id").expect("project id")),
            UserId::from_uuid(row.try_get("created_by_user_id").expect("user id")),
        )
    }

    fn model_record(
        org: OrgId,
        project: ProjectId,
        principal: Principal,
        session: Option<SessionId>,
        cost: u64,
        ts: OffsetDateTime,
    ) -> UsageRecord {
        UsageRecord {
            org_id: org,
            project_id: project,
            principal,
            session_id: session,
            kind: UsageKind::Model {
                model: "test/model".into(),
                usage: TokenUsage {
                    input_tokens: 10,
                    cached_input_tokens: 2,
                    output_tokens: 5,
                    cost_micros: cost,
                },
            },
            cost_micros: cost,
            ts,
        }
    }

    #[tokio::test]
    async fn record_sums_model_and_compute_costs_for_session() {
        let Some(db) = test_db().await else { return };
        let session = insert_test_session(&db).await;
        let (org, project, user) = session_context(&db, session).await;
        let principal = Principal::User(user);
        let base = OffsetDateTime::UNIX_EPOCH + Duration::seconds(1_700_000_000);
        let ledger = PgUsageLedger::new(db);

        ledger
            .record(vec![
                model_record(org, project, principal, Some(session), 100, base),
                model_record(
                    org,
                    project,
                    principal,
                    Some(session),
                    50,
                    base + Duration::seconds(1),
                ),
                UsageRecord {
                    org_id: org,
                    project_id: project,
                    principal,
                    session_id: Some(session),
                    kind: UsageKind::Compute {
                        vcpu_seconds: 30,
                        memory_gib_seconds: 4,
                    },
                    cost_micros: 25,
                    ts: base + Duration::seconds(2),
                },
            ])
            .await
            .expect("records usage");

        assert_eq!(
            ledger
                .session_cost_micros(session)
                .await
                .expect("session cost"),
            175
        );
    }

    #[tokio::test]
    async fn empty_record_batch_is_a_no_op() {
        let Some(db) = test_db().await else { return };
        let ledger = PgUsageLedger::new(db);

        ledger
            .record(Vec::new())
            .await
            .expect("empty batch succeeds");
        assert_eq!(
            ledger
                .org_cost_micros(OrgId::new(), OffsetDateTime::UNIX_EPOCH)
                .await
                .expect("org cost"),
            0
        );
    }

    #[tokio::test]
    async fn record_round_trips_usage_kind_detail_and_principal() {
        let Some(db) = test_db().await else { return };
        let session = insert_test_session(&db).await;
        let (org, project, user) = session_context(&db, session).await;
        let service_account = ServiceAccountId::new();
        let base = OffsetDateTime::UNIX_EPOCH + Duration::seconds(1_700_000_000);
        let model_kind = UsageKind::Model {
            model: "anthropic/claude".into(),
            usage: TokenUsage {
                input_tokens: 100,
                cached_input_tokens: 10,
                output_tokens: 20,
                cost_micros: 80,
            },
        };
        let compute_kind = UsageKind::Compute {
            vcpu_seconds: 12,
            memory_gib_seconds: 3,
        };
        let ledger = PgUsageLedger::new(db.clone());

        ledger
            .record(vec![
                UsageRecord {
                    org_id: org,
                    project_id: project,
                    principal: Principal::User(user),
                    session_id: Some(session),
                    kind: model_kind.clone(),
                    cost_micros: 80,
                    ts: base,
                },
                UsageRecord {
                    org_id: org,
                    project_id: project,
                    principal: Principal::ServiceAccount(service_account),
                    session_id: None,
                    kind: compute_kind.clone(),
                    cost_micros: 30,
                    ts: base + Duration::seconds(1),
                },
            ])
            .await
            .expect("records usage");

        let rows = sqlx::query(
            "SELECT kind, detail, user_id, service_account_id
             FROM usage_records
             ORDER BY id ASC",
        )
        .fetch_all(db.pool())
        .await
        .expect("reads records");
        assert_eq!(rows.len(), 2);

        let first_kind: String = rows[0].try_get("kind").expect("kind");
        let first_detail: serde_json::Value = rows[0].try_get("detail").expect("detail");
        let first_user: Option<Uuid> = rows[0].try_get("user_id").expect("user id");
        let first_service_account: Option<Uuid> = rows[0]
            .try_get("service_account_id")
            .expect("service account id");
        assert_eq!(first_kind, "model");
        assert_eq!(
            serde_json::from_value::<UsageKind>(first_detail).expect("detail round trips"),
            model_kind
        );
        assert_eq!(first_user, Some(user.as_uuid()));
        assert_eq!(first_service_account, None);

        let second_kind: String = rows[1].try_get("kind").expect("kind");
        let second_detail: serde_json::Value = rows[1].try_get("detail").expect("detail");
        let second_user: Option<Uuid> = rows[1].try_get("user_id").expect("user id");
        let second_service_account: Option<Uuid> = rows[1]
            .try_get("service_account_id")
            .expect("service account id");
        assert_eq!(second_kind, "compute");
        assert_eq!(
            serde_json::from_value::<UsageKind>(second_detail).expect("detail round trips"),
            compute_kind
        );
        assert_eq!(second_user, None);
        assert_eq!(second_service_account, Some(service_account.as_uuid()));
    }

    #[tokio::test]
    async fn org_cost_respects_since_and_counts_records_without_session_for_org_only() {
        let Some(db) = test_db().await else { return };
        let session = insert_test_session(&db).await;
        let (org, project, user) = session_context(&db, session).await;
        let principal = Principal::User(user);
        let base = OffsetDateTime::UNIX_EPOCH + Duration::seconds(1_700_000_000);
        let ledger = PgUsageLedger::new(db);

        ledger
            .record(vec![
                model_record(org, project, principal, Some(session), 100, base),
                model_record(
                    org,
                    project,
                    principal,
                    None,
                    40,
                    base + Duration::seconds(10),
                ),
                model_record(
                    org,
                    project,
                    principal,
                    None,
                    7,
                    base - Duration::seconds(10),
                ),
            ])
            .await
            .expect("records usage");

        assert_eq!(
            ledger.org_cost_micros(org, base).await.expect("org cost"),
            140
        );
        assert_eq!(
            ledger
                .org_cost_micros(org, base + Duration::seconds(10))
                .await
                .expect("org cost since"),
            40
        );
        assert_eq!(
            ledger
                .session_cost_micros(session)
                .await
                .expect("session cost"),
            100
        );
        assert_eq!(
            ledger
                .org_cost_micros(OrgId::new(), base)
                .await
                .expect("other org cost"),
            0
        );
    }

    #[tokio::test]
    async fn session_cost_of_unknown_session_is_not_found() {
        let Some(db) = test_db().await else { return };
        let ledger = PgUsageLedger::new(db);

        let result = ledger.session_cost_micros(SessionId::new()).await;
        assert!(matches!(result, Err(StoreError::NotFound)));
    }
}
