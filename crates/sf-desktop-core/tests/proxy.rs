//! Integration tests for the desktop loopback proxy.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{
        OriginalUri, State,
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sf_desktop_core::{
    CredentialStore, DesktopProxy, InstanceUrl, MemoryCredentialStore, ProxyConfig, RunningProxy,
    ZoomLevel,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message as ClientWsMessage, client::IntoClientRequest},
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "sf-desktop-proxy-{label}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("creates temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn web_fixture(label: &str) -> TempDir {
    let dir = TempDir::new(label);
    std::fs::create_dir_all(dir.path.join("assets")).expect("creates assets dir");
    std::fs::write(
        dir.path.join("index.html"),
        "<html><head><title>app</title></head><body>app</body></html>",
    )
    .expect("writes index");
    std::fs::write(dir.path.join("assets/app.js"), "console.log(1);").expect("writes js");
    std::fs::write(dir.path.join("assets/site.css"), "body{}").expect("writes css");
    dir
}

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client builds")
}

async fn spawn_fake(router: Router) -> (InstanceUrl, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds fake");
    let address = listener.local_addr().expect("fake address");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let instance: InstanceUrl = format!("http://{address}")
        .parse()
        .expect("instance url parses");
    (instance, task)
}

async fn start_proxy(
    web_dir: &Path,
    instances_path: PathBuf,
    instance: Option<InstanceUrl>,
    store: Arc<dyn CredentialStore>,
) -> RunningProxy {
    let zoom_path = instances_path.with_file_name("zoom.json");
    DesktopProxy::start(ProxyConfig {
        web_dir: web_dir.to_path_buf(),
        instances_path,
        zoom_path,
        instance,
        store,
        http: reqwest::Client::new(),
        preferred_ports: Vec::new(),
        on_zoom: Arc::new(|_level: ZoomLevel| {}),
    })
    .await
    .expect("proxy starts")
}

fn launch_secret(proxy: &RunningProxy) -> String {
    let url = url::Url::parse(&proxy.launch_url()).expect("launch url parses");
    url.query_pairs()
        .find(|(name, _)| name == "k")
        .map(|(_, value)| value.into_owned())
        .expect("launch url has secret")
}

async fn enter(client: &reqwest::Client, proxy: &RunningProxy) -> (String, String) {
    let response = client
        .get(proxy.launch_url())
        .send()
        .await
        .expect("enter responds");
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/")
    );
    let secret = launch_secret(proxy);
    let expected_cookie = format!("sf_desktop={secret}; HttpOnly; SameSite=Strict; Path=/");
    let set_cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .expect("set-cookie header")
        .to_owned();
    assert_eq!(set_cookie, expected_cookie);
    (secret.clone(), format!("sf_desktop={secret}"))
}

fn proxy_url(proxy: &RunningProxy, path: &str) -> String {
    format!("http://127.0.0.1:{}{path}", proxy.port())
}

fn proxy_origin(proxy: &RunningProxy) -> String {
    format!("http://127.0.0.1:{}", proxy.port())
}

async fn raw_request(port: u16, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connects to proxy");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("writes raw request");
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = timeout(Duration::from_secs(2), stream.read(&mut chunk))
            .await
            .unwrap_or(Ok(0));
        match read {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                buffer.extend_from_slice(&chunk[..count]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    let text = String::from_utf8_lossy(&buffer).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .expect("response has status");
    (status, text)
}

#[tokio::test]
async fn launch_secret_guards_routes_cookie_and_host() {
    let dir = web_fixture("launch");
    let instances_path = dir.path.join("instances.json");
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());
    let proxy = start_proxy(&dir.path, instances_path, None, store).await;
    let client = no_redirect_client();
    let port = proxy.port();

    for path in ["/", "/assets/app.js", "/v1/whoami", "/desktop/state"] {
        let response = client
            .get(proxy_url(&proxy, path))
            .send()
            .await
            .expect("request responds");
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "path {path}");
    }

    let secret = launch_secret(&proxy);
    let wrong = client
        .get(format!("http://127.0.0.1:{port}/desktop/enter?k=wrong"))
        .send()
        .await
        .expect("wrong enter responds");
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);

    let ws_without_cookie = format!(
        "GET /v1/ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    let (status, _) = raw_request(port, &ws_without_cookie).await;
    assert_eq!(status, 403);

    let (_, cookie) = enter(&client, &proxy).await;
    let response = client
        .get(proxy_url(&proxy, "/"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("authorized root responds");
    assert_eq!(response.status(), StatusCode::OK);

    let response = client
        .get(proxy_url(&proxy, "/v1/whoami"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("authorized v1 responds");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let wrong_host = format!(
        "GET / HTTP/1.1\r\nHost: evil.example\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
    );
    let (status, _) = raw_request(port, &wrong_host).await;
    assert_eq!(status, 403);

    let no_host = "GET / HTTP/1.0\r\nConnection: close\r\n\r\n";
    let (status, _) = raw_request(port, no_host).await;
    assert_eq!(status, 403);

    assert!(!secret.is_empty());
}

#[tokio::test]
async fn cross_origin_requests_and_websockets_are_rejected() {
    let dir = web_fixture("origin");
    let instances_path = dir.path.join("instances.json");
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());
    let proxy = start_proxy(&dir.path, instances_path, None, store).await;
    let client = no_redirect_client();
    let (_, cookie) = enter(&client, &proxy).await;
    let port = proxy.port();
    let same_origin = proxy_origin(&proxy);
    let other_port = if port == u16::MAX { port - 1 } else { port + 1 };
    let cross_origin = format!("http://127.0.0.1:{other_port}");

    let body = json!({"url": "http://127.0.0.1:9", "label": "Injected"});
    for origin in [
        cross_origin.clone(),
        format!("http://localhost:{other_port}"),
        "https://evil.example".to_owned(),
        "null".to_owned(),
    ] {
        let response = client
            .post(proxy_url(&proxy, "/desktop/instance"))
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, &origin)
            .json(&body)
            .send()
            .await
            .expect("cross-origin instance responds");
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "origin {origin}");
    }

    let response = client
        .post(proxy_url(&proxy, "/desktop/instance"))
        .header(header::COOKIE, &cookie)
        .json(&body)
        .send()
        .await
        .expect("missing-origin instance responds");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = client
        .post(proxy_url(&proxy, "/desktop/token"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &cross_origin)
        .json(&json!({"token": "stolen"}))
        .send()
        .await
        .expect("cross-origin token responds");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = client
        .delete(proxy_url(
            &proxy,
            "/desktop/instance?url=http%3A%2F%2F127.0.0.1%3A9",
        ))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &cross_origin)
        .send()
        .await
        .expect("cross-origin delete responds");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = client
        .get(proxy_url(&proxy, "/desktop/state"))
        .header(header::COOKIE, &cookie)
        .header("sec-fetch-site", "same-site")
        .send()
        .await
        .expect("same-site get responds");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = client
        .get(proxy_url(&proxy, "/desktop/state"))
        .header(header::COOKIE, &cookie)
        .header(header::REFERER, format!("{cross_origin}/attack.html"))
        .send()
        .await
        .expect("cross-origin referer responds");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = client
        .get(proxy_url(&proxy, "/desktop/state"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &same_origin)
        .header(header::REFERER, format!("{same_origin}/settings"))
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .expect("same-origin state responds");
    assert_eq!(response.status(), StatusCode::OK);
    let state = response.json::<Value>().await.expect("state json");
    assert_eq!(state["instances"], json!([]));

    let ws_with_origin = |origin: Option<&str>| {
        let mut request = format!(
            "GET /v1/ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
        );
        if let Some(origin) = origin {
            request.push_str(&format!("Origin: {origin}\r\n"));
        }
        request.push_str("\r\n");
        request
    };
    let (status, _) = raw_request(port, &ws_with_origin(Some(&cross_origin))).await;
    assert_eq!(status, 403);
    let (status, _) = raw_request(port, &ws_with_origin(None)).await;
    assert_eq!(status, 403);
    let (status, _) = raw_request(port, &ws_with_origin(Some(&same_origin))).await;
    assert_eq!(status, 503);
}

#[tokio::test]
async fn static_files_inject_script_csp_and_refuse_traversal() {
    let dir = web_fixture("static");
    let instances_path = dir.path.join("instances.json");
    let instance: InstanceUrl = "https://example.test".parse().expect("url parses");
    let store = Arc::new(MemoryCredentialStore::new());
    let store_dyn: Arc<dyn CredentialStore> = store.clone();
    let proxy = start_proxy(&dir.path, instances_path, Some(instance), store_dyn).await;
    let client = no_redirect_client();
    let (_, cookie) = enter(&client, &proxy).await;
    let port = proxy.port();

    let response = client
        .get(proxy_url(&proxy, "/"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("index responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    let csp = response
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|value| value.to_str().ok())
        .expect("index has a policy")
        .to_owned();
    let nonce = csp
        .split_once("'nonce-")
        .and_then(|(_, rest)| rest.split_once('\''))
        .map(|(nonce, _)| nonce.to_owned())
        .expect("policy allows one nonce");
    assert_eq!(nonce.len(), 22);
    assert_eq!(
        csp,
        format!(
            "default-src 'self'; script-src 'self' 'wasm-unsafe-eval' 'nonce-{nonce}'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self' ws://127.0.0.1:{port} ws://localhost:{port} blob:; worker-src 'self' blob:; frame-ancestors 'none'"
        )
    );
    let body = response.text().await.expect("index body");
    assert!(body.contains(&format!(
        "<script nonce=\"{nonce}\">window.__SF_DESKTOP__={{\"instanceUrl\":\"https://example.test\",\"connected\":false,\"zoom\":100}}</script></head>"
    )));

    let second = client
        .get(proxy_url(&proxy, "/"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("index responds again");
    let second_csp = second
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|value| value.to_str().ok())
        .expect("index has a policy");
    assert_ne!(second_csp, csp);

    let response = client
        .get(proxy_url(&proxy, "/assets/app.js"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("js responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(response.text().await.expect("js body"), "console.log(1);");

    let response = client
        .get(proxy_url(&proxy, "/sessions/abc"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("spa fallback responds");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("spa body");
    assert!(body.contains("window.__SF_DESKTOP__="));

    let response = client
        .get(proxy_url(&proxy, "/assets/missing.js"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("missing file responds");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = client
        .head(proxy_url(&proxy, "/assets/app.js"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("head responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some("15")
    );
    assert!(response.bytes().await.expect("head body").is_empty());

    for path in ["/../secret", "/%2e%2e/secret", "/assets/../../secret"] {
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
        );
        let (status, _) = raw_request(port, &request).await;
        assert_eq!(status, 404, "path {path}");
    }

    store
        .set(
            &"https://example.test".parse().expect("url parses"),
            "token",
        )
        .expect("stores token");
    let response = client
        .get(proxy_url(&proxy, "/"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("index responds");
    let body = response.text().await.expect("index body");
    assert!(body.contains("\"connected\":true"));
}

#[derive(Debug)]
struct Observed {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Vec<u8>,
}

#[derive(Clone)]
struct CaptureSender {
    sender: mpsc::UnboundedSender<Observed>,
}

async fn capture_handler(
    State(capture): State<CaptureSender>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let _ = capture.sender.send(Observed {
        method,
        uri,
        headers,
        body: body.to_vec(),
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("x-visible", "yes")
        .header("keep-alive", "timeout=5")
        .body(Body::from(body))
        .expect("response builds")
}

#[tokio::test]
async fn forwarding_preserves_request_and_strips_credentials_and_hop_headers() {
    let dir = web_fixture("forward");
    let instances_path = dir.path.join("instances.json");
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let fake_router = Router::new()
        .fallback(capture_handler)
        .with_state(CaptureSender { sender });
    let (instance, fake_task) = spawn_fake(fake_router).await;
    let store = Arc::new(MemoryCredentialStore::new());
    store.set(&instance, "stored-token").expect("stores token");
    let store_dyn: Arc<dyn CredentialStore> = store.clone();
    let proxy = start_proxy(&dir.path, instances_path, Some(instance.clone()), store_dyn).await;
    let client = no_redirect_client();
    let (_, cookie) = enter(&client, &proxy).await;

    let origin = proxy_origin(&proxy);
    let response = client
        .post(proxy_url(&proxy, "/v1/echo?x=1&y=two"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &origin)
        .header(header::AUTHORIZATION, "Bearer page-token")
        .header("x-custom", "value")
        .body("payload")
        .send()
        .await
        .expect("forwarded request responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("x-visible")
            .and_then(|value| value.to_str().ok()),
        Some("yes")
    );
    assert!(response.headers().get("keep-alive").is_none());
    assert_eq!(response.text().await.expect("response body"), "payload");

    let observed = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("observed arrives")
        .expect("observed sent");
    assert_eq!(observed.method, Method::POST);
    assert_eq!(observed.uri.to_string(), "/v1/echo?x=1&y=two");
    assert_eq!(
        observed
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer stored-token")
    );
    assert!(observed.headers.get(header::COOKIE).is_none());
    assert_eq!(
        observed
            .headers
            .get("x-custom")
            .and_then(|value| value.to_str().ok()),
        Some("value")
    );
    assert_eq!(
        observed
            .headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok()),
        Some(instance.authority())
    );
    assert_eq!(observed.body, b"payload");

    store.delete(&instance).expect("deletes token");
    let response = client
        .get(proxy_url(&proxy, "/v1/echo"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("tokenless request responds");
    assert_eq!(response.status(), StatusCode::OK);
    let observed = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("observed arrives")
        .expect("observed sent");
    assert!(observed.headers.get(header::AUTHORIZATION).is_none());

    let raw = format!(
        "GET /v1/raw HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nCookie: {cookie}\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\nTE: trailers\r\n\r\n",
        proxy.port()
    );
    let (status, _) = raw_request(proxy.port(), &raw).await;
    assert_eq!(status, 200);
    let observed = timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("observed arrives")
        .expect("observed sent");
    assert!(observed.headers.get("keep-alive").is_none());
    assert!(observed.headers.get(header::TE).is_none());

    fake_task.abort();
}

#[tokio::test]
async fn sse_events_stream_before_later_events_are_produced() {
    let dir = web_fixture("sse");
    let instances_path = dir.path.join("instances.json");
    let gate = Arc::new(tokio::sync::Notify::new());
    let handler_gate = Arc::clone(&gate);
    let fake_router = Router::new().route(
        "/v1/events",
        get(move || {
            let gate = Arc::clone(&handler_gate);
            async move {
                let (sender, receiver) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                tokio::spawn(async move {
                    let _ = sender.send(Ok(Bytes::from_static(b"data: one\n\n"))).await;
                    gate.notified().await;
                    let _ = sender.send(Ok(Bytes::from_static(b"data: two\n\n"))).await;
                });
                let stream = futures::stream::unfold(receiver, |mut receiver| async move {
                    receiver.recv().await.map(|item| (item, receiver))
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(stream))
                    .expect("stream response builds")
            }
        }),
    );
    let (instance, fake_task) = spawn_fake(fake_router).await;
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());
    let proxy = start_proxy(&dir.path, instances_path, Some(instance), store).await;
    let client = no_redirect_client();
    let (_, cookie) = enter(&client, &proxy).await;

    let mut stream = timeout(
        Duration::from_secs(2),
        client
            .get(proxy_url(&proxy, "/v1/events"))
            .header(header::COOKIE, &cookie)
            .send(),
    )
    .await
    .expect("headers arrive before stream ends")
    .expect("sse request succeeds")
    .bytes_stream();

    let first = timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("first event arrives")
        .expect("first chunk exists")
        .expect("first chunk succeeds");
    assert!(String::from_utf8_lossy(&first).contains("data: one"));

    gate.notify_one();

    let second = timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("second event arrives")
        .expect("second chunk exists")
        .expect("second chunk succeeds");
    assert!(String::from_utf8_lossy(&second).contains("data: two"));

    fake_task.abort();
}

#[derive(Clone)]
struct WsState {
    headers_sender: mpsc::UnboundedSender<(Option<String>, Option<String>)>,
    close_sender: mpsc::UnboundedSender<()>,
}

async fn ws_handler(
    State(state): State<WsState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let _ = state.headers_sender.send((
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
        headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
    ));
    upgrade.on_upgrade(move |socket| echo_socket(socket, state))
}

async fn echo_socket(mut socket: WebSocket, state: WsState) {
    while let Some(message) = socket.recv().await {
        match message {
            Ok(WsMessage::Text(text)) => {
                if text.as_str() == "server-close" {
                    let _ = socket.send(WsMessage::Close(None)).await;
                    break;
                }
                if socket.send(WsMessage::Text(text)).await.is_err() {
                    break;
                }
            }
            Ok(WsMessage::Binary(bytes)) => {
                if socket.send(WsMessage::Binary(bytes)).await.is_err() {
                    break;
                }
            }
            Ok(WsMessage::Ping(bytes)) => {
                if socket.send(WsMessage::Pong(bytes)).await.is_err() {
                    break;
                }
            }
            Ok(WsMessage::Pong(_)) => {}
            Ok(WsMessage::Close(_)) => {
                let _ = state.close_sender.send(());
                break;
            }
            Err(_) => break,
        }
    }
    let _ = state.close_sender.send(());
}

async fn ws_connect(
    proxy: &RunningProxy,
    cookie: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
    let url = format!("ws://127.0.0.1:{}/v1/ws?token=x", proxy.port());
    let mut request = url.as_str().into_client_request().expect("ws request");
    request.headers_mut().insert(
        header::COOKIE,
        HeaderValue::from_str(cookie).expect("cookie header"),
    );
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer page-token"),
    );
    request.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_str(&proxy_origin(proxy)).expect("origin header"),
    );
    let (client, response) = connect_async(request).await.expect("ws connects");
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    client
}

#[tokio::test]
async fn websocket_bridges_messages_headers_and_close() {
    let dir = web_fixture("ws");
    let instances_path = dir.path.join("instances.json");
    let (headers_sender, mut headers_receiver) = mpsc::unbounded_channel();
    let (close_sender, mut close_receiver) = mpsc::unbounded_channel();
    let state = WsState {
        headers_sender,
        close_sender,
    };
    let fake_router = Router::new()
        .route("/v1/ws", get(ws_handler).with_state(state.clone()))
        .with_state(state);
    let (instance, fake_task) = spawn_fake(fake_router).await;
    let store = Arc::new(MemoryCredentialStore::new());
    store
        .set(&instance, "stored-ws-token")
        .expect("stores token");
    let store_dyn: Arc<dyn CredentialStore> = store.clone();
    let proxy = start_proxy(&dir.path, instances_path, Some(instance.clone()), store_dyn).await;
    let client = no_redirect_client();
    let (_, cookie) = enter(&client, &proxy).await;

    let mut socket = ws_connect(&proxy, &cookie).await;
    let (authorization, host) = timeout(Duration::from_secs(2), headers_receiver.recv())
        .await
        .expect("headers arrive")
        .expect("headers sent");
    assert_eq!(authorization.as_deref(), Some("Bearer stored-ws-token"));
    assert_eq!(host.as_deref(), Some(instance.authority()));

    socket
        .send(ClientWsMessage::Text("hello".into()))
        .await
        .expect("sends text");
    let echoed = timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("text arrives")
        .expect("text exists")
        .expect("text succeeds");
    assert_eq!(echoed, ClientWsMessage::Text("hello".into()));

    socket
        .send(ClientWsMessage::Binary(Bytes::from_static(&[1, 2, 3])))
        .await
        .expect("sends binary");
    let echoed = timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("binary arrives")
        .expect("binary exists")
        .expect("binary succeeds");
    assert_eq!(
        echoed,
        ClientWsMessage::Binary(Bytes::from_static(&[1, 2, 3]))
    );

    socket
        .send(ClientWsMessage::Ping(Bytes::from_static(b"probe")))
        .await
        .expect("sends ping");
    let mut saw_pong = false;
    while !saw_pong {
        let message = timeout(Duration::from_secs(2), socket.next())
            .await
            .expect("pong arrives")
            .expect("pong exists")
            .expect("pong succeeds");
        if matches!(message, ClientWsMessage::Pong(ref bytes) if bytes.as_ref() == b"probe") {
            saw_pong = true;
        }
    }

    socket
        .send(ClientWsMessage::Text("server-close".into()))
        .await
        .expect("requests server close");
    let closing = timeout(Duration::from_secs(2), async {
        while let Some(message) = socket.next().await {
            match message {
                Ok(ClientWsMessage::Close(_)) => return true,
                Ok(_) => {}
                Err(_) => return true,
            }
        }
        true
    })
    .await
    .expect("server close arrives");
    assert!(closing);
    drop(socket);

    let mut second = ws_connect(&proxy, &cookie).await;
    let _ = timeout(Duration::from_secs(2), headers_receiver.recv())
        .await
        .expect("second headers arrive")
        .expect("second headers sent");
    second
        .send(ClientWsMessage::Close(None))
        .await
        .expect("sends close");
    timeout(Duration::from_secs(2), close_receiver.recv())
        .await
        .expect("fake sees close")
        .expect("close sent");

    fake_task.abort();
}

#[derive(Clone)]
struct AuthState {
    logout_authorization: Arc<Mutex<Option<String>>>,
}

async fn login_handler(Json(body): Json<Value>) -> Response {
    if body.get("password").and_then(Value::as_str) == Some("wrong") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid_credentials"})),
        )
            .into_response();
    }
    Json(json!({
        "token": "real",
        "expires_at": "2030-01-01T00:00:00Z",
        "org": {"id": "org_1", "name": "Org"},
    }))
    .into_response()
}

async fn logout_handler(State(state): State<AuthState>, headers: HeaderMap) -> StatusCode {
    *state
        .logout_authorization
        .lock()
        .expect("lock not poisoned") = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    StatusCode::NO_CONTENT
}

async fn private_handler() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "unauthorized"})),
    )
        .into_response()
}

#[tokio::test]
async fn login_logout_and_unauthorized_responses_manage_tokens() {
    let dir = web_fixture("auth");
    let instances_path = dir.path.join("instances.json");
    let auth_state = AuthState {
        logout_authorization: Arc::new(Mutex::new(None)),
    };
    let fake_router = Router::new()
        .route("/v1/auth/login", post(login_handler))
        .route(
            "/v1/auth/logout",
            post(logout_handler).with_state(auth_state.clone()),
        )
        .route("/v1/private", get(private_handler));
    let (instance, fake_task) = spawn_fake(fake_router).await;
    let store = Arc::new(MemoryCredentialStore::new());
    let store_dyn: Arc<dyn CredentialStore> = store.clone();
    let proxy = start_proxy(&dir.path, instances_path, Some(instance.clone()), store_dyn).await;
    let client = no_redirect_client();
    let (_, cookie) = enter(&client, &proxy).await;
    let origin = proxy_origin(&proxy);

    let response = client
        .post(proxy_url(&proxy, "/v1/auth/login"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &origin)
        .json(&json!({"email": "a@example.com", "password": "right"}))
        .send()
        .await
        .expect("login responds");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("login json");
    assert_eq!(
        body,
        json!({
            "token": "desktop",
            "expires_at": "2030-01-01T00:00:00Z",
            "org": {"id": "org_1", "name": "Org"},
        })
    );
    assert_eq!(
        store.get(&instance).expect("get succeeds").as_deref(),
        Some("real")
    );

    let response = client
        .post(proxy_url(&proxy, "/v1/auth/logout"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &origin)
        .send()
        .await
        .expect("logout responds");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(store.get(&instance).expect("get succeeds"), None);
    assert_eq!(
        auth_state
            .logout_authorization
            .lock()
            .expect("lock not poisoned")
            .as_deref(),
        Some("Bearer real")
    );

    store.set(&instance, "stored").expect("stores token");
    let response = client
        .get(proxy_url(&proxy, "/v1/private"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("private responds");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(store.get(&instance).expect("get succeeds"), None);

    let response = client
        .post(proxy_url(&proxy, "/v1/auth/login"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &origin)
        .json(&json!({"email": "a@example.com", "password": "wrong"}))
        .send()
        .await
        .expect("failed login responds");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(store.get(&instance).expect("get succeeds"), None);

    fake_task.abort();
}

async fn whoami_handler(headers: HeaderMap) -> Response {
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        == Some("Bearer good-key")
    {
        (StatusCode::OK, Json(json!({"principal": "user_1"}))).into_response()
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized"})),
        )
            .into_response()
    }
}

async fn anything_handler() -> &'static str {
    "anything"
}

#[tokio::test]
async fn zoom_route_saves_calls_callback_and_updates_injected_value() {
    let dir = web_fixture("zoom");
    let instances_path = dir.path.join("instances.json");
    let zoom_path = dir.path.join("zoom.json");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let callback_calls = Arc::clone(&calls);
    let on_zoom: Arc<dyn Fn(ZoomLevel) + Send + Sync> = Arc::new(move |level| {
        callback_calls
            .lock()
            .expect("calls lock not poisoned")
            .push(level);
    });
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());
    let proxy = DesktopProxy::start(ProxyConfig {
        web_dir: dir.path.clone(),
        instances_path,
        zoom_path: zoom_path.clone(),
        instance: None,
        store,
        http: reqwest::Client::new(),
        preferred_ports: Vec::new(),
        on_zoom,
    })
    .await
    .expect("proxy starts");
    let client = no_redirect_client();
    let (_, cookie) = enter(&client, &proxy).await;
    let zoom_url = proxy_url(&proxy, "/desktop/zoom");

    let response = client
        .get(proxy_url(&proxy, "/"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("index responds");
    let body = response.text().await.expect("index body");
    assert!(body.contains("\"zoom\":100"));

    let response = client
        .post(&zoom_url)
        .json(&json!({"percent": 125}))
        .send()
        .await
        .expect("missing cookie responds");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!zoom_path.exists());
    assert!(calls.lock().expect("calls lock not poisoned").is_empty());

    let response = client
        .get(&zoom_url)
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("wrong method responds");
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(!zoom_path.exists());
    assert!(calls.lock().expect("calls lock not poisoned").is_empty());

    let response = client
        .post(&zoom_url)
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, proxy_origin(&proxy))
        .json(&json!({"percent": 123}))
        .send()
        .await
        .expect("unsupported percent responds");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!zoom_path.exists());
    assert!(calls.lock().expect("calls lock not poisoned").is_empty());

    let response = client
        .post(&zoom_url)
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, proxy_origin(&proxy))
        .json(&json!({"percent": 125}))
        .send()
        .await
        .expect("valid zoom responds");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        calls.lock().expect("calls lock not poisoned").as_slice(),
        &[ZoomLevel::Percent125]
    );
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(&zoom_path).expect("zoom saved"))
            .expect("zoom json parses");
    assert_eq!(saved, json!({"percent": 125}));

    let response = client
        .get(proxy_url(&proxy, "/"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("index responds after change");
    let body = response.text().await.expect("index body");
    assert!(body.contains("\"zoom\":125"));
}

#[tokio::test]
async fn zoom_save_failure_returns_500_without_calling_the_callback() {
    let dir = web_fixture("zoom-fail");
    let instances_path = dir.path.join("instances.json");
    let blocked = dir.path.join("blocked");
    std::fs::write(&blocked, "not a directory").expect("writes blocking file");
    let zoom_path = blocked.join("zoom.json");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let callback_calls = Arc::clone(&calls);
    let on_zoom: Arc<dyn Fn(ZoomLevel) + Send + Sync> = Arc::new(move |level| {
        callback_calls
            .lock()
            .expect("calls lock not poisoned")
            .push(level);
    });
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());
    let proxy = DesktopProxy::start(ProxyConfig {
        web_dir: dir.path.clone(),
        instances_path,
        zoom_path,
        instance: None,
        store,
        http: reqwest::Client::new(),
        preferred_ports: Vec::new(),
        on_zoom,
    })
    .await
    .expect("proxy starts");
    let client = no_redirect_client();
    let (_, cookie) = enter(&client, &proxy).await;

    let response = client
        .post(proxy_url(&proxy, "/desktop/zoom"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, proxy_origin(&proxy))
        .json(&json!({"percent": 150}))
        .send()
        .await
        .expect("failed save responds");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(calls.lock().expect("calls lock not poisoned").is_empty());
}

#[tokio::test]
async fn desktop_routes_manage_instances_tokens_and_errors() {
    let dir = web_fixture("desktop");
    let instances_path = dir.path.join("instances.json");
    let fake_router = Router::new()
        .route("/v1/whoami", get(whoami_handler))
        .route("/v1/anything", get(anything_handler));
    let (instance, fake_task) = spawn_fake(fake_router).await;
    let store = Arc::new(MemoryCredentialStore::new());
    let store_dyn: Arc<dyn CredentialStore> = store.clone();
    let proxy = start_proxy(&dir.path, instances_path.clone(), None, store_dyn).await;
    let client = no_redirect_client();
    let (_, cookie) = enter(&client, &proxy).await;
    let origin = proxy_origin(&proxy);

    let response = client
        .get(proxy_url(&proxy, "/desktop/state"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("state responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.expect("state json"),
        json!({"instances": [], "active": null, "connected": false})
    );

    let response = client
        .get(proxy_url(&proxy, "/v1/anything"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("not connected responds");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.json::<Value>().await.expect("error json"),
        json!({"error": "not_connected"})
    );

    let response = client
        .post(proxy_url(&proxy, "/desktop/instance"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &origin)
        .json(&json!({"url": "http://example.com", "label": "Bad"}))
        .send()
        .await
        .expect("invalid instance responds");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        response
            .text()
            .await
            .expect("plain error body")
            .contains("http is only allowed")
    );

    let response = client
        .post(proxy_url(&proxy, "/desktop/instance"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &origin)
        .json(&json!({"url": instance.as_str(), "label": "Fake"}))
        .send()
        .await
        .expect("valid instance responds");
    assert_eq!(response.status(), StatusCode::OK);
    let state = response.json::<Value>().await.expect("state json");
    assert_eq!(state["active"], json!(instance.as_str()));
    assert_eq!(state["connected"], json!(false));
    assert_eq!(
        state["instances"],
        json!([{"url": instance.as_str(), "label": "Fake", "email": ""}])
    );
    let on_disk = std::fs::read_to_string(&instances_path).expect("list saved");
    assert!(!on_disk.contains("good-key"));

    let response = client
        .post(proxy_url(&proxy, "/desktop/token"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &origin)
        .json(&json!({"token": "bad-key"}))
        .send()
        .await
        .expect("invalid token responds");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.json::<Value>().await.expect("error json"),
        json!({"error": "invalid_token"})
    );
    assert_eq!(store.get(&instance).expect("get succeeds"), None);

    let response = client
        .post(proxy_url(&proxy, "/desktop/token"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &origin)
        .json(&json!({"token": "good-key"}))
        .send()
        .await
        .expect("valid token responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.expect("state json")["connected"],
        json!(true)
    );
    assert_eq!(
        store.get(&instance).expect("get succeeds").as_deref(),
        Some("good-key")
    );

    let response = client
        .get(proxy_url(&proxy, "/desktop/state"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("state responds");
    let state = response.json::<Value>().await.expect("state json");
    assert_eq!(state["active"], json!(instance.as_str()));
    assert_eq!(state["connected"], json!(true));

    fake_task.abort();
    let _ = fake_task.await;

    let response = client
        .get(proxy_url(&proxy, "/v1/anything"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("unreachable responds");
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        response.json::<Value>().await.expect("error json"),
        json!({"error": "instance_unreachable"})
    );

    let encoded: String =
        url::form_urlencoded::byte_serialize(instance.as_str().as_bytes()).collect();
    let response = client
        .delete(proxy_url(
            &proxy,
            &format!("/desktop/instance?url={encoded}"),
        ))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &origin)
        .send()
        .await
        .expect("delete responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.expect("state json"),
        json!({"instances": [], "active": null, "connected": false})
    );
    assert_eq!(store.get(&instance).expect("get succeeds"), None);
}

struct CapturedLogs(Arc<Mutex<String>>);

struct CapturedVisitor<'a>(&'a mut String);

impl tracing::field::Visit for CapturedVisitor<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{}={value:?} ", field.name()));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.push_str(&format!("{}={value} ", field.name()));
    }
}

impl tracing::Subscriber for CapturedLogs {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut entry = String::new();
        event.record(&mut CapturedVisitor(&mut entry));
        self.0
            .lock()
            .expect("logs lock not poisoned")
            .push_str(&entry);
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

async fn log_secret_handler() -> Response {
    Json(json!({
        "token": "tracing-must-not-print-this-token",
        "expires_at": "2030-01-01T00:00:00Z",
        "org": {"id": "org_1"},
    }))
    .into_response()
}

#[tokio::test]
async fn captured_tracing_logs_never_include_tokens_or_launch_secret() {
    let buffer = Arc::new(Mutex::new(String::new()));
    let _guard = tracing::subscriber::set_default(CapturedLogs(Arc::clone(&buffer)));

    let dir = web_fixture("logs");
    let instances_path = dir.path.join("instances.json");
    let fake_router = Router::new().route("/v1/auth/login", post(log_secret_handler));
    let (instance, fake_task) = spawn_fake(fake_router).await;
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());
    let proxy = start_proxy(&dir.path, instances_path, Some(instance.clone()), store).await;
    let (secret, cookie) = enter(&no_redirect_client(), &proxy).await;

    let client = no_redirect_client();
    let origin = proxy_origin(&proxy);
    let response = client
        .post(proxy_url(&proxy, "/v1/auth/login"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &origin)
        .json(&json!({"email": "a@example.com", "password": "right"}))
        .send()
        .await
        .expect("login responds");
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.expect("login body");

    fake_task.abort();
    let _ = fake_task.await;

    let response = client
        .get(proxy_url(&proxy, "/v1/after-stop?secret=query-value"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("unreachable responds");
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

    tracing::warn!("log capture check");
    let captured = buffer.lock().expect("buffer lock not poisoned").clone();
    assert!(captured.contains("log capture check"));
    assert!(!captured.contains("tracing-must-not-print-this-token"));
    assert!(!captured.contains(&secret));
    assert!(!captured.contains("query-value"));
}
