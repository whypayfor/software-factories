//! Model provider management HTTP handlers.

use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{StatusCode, header},
};
use serde::{Deserialize, Serialize};
use sf_core::{
    authz::Permission,
    ids::{OrgId, ProviderId},
    net::is_public_address,
    store::StoreError,
};
use sf_db::{
    AuditAction, AuditActor, ModelPriceRow, ProviderKind, ProviderRow, ResolvedProvider,
    providers::ProviderAccessError,
};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PRICE_MICROS: f64 = 9.0e15;

/// Provider kinds accepted by the management API.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum ApiProviderKind {
    /// Anthropic Messages API.
    Anthropic,
    /// OpenAI Chat Completions API.
    Openai,
    /// Any OpenAI-compatible endpoint.
    OpenaiCompatible,
}

impl ApiProviderKind {
    fn to_db(self) -> ProviderKind {
        match self {
            Self::Anthropic => ProviderKind::Anthropic,
            Self::Openai => ProviderKind::OpenAi,
            Self::OpenaiCompatible => ProviderKind::OpenAiCompatible,
        }
    }
}

fn kind_name(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Anthropic => "anthropic",
        ProviderKind::OpenAi => "openai",
        ProviderKind::OpenAiCompatible => "openai-compatible",
        ProviderKind::Bedrock => "bedrock",
    }
}

/// A model price in the API's dollars-per-million-tokens form.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct ModelPriceInput {
    model: String,
    input: f64,
    cached_input: Option<f64>,
    output: f64,
}

/// A model price returned by the API.
#[derive(Debug, Serialize)]
pub(super) struct ModelPriceResponse {
    model: String,
    input: f64,
    cached_input: f64,
    output: f64,
}

/// A provider returned by the instance API, without its credential.
#[derive(Debug, Serialize)]
pub(super) struct ProviderResponse {
    id: ProviderId,
    name: String,
    kind: &'static str,
    base_url: Option<String>,
    enabled: bool,
    all_orgs: bool,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    models: Vec<ModelPriceResponse>,
}

/// The instance provider list response.
#[derive(Debug, Serialize)]
pub(super) struct ProvidersResponse {
    providers: Vec<ProviderResponse>,
}

/// A provider visible to an organisation, without its credential or base URL.
#[derive(Debug, Serialize)]
pub(super) struct OrgProviderResponse {
    id: ProviderId,
    name: String,
    kind: &'static str,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    models: Vec<ModelPriceResponse>,
}

/// The organisation provider list response.
#[derive(Debug, Serialize)]
pub(super) struct OrgProvidersResponse {
    providers: Vec<OrgProviderResponse>,
}

/// One organisation access row returned by the access API.
#[derive(Debug, Serialize)]
pub(super) struct AccessOrgResponse {
    org_id: OrgId,
    name: String,
    slug: String,
    models: Option<Vec<String>>,
}

/// An organisation available to grant provider access to.
#[derive(Debug, Serialize)]
pub(super) struct AvailableOrgResponse {
    id: OrgId,
    name: String,
    slug: String,
}

/// The provider access settings response.
#[derive(Debug, Serialize)]
pub(super) struct AccessResponse {
    all_orgs: bool,
    orgs: Vec<AccessOrgResponse>,
    available_orgs: Vec<AvailableOrgResponse>,
}

/// One organisation entry in an access replacement request.
#[derive(Debug, Deserialize)]
pub(super) struct AccessOrgInput {
    org_id: OrgId,
    #[serde(default)]
    models: Option<Vec<String>>,
}

/// Request body for replacing a provider's organisation access list.
#[derive(Debug, Deserialize)]
pub(super) struct SetAccessRequest {
    all_orgs: bool,
    #[serde(default)]
    orgs: Vec<AccessOrgInput>,
}

/// Request body for creating a provider.
#[derive(Debug, Deserialize)]
pub(super) struct CreateProviderRequest {
    name: String,
    kind: ApiProviderKind,
    base_url: Option<String>,
    api_key: String,
    models: Vec<ModelPriceInput>,
    all_orgs: Option<bool>,
}

/// Request body for updating a provider.
#[derive(Debug, Default, Deserialize)]
pub(super) struct UpdateProviderRequest {
    enabled: Option<bool>,
    api_key: Option<String>,
    models: Option<Vec<ModelPriceInput>>,
    all_orgs: Option<bool>,
}

/// The result of testing a provider connection.
#[derive(Debug, Serialize)]
pub(super) struct TestProviderResponse {
    ok: bool,
    message: String,
}

fn validate_name(name: &str) -> Result<(), ApiError> {
    let bytes = name.as_bytes();
    let Some(first) = bytes.first() else {
        return Err(ApiError::BadRequest(
            "name must match ^[a-z0-9][a-z0-9-]{0,31}$".to_owned(),
        ));
    };
    let first_ok = first.is_ascii_lowercase() || first.is_ascii_digit();
    let rest_ok = bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-');
    if !first_ok || !rest_ok || bytes.len() > 32 {
        return Err(ApiError::BadRequest(
            "name must match ^[a-z0-9][a-z0-9-]{0,31}$".to_owned(),
        ));
    }
    Ok(())
}

fn validate_base_url(
    base_url: Option<&str>,
    kind: ProviderKind,
) -> Result<Option<String>, ApiError> {
    let base_url = base_url.map(str::trim).filter(|value| !value.is_empty());
    let Some(base_url) = base_url else {
        if matches!(kind, ProviderKind::OpenAiCompatible) {
            return Err(ApiError::BadRequest(
                "base_url is required for openai-compatible".to_owned(),
            ));
        }
        return Ok(None);
    };
    let parsed = reqwest::Url::parse(base_url)
        .map_err(|_| ApiError::BadRequest("base_url must be an http(s) url".to_owned()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(ApiError::BadRequest(
            "base_url must be an http(s) url".to_owned(),
        ));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ApiError::BadRequest(
            "base_url must not include credentials, a query or a fragment".to_owned(),
        ));
    }
    Ok(Some(base_url.to_owned()))
}

fn dollars_to_micros(dollars: f64) -> Result<u64, ApiError> {
    if !dollars.is_finite() || dollars < 0.0 {
        return Err(ApiError::BadRequest(
            "prices must be non-negative".to_owned(),
        ));
    }
    let micros = (dollars * 1_000_000.0).round();
    if micros > MAX_PRICE_MICROS {
        return Err(ApiError::BadRequest("price is too large".to_owned()));
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "range checked above"
    )]
    Ok(micros as u64)
}

fn micros_to_dollars(micros: u64) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "prices stay within 2^53")]
    let dollars = micros as f64 / 1_000_000.0;
    dollars
}

fn parse_prices(models: &[ModelPriceInput]) -> Result<Vec<(String, ModelPriceRow)>, ApiError> {
    if models.is_empty() {
        return Err(ApiError::BadRequest(
            "at least one model is required".to_owned(),
        ));
    }
    let mut prices = Vec::with_capacity(models.len());
    for model in models {
        if model.model.trim().is_empty() {
            return Err(ApiError::BadRequest(
                "model name must not be empty".to_owned(),
            ));
        }
        prices.push((
            model.model.clone(),
            ModelPriceRow {
                input_micros_per_mtok: dollars_to_micros(model.input)?,
                cached_input_micros_per_mtok: dollars_to_micros(model.cached_input.unwrap_or(0.0))?,
                output_micros_per_mtok: dollars_to_micros(model.output)?,
            },
        ));
    }
    Ok(prices)
}

fn model_responses(prices: Vec<(String, ModelPriceRow)>) -> Vec<ModelPriceResponse> {
    prices
        .into_iter()
        .map(|(model, price)| ModelPriceResponse {
            model,
            input: micros_to_dollars(price.input_micros_per_mtok),
            cached_input: micros_to_dollars(price.cached_input_micros_per_mtok),
            output: micros_to_dollars(price.output_micros_per_mtok),
        })
        .collect()
}

async fn provider_response(
    state: &AppState,
    row: ProviderRow,
) -> Result<ProviderResponse, ApiError> {
    let prices = state.providers.prices_for_provider(row.id).await?;
    Ok(ProviderResponse {
        id: row.id,
        name: row.name,
        kind: kind_name(row.kind),
        base_url: row.base_url,
        enabled: row.enabled,
        all_orgs: row.all_orgs,
        created_at: row.created_at,
        models: model_responses(prices),
    })
}

fn require_instance_admin(auth: &Auth) -> Result<(), ApiError> {
    if auth.0.instance_admin {
        Ok(())
    } else {
        Err(ApiError::NotFound)
    }
}

fn parse_provider_id(raw_id: &str) -> Result<ProviderId, ApiError> {
    raw_id
        .parse::<ProviderId>()
        .map_err(|_| ApiError::BadRequest("invalid provider id".to_owned()))
}

async fn load_instance_provider(state: &AppState, raw_id: &str) -> Result<ProviderRow, ApiError> {
    let id = parse_provider_id(raw_id)?;
    state.providers.get(id).await?.ok_or(ApiError::NotFound)
}

async fn access_response(state: &AppState, id: ProviderId) -> Result<AccessResponse, ApiError> {
    let settings = state
        .providers
        .access_settings(id)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(AccessResponse {
        all_orgs: settings.all_orgs,
        orgs: settings
            .orgs
            .into_iter()
            .map(|row| AccessOrgResponse {
                org_id: row.org_id,
                name: row.name,
                slug: row.slug,
                models: row.models,
            })
            .collect(),
        available_orgs: settings
            .available_orgs
            .into_iter()
            .map(|row| AvailableOrgResponse {
                id: row.id,
                name: row.name,
                slug: row.slug,
            })
            .collect(),
    })
}

/// Lists the providers accessible to the caller's organisation.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<OrgProvidersResponse>, ApiError> {
    if !auth.0.can(Permission::ProvidersManage, None) && !auth.0.can(Permission::AuditView, None) {
        return Err(ApiError::Forbidden);
    }
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let rows = state.providers.list_enabled(org).await?;
    let mut providers = Vec::with_capacity(rows.len());
    for row in rows {
        let prices = state
            .providers
            .allowed_prices_for_org(org, row.id, row.kind)
            .await?;
        providers.push(OrgProviderResponse {
            id: row.id,
            name: row.name,
            kind: kind_name(row.kind),
            created_at: row.created_at,
            models: model_responses(prices),
        });
    }
    Ok(Json(OrgProvidersResponse { providers }))
}

/// Lists every instance provider with its model prices.
pub(super) async fn list_instance(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<ProvidersResponse>, ApiError> {
    require_instance_admin(&auth)?;
    let rows = state.providers.list_instance().await?;
    let mut providers = Vec::with_capacity(rows.len());
    for row in rows {
        providers.push(provider_response(&state, row).await?);
    }
    Ok(Json(ProvidersResponse { providers }))
}

/// Returns one instance provider.
pub(super) async fn get_instance(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<ProviderResponse>, ApiError> {
    require_instance_admin(&auth)?;
    let row = load_instance_provider(&state, &raw_id).await?;
    Ok(Json(provider_response(&state, row).await?))
}

/// Creates an instance provider and stores its model prices.
pub(super) async fn create_instance(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<CreateProviderRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ProviderResponse>), ApiError> {
    require_instance_admin(&auth)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    validate_name(&request.name)?;
    if request.api_key.trim().is_empty() {
        return Err(ApiError::BadRequest("api_key must not be empty".to_owned()));
    }
    let kind = request.kind.to_db();
    let base_url = validate_base_url(request.base_url.as_deref(), kind)?;
    let prices = parse_prices(&request.models)?;
    let id = state
        .providers
        .create_instance_audited(
            &request.name,
            kind,
            base_url.as_deref(),
            &request.api_key,
            &prices,
            request.all_orgs.unwrap_or(false),
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    let row = state
        .providers
        .get(id)
        .await?
        .ok_or_else(|| ApiError::Internal(Box::new(StoreError::NotFound)))?;
    Ok((
        StatusCode::CREATED,
        Json(provider_response(&state, row).await?),
    ))
}

/// Updates a provider's enabled flag, credential, model prices or access flag.
pub(super) async fn update_instance(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateProviderRequest>, JsonRejection>,
) -> Result<Json<ProviderResponse>, ApiError> {
    require_instance_admin(&auth)?;
    let row = load_instance_provider(&state, &raw_id).await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    if let Some(api_key) = &request.api_key
        && api_key.trim().is_empty()
    {
        return Err(ApiError::BadRequest("api_key must not be empty".to_owned()));
    }
    let prices = match &request.models {
        Some(models) => Some(parse_prices(models)?),
        None => None,
    };
    state
        .providers
        .update_audited(
            row.id,
            request.enabled,
            request.api_key.as_deref(),
            prices.as_deref(),
            request.all_orgs,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    let row = state
        .providers
        .get(row.id)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(provider_response(&state, row).await?))
}

/// Deletes one instance provider.
pub(super) async fn delete_instance(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    require_instance_admin(&auth)?;
    let row = load_instance_provider(&state, &raw_id).await?;
    state
        .providers
        .delete_audited(
            row.id,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Sends one minimal request to an instance provider and reports whether it succeeded.
pub(super) async fn test_instance(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<TestProviderResponse>, ApiError> {
    require_instance_admin(&auth)?;
    let id = parse_provider_id(&raw_id)?;
    let provider = state
        .providers
        .resolve_by_id_any(id)
        .await?
        .ok_or(ApiError::NotFound)?;
    let result = test_provider(&state, &provider).await;
    let ok = result.is_ok();
    let mut detail = serde_json::json!({"ok": ok});
    if !ok && let Some(object) = detail.as_object_mut() {
        object.insert("outcome".to_owned(), serde_json::json!("failed"));
    }
    crate::audit::record_now(
        &state.audit,
        None,
        AuditActor::from_principal(auth.0.principal),
        AuditAction::ProviderTested,
        &provider.id.to_string(),
        detail,
        &auth.audit_context(None, None),
    )
    .await?;
    Ok(Json(match result {
        Ok(()) => TestProviderResponse {
            ok: true,
            message: "provider responded successfully".to_owned(),
        },
        Err(message) => TestProviderResponse { ok: false, message },
    }))
}

/// Returns the access settings for one instance provider.
pub(super) async fn get_access(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<AccessResponse>, ApiError> {
    require_instance_admin(&auth)?;
    let id = parse_provider_id(&raw_id)?;
    Ok(Json(access_response(&state, id).await?))
}

/// Replaces the organisation access list for one instance provider.
pub(super) async fn set_access(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<SetAccessRequest>, JsonRejection>,
) -> Result<Json<AccessResponse>, ApiError> {
    require_instance_admin(&auth)?;
    let id = parse_provider_id(&raw_id)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let orgs: Vec<(OrgId, Option<Vec<String>>)> = request
        .orgs
        .into_iter()
        .map(|org| (org.org_id, org.models))
        .collect();
    match state
        .providers
        .set_access_audited(
            id,
            request.all_orgs,
            &orgs,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await
    {
        Ok(()) => Ok(Json(access_response(&state, id).await?)),
        Err(ProviderAccessError::NotFound) => Err(ApiError::NotFound),
        Err(ProviderAccessError::BadRequest(message)) => Err(ApiError::BadRequest(message)),
        Err(ProviderAccessError::Store(error)) => Err(ApiError::from(error)),
    }
}

struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let resolved = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
            let addresses: Vec<SocketAddr> = resolved
                .filter(|address| is_public_address(address.ip()))
                .collect();
            if addresses.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "destination is not a public address",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn provider_base_url(provider: &ResolvedProvider) -> Result<String, String> {
    let base_url = match (&provider.base_url, provider.kind) {
        (Some(base_url), _) => base_url.trim_end_matches('/').to_owned(),
        (None, ProviderKind::Anthropic) => "https://api.anthropic.com".to_owned(),
        (None, ProviderKind::OpenAi) => "https://api.openai.com/v1".to_owned(),
        (None, ProviderKind::OpenAiCompatible | ProviderKind::Bedrock) => {
            return Err("provider has no base_url".to_owned());
        }
    };
    let parsed = reqwest::Url::parse(&base_url).map_err(|_| "invalid base_url".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("invalid base_url".to_owned());
    }
    Ok(base_url)
}

fn check_literal_address(base_url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(base_url).map_err(|_| "invalid base_url".to_owned())?;
    if let Some(host) = parsed.host_str() {
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(address) = bare.parse::<IpAddr>()
            && !is_public_address(address)
        {
            return Err("destination is not a public address".to_owned());
        }
    }
    Ok(())
}

async fn test_provider(state: &AppState, provider: &ResolvedProvider) -> Result<(), String> {
    let base_url = provider_base_url(provider)?;
    if !state.allow_private_providers {
        check_literal_address(&base_url)?;
    }
    let builder = reqwest::Client::builder()
        .timeout(TEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());
    let client = if state.allow_private_providers {
        builder.build()
    } else {
        builder.dns_resolver(PublicOnlyResolver).build()
    }
    .map_err(|error| format!("failed to build http client: {error}"))?;
    let request = match provider.kind {
        ProviderKind::Anthropic => {
            let prices = state
                .providers
                .prices_for_provider(provider.id)
                .await
                .map_err(|error| format!("failed to read models: {error}"))?;
            let Some((model, _)) = prices.first() else {
                return Err("provider has no configured model".to_owned());
            };
            client
                .post(format!("{base_url}/v1/messages"))
                .header("x-api-key", provider.credential.as_str())
                .header("anthropic-version", "2023-06-01")
                .header(header::CONTENT_TYPE.as_str(), "application/json")
                .json(&serde_json::json!({
                    "model": model,
                    "max_tokens": 1,
                    "messages": [{"role": "user", "content": "ping"}],
                }))
        }
        ProviderKind::OpenAi | ProviderKind::OpenAiCompatible => {
            client.get(format!("{base_url}/models")).header(
                header::AUTHORIZATION.as_str(),
                format!("Bearer {}", provider.credential),
            )
        }
        ProviderKind::Bedrock => return Err("provider kind cannot be tested".to_owned()),
    };
    let response = tokio::time::timeout(TEST_TIMEOUT, request.send())
        .await
        .map_err(|_| "provider request timed out".to_owned())?
        .map_err(|error| format!("provider request failed: {error}"))?;
    if response.status().is_success() {
        Ok(())
    } else {
        Err(format!(
            "provider returned status {}",
            response.status().as_u16()
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::{Json, Router, http::StatusCode};
    use serde_json::{Value, json};
    use sf_core::{
        authz::{BuiltinRole, Principal},
        ids::{OrgId, ProviderId, UserId},
    };
    use sf_db::{ApiKeys, ModelPriceRow, ProviderKind, Tenancy};
    use tokio::net::TcpListener;

    use super::{dollars_to_micros, micros_to_dollars};
    use crate::http::test_support::{RouteEnv, request, send_json, test_env};

    const SECRET: &str = "sk-secret-provider-key";

    fn create_body(
        name: &str,
        kind: &str,
        base_url: Option<&str>,
        api_key: &str,
        models: Value,
    ) -> Value {
        let mut body = json!({
            "name": name,
            "kind": kind,
            "api_key": api_key,
            "models": models,
        });
        if let Some(base_url) = base_url {
            body["base_url"] = json!(base_url);
        }
        body
    }

    async fn make_instance_admin(env: &RouteEnv) -> (UserId, String) {
        let tenancy = Tenancy::new(env.db.clone());
        let user = tenancy
            .create_user("instance-admin@example.com", "Instance Admin", true)
            .await
            .expect("creates instance admin");
        tenancy
            .bind_role(env.org, None, Principal::User(user.id), BuiltinRole::Owner)
            .await
            .expect("binds role");
        let (_, key) = ApiKeys::new(env.db.clone())
            .create(
                env.org,
                Principal::User(user.id),
                "instance-admin",
                None,
                None,
            )
            .await
            .expect("creates instance admin key");
        (user.id, key)
    }

    async fn create_provider(
        env: &RouteEnv,
        admin_key: &str,
        name: &str,
        kind: &str,
        base_url: Option<&str>,
        api_key: &str,
    ) -> String {
        let body = create_body(
            name,
            kind,
            base_url,
            api_key,
            json!([{"model": "m1", "input": 1.5, "cached_input": 0.25, "output": 3.0}]),
        );
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/instance/providers",
            Some(admin_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        created["id"].as_str().expect("id is string").to_owned()
    }

    async fn set_access(
        env: &RouteEnv,
        admin_key: &str,
        id: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        send_json(
            &env.state,
            "PUT",
            &format!("/v1/instance/providers/{id}/access"),
            Some(admin_key),
            Some(&body),
        )
        .await
    }

    async fn spawn_fake_upstream(status: StatusCode) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds fake upstream");
        let addr = listener.local_addr().expect("fake upstream address");
        let hits = Arc::new(AtomicUsize::new(0));
        let handler_hits = Arc::clone(&hits);
        let app = Router::new().fallback(move || {
            let hits = Arc::clone(&handler_hits);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                (status, Json(json!({"data": []})))
            }
        });
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), hits)
    }

    #[tokio::test]
    async fn provider_routes_crud_and_never_return_the_api_key() {
        let Some(env) = test_env().await else { return };
        let (_admin, admin_key) = make_instance_admin(&env).await;
        let mut body = create_body(
            "openrouter",
            "openai-compatible",
            Some("http://127.0.0.1:9999/v1"),
            SECRET,
            json!([{"model": "m1", "input": 1.5, "cached_input": 0.25, "output": 3.0}]),
        );
        body["all_orgs"] = json!(true);
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/instance/providers",
            Some(&admin_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        assert!(!created.to_string().contains(SECRET));
        assert_eq!(created["name"], "openrouter");
        assert_eq!(created["kind"], "openai-compatible");
        assert_eq!(created["base_url"], "http://127.0.0.1:9999/v1");
        assert_eq!(created["enabled"], true);
        assert_eq!(created["all_orgs"], true);
        assert!(created["created_at"].is_string());
        assert_eq!(
            created["models"],
            json!([{"model": "m1", "input": 1.5, "cached_input": 0.25, "output": 3.0}])
        );
        let id = created["id"].as_str().expect("id is string").to_owned();

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/instance/providers",
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!listed.to_string().contains(SECRET));
        assert_eq!(listed["providers"].as_array().expect("array").len(), 1);
        assert_eq!(listed["providers"][0]["id"], id);
        assert_eq!(listed["providers"][0]["all_orgs"], true);
        assert_eq!(
            listed["providers"][0]["models"],
            json!([{"model": "m1", "input": 1.5, "cached_input": 0.25, "output": 3.0}])
        );

        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/instance/providers/{id}"),
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {fetched}");
        assert_eq!(fetched["id"], id);
        assert_eq!(fetched["all_orgs"], true);

        let (status, disabled) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/instance/providers/{id}"),
            Some(&admin_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(disabled["enabled"], false);
        assert!(!disabled.to_string().contains(SECRET));

        let (status, updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/instance/providers/{id}"),
            Some(&admin_key),
            Some(&json!({
                "api_key": "sk-rotated-secret",
                "all_orgs": false,
                "models": [{"model": "m2", "input": 2.0, "output": 4.0}],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!updated.to_string().contains("sk-rotated-secret"));
        assert_eq!(updated["all_orgs"], false);
        assert_eq!(
            updated["models"],
            json!([{"model": "m2", "input": 2.0, "cached_input": 0.0, "output": 4.0}])
        );
        let provider_id = id.parse::<ProviderId>().expect("provider id parses");
        let resolved = env
            .state
            .providers
            .resolve_by_id_any(provider_id)
            .await
            .expect("resolves provider")
            .expect("provider exists");
        assert_eq!(resolved.credential, "sk-rotated-secret");
        assert_eq!(
            env.state
                .providers
                .prices_for_provider(provider_id)
                .await
                .expect("reads provider prices"),
            vec![(
                "m2".to_owned(),
                ModelPriceRow {
                    input_micros_per_mtok: 2_000_000,
                    cached_input_micros_per_mtok: 0,
                    output_micros_per_mtok: 4_000_000,
                },
            )]
        );

        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/instance/providers/{id}"),
            Some(&admin_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/instance/providers",
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed, json!({"providers": []}));
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/instance/providers/{id}"),
            Some(&admin_key),
            Some(&json!({"enabled": true})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn provider_create_validates_name_url_models_and_prices() {
        let Some(env) = test_env().await else { return };
        let (_admin, admin_key) = make_instance_admin(&env).await;
        let models = json!([{"model": "m1", "input": 1.0, "output": 2.0}]);
        let long_name = "a".repeat(33);
        for (name, kind, base_url, api_key, bad_models) in [
            ("Bad", "openai", None, SECRET, models.clone()),
            ("-bad", "openai", None, SECRET, models.clone()),
            (long_name.as_str(), "openai", None, SECRET, models.clone()),
            ("ok", "openai-compatible", None, SECRET, models.clone()),
            (
                "ok",
                "openai-compatible",
                Some("ftp://example.test"),
                SECRET,
                models.clone(),
            ),
            ("ok", "openai", Some("not a url"), SECRET, models.clone()),
            (
                "ok",
                "openai",
                Some("https://user:supersecret@example.test/v1"),
                SECRET,
                models.clone(),
            ),
            (
                "ok",
                "openai",
                Some("https://example.test/v1?api_key=supersecret"),
                SECRET,
                models.clone(),
            ),
            (
                "ok",
                "openai",
                Some("https://example.test/v1#supersecret"),
                SECRET,
                models.clone(),
            ),
            ("ok", "openai", None, SECRET, json!([])),
            (
                "ok",
                "openai",
                None,
                SECRET,
                json!([{"model": "", "input": 1.0, "output": 2.0}]),
            ),
            (
                "ok",
                "openai",
                None,
                SECRET,
                json!([{"model": "m1", "input": -1.0, "output": 2.0}]),
            ),
            (
                "ok",
                "openai",
                None,
                SECRET,
                json!([{"model": "m1", "input": 1.0, "cached_input": -0.5, "output": 2.0}]),
            ),
            (
                "ok",
                "openai",
                None,
                SECRET,
                json!([{"model": "m1", "input": 1.0, "output": -2.0}]),
            ),
            ("ok", "openai", None, "", models.clone()),
            ("ok", "bedrock", None, SECRET, models.clone()),
        ] {
            let body = create_body(name, kind, base_url, api_key, bad_models);
            let (status, response) = send_json(
                &env.state,
                "POST",
                "/v1/instance/providers",
                Some(&admin_key),
                Some(&body),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "response was {response}");
        }

        let body = json!({"name": "ok", "kind": "openai", "models": models});
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/instance/providers",
            Some(&admin_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let body = create_body("ok", "openai", None, SECRET, models);
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/instance/providers",
            Some(&admin_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let (status, duplicate) = send_json(
            &env.state,
            "POST",
            "/v1/instance/providers",
            Some(&admin_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {duplicate}");
    }

    #[tokio::test]
    async fn provider_routes_require_instance_admin_and_org_view_hides_secrets() {
        let Some(env) = test_env().await else { return };
        let (_admin, admin_key) = make_instance_admin(&env).await;
        let body = create_body(
            "mine",
            "openai",
            Some("https://secret-url.example.test/v1"),
            SECRET,
            json!([{"model": "m1", "input": 1.0, "output": 2.0}]),
        );
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/instance/providers",
            Some(&env.owner_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/instance/providers",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let id = create_provider(
            &env,
            &admin_key,
            "mine",
            "openai",
            Some("https://secret-url.example.test/v1"),
            SECRET,
        )
        .await;
        for (method, path, request_body) in [
            ("GET", "/v1/instance/providers".to_owned(), None),
            (
                "POST",
                "/v1/instance/providers".to_owned(),
                Some(body.clone()),
            ),
            ("GET", format!("/v1/instance/providers/{id}"), None),
            (
                "PATCH",
                format!("/v1/instance/providers/{id}"),
                Some(json!({"enabled": false})),
            ),
            ("DELETE", format!("/v1/instance/providers/{id}"), None),
            ("POST", format!("/v1/instance/providers/{id}/test"), None),
            ("GET", format!("/v1/instance/providers/{id}/access"), None),
            (
                "PUT",
                format!("/v1/instance/providers/{id}/access"),
                Some(json!({"all_orgs": true, "orgs": []})),
            ),
            (
                "PATCH",
                "/v1/instance/providers/not-an-id".to_owned(),
                Some(json!({"enabled": false})),
            ),
        ] {
            let (status, _) = send_json(
                &env.state,
                method,
                &path,
                Some(&env.owner_key),
                request_body.as_ref(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
        }

        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/providers",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/providers",
            Some(&env.viewer_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = set_access(
            &env,
            &admin_key,
            &id,
            json!({
                "all_orgs": false,
                "orgs": [{"org_id": env.org.to_string(), "models": null}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, owner_list) = send_json(
            &env.state,
            "GET",
            "/v1/providers",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {owner_list}");
        assert_eq!(owner_list["providers"].as_array().expect("array").len(), 1);
        assert_eq!(owner_list["providers"][0]["name"], "mine");
        assert!(owner_list["providers"][0].get("base_url").is_none());
        assert!(!owner_list.to_string().contains(SECRET));
        assert!(!owner_list.to_string().contains("secret-url.example.test"));
        assert!(!owner_list.to_string().contains(&env.other_org.to_string()));

        let (status, other_list) = send_json(
            &env.state,
            "GET",
            "/v1/providers",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(other_list, json!({"providers": []}));

        let (status, _) = send_json(
            &env.state,
            "PATCH",
            "/v1/instance/providers/not-an-id",
            Some(&admin_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn provider_test_reaches_local_upstream_only_with_private_flag() {
        let Some(mut env) = test_env().await else {
            return;
        };
        let (_admin, admin_key) = make_instance_admin(&env).await;
        env.state.allow_private_providers = true;
        let (base_url, hits) = spawn_fake_upstream(StatusCode::OK).await;
        let id = create_provider(
            &env,
            &admin_key,
            "local",
            "openai-compatible",
            Some(&base_url),
            SECRET,
        )
        .await;
        let (status, ok_body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/instance/providers/{id}/test"),
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ok_body["ok"], true);
        assert!(ok_body["message"].is_string());
        assert!(!ok_body.to_string().contains(SECRET));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let (failing_url, failing_hits) =
            spawn_fake_upstream(StatusCode::INTERNAL_SERVER_ERROR).await;
        let failing_id = create_provider(
            &env,
            &admin_key,
            "failing",
            "openai-compatible",
            Some(&failing_url),
            SECRET,
        )
        .await;
        let (status, failing_body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/instance/providers/{failing_id}/test"),
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(failing_body["ok"], false);
        assert!(
            failing_body["message"]
                .as_str()
                .expect("message")
                .contains("500")
        );
        assert!(!failing_body.to_string().contains(SECRET));
        assert_eq!(failing_hits.load(Ordering::SeqCst), 1);

        env.state.allow_private_providers = false;
        let (status, refused) = send_json(
            &env.state,
            "POST",
            &format!("/v1/instance/providers/{id}/test"),
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(refused["ok"], false);
        assert!(
            refused["message"]
                .as_str()
                .expect("message")
                .contains("public address"),
            "message was {refused}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dollars_round_trip_to_micros() {
        assert_eq!(dollars_to_micros(3.0).expect("valid"), 3_000_000);
        assert_eq!(dollars_to_micros(0.25).expect("valid"), 250_000);
        assert!(dollars_to_micros(-1.0).is_err());
        assert!(dollars_to_micros(f64::NAN).is_err());
        assert_eq!(micros_to_dollars(3_000_000), 3.0);
    }

    #[tokio::test]
    async fn access_route_scopes_models_for_every_creation_path_and_replaces_atomically() {
        let Some(env) = test_env().await else { return };
        let (_admin, admin_key) = make_instance_admin(&env).await;
        env.state
            .pools
            .create_pool(None, "default")
            .await
            .expect("creates pool");
        let price = json!({"input": 1.0, "cached_input": 0.0, "output": 2.0});
        let mut models = Vec::new();
        for model in ["m1", "m2", "m3"] {
            let mut row = price.clone();
            row["model"] = json!(model);
            models.push(row);
        }
        let body = json!({
            "name": "scoped",
            "kind": "openai",
            "api_key": SECRET,
            "all_orgs": false,
            "models": models,
        });
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/instance/providers",
            Some(&admin_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let id = created["id"].as_str().expect("id is string").to_owned();
        let (status, access) = set_access(
            &env,
            &admin_key,
            &id,
            json!({
                "all_orgs": false,
                "orgs": [{
                    "org_id": env.org.to_string(),
                    "models": ["m1", "m2"],
                }],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {access}");
        assert_eq!(access["all_orgs"], false);
        assert_eq!(access["orgs"].as_array().expect("orgs").len(), 1);
        assert_eq!(access["orgs"][0]["models"], json!(["m1", "m2"]));
        assert_eq!(
            access["available_orgs"]
                .as_array()
                .expect("available")
                .len(),
            2
        );

        let (status, owner_models) =
            send_json(&env.state, "GET", "/v1/models", Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            owner_models,
            json!({
                "models": [
                    {"id": "scoped/m1", "provider": "scoped", "model": "m1"},
                    {"id": "scoped/m2", "provider": "scoped", "model": "m2"},
                ]
            })
        );
        let (status, other_models) = send_json(
            &env.state,
            "GET",
            "/v1/models",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(other_models, json!({"models": []}));

        let (status, session) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "scoped/m1", "prompt": "allowed"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {session}");
        for (token, path, model) in [
            (&env.owner_key, "/v1/projects/web/sessions", "scoped/m3"),
            (
                &env.other_org_key,
                "/v1/projects/secret/sessions",
                "scoped/m1",
            ),
        ] {
            let (status, refused) = send_json(
                &env.state,
                "POST",
                path,
                Some(token),
                Some(&json!({"model": model, "prompt": "denied"})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "response was {refused}");
            assert_eq!(refused["error"]["code"], "bad_request");
            assert!(
                refused["error"]["message"]
                    .as_str()
                    .expect("message")
                    .starts_with(&format!("unknown model {model:?}")),
                "response was {refused}"
            );
        }

        let (status, minion) = send_json(
            &env.state,
            "POST",
            "/v1/minions",
            Some(&env.owner_key),
            Some(&json!({"name": "scoped-minion", "default_model": "scoped/m1"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {minion}");
        for (token, model) in [
            (&env.owner_key, "scoped/m3"),
            (&env.other_org_key, "scoped/m1"),
        ] {
            let (status, refused) = send_json(
                &env.state,
                "POST",
                "/v1/minions",
                Some(token),
                Some(&json!({"name": "refused-minion", "default_model": model})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "response was {refused}");
            assert!(
                refused["error"]["message"]
                    .as_str()
                    .expect("message")
                    .starts_with(&format!("unknown model {model:?}")),
                "response was {refused}"
            );
        }

        let (status, goal) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/goals",
            Some(&env.owner_key),
            Some(&json!({
                "name": "Allowed goal",
                "visibility": "private",
                "orchestrator_model": "scoped/m1",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {goal}");
        for (token, path, model) in [
            (&env.owner_key, "/v1/projects/web/goals", "scoped/m3"),
            (&env.other_org_key, "/v1/projects/secret/goals", "scoped/m1"),
        ] {
            let (status, refused) = send_json(
                &env.state,
                "POST",
                path,
                Some(token),
                Some(&json!({
                    "name": "Refused goal",
                    "visibility": "private",
                    "orchestrator_model": model,
                })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "response was {refused}");
            assert!(
                refused["error"]["message"]
                    .as_str()
                    .expect("message")
                    .starts_with(&format!("unknown model {model:?}")),
                "response was {refused}"
            );
        }

        let (status, all_access) =
            set_access(&env, &admin_key, &id, json!({"all_orgs": true, "orgs": []})).await;
        assert_eq!(status, StatusCode::OK, "response was {all_access}");
        for token in [&env.owner_key, &env.other_org_key] {
            let (status, body) =
                send_json(&env.state, "GET", "/v1/models", Some(token), None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["models"].as_array().expect("models").len(), 3);
        }
        let (status, none_access) = set_access(
            &env,
            &admin_key,
            &id,
            json!({"all_orgs": false, "orgs": []}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {none_access}");
        for token in [&env.owner_key, &env.other_org_key] {
            let (status, body) =
                send_json(&env.state, "GET", "/v1/models", Some(token), None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, json!({"models": []}));
        }

        let (status, _) = set_access(
            &env,
            &admin_key,
            &id,
            json!({
                "all_orgs": false,
                "orgs": [{"org_id": env.org.to_string(), "models": ["m1"]}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let unknown_org = OrgId::new();
        let (status, refused) = set_access(
            &env,
            &admin_key,
            &id,
            json!({
                "all_orgs": true,
                "orgs": [
                    {"org_id": env.org.to_string(), "models": ["m1"]},
                    {"org_id": unknown_org.to_string(), "models": null},
                ],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "response was {refused}");
        assert!(
            refused["error"]["message"]
                .as_str()
                .expect("message")
                .contains(&unknown_org.to_string()),
            "response was {refused}"
        );
        let (status, access_after) = send_json(
            &env.state,
            "GET",
            &format!("/v1/instance/providers/{id}/access"),
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(access_after["all_orgs"], false);
        assert_eq!(access_after["orgs"].as_array().expect("orgs").len(), 1);
        assert_eq!(access_after["orgs"][0]["models"], json!(["m1"]));
        let (status, owner_models_after) =
            send_json(&env.state, "GET", "/v1/models", Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            owner_models_after,
            json!({
                "models": [{"id": "scoped/m1", "provider": "scoped", "model": "m1"}]
            })
        );

        let rows = sqlx::query_as::<_, (String, Option<uuid::Uuid>, Value)>(
            "SELECT action, org_id, detail FROM audit_events
             WHERE action IN ('provider.created', 'provider.access_updated')
             ORDER BY id ASC",
        )
        .fetch_all(env.db.pool())
        .await
        .expect("reads provider audit events");
        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|(_, org_id, _)| org_id.is_none()));
        assert_eq!(rows[0].0, "provider.created");
        assert_eq!(rows[0].2["all_orgs"], false);
        assert_eq!(rows[1].0, "provider.access_updated");
        assert_eq!(rows[1].2["before"]["all_orgs"], false);
        assert_eq!(rows[1].2["after"]["orgs"][0]["models"], json!(["m1", "m2"]));
        let verified = env
            .state
            .audit
            .verify(env.org)
            .await
            .expect("verifies org chain");
        assert!(verified.first_break.is_none());
    }

    #[tokio::test]
    async fn provider_prices_are_isolated_per_org_and_from_defaults() {
        let Some(env) = test_env().await else { return };
        let (_admin, admin_key) = make_instance_admin(&env).await;
        let default_price = ModelPriceRow {
            input_micros_per_mtok: 9_000_000,
            cached_input_micros_per_mtok: 900_000,
            output_micros_per_mtok: 90_000_000,
        };
        env.state
            .providers
            .set_price(ProviderKind::OpenAi, "m1", default_price)
            .await
            .expect("sets default price");

        let owner_body = create_body(
            "owner-shared",
            "openai",
            None,
            SECRET,
            json!([{"model": "m1", "input": 1.0, "output": 2.0}]),
        );
        let (status, created_owner) = send_json(
            &env.state,
            "POST",
            "/v1/instance/providers",
            Some(&admin_key),
            Some(&owner_body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created_owner}");
        let owner_id = created_owner["id"]
            .as_str()
            .expect("id is string")
            .parse::<ProviderId>()
            .expect("provider id parses");
        let (status, _) = set_access(
            &env,
            &admin_key,
            &owner_id.to_string(),
            json!({
                "all_orgs": false,
                "orgs": [{"org_id": env.org.to_string(), "models": null}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let other_body = create_body(
            "other-shared",
            "openai",
            None,
            "sk-other-secret",
            json!([{"model": "m1", "input": 5.0, "output": 6.0}]),
        );
        let (status, created_other) = send_json(
            &env.state,
            "POST",
            "/v1/instance/providers",
            Some(&admin_key),
            Some(&other_body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created_other}");
        let other_id = created_other["id"]
            .as_str()
            .expect("id is string")
            .parse::<ProviderId>()
            .expect("provider id parses");
        let (status, _) = set_access(
            &env,
            &admin_key,
            &other_id.to_string(),
            json!({
                "all_orgs": false,
                "orgs": [{"org_id": env.other_org.to_string(), "models": null}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, owner_list) = send_json(
            &env.state,
            "GET",
            "/v1/providers",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            owner_list["providers"][0]["models"],
            json!([{"model": "m1", "input": 1.0, "cached_input": 0.0, "output": 2.0}])
        );
        let (status, other_list) = send_json(
            &env.state,
            "GET",
            "/v1/providers",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            other_list["providers"][0]["models"],
            json!([{"model": "m1", "input": 5.0, "cached_input": 0.0, "output": 6.0}])
        );

        let owner_price = ModelPriceRow {
            input_micros_per_mtok: 1_000_000,
            cached_input_micros_per_mtok: 0,
            output_micros_per_mtok: 2_000_000,
        };
        let other_price = ModelPriceRow {
            input_micros_per_mtok: 5_000_000,
            cached_input_micros_per_mtok: 0,
            output_micros_per_mtok: 6_000_000,
        };
        assert_eq!(
            env.state
                .providers
                .price_for_provider(owner_id, ProviderKind::OpenAi, "m1")
                .await
                .expect("resolves owner price"),
            Some(owner_price)
        );
        assert_eq!(
            env.state
                .providers
                .price_for_provider(other_id, ProviderKind::OpenAi, "m1")
                .await
                .expect("resolves other price"),
            Some(other_price)
        );
        assert_eq!(
            env.state
                .providers
                .price(ProviderKind::OpenAi, "m1")
                .await
                .expect("reads default price"),
            Some(default_price)
        );

        let bare_id = env
            .state
            .providers
            .create(Some(env.org), "bare", ProviderKind::OpenAi, None, "sk-bare")
            .await
            .expect("creates bare provider");
        assert_eq!(
            env.state
                .providers
                .price_for_provider(bare_id, ProviderKind::OpenAi, "m1")
                .await
                .expect("resolves fallback price"),
            Some(default_price)
        );
        let (status, owner_list) = send_json(
            &env.state,
            "GET",
            "/v1/providers",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let bare_id_text = bare_id.to_string();
        let bare = owner_list["providers"]
            .as_array()
            .expect("providers array")
            .iter()
            .find(|provider| provider["id"].as_str() == Some(bare_id_text.as_str()))
            .expect("bare provider is listed");
        assert_eq!(
            bare["models"],
            json!([{"model": "m1", "input": 9.0, "cached_input": 0.9, "output": 90.0}])
        );

        let (status, updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/instance/providers/{owner_id}"),
            Some(&admin_key),
            Some(&json!({"models": [{"model": "m2", "input": 2.0, "output": 3.0}]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {updated}");
        assert_eq!(
            env.state
                .providers
                .price_for_provider(owner_id, ProviderKind::OpenAi, "m1")
                .await
                .expect("resolves owner fallback"),
            Some(default_price)
        );
        assert_eq!(
            env.state
                .providers
                .price_for_provider(owner_id, ProviderKind::OpenAi, "m2")
                .await
                .expect("resolves owner new price"),
            Some(ModelPriceRow {
                input_micros_per_mtok: 2_000_000,
                cached_input_micros_per_mtok: 0,
                output_micros_per_mtok: 3_000_000,
            })
        );
        assert_eq!(
            env.state
                .providers
                .price_for_provider(other_id, ProviderKind::OpenAi, "m1")
                .await
                .expect("resolves other price after update"),
            Some(other_price)
        );
        assert_eq!(
            env.state
                .providers
                .price(ProviderKind::OpenAi, "m1")
                .await
                .expect("reads default price after update"),
            Some(default_price)
        );

        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/instance/providers/{owner_id}"),
            Some(&admin_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            env.state
                .providers
                .prices_for_provider(owner_id)
                .await
                .expect("reads deleted provider prices")
                .is_empty()
        );
        assert_eq!(
            env.state
                .providers
                .price_for_provider(other_id, ProviderKind::OpenAi, "m1")
                .await
                .expect("resolves other price after delete"),
            Some(other_price)
        );
        assert_eq!(
            env.state
                .providers
                .price(ProviderKind::OpenAi, "m1")
                .await
                .expect("reads default price after delete"),
            Some(default_price)
        );
    }
}
