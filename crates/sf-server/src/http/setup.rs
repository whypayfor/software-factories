//! Setup status HTTP handler.

use axum::{Json, extract::State};
use serde::Serialize;
use sf_core::authz::Permission;

use super::{AppState, auth::Auth, error::ApiError};

/// First-run readiness for the caller's org.
#[derive(Debug, Serialize)]
pub(super) struct SetupResponse {
    provider_configured: bool,
    node_online: bool,
    can_manage: bool,
}

/// Returns whether a provider and node are ready and whether the caller can manage providers.
pub(super) async fn get(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<SetupResponse>, ApiError> {
    let (provider_configured, node_online) = match auth.0.org {
        Some(org) => (
            state.providers.has_enabled_for_org(org).await?,
            sf_db::has_online_node_for_org(&state.db, org).await?,
        ),
        None => (false, false),
    };
    let can_manage = auth.0.can(Permission::ProvidersManage, None);
    Ok(Json(SetupResponse {
        provider_configured,
        node_online,
        can_manage,
    }))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;
    use sf_core::ids::NodeId;
    use sf_db::{ProviderKind, insert_test_node, insert_test_pool};

    use crate::http::test_support::{RouteEnv, send_json, test_env};

    async fn setup(env: &RouteEnv, token: Option<&str>) -> (StatusCode, serde_json::Value) {
        send_json(&env.state, "GET", "/v1/setup", token, None).await
    }

    async fn set_node_online(env: &RouteEnv, node: NodeId, online: bool) {
        sqlx::query("UPDATE nodes SET status = $2 WHERE id = $1")
            .bind(node.as_uuid())
            .bind(if online { "online" } else { "offline" })
            .execute(env.db.pool())
            .await
            .expect("sets node status");
    }

    #[tokio::test]
    async fn setup_reports_four_provider_and_node_combinations() {
        let Some(env) = test_env().await else { return };
        let (status, body) = setup(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"provider_configured": false, "node_online": false, "can_manage": true})
        );

        let (status, member_body) = setup(&env, Some(&env.member_key)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(member_body["can_manage"], false);
        let (status, _) = setup(&env, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let provider_id = env
            .state
            .providers
            .create(Some(env.org), "local", ProviderKind::OpenAi, None, "secret")
            .await
            .expect("creates provider");
        let (status, body) = setup(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"provider_configured": true, "node_online": false, "can_manage": true})
        );

        env.state
            .providers
            .set_enabled(provider_id, false)
            .await
            .expect("disables provider");
        let (status, body) = setup(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"provider_configured": false, "node_online": false, "can_manage": true})
        );

        let other_pool = insert_test_pool(&env.db, Some(env.other_org)).await;
        let other_node = insert_test_node(&env.db, other_pool).await;
        set_node_online(&env, other_node, true).await;
        let (status, body) = setup(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["node_online"], false);

        let pool = insert_test_pool(&env.db, None).await;
        let node = insert_test_node(&env.db, pool).await;
        let (status, body) = setup(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"provider_configured": false, "node_online": false, "can_manage": true})
        );
        set_node_online(&env, node, true).await;
        let (status, body) = setup(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"provider_configured": false, "node_online": true, "can_manage": true})
        );

        env.state
            .providers
            .set_enabled(provider_id, true)
            .await
            .expect("enables provider");
        let (status, body) = setup(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"provider_configured": true, "node_online": true, "can_manage": true})
        );

        env.state
            .providers
            .set_enabled(provider_id, false)
            .await
            .expect("disables org provider");
        let platform_id = env
            .state
            .providers
            .create(None, "platform", ProviderKind::OpenAi, None, "secret")
            .await
            .expect("creates platform provider");
        let (status, body) = setup(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["provider_configured"], true);
        env.state
            .providers
            .set_enabled(platform_id, false)
            .await
            .expect("disables platform provider");
        let (status, body) = setup(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["provider_configured"], false);
    }
}
