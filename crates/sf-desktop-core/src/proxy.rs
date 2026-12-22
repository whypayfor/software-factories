//! Loopback proxy for the desktop shell.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{
        FromRequestParts, State,
        ws::{
            CloseFrame as DownstreamCloseFrame, Message as DownstreamMessage, WebSocket,
            WebSocketUpgrade,
        },
    },
    http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{
        Message as UpstreamMessage,
        client::IntoClientRequest,
        protocol::{
            CloseFrame as UpstreamCloseFrame, frame::coding::CloseCode as UpstreamCloseCode,
        },
    },
};

use crate::{
    CredentialError, CredentialStore, InstanceEntry, InstanceList, InstanceListError, InstanceUrl,
    ZoomLevel,
};

const COOKIE_NAME: &str = "sf_desktop";
const INDEX_FILE: &str = "index.html";
const JSON_BODY_LIMIT: usize = 64 * 1024;
const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Errors from starting the desktop proxy.
#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    /// The instance list could not be loaded.
    #[error("instance list error: {0}")]
    InstanceList(#[from] InstanceListError),
    /// The loopback listener could not be bound.
    #[error("failed to bind loopback proxy: {0}")]
    Bind(#[from] std::io::Error),
}

/// Configuration for starting the desktop proxy.
pub struct ProxyConfig {
    /// The directory containing the built web UI.
    pub web_dir: PathBuf,
    /// The path of the instance list JSON file.
    pub instances_path: PathBuf,
    /// The path of the saved text size JSON file.
    pub zoom_path: PathBuf,
    /// The instance to use initially, or none.
    pub instance: Option<InstanceUrl>,
    /// The credential store holding instance tokens.
    pub store: Arc<dyn CredentialStore>,
    /// The HTTP client used for upstream requests.
    pub http: reqwest::Client,
    /// Loopback ports to try in order before letting the system choose one.
    ///
    /// Webviews store page data per origin, which includes the port, so a stable port keeps it.
    pub preferred_ports: Vec<u16>,
    /// Called after a new text size has been saved.
    pub on_zoom: Arc<dyn Fn(ZoomLevel) + Send + Sync>,
}

/// A handle that requests a running desktop proxy to shut down.
#[derive(Clone)]
pub struct ShutdownHandle {
    sender: watch::Sender<bool>,
}

impl ShutdownHandle {
    /// Signals the proxy to stop accepting new requests.
    pub fn trigger(&self) {
        let _ = self.sender.send(true);
    }

    /// Signals the proxy to stop and yields once the signal is delivered.
    pub async fn shutdown(self) {
        self.trigger();
        tokio::task::yield_now().await;
    }
}

/// A desktop proxy bound to a loopback port.
pub struct RunningProxy {
    port: u16,
    launch_url: String,
    shutdown: ShutdownHandle,
    task: Option<JoinHandle<()>>,
}

impl RunningProxy {
    /// Returns the bound loopback port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Returns the one-time launch URL carrying the launch secret.
    pub fn launch_url(&self) -> String {
        self.launch_url.clone()
    }

    /// Returns a handle that can shut the proxy down.
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.shutdown.clone()
    }

    /// Shuts down the proxy and waits for its server task.
    pub async fn shutdown(mut self) {
        self.shutdown.trigger();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for RunningProxy {
    fn drop(&mut self) {
        self.shutdown.trigger();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Starts desktop loopback proxies.
pub struct DesktopProxy;

impl DesktopProxy {
    /// Binds a loopback proxy and starts serving on a background task.
    pub async fn start(config: ProxyConfig) -> Result<RunningProxy, ProxyError> {
        let mut instances = InstanceList::load(&config.instances_path)?;
        if let Some(instance) = &config.instance {
            instances.set_active(instance);
        }
        let listener = bind_loopback(&config.preferred_ports).await?;
        let port = listener.local_addr()?.port();
        let mut random = [0u8; 32];
        rand::fill(&mut random);
        let secret = URL_SAFE_NO_PAD.encode(random);
        let launch_url = format!("http://127.0.0.1:{port}/desktop/enter?k={secret}");
        let zoom = ZoomLevel::load(&config.zoom_path);
        let state = AppState {
            inner: Arc::new(Inner {
                port,
                secret,
                web_dir: config.web_dir,
                store: config.store,
                http: config.http,
                zoom_path: config.zoom_path,
                on_zoom: config.on_zoom,
                mutable: Mutex::new(Mutable { instances, zoom }),
            }),
        };
        let app = Router::new().fallback(handle).with_state(state);
        let (shutdown_sender, mut shutdown_receiver) = watch::channel(false);
        let shutdown = ShutdownHandle {
            sender: shutdown_sender,
        };
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            while !*shutdown_receiver.borrow() {
                if shutdown_receiver.changed().await.is_err() {
                    break;
                }
            }
        });
        let task = tokio::spawn(async move {
            let _ = server.await;
        });
        Ok(RunningProxy {
            port,
            launch_url,
            shutdown,
            task: Some(task),
        })
    }
}

async fn bind_loopback(preferred_ports: &[u16]) -> std::io::Result<TcpListener> {
    for port in preferred_ports {
        match TcpListener::bind(("127.0.0.1", *port)).await {
            Ok(listener) => return Ok(listener),
            Err(error) => {
                tracing::warn!(port, error = %error, "preferred desktop proxy port is unavailable");
            }
        }
    }
    TcpListener::bind("127.0.0.1:0").await
}

struct AppState {
    inner: Arc<Inner>,
}

impl Clone for AppState {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

struct Inner {
    port: u16,
    secret: String,
    web_dir: PathBuf,
    store: Arc<dyn CredentialStore>,
    http: reqwest::Client,
    zoom_path: PathBuf,
    on_zoom: Arc<dyn Fn(ZoomLevel) + Send + Sync>,
    mutable: Mutex<Mutable>,
}

struct Mutable {
    instances: InstanceList,
    zoom: ZoomLevel,
}

impl AppState {
    fn lock(&self) -> MutexGuard<'_, Mutable> {
        self.inner
            .mutable
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

async fn handle(State(state): State<AppState>, request: Request<Body>) -> Response {
    if !host_allowed(request.headers(), state.inner.port) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let path = request.uri().path().to_owned();
    if path == "/desktop/enter" {
        return handle_enter(&state, request).await;
    }
    if !cookie_allowed(request.headers(), &state.inner.secret) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let method = request.method().clone();
    let require_origin = is_websocket_upgrade(request.headers())
        || !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS");
    if !request_headers_allowed(request.headers(), state.inner.port, require_origin) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if path == "/v1" || path.starts_with("/v1/") {
        return forward(&state, request).await;
    }
    if path == "/desktop/state" {
        if method != Method::GET {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        return desktop_state_response(&state);
    }
    if path == "/desktop/instance" {
        if method == Method::POST {
            return add_instance(&state, request).await;
        }
        if method == Method::DELETE {
            return remove_instance(&state, request).await;
        }
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    if path == "/desktop/token" {
        if method != Method::POST {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        return set_token(&state, request).await;
    }
    if path == "/desktop/zoom" {
        if method != Method::POST {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        return set_zoom(&state, request).await;
    }
    if path == "/desktop" || path.starts_with("/desktop/") {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    }
    serve_static(&state, request).await
}

async fn handle_enter(state: &AppState, request: Request<Body>) -> Response {
    if request.method() != Method::GET {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let supplied = request.uri().query().and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(name, _)| name == "k")
            .map(|(_, value)| value.into_owned())
    });
    let Some(supplied) = supplied else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if !constant_time_eq(supplied.as_bytes(), state.inner.secret.as_bytes()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let cookie = format!(
        "{COOKIE_NAME}={}; HttpOnly; SameSite=Strict; Path=/",
        state.inner.secret
    );
    let Ok(cookie_value) = HeaderValue::from_str(&cookie) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = Redirect::to("/").into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, cookie_value);
    response
}

fn host_allowed(headers: &HeaderMap, port: u16) -> bool {
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
}

fn url_is_proxy_origin(url: &url::Url, port: u16) -> bool {
    url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
        && url.port_or_known_default() == Some(port)
        && url.username().is_empty()
        && url.password().is_none()
}

fn origin_header_allowed(headers: &HeaderMap, port: u16) -> bool {
    let Some(value) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    url_is_proxy_origin(&url, port)
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
}

fn request_headers_allowed(headers: &HeaderMap, port: u16, require_origin: bool) -> bool {
    if headers.contains_key(header::ORIGIN) {
        if !origin_header_allowed(headers, port) {
            return false;
        }
    } else if require_origin {
        return false;
    }
    if let Some(value) = headers.get(header::REFERER) {
        let Ok(text) = value.to_str() else {
            return false;
        };
        let Ok(url) = url::Url::parse(text) else {
            return false;
        };
        if !url_is_proxy_origin(&url, port) {
            return false;
        }
    }
    if let Some(value) = headers.get("sec-fetch-site") {
        let Ok(value) = value.to_str() else {
            return false;
        };
        let value = value.trim();
        if !value.eq_ignore_ascii_case("same-origin") && !value.eq_ignore_ascii_case("none") {
            return false;
        }
    }
    true
}

fn cookie_allowed(headers: &HeaderMap, secret: &str) -> bool {
    for value in headers.get_all(header::COOKIE) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for pair in text.split(';') {
            let Some((name, value)) = pair.trim().split_once('=') else {
                continue;
            };
            if name.trim() == COOKIE_NAME
                && constant_time_eq(value.trim().as_bytes(), secret.as_bytes())
            {
                return true;
            }
        }
    }
    false
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut difference = left.len() ^ right.len();
    let limit = left.len().min(right.len());
    let mut index = 0;
    while index < limit {
        difference |= usize::from(left[index] ^ right[index]);
        index += 1;
    }
    difference == 0
}

fn desktop_state_response(state: &AppState) -> Response {
    match state_json(state) {
        Ok(value) => (StatusCode::OK, axum::Json(value)).into_response(),
        Err(_) => {
            tracing::error!("credential store read failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "credential_store")
        }
    }
}

fn state_json(state: &AppState) -> Result<Value, CredentialError> {
    let (instances, active) = {
        let guard = state.lock();
        (
            guard.instances.instances().to_vec(),
            guard.instances.active().cloned(),
        )
    };
    let connected = match &active {
        Some(instance) => state.inner.store.get(instance)?.is_some(),
        None => false,
    };
    Ok(json!({
        "instances": instances,
        "active": active,
        "connected": connected,
    }))
}

#[derive(Deserialize)]
struct AddInstanceRequest {
    url: String,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct SetTokenRequest {
    token: String,
}

#[derive(Deserialize)]
struct SetZoomRequest {
    percent: u16,
}

async fn read_json<T: for<'de> Deserialize<'de>>(request: Request<Body>) -> Result<T, Response> {
    let bytes = to_bytes(request.into_body(), JSON_BODY_LIMIT)
        .await
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "request body could not be read".to_owned(),
            )
                .into_response()
        })?;
    serde_json::from_slice(&bytes).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "request body is not valid json".to_owned(),
        )
            .into_response()
    })
}

async fn add_instance(state: &AppState, request: Request<Body>) -> Response {
    let body: AddInstanceRequest = match read_json(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let url = match InstanceUrl::parse(&body.url) {
        Ok(url) => url,
        Err(error) => {
            return (StatusCode::BAD_REQUEST, error.to_string()).into_response();
        }
    };
    {
        let mut guard = state.lock();
        let email = guard
            .instances
            .instances()
            .iter()
            .find(|entry| entry.url == url)
            .map(|entry| entry.email.clone())
            .unwrap_or_default();
        guard.instances.add_or_update(InstanceEntry {
            url: url.clone(),
            label: body.label,
            email,
        });
        guard.instances.set_active(&url);
        if let Err(error) = guard.instances.save() {
            tracing::error!(error = %error, "failed to save instance list");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "instance_list");
        }
    }
    desktop_state_response(state)
}

async fn remove_instance(state: &AppState, request: Request<Body>) -> Response {
    let query = request.uri().query().unwrap_or("");
    let raw = url::form_urlencoded::parse(query.as_bytes())
        .find(|(name, _)| name == "url")
        .map(|(_, value)| value.into_owned());
    let Some(raw) = raw else {
        return (StatusCode::BAD_REQUEST, "missing url".to_owned()).into_response();
    };
    let url = match InstanceUrl::parse(&raw) {
        Ok(url) => url,
        Err(error) => {
            return (StatusCode::BAD_REQUEST, error.to_string()).into_response();
        }
    };
    {
        let mut guard = state.lock();
        guard.instances.remove(&url);
        if let Err(error) = guard.instances.save() {
            tracing::error!(error = %error, "failed to save instance list");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "instance_list");
        }
    }
    if state.inner.store.delete(&url).is_err() {
        tracing::error!("credential store delete failed");
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "credential_store");
    }
    desktop_state_response(state)
}

async fn set_token(state: &AppState, request: Request<Body>) -> Response {
    let body: SetTokenRequest = match read_json(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let active = {
        let guard = state.lock();
        guard.instances.active().cloned()
    };
    let Some(instance) = active else {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "not_connected");
    };
    let target = format!("{instance}/v1/whoami");
    let response = match state
        .inner
        .http
        .get(target)
        .bearer_auth(&body.token)
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => {
            tracing::warn!(instance = %instance, "upstream token check failed");
            return json_error(StatusCode::BAD_GATEWAY, "instance_unreachable");
        }
    };
    if response.status() == StatusCode::UNAUTHORIZED || !response.status().is_success() {
        return json_error(StatusCode::BAD_REQUEST, "invalid_token");
    }
    if state.inner.store.set(&instance, &body.token).is_err() {
        tracing::error!("credential store write failed");
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "credential_store");
    }
    desktop_state_response(state)
}

async fn set_zoom(state: &AppState, request: Request<Body>) -> Response {
    let body: SetZoomRequest = match read_json(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let level = match ZoomLevel::try_from(body.percent) {
        Ok(level) => level,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "invalid_zoom"),
    };
    {
        let mut guard = state.lock();
        if let Err(error) = level.save(&state.inner.zoom_path) {
            tracing::error!(error = %error, "failed to save zoom file");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "zoom");
        }
        guard.zoom = level;
    }
    (state.inner.on_zoom)(level);
    StatusCode::NO_CONTENT.into_response()
}

fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    let connection = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        });
    let upgrade = headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("websocket"));
    connection && upgrade
}

async fn forward(state: &AppState, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let path = uri.path().to_owned();
    let path_and_query = uri
        .path_and_query()
        .map(|value| value.as_str().to_owned())
        .unwrap_or_else(|| path.clone());
    let is_login = method == Method::POST && path == "/v1/auth/login";
    let is_logout = method == Method::POST && path == "/v1/auth/logout";
    let websocket = is_websocket_upgrade(request.headers());
    let active = {
        let guard = state.lock();
        guard.instances.active().cloned()
    };
    let Some(instance) = active else {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "not_connected");
    };
    let token = match state.inner.store.get(&instance) {
        Ok(token) => token,
        Err(_) => {
            tracing::error!("credential store read failed");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "credential_store");
        }
    };
    if websocket {
        return forward_websocket(state, request, instance, token, path_and_query).await;
    }
    let (parts, body) = request.into_parts();
    let target = format!("{instance}{path_and_query}");
    let method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes())
        .expect("http method is valid");
    let mut builder = state.inner.http.request(method, target);
    let connection_headers = connection_header_names(&parts.headers);
    for (name, value) in parts.headers.iter() {
        if name == header::AUTHORIZATION
            || name == header::COOKIE
            || name == header::HOST
            || is_hop_by_hop(name.as_str(), &connection_headers)
        {
            continue;
        }
        builder = builder.header(name.as_str(), value.as_bytes());
    }
    builder = builder.header(header::HOST.as_str(), instance.authority());
    if let Some(token) = token.as_deref() {
        builder = builder.bearer_auth(token);
    }
    let request_body = reqwest::Body::wrap_stream(body.into_data_stream());
    let response = match builder.body(request_body).send().await {
        Ok(response) => response,
        Err(_) => {
            if is_logout && state.inner.store.delete(&instance).is_err() {
                tracing::error!("credential store delete failed");
            }
            tracing::warn!(instance = %instance, "upstream request failed");
            return json_error(StatusCode::BAD_GATEWAY, "instance_unreachable");
        }
    };
    let status = response.status();
    let headers = response.headers().clone();
    if is_login && status.is_success() {
        let body = match response.bytes().await {
            Ok(body) => body,
            Err(_) => {
                tracing::warn!(instance = %instance, "upstream login response failed");
                return json_error(StatusCode::BAD_GATEWAY, "instance_unreachable");
            }
        };
        let mut output = body.to_vec();
        let mut modified = false;
        if let Ok(mut value) = serde_json::from_slice::<Value>(&body) {
            let login_token = value
                .get("token")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(login_token) = login_token {
                if state.inner.store.set(&instance, &login_token).is_err() {
                    tracing::error!("credential store write failed");
                    return json_error(StatusCode::INTERNAL_SERVER_ERROR, "credential_store");
                }
                if let Some(object) = value.as_object_mut() {
                    object.insert("token".to_owned(), Value::String("desktop".to_owned()));
                }
                match serde_json::to_vec(&value) {
                    Ok(encoded) => {
                        output = encoded;
                        modified = true;
                    }
                    Err(_) => {
                        tracing::error!("upstream login response encoding failed");
                        return json_error(StatusCode::BAD_GATEWAY, "instance_unreachable");
                    }
                }
            }
        }
        return bytes_response(status, &headers, output, modified);
    }
    if is_logout {
        if state.inner.store.delete(&instance).is_err() {
            tracing::error!("credential store delete failed");
        }
    } else if status == StatusCode::UNAUTHORIZED
        && token.is_some()
        && state.inner.store.delete(&instance).is_err()
    {
        tracing::error!("credential store delete failed");
    }
    stream_response(status, &headers, response)
}

async fn forward_websocket(
    state: &AppState,
    request: Request<Body>,
    instance: InstanceUrl,
    token: Option<String>,
    path_and_query: String,
) -> Response {
    let scheme = if instance.scheme() == "https" {
        "wss"
    } else {
        "ws"
    };
    let upstream_url = format!("{scheme}://{}{}", instance.authority(), path_and_query);
    let mut client_request = match upstream_url.as_str().into_client_request() {
        Ok(request) => request,
        Err(_) => {
            tracing::warn!(instance = %instance, "invalid upstream websocket url");
            return json_error(StatusCode::BAD_GATEWAY, "instance_unreachable");
        }
    };
    if let Some(token) = token.as_deref() {
        let Ok(value) = format!("Bearer {token}").parse() else {
            return json_error(StatusCode::BAD_GATEWAY, "instance_unreachable");
        };
        client_request
            .headers_mut()
            .insert(header::AUTHORIZATION, value);
    }
    let (upstream_socket, _) = match connect_async(client_request).await {
        Ok(connection) => connection,
        Err(error) => {
            let unauthorized = matches!(
                &error,
                tokio_tungstenite::tungstenite::Error::Http(response)
                    if response.status().as_u16() == 401
            );
            if unauthorized {
                if token.is_some() && state.inner.store.delete(&instance).is_err() {
                    tracing::error!("credential store delete failed");
                }
                return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
            }
            tracing::warn!(instance = %instance, "upstream websocket connection failed");
            return json_error(StatusCode::BAD_GATEWAY, "instance_unreachable");
        }
    };
    let (mut parts, _body) = request.into_parts();
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, state).await {
        Ok(upgrade) => upgrade,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    upgrade.on_upgrade(move |socket| bridge(socket, upstream_socket))
}

type UpstreamSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn bridge(downstream: WebSocket, upstream: UpstreamSocket) {
    let (mut downstream_sender, mut downstream_receiver) = downstream.split();
    let (mut upstream_sender, mut upstream_receiver) = upstream.split();
    loop {
        tokio::select! {
            message = downstream_receiver.next() => {
                match message {
                    Some(Ok(message)) => {
                        let closing = matches!(message, DownstreamMessage::Close(_));
                        if upstream_sender.send(to_upstream_message(message)).await.is_err() {
                            break;
                        }
                        if closing {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            message = upstream_receiver.next() => {
                match message {
                    Some(Ok(message)) => {
                        let closing = matches!(message, UpstreamMessage::Close(_));
                        if let Some(message) = from_upstream_message(message)
                            && downstream_sender.send(message).await.is_err()
                        {
                            break;
                        }
                        if closing {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
    }
}

fn to_upstream_message(message: DownstreamMessage) -> UpstreamMessage {
    match message {
        DownstreamMessage::Text(text) => UpstreamMessage::Text(text.as_str().to_owned().into()),
        DownstreamMessage::Binary(bytes) => UpstreamMessage::Binary(bytes),
        DownstreamMessage::Ping(bytes) => UpstreamMessage::Ping(bytes),
        DownstreamMessage::Pong(bytes) => UpstreamMessage::Pong(bytes),
        DownstreamMessage::Close(frame) => {
            UpstreamMessage::Close(frame.map(|frame| UpstreamCloseFrame {
                code: UpstreamCloseCode::from(frame.code),
                reason: frame.reason.as_str().to_owned().into(),
            }))
        }
    }
}

fn from_upstream_message(message: UpstreamMessage) -> Option<DownstreamMessage> {
    match message {
        UpstreamMessage::Text(text) => {
            Some(DownstreamMessage::Text(text.as_str().to_owned().into()))
        }
        UpstreamMessage::Binary(bytes) => Some(DownstreamMessage::Binary(bytes)),
        UpstreamMessage::Ping(bytes) => Some(DownstreamMessage::Ping(bytes)),
        UpstreamMessage::Pong(bytes) => Some(DownstreamMessage::Pong(bytes)),
        UpstreamMessage::Close(frame) => Some(DownstreamMessage::Close(frame.map(|frame| {
            DownstreamCloseFrame {
                code: frame.code.into(),
                reason: frame.reason.as_str().to_owned().into(),
            }
        }))),
        UpstreamMessage::Frame(_) => None,
    }
}

fn connection_header_names(headers: &HeaderMap) -> Vec<String> {
    let mut names = Vec::new();
    for value in headers.get_all(header::CONNECTION) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for token in text.split(',') {
            let token = token.trim().to_ascii_lowercase();
            if !token.is_empty() {
                names.push(token);
            }
        }
    }
    names
}

fn is_hop_by_hop(name: &str, connection_headers: &[String]) -> bool {
    let lower = name.to_ascii_lowercase();
    HOP_BY_HOP_HEADERS.contains(&lower.as_str())
        || connection_headers
            .iter()
            .any(|candidate| candidate == &lower)
}

fn stream_response(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    response: reqwest::Response,
) -> Response {
    let status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    let connection_headers = connection_header_names_from_response(headers);
    for (name, value) in headers.iter() {
        if is_hop_by_hop(name.as_str(), &connection_headers) {
            continue;
        }
        let Ok(header_name) = HeaderName::from_bytes(name.as_str().as_bytes()) else {
            continue;
        };
        let Ok(header_value) = HeaderValue::from_bytes(value.as_bytes()) else {
            continue;
        };
        builder = builder.header(header_name, header_value);
    }
    let body = Body::from_stream(response.bytes_stream());
    match builder.body(body) {
        Ok(response) => response,
        Err(_) => json_error(StatusCode::BAD_GATEWAY, "instance_unreachable"),
    }
}

fn bytes_response(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: Vec<u8>,
    modified: bool,
) -> Response {
    let status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    let connection_headers = connection_header_names_from_response(headers);
    for (name, value) in headers.iter() {
        if is_hop_by_hop(name.as_str(), &connection_headers)
            || name == header::CONTENT_LENGTH
            || (modified && name == header::CONTENT_ENCODING)
        {
            continue;
        }
        let Ok(header_name) = HeaderName::from_bytes(name.as_str().as_bytes()) else {
            continue;
        };
        let Ok(header_value) = HeaderValue::from_bytes(value.as_bytes()) else {
            continue;
        };
        builder = builder.header(header_name, header_value);
    }
    builder = builder.header(header::CONTENT_LENGTH, body.len().to_string());
    match builder.body(Body::from(body)) {
        Ok(response) => response,
        Err(_) => json_error(StatusCode::BAD_GATEWAY, "instance_unreachable"),
    }
}

fn connection_header_names_from_response(headers: &reqwest::header::HeaderMap) -> Vec<String> {
    let mut names = Vec::new();
    for value in headers.get_all(header::CONNECTION) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for token in text.split(',') {
            let token = token.trim().to_ascii_lowercase();
            if !token.is_empty() {
                names.push(token);
            }
        }
    }
    names
}

fn json_error(status: StatusCode, code: &'static str) -> Response {
    (status, axum::Json(json!({ "error": code }))).into_response()
}

async fn serve_static(state: &AppState, request: Request<Body>) -> Response {
    let method = request.method().clone();
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::NOT_FOUND.into_response();
    }
    let head = method == Method::HEAD;
    let raw_path = request.uri().path().to_owned();
    match resolve_static(state, &raw_path, head).await {
        Ok(response) => response,
        Err(StaticError::NotFound) => StatusCode::NOT_FOUND.into_response(),
        Err(StaticError::Internal(error)) => {
            tracing::error!(error = %error, "failed to serve desktop web ui file");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

enum StaticError {
    NotFound,
    Internal(std::io::Error),
}

struct StaticIdentity {
    instance_url: String,
    connected: bool,
    zoom: u16,
}

fn static_identity(state: &AppState) -> StaticIdentity {
    let (active, zoom) = {
        let guard = state.lock();
        (guard.instances.active().cloned(), guard.zoom.percent())
    };
    let connected = match &active {
        Some(instance) => state.inner.store.get(instance).ok().flatten().is_some(),
        None => false,
    };
    StaticIdentity {
        instance_url: active
            .map(|instance| instance.to_string())
            .unwrap_or_default(),
        connected,
        zoom,
    }
}

async fn resolve_static(
    state: &AppState,
    raw_path: &str,
    head: bool,
) -> Result<Response, StaticError> {
    let decoded = decode_path(raw_path).ok_or(StaticError::NotFound)?;
    let relative = relative_path(&decoded).ok_or(StaticError::NotFound)?;
    let root = tokio::fs::canonicalize(&state.inner.web_dir)
        .await
        .map_err(map_io)?;
    if !relative.as_os_str().is_empty() {
        match read_file(&root, &relative).await? {
            Some(bytes) => {
                return Ok(render_file(state, &relative, bytes, head).await);
            }
            None => {
                if looks_like_file(&relative) {
                    return Err(StaticError::NotFound);
                }
            }
        }
    }
    let index = Path::new(INDEX_FILE);
    let bytes = read_file(&root, index)
        .await?
        .ok_or(StaticError::NotFound)?;
    Ok(render_file(state, index, bytes, head).await)
}

async fn read_file(root: &Path, relative: &Path) -> Result<Option<Vec<u8>>, StaticError> {
    let candidate = root.join(relative);
    let resolved = match tokio::fs::canonicalize(&candidate).await {
        Ok(resolved) => resolved,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(StaticError::Internal(error)),
    };
    if !resolved.starts_with(root) {
        return Err(StaticError::NotFound);
    }
    match tokio::fs::metadata(&resolved).await {
        Ok(metadata) if metadata.is_file() => {
            tokio::fs::read(&resolved).await.map(Some).map_err(map_io)
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StaticError::Internal(error)),
    }
}

fn map_io(error: std::io::Error) -> StaticError {
    if error.kind() == std::io::ErrorKind::NotFound {
        StaticError::NotFound
    } else {
        StaticError::Internal(error)
    }
}

async fn render_file(state: &AppState, relative: &Path, bytes: Vec<u8>, head: bool) -> Response {
    let content_type = content_type_for(relative);
    let is_html = content_type.starts_with("text/html");
    let is_index = relative == Path::new(INDEX_FILE);
    let nonce = script_nonce();
    let body_bytes = if is_index {
        let identity = static_identity(state);
        match String::from_utf8(bytes) {
            Ok(html) => inject_script(
                &html,
                &nonce,
                &identity.instance_url,
                identity.connected,
                identity.zoom,
            )
            .into_bytes(),
            Err(error) => error.into_bytes(),
        }
    } else {
        bytes
    };
    let length = body_bytes.len();
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, length.to_string());
    if is_html {
        builder = builder.header(
            header::CONTENT_SECURITY_POLICY,
            content_security_policy(state.inner.port, &nonce),
        );
    }
    let body = if head {
        Body::empty()
    } else {
        Body::from(body_bytes)
    };
    match builder.body(body) {
        Ok(response) => response,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn script_nonce() -> String {
    let mut random = [0u8; 16];
    rand::fill(&mut random);
    URL_SAFE_NO_PAD.encode(random)
}

fn content_security_policy(port: u16, nonce: &str) -> String {
    format!(
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval' 'nonce-{nonce}'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self' ws://127.0.0.1:{port} ws://localhost:{port} blob:; worker-src 'self' blob:; frame-ancestors 'none'"
    )
}

fn inject_script(
    html: &str,
    nonce: &str,
    instance_url: &str,
    connected: bool,
    zoom: u16,
) -> String {
    let html = html.replace("<script", &format!("<script nonce=\"{nonce}\""));
    let escaped_url =
        serde_json::to_string(instance_url).expect("serializing a string cannot fail");
    let escaped_url = escape_script_text(&escaped_url);
    let script = format!(
        "<script nonce=\"{nonce}\">window.__SF_DESKTOP__={{\"instanceUrl\":{escaped_url},\"connected\":{connected},\"zoom\":{zoom}}}</script>"
    );
    match html.find("</head>") {
        Some(index) => {
            let mut output = String::with_capacity(html.len() + script.len());
            output.push_str(&html[..index]);
            output.push_str(&script);
            output.push_str(&html[index..]);
            output
        }
        None => {
            let mut output = String::with_capacity(html.len() + script.len());
            output.push_str(&html);
            output.push_str(&script);
            output
        }
    }
}

fn escape_script_text(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for character in input.chars() {
        match character {
            '<' => output.push_str("\\u003c"),
            '>' => output.push_str("\\u003e"),
            '&' => output.push_str("\\u0026"),
            '\u{2028}' => output.push_str("\\u2028"),
            '\u{2029}' => output.push_str("\\u2029"),
            other => output.push(other),
        }
    }
    output
}

fn decode_path(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix('/')?;
    let bytes = percent_decode(rest)?;
    let decoded = String::from_utf8(bytes).ok()?;
    if decoded.starts_with('/') || decoded.contains('\0') {
        return None;
    }
    Some(decoded)
}

fn percent_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_value(bytes[index + 1])?;
            let low = hex_value(bytes[index + 2])?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Some(decoded)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn relative_path(decoded: &str) -> Option<PathBuf> {
    let mut relative = PathBuf::new();
    for component in decoded.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return None;
        }
        relative.push(component);
    }
    Some(relative)
}

fn looks_like_file(relative: &Path) -> bool {
    relative
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.contains('.'))
}

fn content_type_for(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        Some("xml") => "application/xml",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::{bind_loopback, escape_script_text, inject_script};

    #[tokio::test]
    async fn preferred_ports_are_tried_in_order_before_a_random_one() {
        let taken = bind_loopback(&[]).await.expect("binds a random port");
        let taken_port = taken.local_addr().expect("has address").port();
        let free = bind_loopback(&[]).await.expect("binds a random port");
        let free_port = free.local_addr().expect("has address").port();
        drop(free);

        let second = bind_loopback(&[taken_port, free_port])
            .await
            .expect("falls through to the free port");
        assert_eq!(second.local_addr().expect("has address").port(), free_port);

        let random = bind_loopback(&[taken_port, free_port])
            .await
            .expect("falls back to a random port");
        let random_port = random.local_addr().expect("has address").port();
        assert_ne!(random_port, taken_port);
        assert_ne!(random_port, free_port);
    }

    #[test]
    fn every_script_in_the_page_carries_the_nonce() {
        let html = "<html><head><script>a()</script><script type=\"module\" src=\"/a.js\"></script></head></html>";
        let output = inject_script(html, "abc", "https://example.test", false, 100);
        assert_eq!(output.matches("<script").count(), 3);
        assert_eq!(output.matches("<script nonce=\"abc\"").count(), 3);
    }

    #[test]
    fn injected_script_escapes_html_breaking_characters() {
        let html = "<html><head><title>app</title></head><body></body></html>";
        let url = "https://example.test/</script><script>alert(\"x\")</script>&";
        let output = inject_script(html, "abc", url, true, 125);
        assert!(!output.contains("</script><script>alert"));
        assert!(output.contains("\\u003c/script\\u003e"));
        assert!(output.contains("\\u0026"));
        assert!(output.contains("\"connected\":true"));
        let start = output
            .find("window.__SF_DESKTOP__=")
            .expect("script marker exists")
            + "window.__SF_DESKTOP__=".len();
        let end = output[start..].find("</script>").expect("script closes") + start;
        let value: serde_json::Value =
            serde_json::from_str(&output[start..end]).expect("script json parses");
        assert_eq!(value["instanceUrl"], url);
        assert_eq!(value["connected"], true);
        assert_eq!(value["zoom"], 125);
        assert_eq!(escape_script_text("<"), "\\u003c");
    }
}
