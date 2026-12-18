//! Model listing HTTP handler.

use std::collections::{BTreeMap, BTreeSet};

use axum::{Json, extract::State};
use serde::Serialize;
use sf_core::authz::Permission;

use super::{AppState, auth::Auth, error::ApiError};

/// A model available to the caller's org.
#[derive(Debug, Serialize)]
pub(super) struct ModelResponse {
    id: String,
    provider: String,
    model: String,
}

/// The model list response.
#[derive(Debug, Serialize)]
pub(super) struct ModelsResponse {
    models: Vec<ModelResponse>,
}

/// Lists the models available to the caller's org, sorted by id.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<ModelsResponse>, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let projects = state.tenancy.list_projects(org).await?;
    if !projects
        .iter()
        .filter(|project| project.archived_at.is_none())
        .any(|project| auth.0.can(Permission::SessionsCreate, Some(project.id)))
    {
        return Err(ApiError::Forbidden);
    }
    let rows = state.providers.list_enabled(org).await?;
    let mut models = BTreeMap::new();
    for row in rows {
        let mut names = BTreeSet::new();
        for (model, _) in state
            .providers
            .allowed_prices_for_org(org, row.id, row.kind)
            .await?
        {
            names.insert(model);
        }
        for model in names {
            let id = format!("{}/{}", row.name, model);
            models.insert(
                id.clone(),
                ModelResponse {
                    id,
                    provider: row.name.clone(),
                    model,
                },
            );
        }
    }
    Ok(Json(ModelsResponse {
        models: models.into_values().collect(),
    }))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use sf_db::{ModelPriceRow, ProviderKind};

    use crate::http::test_support::{RouteEnv, send_json, test_env};

    fn price() -> ModelPriceRow {
        ModelPriceRow {
            input_micros_per_mtok: 1_000_000,
            cached_input_micros_per_mtok: 0,
            output_micros_per_mtok: 2_000_000,
        }
    }

    async fn models(env: &RouteEnv, token: Option<&str>) -> (StatusCode, Value) {
        send_json(&env.state, "GET", "/v1/models", token, None).await
    }

    #[tokio::test]
    async fn lists_org_provider_own_prices_union_kind_defaults_sorted() {
        let Some(env) = test_env().await else { return };
        let id = env
            .state
            .providers
            .create(
                Some(env.org),
                "openrouter",
                ProviderKind::OpenAiCompatible,
                Some("https://example.test/v1"),
                "secret",
            )
            .await
            .expect("creates provider");
        env.state
            .providers
            .replace_provider_prices(
                id,
                ProviderKind::OpenAiCompatible,
                &[("zeta".to_owned(), price()), ("alpha".to_owned(), price())],
            )
            .await
            .expect("stores provider prices");
        env.state
            .providers
            .set_price(ProviderKind::OpenAiCompatible, "beta", price())
            .await
            .expect("stores default price");
        env.state
            .providers
            .set_price(ProviderKind::Anthropic, "claude", price())
            .await
            .expect("stores other kind default");

        let (status, body) = models(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(
            body,
            json!({
                "models": [
                    {"id": "openrouter/alpha", "provider": "openrouter", "model": "alpha"},
                    {"id": "openrouter/beta", "provider": "openrouter", "model": "beta"},
                    {"id": "openrouter/zeta", "provider": "openrouter", "model": "zeta"},
                ]
            })
        );
        let text = body.to_string();
        assert!(!text.contains("secret"));
        assert!(!text.contains("example.test"));
        assert!(!text.contains("1000000"));
    }

    #[tokio::test]
    async fn lists_provider_with_only_kind_defaults() {
        let Some(env) = test_env().await else { return };
        env.state
            .providers
            .create(
                Some(env.org),
                "anthropic",
                ProviderKind::Anthropic,
                None,
                "secret",
            )
            .await
            .expect("creates provider");
        env.state
            .providers
            .set_price(ProviderKind::Anthropic, "claude-sonnet", price())
            .await
            .expect("stores default price");

        let (status, body) = models(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(
            body,
            json!({
                "models": [
                    {
                        "id": "anthropic/claude-sonnet",
                        "provider": "anthropic",
                        "model": "claude-sonnet",
                    }
                ]
            })
        );
    }

    #[tokio::test]
    async fn platform_provider_is_visible_to_two_orgs() {
        let Some(env) = test_env().await else { return };
        let id = env
            .state
            .providers
            .create(
                None,
                "shared",
                ProviderKind::OpenAi,
                None,
                "platform-secret",
            )
            .await
            .expect("creates platform provider");
        env.state
            .providers
            .replace_provider_prices(id, ProviderKind::OpenAi, &[("gpt".to_owned(), price())])
            .await
            .expect("stores platform provider prices");

        for token in [&env.owner_key, &env.other_org_key] {
            let (status, body) = models(&env, Some(token)).await;
            assert_eq!(status, StatusCode::OK, "response was {body}");
            assert_eq!(
                body,
                json!({
                    "models": [
                        {"id": "shared/gpt", "provider": "shared", "model": "gpt"}
                    ]
                })
            );
        }
    }

    #[tokio::test]
    async fn excludes_disabled_and_other_org_providers() {
        let Some(env) = test_env().await else { return };
        let disabled = env
            .state
            .providers
            .create(Some(env.org), "off", ProviderKind::OpenAi, None, "secret")
            .await
            .expect("creates disabled provider");
        env.state
            .providers
            .set_price(ProviderKind::OpenAi, "gpt", price())
            .await
            .expect("stores default price");
        env.state
            .providers
            .set_enabled(disabled, false)
            .await
            .expect("disables provider");
        env.state
            .providers
            .create(
                Some(env.other_org),
                "theirs",
                ProviderKind::OpenAi,
                None,
                "other-secret",
            )
            .await
            .expect("creates other org provider");
        env.state
            .providers
            .create(Some(env.org), "mine", ProviderKind::OpenAi, None, "secret")
            .await
            .expect("creates own provider");

        let (status, body) = models(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(
            body,
            json!({
                "models": [
                    {"id": "mine/gpt", "provider": "mine", "model": "gpt"}
                ]
            })
        );

        let (status, other_body) = models(&env, Some(&env.other_org_key)).await;
        assert_eq!(status, StatusCode::OK, "response was {other_body}");
        assert_eq!(
            other_body,
            json!({
                "models": [
                    {"id": "theirs/gpt", "provider": "theirs", "model": "gpt"}
                ]
            })
        );
    }

    #[tokio::test]
    async fn access_scoping_filters_provider_models_per_org() {
        let Some(env) = test_env().await else { return };
        let id = env
            .state
            .providers
            .create_instance_audited(
                "shared",
                ProviderKind::OpenAi,
                None,
                "platform-secret",
                &[
                    ("m1".to_owned(), price()),
                    ("m2".to_owned(), price()),
                    ("m3".to_owned(), price()),
                ],
                false,
                sf_db::AuditActor::System,
                &sf_db::AuditContext::default(),
            )
            .await
            .expect("creates provider");
        env.state
            .providers
            .set_access_audited(
                id,
                false,
                &[(env.org, Some(vec!["m1".to_owned(), "m2".to_owned()]))],
                sf_db::AuditActor::System,
                &sf_db::AuditContext::default(),
            )
            .await
            .expect("sets access");

        let (status, body) = models(&env, Some(&env.owner_key)).await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(
            body,
            json!({
                "models": [
                    {"id": "shared/m1", "provider": "shared", "model": "m1"},
                    {"id": "shared/m2", "provider": "shared", "model": "m2"},
                ]
            })
        );
        let (status, other_body) = models(&env, Some(&env.other_org_key)).await;
        assert_eq!(status, StatusCode::OK, "response was {other_body}");
        assert_eq!(other_body, json!({"models": []}));

        env.state
            .providers
            .set_access_audited(
                id,
                true,
                &[],
                sf_db::AuditActor::System,
                &sf_db::AuditContext::default(),
            )
            .await
            .expect("opens to every org");
        for token in [&env.owner_key, &env.other_org_key] {
            let (status, body) = models(&env, Some(token)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["models"].as_array().expect("models").len(), 3);
        }
        env.state
            .providers
            .set_access_audited(
                id,
                false,
                &[],
                sf_db::AuditActor::System,
                &sf_db::AuditContext::default(),
            )
            .await
            .expect("closes to every org");
        for token in [&env.owner_key, &env.other_org_key] {
            let (status, body) = models(&env, Some(token)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, json!({"models": []}));
        }
    }

    #[tokio::test]
    async fn member_without_provider_management_can_list_and_unauthenticated_is_401() {
        let Some(env) = test_env().await else { return };
        env.state
            .providers
            .create(Some(env.org), "mine", ProviderKind::OpenAi, None, "secret")
            .await
            .expect("creates provider");
        env.state
            .providers
            .set_price(ProviderKind::OpenAi, "gpt", price())
            .await
            .expect("stores default price");

        let (status, body) = models(&env, Some(&env.member_key)).await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(
            body,
            json!({
                "models": [
                    {"id": "mine/gpt", "provider": "mine", "model": "gpt"}
                ]
            })
        );

        let (status, _) = models(&env, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn viewer_without_session_create_is_forbidden() {
        let Some(env) = test_env().await else { return };
        let (status, _) = models(&env, Some(&env.viewer_key)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}
