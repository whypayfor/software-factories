//! HTTP proxy for the Anthropic Messages and OpenAI Chat Completions APIs.

use std::{
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
    routing::post,
};
use futures::Stream;
use serde_json::{Value, json};
use sf_core::{ids::SessionId, net::is_public_address, session::TokenUsage};
use time::OffsetDateTime;

use crate::{
    pricing::{ModelPrice, to_token_usage},
    token::TokenSigner,
    upstream::{GatewayBackend, ProviderKind, Upstream},
    usage::{SseUsageTracker, WireFormat, usage_from_json},
};

/// Shared state for the gateway proxy router.
#[derive(Clone)]
pub struct GatewayState {
    /// Backend that supplies session grants, upstreams, budgets and metering.
    pub backend: Arc<dyn GatewayBackend>,
    /// Signer used to verify session tokens.
    pub signer: Arc<TokenSigner>,
    /// HTTP client used to call upstream providers.
    pub http: reqwest::Client,
    /// Whether upstream requests may reach non-public addresses.
    pub allow_private_providers: bool,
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

/// Builds the HTTP client used for upstream provider requests.
pub fn upstream_http_client(
    allow_private_providers: bool,
) -> Result<reqwest::Client, reqwest::Error> {
    let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    let builder = if allow_private_providers {
        builder
    } else {
        builder.dns_resolver(PublicOnlyResolver)
    };
    builder.build()
}

fn upstream_destination_is_public(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<IpAddr>() {
        Ok(address) => is_public_address(address),
        Err(_) => true,
    }
}

/// Largest accepted request body. Prompts with long context or inline images
/// far exceed axum's 2 MiB default.
const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;

/// Builds the gateway proxy router.
pub fn router(state: GatewayState) -> Router {
    Router::new()
        .route("/anthropic/v1/messages", post(anthropic_messages))
        .route("/openai/v1/chat/completions", post(openai_chat_completions))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(state)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Endpoint {
    Anthropic,
    OpenAi,
}

impl Endpoint {
    fn wire_format(self) -> WireFormat {
        match self {
            Self::Anthropic => WireFormat::AnthropicMessages,
            Self::OpenAi => WireFormat::OpenAiChat,
        }
    }
}

async fn anthropic_messages(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(&state, Endpoint::Anthropic, &headers, body).await
}

async fn openai_chat_completions(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(&state, Endpoint::OpenAi, &headers, body).await
}

async fn handle(
    state: &GatewayState,
    endpoint: Endpoint,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    let token = match endpoint {
        Endpoint::Anthropic => headers
            .get("x-api-key")
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .or_else(|| bearer_token(headers)),
        Endpoint::OpenAi => bearer_token(headers),
    };
    let Some(token) = token else {
        return error_response(
            endpoint,
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "missing session token",
        );
    };
    let session_id = match state.signer.verify(token, OffsetDateTime::now_utc()) {
        Ok(session_id) => session_id,
        Err(_) => return invalid_session_token(endpoint),
    };

    let grant = match state.backend.grant(session_id).await {
        Ok(Some(grant)) => grant,
        Ok(None) => return invalid_session_token(endpoint),
        Err(error) => {
            tracing::error!(
                session_id = %session_id,
                error = %error,
                "gateway backend grant failed"
            );
            return internal_error(endpoint);
        }
    };

    let mut body_value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return error_response(
                endpoint,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "invalid json body",
            );
        }
    };
    let Some(model) = body_value
        .as_object()
        .and_then(|object| object.get("model"))
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
    else {
        return error_response(
            endpoint,
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing model",
        );
    };

    if !grant.policy.allows_model(&model) {
        return error_response(
            endpoint,
            StatusCode::FORBIDDEN,
            "permission_error",
            "model not allowed",
        );
    }

    match state.backend.check_budget(session_id).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                endpoint,
                StatusCode::PAYMENT_REQUIRED,
                "budget_exhausted",
                "budget exhausted",
            );
        }
        Err(error) => {
            tracing::error!(
                session_id = %session_id,
                error = %error,
                "gateway backend budget check failed"
            );
            return internal_error(endpoint);
        }
    }

    let upstream = match state.backend.resolve(session_id, &model).await {
        Ok(Some(upstream)) => upstream,
        Ok(None) => {
            return error_response(
                endpoint,
                StatusCode::FORBIDDEN,
                "permission_error",
                "unknown model",
            );
        }
        Err(error) => {
            tracing::error!(
                session_id = %session_id,
                error = %error,
                "gateway backend model resolution failed"
            );
            return internal_error(endpoint);
        }
    };

    let kind_matches = match endpoint {
        Endpoint::Anthropic => upstream.kind == ProviderKind::Anthropic,
        Endpoint::OpenAi => matches!(
            upstream.kind,
            ProviderKind::OpenAi | ProviderKind::OpenAiCompatible
        ),
    };
    if !kind_matches {
        return error_response(
            endpoint,
            StatusCode::FORBIDDEN,
            "permission_error",
            "model provider does not match endpoint",
        );
    }

    if !state.allow_private_providers && !upstream_destination_is_public(&upstream.base_url) {
        tracing::warn!(
            session_id = %session_id,
            "upstream destination is not a public address"
        );
        return error_response(
            endpoint,
            StatusCode::BAD_GATEWAY,
            "api_error",
            "upstream unreachable",
        );
    }

    rewrite_body(&mut body_value, endpoint, &upstream);
    let payload = serde_json::to_vec(&body_value).expect("json value serializes");

    let request = build_upstream_request(state, endpoint, headers, &upstream, payload);
    let upstream_response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(session_id = %session_id, error = %error, "upstream request failed");
            return error_response(
                endpoint,
                StatusCode::BAD_GATEWAY,
                "api_error",
                "upstream unreachable",
            );
        }
    };

    let status = upstream_response.status();
    let content_type = upstream_response
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned();
    let is_sse = content_type
        .as_ref()
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("text/event-stream"));

    if is_sse {
        let tracker = status
            .is_success()
            .then(|| SseUsageTracker::new(endpoint.wire_format()));
        let inner: UpstreamBytesStream = Box::pin(upstream_response.bytes_stream());
        let stream = MeteredStream {
            inner: Some(inner),
            tracker,
            price: upstream.price,
            backend: Arc::clone(&state.backend),
            session_id,
            model,
            recording: None,
            finished: false,
        };
        return upstream_response_with_body(status, content_type, Body::from_stream(stream));
    }

    let bytes = match upstream_response.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(session_id = %session_id, error = %error, "upstream response failed");
            return error_response(
                endpoint,
                StatusCode::BAD_GATEWAY,
                "api_error",
                "upstream unreachable",
            );
        }
    };
    if status.is_success()
        && let Ok(raw) = usage_from_json(endpoint.wire_format(), &bytes)
    {
        let args = RecordArgs {
            backend: Arc::clone(&state.backend),
            session_id,
            model,
            usage: to_token_usage(&raw, &upstream.price),
        };
        record_usage(args).await;
    }
    upstream_response_with_body(status, content_type, Body::from(bytes))
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let mut pieces = value.split_whitespace();
    let scheme = pieces.next()?;
    let token = pieces.next()?;
    if !scheme.eq_ignore_ascii_case("bearer") || pieces.next().is_some() {
        return None;
    }
    Some(token)
}

fn rewrite_body(value: &mut Value, endpoint: Endpoint, upstream: &Upstream) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.insert("model".to_owned(), Value::String(upstream.model.clone()));
    if endpoint == Endpoint::OpenAi && object.get("stream").and_then(Value::as_bool) == Some(true) {
        let options = object
            .entry("stream_options".to_owned())
            .or_insert_with(|| json!({}));
        if !options.is_object() {
            *options = json!({});
        }
        if let Some(options) = options.as_object_mut() {
            options.insert("include_usage".to_owned(), Value::Bool(true));
        }
    }
}

fn build_upstream_request(
    state: &GatewayState,
    endpoint: Endpoint,
    headers: &HeaderMap,
    upstream: &Upstream,
    payload: Vec<u8>,
) -> reqwest::RequestBuilder {
    let base_url = upstream.base_url.trim_end_matches('/');
    match endpoint {
        Endpoint::Anthropic => {
            let mut request = state
                .http
                .post(format!("{base_url}/v1/messages"))
                .header(header::CONTENT_TYPE.as_str(), "application/json")
                .header("x-api-key", upstream.api_key.as_str())
                .body(payload);
            let version = headers
                .get("anthropic-version")
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("2023-06-01"));
            request = request.header("anthropic-version", version);
            if let Some(beta) = headers.get("anthropic-beta").cloned() {
                request = request.header("anthropic-beta", beta);
            }
            request
        }
        Endpoint::OpenAi => state
            .http
            .post(format!("{base_url}/chat/completions"))
            .header(header::CONTENT_TYPE.as_str(), "application/json")
            .header(
                header::AUTHORIZATION.as_str(),
                format!("Bearer {}", upstream.api_key),
            )
            .body(payload),
    }
}

fn upstream_response_with_body(
    status: StatusCode,
    content_type: Option<HeaderValue>,
    body: Body,
) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    if let Some(content_type) = content_type {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
    }
    response
}

fn internal_error(endpoint: Endpoint) -> Response {
    error_response(
        endpoint,
        StatusCode::INTERNAL_SERVER_ERROR,
        "api_error",
        "internal error",
    )
}

fn invalid_session_token(endpoint: Endpoint) -> Response {
    error_response(
        endpoint,
        StatusCode::UNAUTHORIZED,
        "authentication_error",
        "invalid or expired session token",
    )
}

fn error_response(
    endpoint: Endpoint,
    status: StatusCode,
    kind: &'static str,
    message: &'static str,
) -> Response {
    let body = match endpoint {
        Endpoint::Anthropic => json!({
            "type": "error",
            "error": {"type": kind, "message": message},
        }),
        Endpoint::OpenAi => json!({
            "error": {"type": kind, "message": message, "code": kind},
        }),
    };
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

#[derive(Clone)]
struct RecordArgs {
    backend: Arc<dyn GatewayBackend>,
    session_id: SessionId,
    model: String,
    usage: TokenUsage,
}

type UpstreamBytesStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

async fn record_usage(args: RecordArgs) {
    if let Err(error) = args
        .backend
        .record(args.session_id, &args.model, args.usage)
        .await
    {
        tracing::warn!(
            session_id = %args.session_id,
            error = %error,
            "failed to record model usage"
        );
    }
}

/// Records usage on its own task, so the record is written exactly once
/// whether or not the response stream is polled to its end.
fn spawn_record(args: RecordArgs) -> Option<tokio::task::JoinHandle<()>> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Some(handle.spawn(record_usage(args))),
        Err(_) => {
            tracing::warn!(
                session_id = %args.session_id,
                "cannot record model usage without a tokio runtime"
            );
            None
        }
    }
}

struct MeteredStream {
    inner: Option<UpstreamBytesStream>,
    tracker: Option<SseUsageTracker>,
    price: ModelPrice,
    backend: Arc<dyn GatewayBackend>,
    session_id: SessionId,
    model: String,
    /// The task writing this call's usage record. The stream ends once it
    /// completes, so the next call's budget check sees the cost.
    recording: Option<tokio::task::JoinHandle<()>>,
    finished: bool,
}

impl MeteredStream {
    fn prepare_record(&mut self) {
        let Some(tracker) = self.tracker.take() else {
            return;
        };
        let Some(raw) = tracker.finish() else {
            return;
        };
        let args = RecordArgs {
            backend: Arc::clone(&self.backend),
            session_id: self.session_id,
            model: self.model.clone(),
            usage: to_token_usage(&raw, &self.price),
        };
        self.recording = spawn_record(args);
    }
}

impl Stream for MeteredStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if this.recording.is_some() {
                let ready = match this.recording.as_mut() {
                    Some(task) => Pin::new(task).poll(cx).is_ready(),
                    None => false,
                };
                if ready {
                    this.recording = None;
                    this.finished = true;
                    return Poll::Ready(None);
                }
                return Poll::Pending;
            }
            if this.inner.is_none() {
                this.finished = true;
                return Poll::Ready(None);
            }
            let poll = this
                .inner
                .as_mut()
                .map(|inner| inner.as_mut().poll_next(cx));
            match poll {
                Some(Poll::Pending) => return Poll::Pending,
                Some(Poll::Ready(Some(Ok(bytes)))) => {
                    if let Some(tracker) = this.tracker.as_mut() {
                        tracker.feed(&bytes);
                    }
                    return Poll::Ready(Some(Ok(bytes)));
                }
                Some(Poll::Ready(Some(Err(error)))) => {
                    tracing::warn!(error = %error, "upstream response stream failed");
                    this.inner = None;
                    this.prepare_record();
                    return Poll::Ready(Some(Err(std::io::Error::other(error))));
                }
                Some(Poll::Ready(None)) => {
                    this.inner = None;
                    this.prepare_record();
                }
                None => {}
            }
        }
    }
}

/// Finishes metering on early drop; a recording task already spawned outlives the stream.
impl Drop for MeteredStream {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if self.recording.is_some() {
            return;
        }
        if let Some(tracker) = self.tracker.take()
            && let Some(raw) = tracker.finish()
        {
            let args = RecordArgs {
                backend: Arc::clone(&self.backend),
                session_id: self.session_id,
                model: self.model.clone(),
                usage: to_token_usage(&raw, &self.price),
            };
            let _ = spawn_record(args);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::TcpListener,
        sync::{Arc, Mutex},
    };

    use async_trait::async_trait;
    use axum::{
        Router,
        body::{Body, Bytes, to_bytes},
        extract::{Request, State as AxumState},
        http::{HeaderMap, StatusCode, header},
        response::Response,
    };
    use futures::StreamExt;
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use sf_core::{ids::SessionId, policy::Policy, session::TokenUsage};
    use time::{Duration, OffsetDateTime};
    use tower::ServiceExt;

    use super::{Endpoint, GatewayState, router};
    use crate::{
        pricing::ModelPrice,
        token::TokenSigner,
        upstream::{GatewayBackend, GatewayError, ProviderKind, SessionGrant, Upstream},
    };

    const SECRET: &[u8] = b"test-secret-0123456789abcdef0123456789";
    const UPSTREAM_KEY: &str = "upstream-secret-key";
    const PRICE: ModelPrice = ModelPrice {
        input_micros_per_mtok: 3_000_000,
        cached_input_micros_per_mtok: 300_000,
        output_micros_per_mtok: 15_000_000,
    };

    const ANTHROPIC_JSON: &str = r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"hi"}],"model":"claude-sonnet-4","usage":{"input_tokens":100,"cache_creation_input_tokens":20,"cache_read_input_tokens":300,"output_tokens":50}}"#;

    const OPENAI_JSON: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":250,"total_tokens":1250,"prompt_tokens_details":{"cached_tokens":400}}}"#;

    const ANTHROPIC_STREAM: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4\",\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":20,\"cache_read_input_tokens\":300,\"output_tokens\":1}}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":50}}\n\
\n";

    const OPENAI_STREAM: &str = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\
\n\
data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":250,\"total_tokens\":1250,\"prompt_tokens_details\":{\"cached_tokens\":400}}}\n\
\n\
data: [DONE]\n\
\n";

    const ANTHROPIC_USAGE: TokenUsage = TokenUsage {
        input_tokens: 120,
        cached_input_tokens: 300,
        output_tokens: 50,
        cost_micros: 1200,
    };

    const OPENAI_USAGE: TokenUsage = TokenUsage {
        input_tokens: 600,
        cached_input_tokens: 400,
        output_tokens: 250,
        cost_micros: 5670,
    };

    #[derive(Clone)]
    struct MockResponse {
        status: StatusCode,
        content_type: Option<&'static str>,
        body: Vec<u8>,
    }

    #[derive(Debug)]
    struct RecordedRequest {
        method: String,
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
        let method = request.method().as_str().to_owned();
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
                method,
                path,
                headers,
                body,
            });
        let mut response = Response::builder().status(state.response.status);
        if let Some(content_type) = state.response.content_type {
            response = response.header(header::CONTENT_TYPE, content_type);
        }
        response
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

    fn closed_base_url() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("closed listener binds");
        let address = listener.local_addr().expect("closed listener address");
        drop(listener);
        format!("http://{address}")
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum BackendCall {
        Grant,
        Resolve,
        CheckBudget,
        Record,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FailMethod {
        Grant,
        Resolve,
        CheckBudget,
        Record,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Recorded {
        session_id: SessionId,
        model: String,
        usage: TokenUsage,
    }

    struct TestBackend {
        grant: Option<SessionGrant>,
        upstream: Option<Upstream>,
        budget_ok: bool,
        fail: Option<FailMethod>,
        calls: Mutex<Vec<BackendCall>>,
        resolved_models: Mutex<Vec<String>>,
        recorded: Mutex<Vec<Recorded>>,
        /// Sleeps after writing the row, like a real backend publishing the usage event.
        slow_record: bool,
    }

    impl TestBackend {
        fn new(grant: Option<SessionGrant>, upstream: Option<Upstream>) -> Self {
            Self {
                grant,
                upstream,
                budget_ok: true,
                fail: None,
                calls: Mutex::new(Vec::new()),
                resolved_models: Mutex::new(Vec::new()),
                recorded: Mutex::new(Vec::new()),
                slow_record: false,
            }
        }

        fn with_budget(mut self, budget_ok: bool) -> Self {
            self.budget_ok = budget_ok;
            self
        }

        fn failing(mut self, method: FailMethod) -> Self {
            self.fail = Some(method);
            self
        }

        fn calls(&self) -> Vec<BackendCall> {
            self.calls.lock().expect("calls lock").clone()
        }

        fn resolved_models(&self) -> Vec<String> {
            self.resolved_models.lock().expect("models lock").clone()
        }

        fn recorded(&self) -> Vec<Recorded> {
            self.recorded.lock().expect("recorded lock").clone()
        }
    }

    fn backend_error() -> GatewayError {
        GatewayError::new(std::io::Error::other("secret backend cause"))
    }

    #[async_trait]
    impl GatewayBackend for TestBackend {
        async fn grant(&self, _session: SessionId) -> Result<Option<SessionGrant>, GatewayError> {
            self.calls
                .lock()
                .expect("calls lock")
                .push(BackendCall::Grant);
            if self.fail == Some(FailMethod::Grant) {
                return Err(backend_error());
            }
            Ok(self.grant.clone())
        }

        async fn resolve(
            &self,
            _session: SessionId,
            model: &str,
        ) -> Result<Option<Upstream>, GatewayError> {
            self.calls
                .lock()
                .expect("calls lock")
                .push(BackendCall::Resolve);
            self.resolved_models
                .lock()
                .expect("models lock")
                .push(model.to_owned());
            if self.fail == Some(FailMethod::Resolve) {
                return Err(backend_error());
            }
            Ok(self.upstream.clone())
        }

        async fn check_budget(&self, _session: SessionId) -> Result<bool, GatewayError> {
            self.calls
                .lock()
                .expect("calls lock")
                .push(BackendCall::CheckBudget);
            if self.fail == Some(FailMethod::CheckBudget) {
                return Err(backend_error());
            }
            Ok(self.budget_ok)
        }

        async fn record(
            &self,
            session: SessionId,
            model: &str,
            usage: TokenUsage,
        ) -> Result<(), GatewayError> {
            self.calls
                .lock()
                .expect("calls lock")
                .push(BackendCall::Record);
            if self.fail == Some(FailMethod::Record) {
                return Err(backend_error());
            }
            self.recorded.lock().expect("recorded lock").push(Recorded {
                session_id: session,
                model: model.to_owned(),
                usage,
            });
            if self.slow_record {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            Ok(())
        }
    }

    /// The upstream has ended and the record is in flight when the client disconnects.
    #[tokio::test]
    async fn usage_is_recorded_once_when_the_client_leaves_while_recording() {
        use crate::{
            proxy::{MeteredStream, UpstreamBytesStream},
            usage::{SseUsageTracker, WireFormat},
        };
        use futures::StreamExt as _;
        let mut backend = TestBackend::new(None, None);
        backend.slow_record = true;
        let backend = Arc::new(backend);
        let inner: UpstreamBytesStream = Box::pin(futures::stream::iter(vec![Ok(
            Bytes::from_static(OPENAI_STREAM.as_bytes()),
        )]));
        let mut stream = MeteredStream {
            inner: Some(inner),
            tracker: Some(SseUsageTracker::new(WireFormat::OpenAiChat)),
            price: PRICE,
            backend: Arc::clone(&backend) as Arc<dyn GatewayBackend>,
            session_id: SessionId::new(),
            model: "test-model".to_owned(),
            recording: None,
            finished: false,
        };

        let first = stream.next().await.expect("body chunk").expect("ok chunk");
        assert_eq!(first, Bytes::from_static(OPENAI_STREAM.as_bytes()));
        let pending = tokio::time::timeout(std::time::Duration::from_millis(50), stream.next());
        assert!(pending.await.is_err(), "stream waits for the record");
        drop(stream);
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;

        assert_eq!(backend.recorded.lock().expect("recorded lock").len(), 1);
    }

    fn gateway(backend: Arc<TestBackend>) -> GatewayState {
        let backend: Arc<dyn GatewayBackend> = backend;
        GatewayState {
            backend,
            signer: Arc::new(TokenSigner::new(SECRET).expect("valid test secret")),
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("test client builds"),
            allow_private_providers: true,
        }
    }

    fn token_for(session: SessionId) -> String {
        TokenSigner::new(SECRET)
            .expect("valid test secret")
            .mint(session, OffsetDateTime::now_utc() + Duration::minutes(5))
    }

    fn provider_kind(endpoint: Endpoint) -> ProviderKind {
        match endpoint {
            Endpoint::Anthropic => ProviderKind::Anthropic,
            Endpoint::OpenAi => ProviderKind::OpenAi,
        }
    }

    fn upstream(kind: ProviderKind, base_url: String, model: &str) -> Upstream {
        Upstream {
            kind,
            base_url,
            api_key: UPSTREAM_KEY.to_owned(),
            model: model.to_owned(),
            price: PRICE,
        }
    }

    fn grant(session: SessionId, policy: Policy) -> SessionGrant {
        SessionGrant {
            session_id: session,
            policy,
        }
    }

    fn valid_backend(session: SessionId, endpoint: Endpoint, base_url: String) -> Arc<TestBackend> {
        Arc::new(TestBackend::new(
            Some(grant(session, Policy::default())),
            Some(upstream(
                provider_kind(endpoint),
                base_url,
                "upstream-model",
            )),
        ))
    }

    fn model_for(endpoint: Endpoint) -> &'static str {
        match endpoint {
            Endpoint::Anthropic => "anthropic/claude",
            Endpoint::OpenAi => "openai/gpt",
        }
    }

    fn body_for(endpoint: Endpoint) -> String {
        format!(
            r#"{{"model":"{}","messages":[{{"role":"user","content":"hello"}}]}}"#,
            model_for(endpoint)
        )
    }

    fn post_request(path: &str, headers: &[(&str, &str)], body: &str) -> Request {
        let mut builder = Request::builder()
            .method("POST")
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder
            .body(Body::from(body.to_owned()))
            .expect("request builds")
    }

    fn request_for(endpoint: Endpoint, token: Option<&str>, body: &str) -> Request {
        match endpoint {
            Endpoint::Anthropic => match token {
                Some(token) => {
                    post_request("/anthropic/v1/messages", &[("x-api-key", token)], body)
                }
                None => post_request("/anthropic/v1/messages", &[], body),
            },
            Endpoint::OpenAi => match token {
                Some(token) => {
                    let authorization = format!("Bearer {token}");
                    post_request(
                        "/openai/v1/chat/completions",
                        &[("authorization", &authorization)],
                        body,
                    )
                }
                None => post_request("/openai/v1/chat/completions", &[], body),
            },
        }
    }

    async fn send_request(state: GatewayState, request: Request) -> Response {
        router(state)
            .oneshot(request)
            .await
            .expect("router handles request")
    }

    async fn collect_response(response: Response) -> (StatusCode, HeaderMap, Bytes) {
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("response body collects")
            .to_bytes();
        (status, headers, body)
    }

    fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
        headers.get(name).and_then(|value| value.to_str().ok())
    }

    fn assert_no_token_in_request(request: &RecordedRequest, token: &str) {
        for value in request.headers.values() {
            assert!(
                !value.to_str().unwrap_or("").contains(token),
                "session token leaked in upstream request header"
            );
        }
        let body = String::from_utf8_lossy(&request.body);
        assert!(
            !body.contains(token),
            "session token leaked in upstream request body"
        );
    }

    fn assert_no_secret_in_response(headers: &HeaderMap, body: &[u8], secret: &str) {
        for value in headers.values() {
            assert!(
                !value.to_str().unwrap_or("").contains(secret),
                "secret leaked in gateway response header"
            );
        }
        let body = String::from_utf8_lossy(body);
        assert!(
            !body.contains(secret),
            "secret leaked in gateway response body"
        );
    }

    async fn expect_error(
        endpoint: Endpoint,
        response: Response,
        expected_status: StatusCode,
        expected_kind: &str,
    ) -> Value {
        let (status, headers, bytes) = collect_response(response).await;
        assert_eq!(status, expected_status);
        assert_eq!(
            header_value(&headers, "content-type"),
            Some("application/json")
        );
        let text = String::from_utf8(bytes.to_vec()).expect("error body is utf-8");
        let value: Value = serde_json::from_str(&text).expect("error body is json");
        let message = value["error"]["message"]
            .as_str()
            .expect("error message is a string");
        assert!(!message.is_empty());
        match endpoint {
            Endpoint::Anthropic => {
                assert_eq!(value["type"], "error");
                assert_eq!(value["error"]["type"], expected_kind);
                assert!(value["error"].get("code").is_none());
                assert!(value.get("error").is_some_and(|error| error.is_object()));
                assert_eq!(value.as_object().expect("object").len(), 2);
            }
            Endpoint::OpenAi => {
                assert!(value.get("type").is_none());
                assert_eq!(value["error"]["type"], expected_kind);
                assert_eq!(value["error"]["code"], expected_kind);
                assert_eq!(value.as_object().expect("object").len(), 1);
                assert_eq!(value["error"].as_object().expect("object").len(), 3);
            }
        }
        value
    }

    #[tokio::test]
    async fn request_body_larger_than_two_mebibytes_is_forwarded() {
        let (base_url, requests) = spawn_upstream(MockResponse {
            status: StatusCode::OK,
            content_type: Some("application/json"),
            body: ANTHROPIC_JSON.as_bytes().to_vec(),
        })
        .await;
        let session = SessionId::new();
        let backend = Arc::new(TestBackend::new(
            Some(grant(session, Policy::default())),
            Some(upstream(
                ProviderKind::Anthropic,
                base_url,
                "claude-sonnet-4",
            )),
        ));
        let token = token_for(session);
        let content = "a".repeat(3 * 1024 * 1024);
        let body = format!(
            r#"{{"model":"anthropic/claude","max_tokens":64,"messages":[{{"role":"user","content":"{content}"}}]}}"#
        );
        let response = send_request(
            gateway(Arc::clone(&backend)),
            post_request("/anthropic/v1/messages", &[("x-api-key", &token)], &body),
        )
        .await;
        let (status, _, _) = collect_response(response).await;
        assert_eq!(status, StatusCode::OK);
        let recorded = requests.lock().expect("requests lock");
        assert_eq!(recorded.len(), 1);
    }

    #[tokio::test]
    async fn anthropic_non_streaming_success_rewrites_model_and_records_usage() {
        let (base_url, requests) = spawn_upstream(MockResponse {
            status: StatusCode::OK,
            content_type: Some("application/json"),
            body: ANTHROPIC_JSON.as_bytes().to_vec(),
        })
        .await;
        let session = SessionId::new();
        let backend = Arc::new(TestBackend::new(
            Some(grant(session, Policy::default())),
            Some(upstream(
                ProviderKind::Anthropic,
                base_url,
                "claude-sonnet-4",
            )),
        ));
        let token = token_for(session);
        let body = r#"{"model":"anthropic/claude","max_tokens":64,"messages":[{"role":"user","content":"hello"}]}"#;
        let response = send_request(
            gateway(Arc::clone(&backend)),
            post_request(
                "/anthropic/v1/messages",
                &[
                    ("x-api-key", &token),
                    ("x-client-ignored", "must-not-be-forwarded"),
                ],
                body,
            ),
        )
        .await;
        let (status, headers, bytes) = collect_response(response).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            header_value(&headers, "content-type"),
            Some("application/json")
        );
        assert_eq!(bytes.as_ref(), ANTHROPIC_JSON.as_bytes());
        assert_eq!(
            backend.recorded(),
            vec![Recorded {
                session_id: session,
                model: "anthropic/claude".to_owned(),
                usage: ANTHROPIC_USAGE,
            }]
        );
        assert_eq!(
            backend.calls(),
            vec![
                BackendCall::Grant,
                BackendCall::CheckBudget,
                BackendCall::Resolve,
                BackendCall::Record,
            ]
        );
        assert_eq!(
            backend.resolved_models(),
            vec!["anthropic/claude".to_owned()]
        );

        let requests = requests.lock().expect("requests lock");
        assert_eq!(requests.len(), 1);
        let upstream_request = &requests[0];
        assert_eq!(upstream_request.method, "POST");
        assert_eq!(upstream_request.path, "/v1/messages");
        assert_eq!(
            header_value(&upstream_request.headers, "x-api-key"),
            Some(UPSTREAM_KEY)
        );
        assert_eq!(
            header_value(&upstream_request.headers, "anthropic-version"),
            Some("2023-06-01")
        );
        assert_eq!(
            header_value(&upstream_request.headers, "anthropic-beta"),
            None
        );
        assert_eq!(
            header_value(&upstream_request.headers, "authorization"),
            None
        );
        assert_eq!(
            header_value(&upstream_request.headers, "content-type"),
            Some("application/json")
        );
        assert_eq!(
            header_value(&upstream_request.headers, "x-client-ignored"),
            None
        );
        let sent_body: Value =
            serde_json::from_slice(&upstream_request.body).expect("upstream body is json");
        assert_eq!(sent_body["model"], "claude-sonnet-4");
        assert_eq!(sent_body["max_tokens"], 64);
        assert_eq!(
            sent_body["messages"],
            json!([{"role": "user", "content": "hello"}])
        );
        assert_no_token_in_request(upstream_request, &token);
        assert_no_secret_in_response(&headers, &bytes, UPSTREAM_KEY);
        assert_no_secret_in_response(&headers, &bytes, &token);
    }

    #[tokio::test]
    async fn openai_non_streaming_success_rewrites_model_and_records_usage() {
        let (base_url, requests) = spawn_upstream(MockResponse {
            status: StatusCode::OK,
            content_type: Some("application/json"),
            body: OPENAI_JSON.as_bytes().to_vec(),
        })
        .await;
        let session = SessionId::new();
        let backend = Arc::new(TestBackend::new(
            Some(grant(session, Policy::default())),
            Some(upstream(ProviderKind::OpenAi, base_url, "gpt-4o-mini")),
        ));
        let token = token_for(session);
        let body = r#"{"model":"openai/gpt-4o","stream":false,"messages":[{"role":"user","content":"hello"}]}"#;
        let response = send_request(
            gateway(Arc::clone(&backend)),
            post_request(
                "/openai/v1/chat/completions",
                &[
                    ("authorization", &format!("Bearer {token}")),
                    ("x-client-ignored", "must-not-be-forwarded"),
                ],
                body,
            ),
        )
        .await;
        let (status, headers, bytes) = collect_response(response).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            header_value(&headers, "content-type"),
            Some("application/json")
        );
        assert_eq!(bytes.as_ref(), OPENAI_JSON.as_bytes());
        assert_eq!(
            backend.recorded(),
            vec![Recorded {
                session_id: session,
                model: "openai/gpt-4o".to_owned(),
                usage: OPENAI_USAGE,
            }]
        );
        assert_eq!(
            backend.calls(),
            vec![
                BackendCall::Grant,
                BackendCall::CheckBudget,
                BackendCall::Resolve,
                BackendCall::Record,
            ]
        );

        let requests = requests.lock().expect("requests lock");
        assert_eq!(requests.len(), 1);
        let upstream_request = &requests[0];
        assert_eq!(upstream_request.method, "POST");
        assert_eq!(upstream_request.path, "/chat/completions");
        let expected_authorization = format!("Bearer {UPSTREAM_KEY}");
        assert_eq!(
            header_value(&upstream_request.headers, "authorization"),
            Some(expected_authorization.as_str())
        );
        assert_eq!(header_value(&upstream_request.headers, "x-api-key"), None);
        assert_eq!(
            header_value(&upstream_request.headers, "content-type"),
            Some("application/json")
        );
        assert_eq!(
            header_value(&upstream_request.headers, "x-client-ignored"),
            None
        );
        let sent_body: Value =
            serde_json::from_slice(&upstream_request.body).expect("upstream body is json");
        assert_eq!(sent_body["model"], "gpt-4o-mini");
        assert!(sent_body.get("stream_options").is_none());
        assert_no_token_in_request(upstream_request, &token);
        assert_no_secret_in_response(&headers, &bytes, UPSTREAM_KEY);
        assert_no_secret_in_response(&headers, &bytes, &token);
    }

    #[tokio::test]
    async fn anthropic_streaming_success_passes_bytes_and_records_usage() {
        let (base_url, requests) = spawn_upstream(MockResponse {
            status: StatusCode::OK,
            content_type: Some("text/event-stream"),
            body: ANTHROPIC_STREAM.as_bytes().to_vec(),
        })
        .await;
        let session = SessionId::new();
        let backend = Arc::new(TestBackend::new(
            Some(grant(session, Policy::default())),
            Some(upstream(
                ProviderKind::Anthropic,
                base_url,
                "claude-sonnet-4",
            )),
        ));
        let token = token_for(session);
        let body = r#"{"model":"anthropic/claude","stream":true,"messages":[{"role":"user","content":"hello"}]}"#;
        let response = send_request(
            gateway(Arc::clone(&backend)),
            post_request(
                "/anthropic/v1/messages",
                &[
                    ("x-api-key", &token),
                    ("anthropic-version", "2024-01-01"),
                    ("anthropic-beta", "prompt-caching-2024-07-31"),
                ],
                body,
            ),
        )
        .await;
        let (status, headers, bytes) = collect_response(response).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            header_value(&headers, "content-type"),
            Some("text/event-stream")
        );
        assert_eq!(bytes.as_ref(), ANTHROPIC_STREAM.as_bytes());
        assert_eq!(
            backend.recorded(),
            vec![Recorded {
                session_id: session,
                model: "anthropic/claude".to_owned(),
                usage: ANTHROPIC_USAGE,
            }]
        );
        assert_eq!(
            backend.calls(),
            vec![
                BackendCall::Grant,
                BackendCall::CheckBudget,
                BackendCall::Resolve,
                BackendCall::Record,
            ]
        );

        let requests = requests.lock().expect("requests lock");
        assert_eq!(requests.len(), 1);
        let upstream_request = &requests[0];
        assert_eq!(upstream_request.path, "/v1/messages");
        assert_eq!(
            header_value(&upstream_request.headers, "anthropic-version"),
            Some("2024-01-01")
        );
        assert_eq!(
            header_value(&upstream_request.headers, "anthropic-beta"),
            Some("prompt-caching-2024-07-31")
        );
        let sent_body: Value =
            serde_json::from_slice(&upstream_request.body).expect("upstream body is json");
        assert_eq!(sent_body["model"], "claude-sonnet-4");
        assert_no_token_in_request(upstream_request, &token);
        assert_no_secret_in_response(&headers, &bytes, UPSTREAM_KEY);
    }

    #[tokio::test]
    async fn openai_streaming_success_injects_stream_usage_and_records_usage() {
        let (base_url, requests) = spawn_upstream(MockResponse {
            status: StatusCode::OK,
            content_type: Some("text/event-stream; charset=utf-8"),
            body: OPENAI_STREAM.as_bytes().to_vec(),
        })
        .await;
        let session = SessionId::new();
        let backend = Arc::new(TestBackend::new(
            Some(grant(session, Policy::default())),
            Some(upstream(ProviderKind::OpenAi, base_url, "gpt-4o-mini")),
        ));
        let token = token_for(session);
        let body = r#"{"model":"openai/gpt-4o","stream":true,"stream_options":{"include_usage":false,"custom":"keep"},"messages":[{"role":"user","content":"hello"}]}"#;
        let response = send_request(
            gateway(Arc::clone(&backend)),
            post_request(
                "/openai/v1/chat/completions",
                &[("authorization", &format!("Bearer {token}"))],
                body,
            ),
        )
        .await;
        let (status, headers, bytes) = collect_response(response).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            header_value(&headers, "content-type"),
            Some("text/event-stream; charset=utf-8")
        );
        assert_eq!(bytes.as_ref(), OPENAI_STREAM.as_bytes());
        assert_eq!(
            backend.recorded(),
            vec![Recorded {
                session_id: session,
                model: "openai/gpt-4o".to_owned(),
                usage: OPENAI_USAGE,
            }]
        );

        let requests = requests.lock().expect("requests lock");
        assert_eq!(requests.len(), 1);
        let upstream_request = &requests[0];
        assert_eq!(upstream_request.path, "/chat/completions");
        let sent_body: Value =
            serde_json::from_slice(&upstream_request.body).expect("upstream body is json");
        assert_eq!(sent_body["model"], "gpt-4o-mini");
        assert_eq!(
            sent_body["stream_options"],
            json!({"include_usage": true, "custom": "keep"})
        );
        assert_no_token_in_request(upstream_request, &token);
        assert_no_secret_in_response(&headers, &bytes, UPSTREAM_KEY);
    }

    #[tokio::test]
    async fn openai_streaming_creates_stream_options_when_missing() {
        let (base_url, requests) = spawn_upstream(MockResponse {
            status: StatusCode::OK,
            content_type: Some("text/event-stream"),
            body: OPENAI_STREAM.as_bytes().to_vec(),
        })
        .await;
        let session = SessionId::new();
        let backend = valid_backend(session, Endpoint::OpenAi, base_url);
        let token = token_for(session);
        let body = r#"{"model":"openai/gpt","stream":true,"messages":[]}"#;
        let response = send_request(
            gateway(Arc::clone(&backend)),
            post_request(
                "/openai/v1/chat/completions",
                &[("authorization", &format!("Bearer {token}"))],
                body,
            ),
        )
        .await;
        let (status, _, _) = collect_response(response).await;
        assert_eq!(status, StatusCode::OK);
        let requests = requests.lock().expect("requests lock");
        let sent_body: Value =
            serde_json::from_slice(&requests[0].body).expect("upstream body is json");
        assert_eq!(sent_body["stream_options"], json!({"include_usage": true}));
    }

    #[tokio::test]
    async fn openai_endpoint_accepts_openai_compatible_upstream() {
        let (base_url, requests) = spawn_upstream(MockResponse {
            status: StatusCode::OK,
            content_type: Some("application/json"),
            body: OPENAI_JSON.as_bytes().to_vec(),
        })
        .await;
        let session = SessionId::new();
        let backend = Arc::new(TestBackend::new(
            Some(grant(session, Policy::default())),
            Some(upstream(
                ProviderKind::OpenAiCompatible,
                base_url,
                "compatible-model",
            )),
        ));
        let token = token_for(session);
        let response = send_request(
            gateway(Arc::clone(&backend)),
            request_for(Endpoint::OpenAi, Some(&token), &body_for(Endpoint::OpenAi)),
        )
        .await;
        let (status, _, bytes) = collect_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes.as_ref(), OPENAI_JSON.as_bytes());
        let requests = requests.lock().expect("requests lock");
        let sent_body: Value =
            serde_json::from_slice(&requests[0].body).expect("upstream body is json");
        assert_eq!(sent_body["model"], "compatible-model");
    }

    #[tokio::test]
    async fn anthropic_endpoint_accepts_bearer_token() {
        let (base_url, _) = spawn_upstream(MockResponse {
            status: StatusCode::OK,
            content_type: Some("application/json"),
            body: ANTHROPIC_JSON.as_bytes().to_vec(),
        })
        .await;
        let session = SessionId::new();
        let backend = valid_backend(session, Endpoint::Anthropic, base_url);
        let token = token_for(session);
        let response = send_request(
            gateway(Arc::clone(&backend)),
            post_request(
                "/anthropic/v1/messages",
                &[("authorization", &format!("Bearer {token}"))],
                &body_for(Endpoint::Anthropic),
            ),
        )
        .await;
        let (status, _, bytes) = collect_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes.as_ref(), ANTHROPIC_JSON.as_bytes());
        assert_eq!(backend.recorded().len(), 1);
    }

    #[tokio::test]
    async fn bad_missing_and_expired_tokens_return_401_for_both_endpoints() {
        for endpoint in [Endpoint::Anthropic, Endpoint::OpenAi] {
            let session = SessionId::new();
            let body = body_for(endpoint);
            let base_url = closed_base_url();

            let backend = valid_backend(session, endpoint, base_url.clone());
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, None, &body),
            )
            .await;
            expect_error(
                endpoint,
                response,
                StatusCode::UNAUTHORIZED,
                "authentication_error",
            )
            .await;
            assert!(backend.calls().is_empty());

            let backend = valid_backend(session, endpoint, base_url.clone());
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some("sfs_bad.token"), &body),
            )
            .await;
            expect_error(
                endpoint,
                response,
                StatusCode::UNAUTHORIZED,
                "authentication_error",
            )
            .await;
            assert!(backend.calls().is_empty());

            let backend = valid_backend(session, endpoint, base_url);
            let expired = TokenSigner::new(SECRET)
                .expect("valid test secret")
                .mint(session, OffsetDateTime::now_utc() - Duration::minutes(1));
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some(&expired), &body),
            )
            .await;
            expect_error(
                endpoint,
                response,
                StatusCode::UNAUTHORIZED,
                "authentication_error",
            )
            .await;
            assert!(backend.calls().is_empty());
        }
    }

    #[tokio::test]
    async fn unknown_session_returns_401_for_both_endpoints() {
        for endpoint in [Endpoint::Anthropic, Endpoint::OpenAi] {
            let session = SessionId::new();
            let backend = Arc::new(TestBackend::new(
                None,
                Some(upstream(
                    provider_kind(endpoint),
                    closed_base_url(),
                    "upstream-model",
                )),
            ));
            let token = token_for(session);
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some(&token), &body_for(endpoint)),
            )
            .await;
            expect_error(
                endpoint,
                response,
                StatusCode::UNAUTHORIZED,
                "authentication_error",
            )
            .await;
            assert_eq!(backend.calls(), vec![BackendCall::Grant]);
        }
    }

    #[tokio::test]
    async fn invalid_json_and_missing_model_return_400_for_both_endpoints() {
        for endpoint in [Endpoint::Anthropic, Endpoint::OpenAi] {
            let session = SessionId::new();
            let token = token_for(session);

            let backend = valid_backend(session, endpoint, closed_base_url());
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some(&token), "{not json"),
            )
            .await;
            expect_error(
                endpoint,
                response,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
            )
            .await;
            assert_eq!(backend.calls(), vec![BackendCall::Grant]);

            let backend = valid_backend(session, endpoint, closed_base_url());
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some(&token), r#"{"messages":[]}"#),
            )
            .await;
            expect_error(
                endpoint,
                response,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
            )
            .await;
            assert_eq!(backend.calls(), vec![BackendCall::Grant]);

            let backend = valid_backend(session, endpoint, closed_base_url());
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some(&token), r#"{"model":123}"#),
            )
            .await;
            expect_error(
                endpoint,
                response,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
            )
            .await;
            assert_eq!(backend.calls(), vec![BackendCall::Grant]);
        }
    }

    #[tokio::test]
    async fn model_not_allowed_returns_403_for_both_endpoints() {
        for endpoint in [Endpoint::Anthropic, Endpoint::OpenAi] {
            let session = SessionId::new();
            let policy = Policy {
                allowed_models: Some(vec!["other/model".to_owned()]),
                ..Policy::default()
            };
            let backend = Arc::new(TestBackend::new(
                Some(grant(session, policy)),
                Some(upstream(
                    provider_kind(endpoint),
                    closed_base_url(),
                    "upstream-model",
                )),
            ));
            let token = token_for(session);
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some(&token), &body_for(endpoint)),
            )
            .await;
            expect_error(
                endpoint,
                response,
                StatusCode::FORBIDDEN,
                "permission_error",
            )
            .await;
            assert_eq!(backend.calls(), vec![BackendCall::Grant]);
        }
    }

    #[tokio::test]
    async fn unknown_model_returns_403_for_both_endpoints() {
        for endpoint in [Endpoint::Anthropic, Endpoint::OpenAi] {
            let session = SessionId::new();
            let backend = Arc::new(TestBackend::new(
                Some(grant(session, Policy::default())),
                None,
            ));
            let token = token_for(session);
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some(&token), &body_for(endpoint)),
            )
            .await;
            expect_error(
                endpoint,
                response,
                StatusCode::FORBIDDEN,
                "permission_error",
            )
            .await;
            assert_eq!(
                backend.calls(),
                vec![
                    BackendCall::Grant,
                    BackendCall::CheckBudget,
                    BackendCall::Resolve,
                ]
            );
        }
    }

    #[tokio::test]
    async fn wrong_endpoint_for_provider_returns_403_for_both_endpoints() {
        for endpoint in [Endpoint::Anthropic, Endpoint::OpenAi] {
            let session = SessionId::new();
            let wrong_kind = match endpoint {
                Endpoint::Anthropic => ProviderKind::OpenAi,
                Endpoint::OpenAi => ProviderKind::Anthropic,
            };
            let backend = Arc::new(TestBackend::new(
                Some(grant(session, Policy::default())),
                Some(upstream(wrong_kind, closed_base_url(), "upstream-model")),
            ));
            let token = token_for(session);
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some(&token), &body_for(endpoint)),
            )
            .await;
            expect_error(
                endpoint,
                response,
                StatusCode::FORBIDDEN,
                "permission_error",
            )
            .await;
            assert_eq!(
                backend.calls(),
                vec![
                    BackendCall::Grant,
                    BackendCall::CheckBudget,
                    BackendCall::Resolve,
                ]
            );
            assert!(backend.recorded().is_empty());
        }
    }

    #[tokio::test]
    async fn budget_exhausted_returns_402_for_both_endpoints() {
        for endpoint in [Endpoint::Anthropic, Endpoint::OpenAi] {
            let session = SessionId::new();
            let backend = Arc::new(
                TestBackend::new(
                    Some(grant(session, Policy::default())),
                    Some(upstream(
                        provider_kind(endpoint),
                        closed_base_url(),
                        "upstream-model",
                    )),
                )
                .with_budget(false),
            );
            let token = token_for(session);
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some(&token), &body_for(endpoint)),
            )
            .await;
            expect_error(
                endpoint,
                response,
                StatusCode::PAYMENT_REQUIRED,
                "budget_exhausted",
            )
            .await;
            assert_eq!(
                backend.calls(),
                vec![BackendCall::Grant, BackendCall::CheckBudget]
            );
        }
    }

    #[tokio::test]
    async fn upstream_unreachable_returns_502_for_both_endpoints() {
        for endpoint in [Endpoint::Anthropic, Endpoint::OpenAi] {
            let session = SessionId::new();
            let backend = valid_backend(session, endpoint, closed_base_url());
            let token = token_for(session);
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some(&token), &body_for(endpoint)),
            )
            .await;
            expect_error(endpoint, response, StatusCode::BAD_GATEWAY, "api_error").await;
            assert!(backend.recorded().is_empty());
        }
    }

    #[tokio::test]
    async fn backend_errors_return_500_without_exposing_cause_for_both_endpoints() {
        for endpoint in [Endpoint::Anthropic, Endpoint::OpenAi] {
            for fail in [
                FailMethod::Grant,
                FailMethod::CheckBudget,
                FailMethod::Resolve,
            ] {
                let session = SessionId::new();
                let backend = Arc::new(
                    TestBackend::new(
                        Some(grant(session, Policy::default())),
                        Some(upstream(
                            provider_kind(endpoint),
                            closed_base_url(),
                            "upstream-model",
                        )),
                    )
                    .failing(fail),
                );
                let token = token_for(session);
                let response = send_request(
                    gateway(Arc::clone(&backend)),
                    request_for(endpoint, Some(&token), &body_for(endpoint)),
                )
                .await;
                let value = expect_error(
                    endpoint,
                    response,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "api_error",
                )
                .await;
                assert!(!value.to_string().contains("secret backend cause"));
                assert!(backend.recorded().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn upstream_429_is_passed_through_without_recording_for_both_endpoints() {
        for endpoint in [Endpoint::Anthropic, Endpoint::OpenAi] {
            let fixture =
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
            let (base_url, requests) = spawn_upstream(MockResponse {
                status: StatusCode::TOO_MANY_REQUESTS,
                content_type: Some("application/json"),
                body: fixture.as_bytes().to_vec(),
            })
            .await;
            let session = SessionId::new();
            let backend = valid_backend(session, endpoint, base_url);
            let token = token_for(session);
            let response = send_request(
                gateway(Arc::clone(&backend)),
                request_for(endpoint, Some(&token), &body_for(endpoint)),
            )
            .await;
            let (status, headers, bytes) = collect_response(response).await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(
                header_value(&headers, "content-type"),
                Some("application/json")
            );
            assert_eq!(bytes.as_ref(), fixture.as_bytes());
            assert!(backend.recorded().is_empty());
            assert_eq!(
                backend.calls(),
                vec![
                    BackendCall::Grant,
                    BackendCall::CheckBudget,
                    BackendCall::Resolve,
                ]
            );
            let requests = requests.lock().expect("requests lock");
            assert_eq!(requests.len(), 1);
            assert_no_token_in_request(&requests[0], &token);
            assert_no_secret_in_response(&headers, &bytes, UPSTREAM_KEY);
        }
    }

    #[tokio::test]
    async fn record_failure_does_not_change_successful_response() {
        let (base_url, _) = spawn_upstream(MockResponse {
            status: StatusCode::OK,
            content_type: Some("application/json"),
            body: ANTHROPIC_JSON.as_bytes().to_vec(),
        })
        .await;
        let session = SessionId::new();
        let backend = Arc::new(
            TestBackend::new(
                Some(grant(session, Policy::default())),
                Some(upstream(
                    ProviderKind::Anthropic,
                    base_url,
                    "claude-sonnet-4",
                )),
            )
            .failing(FailMethod::Record),
        );
        let token = token_for(session);
        let response = send_request(
            gateway(Arc::clone(&backend)),
            request_for(
                Endpoint::Anthropic,
                Some(&token),
                &body_for(Endpoint::Anthropic),
            ),
        )
        .await;
        let (status, _, bytes) = collect_response(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes.as_ref(), ANTHROPIC_JSON.as_bytes());
        assert!(backend.recorded().is_empty());
    }

    #[tokio::test]
    async fn streaming_client_disconnect_still_records_seen_usage() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock upstream binds");
        let address = listener.local_addr().expect("mock upstream address");
        let app = Router::new().fallback(disconnect_upstream_handler);
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("mock upstream serves");
        });
        let base_url = format!("http://{address}");
        let session = SessionId::new();
        let backend = valid_backend(session, Endpoint::Anthropic, base_url);
        let token = token_for(session);
        let body = r#"{"model":"anthropic/claude","stream":true,"messages":[]}"#;
        let response = send_request(
            gateway(Arc::clone(&backend)),
            post_request("/anthropic/v1/messages", &[("x-api-key", &token)], body),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.into_body().into_data_stream();
        let first = stream
            .next()
            .await
            .expect("first chunk arrives")
            .expect("first chunk is ok");
        assert_eq!(first.as_ref(), ANTHROPIC_STREAM.as_bytes());
        drop(stream);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if !backend.recorded().is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "usage was not recorded after client disconnect"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            backend.recorded(),
            vec![Recorded {
                session_id: session,
                model: "anthropic/claude".to_owned(),
                usage: ANTHROPIC_USAGE,
            }]
        );
    }

    #[test]
    fn upstream_public_literal_check_normalizes_numeric_and_ipv6_hosts() {
        for destination in [
            "http://127.0.0.1/",
            "http://2130706433/",
            "http://0x7f000001/",
            "http://017700000001/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "ftp://127.0.0.1/",
            "file:///etc/passwd",
        ] {
            assert!(
                !super::upstream_destination_is_public(destination),
                "accepted {destination}"
            );
        }
        for destination in [
            "https://api.anthropic.com",
            "https://api.openai.com/v1",
            "http://[2606:4700:4700::1111]/",
            "http://8.8.8.8/",
        ] {
            assert!(
                super::upstream_destination_is_public(destination),
                "rejected {destination}"
            );
        }
    }

    #[tokio::test]
    async fn upstream_redirect_is_not_followed_and_does_not_leak_credentials() {
        use std::{
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
            time::Duration as StdDuration,
        };

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let target = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("redirect target binds");
        let target_addr = target.local_addr().expect("redirect target address");
        let target_hit = Arc::new(AtomicBool::new(false));
        let hit = Arc::clone(&target_hit);
        let target_task = tokio::spawn(async move {
            if let Ok(Ok((mut socket, _))) =
                tokio::time::timeout(StdDuration::from_secs(2), target.accept()).await
            {
                hit.store(true, Ordering::SeqCst);
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno",
                    )
                    .await;
            }
        });
        let source = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("redirect source binds");
        let source_addr = source.local_addr().expect("redirect source address");
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let source_task = tokio::spawn(async move {
            let (mut socket, _) = source.accept().await.expect("redirect source accepts");
            let mut head = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut chunk).await.expect("reads request");
                if read == 0 {
                    break;
                }
                head.extend_from_slice(&chunk[..read]);
            }
            let _ = request_tx.send(head);
            let response = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target_addr}/leaked\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("writes redirect");
            let _ = socket.shutdown().await;
        });
        let session = SessionId::new();
        let backend = Arc::new(TestBackend::new(
            Some(grant(session, Policy::default())),
            Some(upstream(
                ProviderKind::Anthropic,
                format!("http://{source_addr}"),
                "claude-sonnet-4",
            )),
        ));
        let token = token_for(session);
        let state = GatewayState {
            backend,
            signer: Arc::new(TokenSigner::new(SECRET).expect("valid test secret")),
            http: super::upstream_http_client(true).expect("client builds"),
            allow_private_providers: true,
        };
        let body = r#"{"model":"anthropic/claude","max_tokens":64,"messages":[{"role":"user","content":"hello"}]}"#;
        let response = send_request(
            state,
            post_request("/anthropic/v1/messages", &[("x-api-key", &token)], body),
        )
        .await;
        let (status, _, _) = collect_response(response).await;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        let head = tokio::time::timeout(StdDuration::from_secs(2), request_rx)
            .await
            .expect("request captured")
            .expect("request channel");
        let head = String::from_utf8_lossy(&head);
        assert!(
            head.starts_with("POST /v1/messages HTTP/1.1\r\n"),
            "head was {head:?}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("x-api-key: upstream-secret-key\r\n"),
            "head was {head:?}"
        );
        tokio::time::sleep(StdDuration::from_millis(100)).await;
        assert!(
            !target_hit.load(Ordering::SeqCst),
            "redirect target was contacted"
        );
        target_task.abort();
        source_task.await.expect("redirect source finishes");
    }

    #[tokio::test]
    async fn non_public_upstream_destinations_are_blocked_by_default() {
        let (base_url, requests) = spawn_upstream(MockResponse {
            status: StatusCode::OK,
            content_type: Some("application/json"),
            body: ANTHROPIC_JSON.as_bytes().to_vec(),
        })
        .await;
        let localhost_url = base_url.replace("127.0.0.1", "localhost");
        for destination in [base_url, localhost_url] {
            let session = SessionId::new();
            let backend = Arc::new(TestBackend::new(
                Some(grant(session, Policy::default())),
                Some(upstream(
                    ProviderKind::Anthropic,
                    destination,
                    "claude-sonnet-4",
                )),
            ));
            let token = token_for(session);
            let state = GatewayState {
                backend,
                signer: Arc::new(TokenSigner::new(SECRET).expect("valid test secret")),
                http: super::upstream_http_client(false).expect("client builds"),
                allow_private_providers: false,
            };
            let body = r#"{"model":"anthropic/claude","max_tokens":64,"messages":[{"role":"user","content":"hello"}]}"#;
            let response = send_request(
                state,
                post_request("/anthropic/v1/messages", &[("x-api-key", &token)], body),
            )
            .await;
            expect_error(
                Endpoint::Anthropic,
                response,
                StatusCode::BAD_GATEWAY,
                "api_error",
            )
            .await;
        }
        assert!(
            requests.lock().expect("requests lock").is_empty(),
            "blocked upstream received a request"
        );
    }

    async fn disconnect_upstream_handler() -> Response {
        let stream = futures::stream::once(async {
            Ok::<Bytes, std::io::Error>(Bytes::from_static(ANTHROPIC_STREAM.as_bytes()))
        })
        .chain(futures::stream::pending());
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from_stream(stream))
            .expect("streaming response builds")
    }
}
