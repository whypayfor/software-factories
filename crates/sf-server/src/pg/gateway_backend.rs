//! Postgres-backed gateway backend.

use std::sync::Arc;

use async_trait::async_trait;
use sf_core::{
    ids::SessionId,
    session::{EventBody, NewSessionEvent, TokenUsage},
    store::{BusMessage, EventBus, EventStore, StoreError, UsageKind, UsageLedger, UsageRecord},
};
use sf_db::{Db, ProviderKind as DbProviderKind, Providers, Sessions};
use sf_gateway::{
    pricing::ModelPrice,
    upstream::{GatewayBackend, GatewayError, ProviderKind, SessionGrant, Upstream},
};
use time::OffsetDateTime;

/// A [`GatewayBackend`] backed by Postgres.
pub struct PgGatewayBackend {
    db: Db,
    providers: Providers,
    sessions: Sessions,
    ledger: Arc<dyn UsageLedger>,
    events: Arc<dyn EventStore>,
    bus: Arc<dyn EventBus>,
}

impl PgGatewayBackend {
    /// Creates a gateway backend from its Postgres repositories and storage seams.
    #[must_use]
    pub fn new(
        db: Db,
        providers: Providers,
        sessions: Sessions,
        ledger: Arc<dyn UsageLedger>,
        events: Arc<dyn EventStore>,
        bus: Arc<dyn EventBus>,
    ) -> Self {
        Self {
            db,
            providers,
            sessions,
            ledger,
            events,
            bus,
        }
    }
}

#[async_trait]
impl GatewayBackend for PgGatewayBackend {
    async fn grant(&self, session: SessionId) -> Result<Option<SessionGrant>, GatewayError> {
        let session = self
            .sessions
            .get(session)
            .await
            .map_err(GatewayError::new)?;
        Ok(session
            .filter(|session| !session.status.is_terminal())
            .map(|session| SessionGrant {
                session_id: session.id,
                policy: session.policy,
            }))
    }

    async fn resolve(
        &self,
        session: SessionId,
        model: &str,
    ) -> Result<Option<Upstream>, GatewayError> {
        let Some((provider_name, model_name)) = model.split_once('/') else {
            return Ok(None);
        };
        let Some(session) = self
            .sessions
            .get(session)
            .await
            .map_err(GatewayError::new)?
        else {
            return Ok(None);
        };
        let Some(provider) = self
            .providers
            .resolve_model(session.org_id, provider_name, model_name)
            .await
            .map_err(GatewayError::new)?
        else {
            return Ok(None);
        };
        let kind = match provider.kind {
            DbProviderKind::Anthropic => ProviderKind::Anthropic,
            DbProviderKind::OpenAi => ProviderKind::OpenAi,
            DbProviderKind::OpenAiCompatible => ProviderKind::OpenAiCompatible,
            DbProviderKind::Bedrock => return Ok(None),
        };
        let base_url = match (kind, provider.base_url) {
            (_, Some(base_url)) => base_url,
            (ProviderKind::Anthropic, None) => "https://api.anthropic.com".to_owned(),
            (ProviderKind::OpenAi, None) => "https://api.openai.com/v1".to_owned(),
            (ProviderKind::OpenAiCompatible, None) => return Ok(None),
        };
        let price = self
            .providers
            .price_for_provider(provider.id, provider.kind, model_name)
            .await
            .map_err(GatewayError::new)?
            .map(|row| ModelPrice {
                input_micros_per_mtok: row.input_micros_per_mtok,
                cached_input_micros_per_mtok: row.cached_input_micros_per_mtok,
                output_micros_per_mtok: row.output_micros_per_mtok,
            })
            .unwrap_or_default();
        Ok(Some(Upstream {
            kind,
            base_url,
            api_key: provider.credential,
            model: model_name.to_owned(),
            price,
        }))
    }

    async fn check_budget(&self, session: SessionId) -> Result<bool, GatewayError> {
        let Some(session) = self
            .sessions
            .get(session)
            .await
            .map_err(GatewayError::new)?
        else {
            return Ok(false);
        };
        if let Some(max_cost) = session.policy.max_session_cost_micros {
            let cost = self
                .ledger
                .session_cost_micros(session.id)
                .await
                .map_err(GatewayError::new)?;
            if cost >= max_cost {
                return Ok(false);
            }
        }
        let goal_budget: Option<(Option<i64>, i64)> = sqlx::query_as(
            "SELECT g.max_cost_micros,
                    COALESCE((
                        SELECT sum(s2.cost_micros)::bigint
                        FROM sessions s2
                        WHERE s2.goal_id = g.id
                    ), 0)
             FROM sessions s
             JOIN goals g ON g.id = s.goal_id
             WHERE s.id = $1",
        )
        .bind(session.id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .map_err(GatewayError::new)?;
        if let Some((Some(max_cost), cost)) = goal_budget
            && cost >= max_cost
        {
            return Ok(false);
        }
        let credit: Option<i64> =
            sqlx::query_scalar("SELECT credit_micros FROM orgs WHERE id = $1")
                .bind(session.org_id.as_uuid())
                .fetch_optional(self.db.pool())
                .await
                .map_err(GatewayError::new)?;
        let Some(credit) = credit else {
            return Ok(false);
        };
        if credit <= 0 {
            let has_own_enabled = self
                .providers
                .has_enabled_scoped_for_org(session.org_id)
                .await
                .map_err(GatewayError::new)?;
            if !has_own_enabled {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn record(
        &self,
        session: SessionId,
        model: &str,
        usage: TokenUsage,
    ) -> Result<(), GatewayError> {
        let Some(session) = self
            .sessions
            .get(session)
            .await
            .map_err(GatewayError::new)?
        else {
            return Err(GatewayError::new(StoreError::NotFound));
        };
        let now = OffsetDateTime::now_utc();
        let record = UsageRecord {
            org_id: session.org_id,
            project_id: session.project_id,
            principal: session.created_by,
            session_id: Some(session.id),
            kind: UsageKind::Model {
                model: model.to_owned(),
                usage,
            },
            cost_micros: usage.cost_micros,
            ts: now,
        };
        self.ledger
            .record(vec![record])
            .await
            .map_err(GatewayError::new)?;

        let event = NewSessionEvent {
            run_id: None,
            ts: now,
            body: EventBody::ModelUsage {
                model: model.to_owned(),
                usage,
            },
        };
        let stored = self
            .events
            .append(session.id, vec![event])
            .await
            .map_err(GatewayError::new)?;
        let last_seq = match stored.last() {
            Some(event) => event.seq,
            None => self
                .events
                .last_seq(session.id)
                .await
                .map_err(GatewayError::new)?,
        };
        self.bus
            .publish(session.id, BusMessage::Appended { last_seq })
            .await
            .map_err(GatewayError::new)?;

        if let Some((provider_name, _)) = model.split_once('/')
            && let Some(provider) = self
                .providers
                .resolve(session.org_id, provider_name)
                .await
                .map_err(GatewayError::new)?
            && provider.platform
        {
            let cost = i64::try_from(usage.cost_micros).map_err(GatewayError::new)?;
            sqlx::query("UPDATE orgs SET credit_micros = credit_micros - $2 WHERE id = $1")
                .bind(session.org_id.as_uuid())
                .bind(cost)
                .execute(self.db.pool())
                .await
                .map_err(GatewayError::new)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        Router,
        body::{Body, to_bytes},
        extract::{Request, State as AxumState},
        http::{HeaderMap, StatusCode, header},
        response::Response,
    };
    use futures::StreamExt;
    use http_body_util::BodyExt;
    use serde_json::Value;
    use sf_core::{
        authz::Principal,
        ids::{GoalId, OrgId, ProjectId, SessionId, UserId},
        policy::Policy,
        session::{EventBody, Session, SessionStatus, TokenUsage},
        store::{BusMessage, EventStore, UsageKind, UsageLedger, UsageRecord},
    };
    use sf_db::{
        ModelPriceRow, NewSession, PgEventBus, PgEventStore, PgUsageLedger,
        ProviderKind as DbProviderKind, Providers, SecretKey, Sessions, Tenancy, test_db,
    };
    use sf_gateway::{
        pricing::ModelPrice,
        proxy::{GatewayState, router as gateway_router},
        token::{SESSION_TOKEN_TTL, TokenSigner},
        upstream::{GatewayBackend, ProviderKind},
    };
    use sqlx::Row;
    use time::{Duration, OffsetDateTime};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    const KEY_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const TOKEN_SECRET: &[u8] = b"test-secret-0123456789abcdef0123456789";
    const UPSTREAM_KEY: &str = "sk-stored-upstream-key";

    const OPENAI_STREAM: &str = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\
\n\
data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":250,\"total_tokens\":1250,\"prompt_tokens_details\":{\"cached_tokens\":400}}}\n\
\n\
data: [DONE]\n\
\n";

    const ANTHROPIC_STREAM: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet\",\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":20,\"cache_read_input_tokens\":300,\"output_tokens\":1}}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":50}}\n\
\n";

    struct Env {
        db: Db,
        org: OrgId,
        project: ProjectId,
        user: UserId,
        providers: Providers,
        sessions: Sessions,
    }

    async fn env_from(db: Db) -> Env {
        let tenancy = Tenancy::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("alice@example.com", "Alice", false)
            .await
            .expect("creates user");
        let project = tenancy
            .create_project(org.id, "web", "Web")
            .await
            .expect("creates project");
        let providers =
            Providers::new(db.clone(), SecretKey::from_hex(KEY_HEX).expect("valid key"));
        let sessions = Sessions::new(db.clone());
        Env {
            db,
            org: org.id,
            project: project.id,
            user: user.id,
            providers,
            sessions,
        }
    }

    async fn create_session_with_model(env: &Env, policy: Policy, model: &str) -> Session {
        env.sessions
            .create(NewSession {
                org_id: env.org,
                project_id: env.project,
                created_by: Principal::User(env.user),
                requested_by: None,
                instructions: String::new(),
                agent: "opencode".to_owned(),
                model: model.to_owned(),
                policy,
                title: "Test session".to_owned(),
            })
            .await
            .expect("creates session")
    }

    async fn create_session(env: &Env, policy: Policy) -> Session {
        create_session_with_model(env, policy, "acme/gpt-4o-mini").await
    }

    async fn backend_with_bus(env: &Env) -> (PgGatewayBackend, Arc<PgEventBus>) {
        let bus = Arc::new(PgEventBus::start(env.db.clone()).await.expect("starts bus"));
        let backend = PgGatewayBackend::new(
            env.db.clone(),
            env.providers.clone(),
            Sessions::new(env.db.clone()),
            Arc::new(PgUsageLedger::new(env.db.clone())),
            Arc::new(PgEventStore::new(env.db.clone())),
            bus.clone(),
        );
        (backend, bus)
    }

    async fn backend(env: &Env) -> PgGatewayBackend {
        backend_with_bus(env).await.0
    }

    async fn set_credit(db: &Db, org: OrgId, credit: i64) {
        sqlx::query("UPDATE orgs SET credit_micros = $2 WHERE id = $1")
            .bind(org.as_uuid())
            .bind(credit)
            .execute(db.pool())
            .await
            .expect("sets credit");
    }

    async fn credit(db: &Db, org: OrgId) -> i64 {
        sqlx::query_scalar("SELECT credit_micros FROM orgs WHERE id = $1")
            .bind(org.as_uuid())
            .fetch_one(db.pool())
            .await
            .expect("reads credit")
    }

    async fn session_cost(db: &Db, session: SessionId) -> i64 {
        sqlx::query_scalar("SELECT cost_micros FROM sessions WHERE id = $1")
            .bind(session.as_uuid())
            .fetch_one(db.pool())
            .await
            .expect("reads session cost")
    }

    async fn record_cost(env: &Env, session: SessionId, cost_micros: u64) {
        let usage = TokenUsage {
            cost_micros,
            ..TokenUsage::default()
        };
        PgUsageLedger::new(env.db.clone())
            .record(vec![UsageRecord {
                org_id: env.org,
                project_id: env.project,
                principal: Principal::User(env.user),
                session_id: Some(session),
                kind: UsageKind::Model {
                    model: "acme/gpt".to_owned(),
                    usage,
                },
                cost_micros,
                ts: OffsetDateTime::now_utc(),
            }])
            .await
            .expect("records usage");
    }

    async fn create_goal(env: &Env, max_cost_micros: Option<i64>) -> GoalId {
        let goal = GoalId::new();
        sqlx::query(
            "INSERT INTO goals
             (id, org_id, project_id, name, visibility, max_cost_micros, created_by)
             VALUES ($1, $2, $3, 'Gateway goal', 'private', $4, $5)",
        )
        .bind(goal.as_uuid())
        .bind(env.org.as_uuid())
        .bind(env.project.as_uuid())
        .bind(max_cost_micros)
        .bind(env.user.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("creates goal");
        goal
    }

    async fn assign_goal_session(env: &Env, session: SessionId, goal: GoalId, role: &str) {
        sqlx::query(
            "UPDATE sessions
             SET goal_id = $2, goal_role = $3
             WHERE id = $1",
        )
        .bind(session.as_uuid())
        .bind(goal.as_uuid())
        .bind(role)
        .execute(env.db.pool())
        .await
        .expect("assigns goal session");
    }

    #[tokio::test]
    async fn grant_returns_policy_for_live_sessions_and_none_for_missing_or_terminal() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db).await;
        let backend = backend(&env).await;

        assert!(
            backend
                .grant(SessionId::new())
                .await
                .expect("grants missing session")
                .is_none()
        );

        let policy = Policy {
            max_session_cost_micros: Some(123),
            ..Policy::default()
        };
        let session = create_session(&env, policy.clone()).await;
        let grant = backend
            .grant(session.id)
            .await
            .expect("grants live session")
            .expect("live session has a grant");
        assert_eq!(grant.session_id, session.id);
        assert_eq!(grant.policy, policy);

        for status in [
            SessionStatus::Completed,
            SessionStatus::Cancelled,
            SessionStatus::Failed,
        ] {
            let terminal = create_session(&env, Policy::default()).await;
            env.sessions
                .set_status(terminal.id, status)
                .await
                .expect("sets terminal status");
            assert!(
                backend
                    .grant(terminal.id)
                    .await
                    .expect("grants terminal session")
                    .is_none(),
                "terminal session {status:?} should have no grant"
            );
        }
    }

    #[tokio::test]
    async fn resolve_returns_none_for_malformed_unknown_and_unsupported_providers() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db).await;
        let backend = backend(&env).await;
        let session = create_session(&env, Policy::default()).await;

        assert!(
            backend
                .resolve(session.id, "no-slash")
                .await
                .expect("resolves malformed model")
                .is_none()
        );
        assert!(
            backend
                .resolve(session.id, "missing/model")
                .await
                .expect("resolves unknown provider")
                .is_none()
        );
        assert!(
            backend
                .resolve(SessionId::new(), "missing/model")
                .await
                .expect("resolves unknown session")
                .is_none()
        );

        env.providers
            .create(
                Some(env.org),
                "compatible",
                DbProviderKind::OpenAiCompatible,
                None,
                "key",
            )
            .await
            .expect("creates compatible provider");
        assert!(
            backend
                .resolve(session.id, "compatible/model")
                .await
                .expect("resolves compatible without url")
                .is_none()
        );

        env.providers
            .create(
                Some(env.org),
                "bedrock",
                DbProviderKind::Bedrock,
                Some("https://bedrock.test"),
                "key",
            )
            .await
            .expect("creates bedrock provider");
        assert!(
            backend
                .resolve(session.id, "bedrock/model")
                .await
                .expect("resolves bedrock")
                .is_none()
        );
    }

    #[tokio::test]
    async fn resolve_applies_default_base_urls_and_prices() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db).await;
        let backend = backend(&env).await;
        let session = create_session(&env, Policy::default()).await;

        env.providers
            .create(
                Some(env.org),
                "anthropic",
                DbProviderKind::Anthropic,
                None,
                "anthropic-key",
            )
            .await
            .expect("creates anthropic provider");
        let anthropic = backend
            .resolve(session.id, "anthropic/claude-sonnet")
            .await
            .expect("resolves anthropic")
            .expect("anthropic exists");
        assert_eq!(anthropic.kind, ProviderKind::Anthropic);
        assert_eq!(anthropic.base_url, "https://api.anthropic.com");
        assert_eq!(anthropic.api_key, "anthropic-key");
        assert_eq!(anthropic.model, "claude-sonnet");
        assert_eq!(anthropic.price, ModelPrice::default());

        env.providers
            .set_price(
                DbProviderKind::Anthropic,
                "claude-sonnet",
                ModelPriceRow {
                    input_micros_per_mtok: 3_000_000,
                    cached_input_micros_per_mtok: 300_000,
                    output_micros_per_mtok: 15_000_000,
                },
            )
            .await
            .expect("sets price");
        let priced = backend
            .resolve(session.id, "anthropic/claude-sonnet")
            .await
            .expect("resolves priced anthropic")
            .expect("anthropic exists");
        assert_eq!(
            priced.price,
            ModelPrice {
                input_micros_per_mtok: 3_000_000,
                cached_input_micros_per_mtok: 300_000,
                output_micros_per_mtok: 15_000_000,
            }
        );

        env.providers
            .create(
                Some(env.org),
                "openai",
                DbProviderKind::OpenAi,
                None,
                "openai-key",
            )
            .await
            .expect("creates openai provider");
        let openai = backend
            .resolve(session.id, "openai/gpt-4o")
            .await
            .expect("resolves openai")
            .expect("openai exists");
        assert_eq!(openai.kind, ProviderKind::OpenAi);
        assert_eq!(openai.base_url, "https://api.openai.com/v1");
        assert_eq!(openai.api_key, "openai-key");
        assert_eq!(openai.model, "gpt-4o");

        env.providers
            .create(
                Some(env.org),
                "custom",
                DbProviderKind::OpenAiCompatible,
                Some("http://upstream.test/v1"),
                "custom-key",
            )
            .await
            .expect("creates custom provider");
        let custom = backend
            .resolve(session.id, "custom/org/model")
            .await
            .expect("resolves custom")
            .expect("custom exists");
        assert_eq!(custom.kind, ProviderKind::OpenAiCompatible);
        assert_eq!(custom.base_url, "http://upstream.test/v1");
        assert_eq!(custom.api_key, "custom-key");
        assert_eq!(custom.model, "org/model");
    }

    #[tokio::test]
    async fn providers_bill_each_org_at_their_own_model_prices() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db.clone()).await;
        let tenancy = Tenancy::new(db.clone());
        let other_org = tenancy
            .create_org("other", "Other")
            .await
            .expect("creates other org")
            .id;
        let other_user = tenancy
            .create_user("bob@example.com", "Bob", false)
            .await
            .expect("creates other user")
            .id;
        let other_project = tenancy
            .create_project(other_org, "web", "Web")
            .await
            .expect("creates other project")
            .id;
        let (base_url, _requests) = spawn_upstream(MockResponse {
            content_type: "text/event-stream",
            body: OPENAI_STREAM.as_bytes().to_vec(),
        })
        .await;
        let default_price = ModelPriceRow {
            input_micros_per_mtok: 2_000_000,
            cached_input_micros_per_mtok: 200_000,
            output_micros_per_mtok: 10_000_000,
        };
        env.providers
            .set_price(
                DbProviderKind::OpenAiCompatible,
                "gpt-4o-mini",
                default_price,
            )
            .await
            .expect("sets default price");
        let acme_provider = env
            .providers
            .create(
                Some(env.org),
                "acme",
                DbProviderKind::OpenAiCompatible,
                Some(&base_url),
                UPSTREAM_KEY,
            )
            .await
            .expect("creates acme provider");
        let other_provider = env
            .providers
            .create(
                Some(other_org),
                "other-acme",
                DbProviderKind::OpenAiCompatible,
                Some(&base_url),
                UPSTREAM_KEY,
            )
            .await
            .expect("creates other provider");
        env.providers
            .replace_provider_prices(
                acme_provider,
                DbProviderKind::OpenAiCompatible,
                &[(
                    "gpt-4o-mini".to_owned(),
                    ModelPriceRow {
                        input_micros_per_mtok: 3_000_000,
                        cached_input_micros_per_mtok: 300_000,
                        output_micros_per_mtok: 15_000_000,
                    },
                )],
            )
            .await
            .expect("sets acme prices");
        env.providers
            .replace_provider_prices(
                other_provider,
                DbProviderKind::OpenAiCompatible,
                &[(
                    "gpt-4o-mini".to_owned(),
                    ModelPriceRow {
                        input_micros_per_mtok: 1_000_000,
                        cached_input_micros_per_mtok: 100_000,
                        output_micros_per_mtok: 5_000_000,
                    },
                )],
            )
            .await
            .expect("sets other prices");
        env.providers
            .create(
                Some(env.org),
                "fallback",
                DbProviderKind::OpenAiCompatible,
                Some(&base_url),
                UPSTREAM_KEY,
            )
            .await
            .expect("creates fallback provider");

        let acme_session = create_session(&env, Policy::default()).await;
        let other_session = env
            .sessions
            .create(NewSession {
                org_id: other_org,
                project_id: other_project,
                created_by: Principal::User(other_user),
                requested_by: None,
                instructions: String::new(),
                agent: "opencode".to_owned(),
                model: "other-acme/gpt-4o-mini".to_owned(),
                policy: Policy::default(),
                title: "Other session".to_owned(),
            })
            .await
            .expect("creates other session");
        let fallback_session =
            create_session_with_model(&env, Policy::default(), "fallback/gpt-4o-mini").await;
        let (backend, _bus) = backend_with_bus(&env).await;
        let signer = TokenSigner::new(TOKEN_SECRET).expect("valid token secret");
        let state = GatewayState {
            backend: Arc::new(backend),
            signer: Arc::new(signer),
            http: Default::default(),
            allow_private_providers: true,
        };
        for (session_id, model, expected_cost) in [
            (acme_session.id, "acme/gpt-4o-mini", 5670),
            (other_session.id, "other-acme/gpt-4o-mini", 1890),
            (fallback_session.id, "fallback/gpt-4o-mini", 3780),
        ] {
            let token = state
                .signer
                .mint(session_id, OffsetDateTime::now_utc() + Duration::minutes(5));
            let body = format!(
                r#"{{"model":"{model}","stream":true,"messages":[{{"role":"user","content":"hello"}}]}}"#
            );
            let response = gateway_router(state.clone())
                .oneshot(openai_request(&token, &body))
                .await
                .expect("router handles request");
            assert_eq!(response.status(), StatusCode::OK);
            let _ = response
                .into_body()
                .collect()
                .await
                .expect("response body collects");
            assert_eq!(
                session_cost(&env.db, session_id).await,
                expected_cost,
                "unexpected cost for {model}"
            );
        }
        assert_eq!(
            env.providers
                .price(DbProviderKind::OpenAiCompatible, "gpt-4o-mini")
                .await
                .expect("reads default price"),
            Some(default_price)
        );
    }

    #[tokio::test]
    async fn check_budget_refuses_when_session_cost_reaches_policy_cap() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db).await;
        set_credit(&env.db, env.org, 1_000).await;
        let backend = backend(&env).await;

        let uncapped = create_session(&env, Policy::default()).await;
        assert!(
            backend
                .check_budget(uncapped.id)
                .await
                .expect("checks uncapped budget")
        );

        let capped = create_session(
            &env,
            Policy {
                max_session_cost_micros: Some(100),
                ..Policy::default()
            },
        )
        .await;
        assert!(
            backend
                .check_budget(capped.id)
                .await
                .expect("checks fresh capped budget")
        );
        record_cost(&env, capped.id, 99).await;
        assert!(
            backend
                .check_budget(capped.id)
                .await
                .expect("checks below cap")
        );
        record_cost(&env, capped.id, 1).await;
        assert!(
            !backend
                .check_budget(capped.id)
                .await
                .expect("checks at cap")
        );
        record_cost(&env, capped.id, 50).await;
        assert!(
            !backend
                .check_budget(capped.id)
                .await
                .expect("checks above cap")
        );
    }

    #[tokio::test]
    async fn gateway_respects_provider_model_access_per_org() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db.clone()).await;
        let tenancy = Tenancy::new(db.clone());
        let other_org = tenancy
            .create_org("other", "Other")
            .await
            .expect("creates other org")
            .id;
        let other_user = tenancy
            .create_user("bob@example.com", "Bob", false)
            .await
            .expect("creates other user")
            .id;
        let other_project = tenancy
            .create_project(other_org, "web", "Web")
            .await
            .expect("creates other project")
            .id;
        let price = ModelPriceRow {
            input_micros_per_mtok: 1_000_000,
            cached_input_micros_per_mtok: 0,
            output_micros_per_mtok: 2_000_000,
        };
        let id = env
            .providers
            .create_instance_audited(
                "scoped",
                DbProviderKind::OpenAiCompatible,
                Some("http://upstream.test/v1"),
                UPSTREAM_KEY,
                &[
                    ("m1".to_owned(), price),
                    ("m2".to_owned(), price),
                    ("m3".to_owned(), price),
                ],
                false,
                sf_db::AuditActor::System,
                &sf_db::AuditContext::default(),
            )
            .await
            .expect("creates provider");
        env.providers
            .set_access_audited(
                id,
                false,
                &[(env.org, Some(vec!["m1".to_owned(), "m2".to_owned()]))],
                sf_db::AuditActor::System,
                &sf_db::AuditContext::default(),
            )
            .await
            .expect("sets access");
        let acme_session = create_session_with_model(&env, Policy::default(), "scoped/m1").await;
        let other_session = env
            .sessions
            .create(NewSession {
                org_id: other_org,
                project_id: other_project,
                created_by: Principal::User(other_user),
                requested_by: None,
                instructions: String::new(),
                agent: "opencode".to_owned(),
                model: "scoped/m1".to_owned(),
                policy: Policy::default(),
                title: "Other session".to_owned(),
            })
            .await
            .expect("creates other session");
        let backend = backend(&env).await;
        assert!(
            backend
                .resolve(acme_session.id, "scoped/m1")
                .await
                .expect("resolves")
                .is_some()
        );
        assert!(
            backend
                .resolve(acme_session.id, "scoped/m2")
                .await
                .expect("resolves")
                .is_some()
        );
        assert!(
            backend
                .resolve(acme_session.id, "scoped/m3")
                .await
                .expect("resolves")
                .is_none()
        );
        assert!(
            backend
                .resolve(other_session.id, "scoped/m1")
                .await
                .expect("resolves")
                .is_none()
        );
        assert!(
            backend
                .resolve(other_session.id, "scoped/m3")
                .await
                .expect("resolves")
                .is_none()
        );

        env.providers
            .set_access_audited(
                id,
                true,
                &[],
                sf_db::AuditActor::System,
                &sf_db::AuditContext::default(),
            )
            .await
            .expect("opens access");
        assert!(
            backend
                .resolve(other_session.id, "scoped/m3")
                .await
                .expect("resolves")
                .is_some()
        );
        env.providers
            .set_access_audited(
                id,
                false,
                &[],
                sf_db::AuditActor::System,
                &sf_db::AuditContext::default(),
            )
            .await
            .expect("closes access");
        assert!(
            backend
                .resolve(acme_session.id, "scoped/m1")
                .await
                .expect("resolves")
                .is_none()
        );
    }

    #[tokio::test]
    async fn check_budget_refuses_when_goal_total_cost_reaches_goal_cap() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db).await;
        set_credit(&env.db, env.org, 1_000).await;
        let backend = backend(&env).await;
        let goal = create_goal(&env, Some(150)).await;
        let policy = Policy {
            max_session_cost_micros: Some(1_000),
            ..Policy::default()
        };
        let first = create_session(&env, policy.clone()).await;
        let second = create_session(&env, policy).await;
        assign_goal_session(&env, first.id, goal, "agent").await;
        assign_goal_session(&env, second.id, goal, "orchestrator").await;

        assert!(
            backend
                .check_budget(first.id)
                .await
                .expect("checks first goal session")
        );
        assert!(
            backend
                .check_budget(second.id)
                .await
                .expect("checks second goal session")
        );
        record_cost(&env, first.id, 100).await;
        assert!(
            backend
                .check_budget(second.id)
                .await
                .expect("checks second goal session below cap")
        );
        record_cost(&env, first.id, 50).await;
        assert!(
            !backend
                .check_budget(first.id)
                .await
                .expect("checks first goal session at cap")
        );
        assert!(
            !backend
                .check_budget(second.id)
                .await
                .expect("checks second goal session at cap"),
            "a goal's total spend cap must cover every session of the goal"
        );

        let lowered = create_goal(&env, None).await;
        let session = create_session(&env, Policy::default()).await;
        assign_goal_session(&env, session.id, lowered, "agent").await;
        assert!(
            backend
                .check_budget(session.id)
                .await
                .expect("checks uncapped goal")
        );
        record_cost(&env, session.id, 200).await;
        sqlx::query("UPDATE goals SET max_cost_micros = 100 WHERE id = $1")
            .bind(lowered.as_uuid())
            .execute(env.db.pool())
            .await
            .expect("lowers goal cap");
        assert!(
            !backend
                .check_budget(session.id)
                .await
                .expect("checks lowered goal cap"),
            "lowering a goal's spend cap must stop its existing sessions"
        );
    }

    #[tokio::test]
    async fn check_budget_requires_credit_unless_org_has_enabled_own_provider() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db).await;
        let backend = backend(&env).await;
        let session = create_session(&env, Policy::default()).await;

        assert!(
            !backend
                .check_budget(session.id)
                .await
                .expect("checks zero credit without provider")
        );

        env.providers
            .create(
                None,
                "platform",
                DbProviderKind::OpenAi,
                None,
                "platform-key",
            )
            .await
            .expect("creates platform provider");
        assert!(
            !backend
                .check_budget(session.id)
                .await
                .expect("checks zero credit with only platform provider")
        );

        set_credit(&env.db, env.org, 1).await;
        assert!(
            backend
                .check_budget(session.id)
                .await
                .expect("checks positive credit")
        );

        set_credit(&env.db, env.org, 0).await;
        let own = env
            .providers
            .create(
                Some(env.org),
                "own",
                DbProviderKind::OpenAi,
                None,
                "own-key",
            )
            .await
            .expect("creates own provider");
        env.providers
            .set_enabled(own, false)
            .await
            .expect("disables own provider");
        assert!(
            !backend
                .check_budget(session.id)
                .await
                .expect("checks zero credit with disabled own provider")
        );

        env.providers
            .set_enabled(own, true)
            .await
            .expect("enables own provider");
        set_credit(&env.db, env.org, -50).await;
        assert!(
            backend
                .check_budget(session.id)
                .await
                .expect("checks negative credit with enabled own provider")
        );
    }

    #[tokio::test]
    async fn record_writes_ledger_event_and_charges_credit_only_for_platform_providers() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db).await;
        let (backend, bus) = backend_with_bus(&env).await;
        let session = create_session(&env, Policy::default()).await;
        env.providers
            .create(
                Some(env.org),
                "own",
                DbProviderKind::OpenAi,
                None,
                "own-key",
            )
            .await
            .expect("creates own provider");
        env.providers
            .create(
                None,
                "platform",
                DbProviderKind::OpenAi,
                None,
                "platform-key",
            )
            .await
            .expect("creates platform provider");
        set_credit(&env.db, env.org, 500).await;
        let mut stream = bus.subscribe(session.id).await.expect("subscribes");

        let usage = TokenUsage {
            input_tokens: 10,
            cached_input_tokens: 2,
            output_tokens: 5,
            cost_micros: 123,
        };
        backend
            .record(session.id, "own/gpt", usage)
            .await
            .expect("records own usage");

        let row = sqlx::query(
            "SELECT org_id, project_id, user_id, service_account_id, session_id,
                    kind, detail, cost_micros
             FROM usage_records
             WHERE session_id = $1",
        )
        .bind(session.id.as_uuid())
        .fetch_one(env.db.pool())
        .await
        .expect("reads usage record");
        assert_eq!(
            OrgId::from_uuid(row.try_get("org_id").expect("org id")),
            env.org
        );
        assert_eq!(
            ProjectId::from_uuid(row.try_get("project_id").expect("project id")),
            env.project
        );
        assert_eq!(
            row.try_get::<Option<Uuid>, _>("user_id").expect("user id"),
            Some(env.user.as_uuid())
        );
        assert_eq!(
            row.try_get::<Option<Uuid>, _>("service_account_id")
                .expect("service account id"),
            None
        );
        assert_eq!(
            row.try_get::<Option<Uuid>, _>("session_id")
                .expect("session id"),
            Some(session.id.as_uuid())
        );
        assert_eq!(row.try_get::<String, _>("kind").expect("kind"), "model");
        let detail: Value = row.try_get("detail").expect("detail");
        assert_eq!(
            serde_json::from_value::<UsageKind>(detail).expect("usage kind round trips"),
            UsageKind::Model {
                model: "own/gpt".to_owned(),
                usage,
            }
        );
        assert_eq!(row.try_get::<i64, _>("cost_micros").expect("cost"), 123);
        assert_eq!(session_cost(&env.db, session.id).await, 123);
        assert_eq!(credit(&env.db, env.org).await, 500);

        let events = PgEventStore::new(env.db.clone())
            .read(session.id, 0, 10)
            .await
            .expect("reads events");
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].body,
            EventBody::ModelUsage {
                model: "own/gpt".to_owned(),
                usage,
            }
        );
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("receives bus message")
            .expect("stream yields message");
        assert_eq!(message, BusMessage::Appended { last_seq: 1 });

        backend
            .record(session.id, "platform/gpt", usage)
            .await
            .expect("records platform usage");
        assert_eq!(credit(&env.db, env.org).await, 377);
        assert_eq!(session_cost(&env.db, session.id).await, 246);

        set_credit(&env.db, env.org, 50).await;
        backend
            .record(session.id, "platform/gpt", usage)
            .await
            .expect("records platform usage past zero credit");
        assert_eq!(credit(&env.db, env.org).await, -73);
    }

    #[derive(Clone)]
    struct MockResponse {
        content_type: &'static str,
        body: Vec<u8>,
    }

    #[derive(Debug)]
    struct RecordedRequest {
        path: String,
        headers: HeaderMap,
        body: Vec<u8>,
    }

    #[derive(Clone)]
    struct MockState {
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        response: MockResponse,
    }

    async fn mock_handler(AxumState(state): AxumState<MockState>, request: Request) -> Response {
        let path = request.uri().path().to_owned();
        let headers = request.headers().clone();
        let body = to_bytes(request.into_body(), usize::MAX)
            .await
            .expect("mock request body collects")
            .to_vec();
        state
            .requests
            .lock()
            .expect("mock requests lock")
            .push(RecordedRequest {
                path,
                headers,
                body,
            });
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, state.response.content_type)
            .body(Body::from(state.response.body))
            .expect("mock response builds")
    }

    async fn spawn_upstream(response: MockResponse) -> (String, Arc<Mutex<Vec<RecordedRequest>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock upstream binds");
        let address = listener.local_addr().expect("mock upstream address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let state = MockState {
            requests: Arc::clone(&requests),
            response,
        };
        let app = Router::new().fallback(mock_handler).with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("mock upstream serves");
        });
        (format!("http://{address}"), requests)
    }

    fn openai_request(token: &str, body: &str) -> Request {
        Request::builder()
            .method("POST")
            .uri("/openai/v1/chat/completions")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(body.to_owned()))
            .expect("request builds")
    }

    fn token_minted_ago(signer: &TokenSigner, session: SessionId, age: Duration) -> String {
        signer.mint(session, OffsetDateTime::now_utc() - age + SESSION_TOKEN_TTL)
    }

    async fn json_error_response(state: &GatewayState, request: Request) -> (StatusCode, Value) {
        let response = gateway_router(state.clone())
            .oneshot(request)
            .await
            .expect("router handles request");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("response body collects")
            .to_bytes();
        let body = serde_json::from_slice(&bytes).expect("error body is json");
        (status, body)
    }

    #[tokio::test]
    async fn gateway_session_token_lasts_for_the_session_and_ends_with_it() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db).await;
        let (base_url, _requests) = spawn_upstream(MockResponse {
            content_type: "text/event-stream",
            body: OPENAI_STREAM.as_bytes().to_vec(),
        })
        .await;
        env.providers
            .create(
                Some(env.org),
                "acme",
                DbProviderKind::OpenAiCompatible,
                Some(&base_url),
                UPSTREAM_KEY,
            )
            .await
            .expect("creates provider");
        let signer = TokenSigner::new(TOKEN_SECRET).expect("valid token secret");
        let state = GatewayState {
            backend: Arc::new(backend(&env).await),
            signer: Arc::new(TokenSigner::new(TOKEN_SECRET).expect("valid token secret")),
            http: Default::default(),
            allow_private_providers: true,
        };
        let live = create_session(&env, Policy::default()).await;
        env.sessions
            .set_status(live.id, SessionStatus::Running)
            .await
            .expect("sets running status");
        let body = r#"{"model":"acme/gpt-4o-mini","stream":true,"messages":[{"role":"user","content":"hello"}]}"#;
        for age in [Duration::minutes(61), Duration::days(30)] {
            let token = token_minted_ago(&signer, live.id, age);
            let response = gateway_router(state.clone())
                .oneshot(openai_request(&token, body))
                .await
                .expect("router handles request");
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "token minted {age:?} ago"
            );
            let _ = response
                .into_body()
                .collect()
                .await
                .expect("response body collects");
        }

        let bad_signer =
            TokenSigner::new(b"other-secret-0123456789abcdef01234567").expect("valid other secret");
        let bad_token = token_minted_ago(&bad_signer, live.id, Duration::ZERO);
        let (invalid_status, invalid_body) =
            json_error_response(&state, openai_request(&bad_token, body)).await;
        assert_eq!(invalid_status, StatusCode::UNAUTHORIZED);

        for status in [
            SessionStatus::Completed,
            SessionStatus::Cancelled,
            SessionStatus::Failed,
        ] {
            let terminal = create_session(&env, Policy::default()).await;
            env.sessions
                .set_status(terminal.id, status)
                .await
                .expect("sets terminal status");
            let token = token_minted_ago(&signer, terminal.id, Duration::minutes(1));
            let (response_status, response_body) =
                json_error_response(&state, openai_request(&token, body)).await;
            assert_eq!(
                (response_status, &response_body),
                (invalid_status, &invalid_body),
                "terminal session {status:?}"
            );
        }
    }

    fn anthropic_request(token: &str, body: &str) -> Request {
        Request::builder()
            .method("POST")
            .uri("/gateway/anthropic/v1/messages")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-api-key", token)
            .body(Body::from(body.to_owned()))
            .expect("request builds")
    }

    #[tokio::test]
    async fn proxy_passes_streamed_openai_completion_and_enforces_session_cap() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db).await;
        let (base_url, requests) = spawn_upstream(MockResponse {
            content_type: "text/event-stream",
            body: OPENAI_STREAM.as_bytes().to_vec(),
        })
        .await;
        env.providers
            .create(
                Some(env.org),
                "acme",
                DbProviderKind::OpenAiCompatible,
                Some(&base_url),
                UPSTREAM_KEY,
            )
            .await
            .expect("creates provider");
        env.providers
            .set_price(
                DbProviderKind::OpenAiCompatible,
                "gpt-4o-mini",
                ModelPriceRow {
                    input_micros_per_mtok: 3_000_000,
                    cached_input_micros_per_mtok: 300_000,
                    output_micros_per_mtok: 15_000_000,
                },
            )
            .await
            .expect("sets price");
        let session = create_session(
            &env,
            Policy {
                max_session_cost_micros: Some(5670),
                ..Policy::default()
            },
        )
        .await;
        let (backend, _bus) = backend_with_bus(&env).await;
        let signer = TokenSigner::new(TOKEN_SECRET).expect("valid token secret");
        let token = signer.mint(session.id, OffsetDateTime::now_utc() + Duration::minutes(5));
        let state = GatewayState {
            backend: Arc::new(backend),
            signer: Arc::new(signer),
            http: Default::default(),
            allow_private_providers: true,
        };

        let body = r#"{"model":"acme/gpt-4o-mini","stream":true,"messages":[{"role":"user","content":"hello"}]}"#;
        let response = gateway_router(state.clone())
            .oneshot(openai_request(&token, body))
            .await
            .expect("router handles request");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("response body collects")
            .to_bytes();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes.as_ref(), OPENAI_STREAM.as_bytes());

        {
            let recorded = requests.lock().expect("requests lock");
            assert_eq!(recorded.len(), 1);
            let upstream_request = &recorded[0];
            assert_eq!(upstream_request.path, "/chat/completions");
            let expected_authorization = format!("Bearer {UPSTREAM_KEY}");
            assert_eq!(
                upstream_request
                    .headers
                    .get(header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok()),
                Some(expected_authorization.as_str())
            );
            let sent_body: Value =
                serde_json::from_slice(&upstream_request.body).expect("upstream body is json");
            assert_eq!(sent_body["model"], "gpt-4o-mini");
            assert_eq!(sent_body["stream_options"]["include_usage"], true);
        }

        let expected_usage = TokenUsage {
            input_tokens: 600,
            cached_input_tokens: 400,
            output_tokens: 250,
            cost_micros: 5670,
        };
        assert_eq!(session_cost(&env.db, session.id).await, 5670);
        let rows = sqlx::query(
            "SELECT detail, cost_micros
             FROM usage_records
             WHERE session_id = $1",
        )
        .bind(session.id.as_uuid())
        .fetch_all(env.db.pool())
        .await
        .expect("reads usage records");
        assert_eq!(rows.len(), 1);
        let detail: Value = rows[0].try_get("detail").expect("detail");
        assert_eq!(
            serde_json::from_value::<UsageKind>(detail).expect("usage kind round trips"),
            UsageKind::Model {
                model: "acme/gpt-4o-mini".to_owned(),
                usage: expected_usage,
            }
        );
        assert_eq!(
            rows[0].try_get::<i64, _>("cost_micros").expect("cost"),
            5670
        );

        let events = PgEventStore::new(env.db.clone())
            .read(session.id, 0, 10)
            .await
            .expect("reads events");
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].body,
            EventBody::ModelUsage {
                model: "acme/gpt-4o-mini".to_owned(),
                usage: expected_usage,
            }
        );

        let second = gateway_router(state)
            .oneshot(openai_request(&token, body))
            .await
            .expect("router handles second request");
        assert_eq!(second.status(), StatusCode::PAYMENT_REQUIRED);
        let second_bytes = second
            .into_body()
            .collect()
            .await
            .expect("second body collects")
            .to_bytes();
        let error_body: Value = serde_json::from_slice(&second_bytes).expect("error body is json");
        assert_eq!(error_body["error"]["code"], "budget_exhausted");
        assert_eq!(requests.lock().expect("requests lock").len(), 1);
    }

    #[tokio::test]
    async fn proxy_passes_streamed_anthropic_messages_with_stored_key_and_meters_usage() {
        let Some(db) = test_db().await else { return };
        let env = env_from(db).await;
        let (base_url, requests) = spawn_upstream(MockResponse {
            content_type: "text/event-stream",
            body: ANTHROPIC_STREAM.as_bytes().to_vec(),
        })
        .await;
        env.providers
            .create(
                Some(env.org),
                "anthropic",
                DbProviderKind::Anthropic,
                Some(&base_url),
                UPSTREAM_KEY,
            )
            .await
            .expect("creates anthropic provider");
        env.providers
            .set_price(
                DbProviderKind::Anthropic,
                "claude-sonnet",
                ModelPriceRow {
                    input_micros_per_mtok: 3_000_000,
                    cached_input_micros_per_mtok: 300_000,
                    output_micros_per_mtok: 15_000_000,
                },
            )
            .await
            .expect("sets price");
        let session = create_session_with_model(
            &env,
            Policy {
                max_session_cost_micros: Some(1200),
                ..Policy::default()
            },
            "anthropic/claude-sonnet",
        )
        .await;
        let (backend, _bus) = backend_with_bus(&env).await;
        let signer = TokenSigner::new(TOKEN_SECRET).expect("valid token secret");
        let token = signer.mint(session.id, OffsetDateTime::now_utc() + Duration::minutes(5));
        let state = GatewayState {
            backend: Arc::new(backend),
            signer: Arc::new(signer),
            http: Default::default(),
            allow_private_providers: true,
        };
        let app = Router::new().nest("/gateway", gateway_router(state));

        let body = r#"{"model":"anthropic/claude-sonnet","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hello"}]}"#;
        let response = app
            .clone()
            .oneshot(anthropic_request(&token, body))
            .await
            .expect("router handles request");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("response body collects")
            .to_bytes();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/event-stream")
        );
        assert_eq!(bytes.as_ref(), ANTHROPIC_STREAM.as_bytes());

        {
            let recorded = requests.lock().expect("requests lock");
            assert_eq!(recorded.len(), 1);
            let upstream_request = &recorded[0];
            assert_eq!(upstream_request.path, "/v1/messages");
            assert_eq!(
                upstream_request
                    .headers
                    .get("x-api-key")
                    .and_then(|value| value.to_str().ok()),
                Some(UPSTREAM_KEY)
            );
            assert_eq!(upstream_request.headers.get(header::AUTHORIZATION), None);
            assert_eq!(
                upstream_request
                    .headers
                    .get("anthropic-version")
                    .and_then(|value| value.to_str().ok()),
                Some("2023-06-01")
            );
            let sent_body: Value =
                serde_json::from_slice(&upstream_request.body).expect("upstream body is json");
            assert_eq!(sent_body["model"], "claude-sonnet");
            assert_eq!(
                sent_body["messages"],
                serde_json::json!([{"role": "user", "content": "hello"}])
            );
        }

        let expected_usage = TokenUsage {
            input_tokens: 120,
            cached_input_tokens: 300,
            output_tokens: 50,
            cost_micros: 1200,
        };
        assert_eq!(session_cost(&env.db, session.id).await, 1200);
        let rows = sqlx::query(
            "SELECT detail, cost_micros
             FROM usage_records
             WHERE session_id = $1",
        )
        .bind(session.id.as_uuid())
        .fetch_all(env.db.pool())
        .await
        .expect("reads usage records");
        assert_eq!(rows.len(), 1);
        let detail: Value = rows[0].try_get("detail").expect("detail");
        assert_eq!(
            serde_json::from_value::<UsageKind>(detail).expect("usage kind round trips"),
            UsageKind::Model {
                model: "anthropic/claude-sonnet".to_owned(),
                usage: expected_usage,
            }
        );
        assert_eq!(
            rows[0].try_get::<i64, _>("cost_micros").expect("cost"),
            1200
        );

        let events = PgEventStore::new(env.db.clone())
            .read(session.id, 0, 10)
            .await
            .expect("reads events");
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].body,
            EventBody::ModelUsage {
                model: "anthropic/claude-sonnet".to_owned(),
                usage: expected_usage,
            }
        );

        let second = app
            .oneshot(anthropic_request(&token, body))
            .await
            .expect("router handles second request");
        assert_eq!(second.status(), StatusCode::PAYMENT_REQUIRED);
        let second_bytes = second
            .into_body()
            .collect()
            .await
            .expect("second body collects")
            .to_bytes();
        let error_body: Value = serde_json::from_slice(&second_bytes).expect("error body is json");
        assert_eq!(error_body["error"]["type"], "budget_exhausted");
        assert_eq!(requests.lock().expect("requests lock").len(), 1);
    }
}
