//! Relays guest-initiated connections to the control plane and the egress proxy.

use std::{
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    task::{Context, Poll},
    time::Duration,
};

use base64::Engine as _;
use futures::{StreamExt, stream::BoxStream};
use sf_compute::{GuestDial, GuestStream};
use sf_core::{
    compute::{EgressDefault, EgressPolicy},
    ids::ComputerId,
};
use sf_proto::{
    EGRESS_VSOCK_PORT, GATEWAY_VSOCK_PORT,
    node::{SecretInjection, SecretRule},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, copy_bidirectional},
    net::{TcpStream, lookup_host},
    task::JoinSet,
};
use tokio_rustls::{TlsAcceptor, TlsConnector, rustls::pki_types::ServerName};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{
    ca::CertificateAuthority,
    secrets::{SecretStore, default_secret_store, first_matching_rule},
};

const MAX_RELAYS_PER_COMPUTER: usize = 64;
const MAX_HEAD_BYTES: usize = 16 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

static DEFAULT_EGRESS_POLICIES: LazyLock<Arc<EgressPolicies>> =
    LazyLock::new(|| Arc::new(EgressPolicies::new()));

/// Where guest connections are relayed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressTarget {
    /// A plain TCP endpoint.
    Tcp {
        /// Host name or IP address.
        host: String,
        /// TCP port.
        port: u16,
    },
    /// A TLS endpoint.
    Tls {
        /// Host name or IP address, also used as the TLS server name.
        host: String,
        /// TCP port.
        port: u16,
    },
}

/// Why a control plane URL could not be turned into an [`EgressTarget`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EgressTargetError {
    /// The URL could not be parsed.
    #[error("invalid control plane url: {0}")]
    InvalidUrl(String),
    /// The URL scheme is neither `ws` nor `wss`.
    #[error("unsupported control plane url scheme {0:?}")]
    UnsupportedScheme(String),
    /// The URL does not contain a host.
    #[error("control plane url has no host")]
    MissingHost,
    /// The URL does not contain a port and has no default for its scheme.
    #[error("control plane url has no port")]
    MissingPort,
}

impl EgressTarget {
    /// Derives the egress target from the node's control plane URL.
    pub fn parse(url: &str) -> Result<Self, EgressTargetError> {
        let parsed =
            Url::parse(url).map_err(|error| EgressTargetError::InvalidUrl(error.to_string()))?;
        let host = parsed
            .host_str()
            .ok_or(EgressTargetError::MissingHost)?
            .to_owned();
        let port = parsed
            .port_or_known_default()
            .ok_or(EgressTargetError::MissingPort)?;
        match parsed.scheme() {
            "ws" => Ok(Self::Tcp { host, port }),
            "wss" => Ok(Self::Tls { host, port }),
            other => Err(EgressTargetError::UnsupportedScheme(other.to_owned())),
        }
    }
}

/// Stores each computer's outbound network policy on the node.
#[derive(Default)]
pub struct EgressPolicies {
    policies: Mutex<HashMap<ComputerId, EgressPolicy>>,
}

impl EgressPolicies {
    /// Creates an empty policy store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the egress policy for a computer.
    pub fn insert(&self, computer: ComputerId, policy: EgressPolicy) {
        self.policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(computer, policy);
    }

    /// Returns the egress policy for a computer, if known.
    pub fn get(&self, computer: ComputerId) -> Option<EgressPolicy> {
        self.policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&computer)
            .cloned()
    }

    /// Removes the egress policy for a computer.
    pub fn remove(&self, computer: ComputerId) -> Option<EgressPolicy> {
        self.policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&computer)
    }
}

/// Returns the policy store shared by the node dispatcher and egress proxy.
pub fn default_egress_policies() -> Arc<EgressPolicies> {
    Arc::clone(&DEFAULT_EGRESS_POLICIES)
}

/// Resolves destination hosts to addresses the egress proxy may connect to.
pub trait AddressResolver: Send + Sync {
    /// Resolves `host` on `port` to the addresses the proxy may connect to.
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send + 'a>>;
}

/// Resolves host names with the operating system and keeps only public addresses.
#[derive(Debug, Default, Clone, Copy)]
pub struct PublicAddressResolver;

impl AddressResolver for PublicAddressResolver {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send + 'a>> {
        Box::pin(async move {
            let addresses = lookup_host((host, port)).await?;
            Ok(addresses
                .filter(|address| is_public_address(address.ip()))
                .collect())
        })
    }
}

pub use sf_core::net::is_public_address;

#[derive(Clone)]
struct EgressProxy {
    policies: Arc<EgressPolicies>,
    secrets: Arc<SecretStore>,
    resolver: Arc<dyn AddressResolver>,
    ca: Arc<CertificateAuthority>,
    upstream_connector: TlsConnector,
}

/// Relays guest dials to the control plane and egress proxy until `shutdown` is cancelled.
pub async fn run_egress(
    dials: BoxStream<'static, GuestDial>,
    target: EgressTarget,
    ca: Arc<CertificateAuthority>,
    shutdown: CancellationToken,
) {
    let upstream_connector =
        tls_connector().expect("default tls provider supports default protocol versions");
    let proxy = EgressProxy {
        policies: default_egress_policies(),
        secrets: default_secret_store(),
        resolver: Arc::new(PublicAddressResolver),
        ca,
        upstream_connector,
    };
    run_egress_with(dials, target, proxy, shutdown).await;
}

async fn run_egress_with(
    mut dials: BoxStream<'static, GuestDial>,
    target: EgressTarget,
    proxy: EgressProxy,
    shutdown: CancellationToken,
) {
    let active = Arc::new(Mutex::new(HashMap::<ComputerId, usize>::new()));
    let mut relays = JoinSet::new();
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            dial = dials.next() => {
                let Some(dial) = dial else {
                    break;
                };
                match dial.port {
                    GATEWAY_VSOCK_PORT | EGRESS_VSOCK_PORT => {}
                    port => {
                        tracing::warn!(
                            computer_id = %dial.computer,
                            port,
                            "closing guest dial to unsupported port"
                        );
                        continue;
                    }
                }
                let computer = dial.computer;
                let admitted = {
                    let mut counts = active
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let count = counts.entry(computer).or_insert(0);
                    if *count >= MAX_RELAYS_PER_COMPUTER {
                        false
                    } else {
                        *count += 1;
                        true
                    }
                };
                if !admitted {
                    tracing::warn!(
                        computer_id = %computer,
                        host = "",
                        port = dial.port,
                        decision = "relay limit reached",
                        "closing guest dial because the relay limit was reached"
                    );
                    continue;
                }
                let target = target.clone();
                let active = Arc::clone(&active);
                let proxy = proxy.clone();
                relays.spawn(async move {
                    let _guard = RelayGuard { computer, active };
                    match dial.port {
                        GATEWAY_VSOCK_PORT => {
                            if let Err(error) = relay(dial, &target).await {
                                tracing::warn!(
                                    computer_id = %computer,
                                    error = %error,
                                    "gateway relay failed"
                                );
                            }
                        }
                        EGRESS_VSOCK_PORT => {
                            handle_proxy(dial, &proxy).await;
                        }
                        _ => {}
                    }
                });
            }
            result = relays.join_next(), if !relays.is_empty() => {
                if let Some(Err(error)) = result
                    && !error.is_cancelled()
                {
                    tracing::warn!(error = %error, "relay task failed");
                }
            }
        }
    }
    relays.abort_all();
    while relays.join_next().await.is_some() {}
}

struct RelayGuard {
    computer: ComputerId,
    active: Arc<Mutex<HashMap<ComputerId, usize>>>,
}

impl Drop for RelayGuard {
    fn drop(&mut self) {
        let mut counts = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = counts.get_mut(&self.computer) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.computer);
            }
        }
    }
}

async fn relay(dial: GuestDial, target: &EgressTarget) -> std::io::Result<()> {
    let mut guest = dial.stream;
    match target {
        EgressTarget::Tcp { host, port } => {
            let mut upstream = TcpStream::connect((host.as_str(), *port)).await?;
            copy_bidirectional(&mut guest, &mut upstream).await?;
        }
        EgressTarget::Tls { host, port } => {
            let tcp = TcpStream::connect((host.as_str(), *port)).await?;
            let connector =
                tls_connector().map_err(|error| std::io::Error::other(error.to_string()))?;
            let server_name = ServerName::try_from(host.clone()).map_err(|error| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string())
            })?;
            let mut upstream = connector.connect(server_name, tcp).await?;
            copy_bidirectional(&mut guest, &mut upstream).await?;
        }
    }
    Ok(())
}

#[allow(deprecated)]
fn tls_connector() -> Result<TlsConnector, tokio_rustls::rustls::Error> {
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    tls_connector_with_roots(roots)
}

#[allow(deprecated)]
fn tls_connector_with_roots(
    roots: tokio_rustls::rustls::RootCertStore,
) -> Result<TlsConnector, tokio_rustls::rustls::Error> {
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let config = tokio_rustls::rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

#[derive(Debug, Clone, Copy)]
enum Decision {
    Allowed,
    DeniedByPolicy,
    NotPublicAddress,
    BadRequest,
    UpstreamFailed,
    SecretRequiresHttps,
    SecretRequiresPort443,
    SecretUpstreamFailed,
}

impl Decision {
    fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::DeniedByPolicy => "denied by egress policy",
            Self::NotPublicAddress => "destination is not a public address",
            Self::BadRequest => "bad request",
            Self::UpstreamFailed => "upstream connection failed",
            Self::SecretRequiresHttps => "secret host requires https",
            Self::SecretRequiresPort443 => "secret host requires port 443",
            Self::SecretUpstreamFailed => "secret upstream tls failed",
        }
    }
}

async fn handle_proxy(dial: GuestDial, proxy: &EgressProxy) {
    let computer = dial.computer;
    let mut stream = dial.stream;
    let mut host = String::new();
    let mut port = 0_u16;
    let decision = proxy_connection(&mut stream, computer, proxy, &mut host, &mut port).await;
    tracing::info!(
        computer_id = %computer,
        host = %host,
        port,
        decision = decision.as_str(),
        "egress proxy connection"
    );
}

async fn proxy_connection(
    stream: &mut Box<dyn GuestStream>,
    computer: ComputerId,
    proxy: &EgressProxy,
    host_out: &mut String,
    port_out: &mut u16,
) -> Decision {
    let head = match tokio::time::timeout(HEAD_TIMEOUT, read_head(stream)).await {
        Ok(Ok(head)) => head,
        _ => {
            let _ = write_response(stream, "400 Bad Request", "malformed request\n").await;
            return Decision::BadRequest;
        }
    };
    let ProxyRequest {
        host,
        port,
        leftover,
        kind,
    } = match parse_request(&head.head, head.leftover) {
        Ok(request) => request,
        Err(()) => {
            let _ = write_response(stream, "400 Bad Request", "malformed request\n").await;
            return Decision::BadRequest;
        }
    };
    *host_out = host.clone();
    *port_out = port;

    let Some(policy) = proxy.policies.get(computer) else {
        let _ = write_forbidden(stream, &host, "denied by egress policy").await;
        return Decision::DeniedByPolicy;
    };
    if !host_allowed(&policy, &host) {
        let _ = write_forbidden(stream, &host, "denied by egress policy").await;
        return Decision::DeniedByPolicy;
    }
    let addresses = match proxy.resolver.resolve(&host, port).await {
        Ok(addresses) if !addresses.is_empty() => addresses,
        _ => {
            let _ = write_forbidden(stream, &host, "destination is not a public address").await;
            return Decision::NotPublicAddress;
        }
    };
    let normalized_host = normalize_host(&host);
    let rules = proxy.secrets.rules(computer);
    let matched_rule = first_matching_rule(&rules, &host).cloned();
    if let Some(_rule) = &matched_rule {
        match &kind {
            RequestKind::Http { .. } => {
                let _ = write_forbidden(
                    stream,
                    &host,
                    "this host has a secret bound to it and must be reached over HTTPS",
                )
                .await;
                return Decision::SecretRequiresHttps;
            }
            RequestKind::Connect => {
                if port != 443 {
                    let reason = format!("secret host requires port 443, not {port}");
                    let _ = write_forbidden(stream, &host, &reason).await;
                    return Decision::SecretRequiresPort443;
                }
            }
        }
    }
    let mut upstream = match tokio::time::timeout(CONNECT_TIMEOUT, connect_any(&addresses)).await {
        Ok(Ok(stream)) => stream,
        _ => {
            let _ = write_response(stream, "502 Bad Gateway", "upstream connection failed\n").await;
            return Decision::UpstreamFailed;
        }
    };

    match kind {
        RequestKind::Connect => {
            if matched_rule.is_some() {
                return handle_secret_tunnel(
                    stream,
                    upstream,
                    leftover,
                    computer,
                    &normalized_host,
                    &rules,
                    proxy,
                )
                .await;
            }
            if stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .is_err()
            {
                return Decision::Allowed;
            }
            if !leftover.is_empty() && upstream.write_all(&leftover).await.is_err() {
                return Decision::Allowed;
            }
            let _ = copy_bidirectional(stream.as_mut(), &mut upstream).await;
            Decision::Allowed
        }
        RequestKind::Http { forwarded_head } => {
            let forwarded = async {
                upstream.write_all(&forwarded_head).await?;
                if !leftover.is_empty() {
                    upstream.write_all(&leftover).await?;
                }
                Ok::<(), std::io::Error>(())
            }
            .await;
            if forwarded.is_err() {
                let _ =
                    write_response(stream, "502 Bad Gateway", "upstream connection failed\n").await;
                return Decision::UpstreamFailed;
            }
            let _ = copy_bidirectional(stream.as_mut(), &mut upstream).await;
            Decision::Allowed
        }
    }
}

struct PrefixedStream<'a> {
    inner: &'a mut Box<dyn GuestStream>,
    prefix: Vec<u8>,
    offset: usize,
}

impl<'a> PrefixedStream<'a> {
    fn new(inner: &'a mut Box<dyn GuestStream>, prefix: Vec<u8>) -> Self {
        Self {
            inner,
            prefix,
            offset: 0,
        }
    }
}

impl AsyncRead for PrefixedStream<'_> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.offset < this.prefix.len() {
            let remaining = &this.prefix[this.offset..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            this.offset += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut **this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PrefixedStream<'_> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut **self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut **self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut **self.get_mut().inner).poll_shutdown(cx)
    }
}

async fn handle_secret_tunnel(
    stream: &mut Box<dyn GuestStream>,
    upstream_tcp: TcpStream,
    leftover: Vec<u8>,
    computer: ComputerId,
    host: &str,
    rules: &[SecretRule],
    proxy: &EgressProxy,
) -> Decision {
    let config = match proxy.ca.leaf_for(rules, host) {
        Ok(config) => config,
        Err(_) => {
            let _ = write_response(stream, "502 Bad Gateway", "host certificate failed\n").await;
            return Decision::UpstreamFailed;
        }
    };
    let server_name = match ServerName::try_from(host.to_owned()) {
        Ok(name) => name,
        Err(_) => {
            let _ = write_response(stream, "400 Bad Request", "invalid host name\n").await;
            return Decision::BadRequest;
        }
    };
    let upstream_tls = match proxy
        .upstream_connector
        .connect(server_name, upstream_tcp)
        .await
    {
        Ok(stream) => stream,
        Err(_) => {
            let _ = write_response(
                stream,
                "502 Bad Gateway",
                "upstream certificate verification failed\n",
            )
            .await;
            return Decision::SecretUpstreamFailed;
        }
    };
    if stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return Decision::Allowed;
    }
    let acceptor = TlsAcceptor::from(config);
    let prefixed = PrefixedStream::new(stream, leftover);
    let client_tls = match acceptor.accept(prefixed).await {
        Ok(stream) => stream,
        Err(_) => {
            tracing::debug!(
                computer_id = %computer,
                host = %host,
                "client tls handshake failed for secret host"
            );
            return Decision::Allowed;
        }
    };
    if let Err(error) = relay_secret_http(
        computer,
        host,
        client_tls,
        upstream_tls,
        proxy.secrets.as_ref(),
    )
    .await
    {
        tracing::debug!(
            computer_id = %computer,
            host = %host,
            error = %error,
            "secret tunnel ended with error"
        );
    }
    Decision::Allowed
}

struct HeaderLine {
    raw: Vec<u8>,
    name: String,
    value: String,
}

struct ParsedHead {
    start_line: Vec<u8>,
    headers: Vec<HeaderLine>,
}

struct TunnelRequest {
    method: String,
    version: String,
    head: ParsedHead,
}

struct TunnelResponse {
    status: u16,
    version: String,
    head: ParsedHead,
}

enum RequestBodyFraming {
    None,
    ContentLength(u64),
    Chunked,
}

enum ResponseBodyFraming {
    NoBody,
    ContentLength(u64),
    Chunked,
    UntilClose,
}

enum ResponseOutcome {
    Continue,
    Close,
    Upgrade,
}

struct HttpConn<S> {
    stream: S,
    buffer: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> HttpConn<S> {
    fn new(stream: S) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    async fn read_head(&mut self) -> std::io::Result<Vec<u8>> {
        loop {
            if let Some(position) = find_head_end(&self.buffer) {
                let end = position + 4;
                if end > MAX_HEAD_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "request head too large",
                    ));
                }
                return Ok(self.buffer.drain(..end).collect());
            }
            if self.buffer.len() >= MAX_HEAD_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "request head too large",
                ));
            }
            let mut chunk = [0_u8; 4096];
            let limit = (MAX_HEAD_BYTES - self.buffer.len()).min(chunk.len());
            let read = self.stream.read(&mut chunk[..limit]).await?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed before request head",
                ));
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    async fn read_some(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.buffer.is_empty() {
            let n = buf.len().min(self.buffer.len());
            buf[..n].copy_from_slice(&self.buffer[..n]);
            self.buffer.drain(..n);
            return Ok(n);
        }
        self.stream.read(buf).await
    }

    async fn read_exact_bytes(&mut self, len: usize) -> std::io::Result<Vec<u8>> {
        let mut out = vec![0_u8; len];
        let mut offset = 0;
        while offset < len {
            let n = self.read_some(&mut out[offset..]).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed mid-body",
                ));
            }
            offset += n;
        }
        Ok(out)
    }

    async fn read_line(&mut self, max: usize) -> std::io::Result<Vec<u8>> {
        loop {
            if let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
                if position + 1 > max {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "line too long",
                    ));
                }
                return Ok(self.buffer.drain(..=position).collect());
            }
            if self.buffer.len() >= max {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "line too long",
                ));
            }
            let mut chunk = [0_u8; 4096];
            let read = self.stream.read(&mut chunk).await?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "connection closed mid-line",
                ));
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    async fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.stream.write_all(bytes).await
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush().await
    }

    async fn shutdown(&mut self) -> std::io::Result<()> {
        self.stream.shutdown().await
    }

    fn into_parts(self) -> (S, Vec<u8>) {
        (self.stream, self.buffer)
    }
}

fn invalid_data(message: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

fn parse_http_head(head: &[u8]) -> Result<ParsedHead, ()> {
    let body = head.strip_suffix(b"\r\n\r\n").ok_or(())?;
    let lines = split_crlf(body);
    let (start_line, header_lines) = lines.split_first().ok_or(())?;
    if start_line.is_empty() {
        return Err(());
    }
    let mut headers = Vec::with_capacity(header_lines.len());
    for line in header_lines {
        if line.is_empty() {
            return Err(());
        }
        let colon = line.iter().position(|byte| *byte == b':').ok_or(())?;
        if colon == 0 || line[..colon].iter().any(u8::is_ascii_whitespace) {
            return Err(());
        }
        let name = String::from_utf8_lossy(&line[..colon]).to_ascii_lowercase();
        let value = String::from_utf8_lossy(&line[colon + 1..])
            .trim()
            .to_owned();
        headers.push(HeaderLine {
            raw: line.to_vec(),
            name,
            value,
        });
    }
    Ok(ParsedHead {
        start_line: start_line.to_vec(),
        headers,
    })
}

fn parse_tunnel_request(head: &[u8]) -> Result<TunnelRequest, ()> {
    let parsed = parse_http_head(head)?;
    let start = std::str::from_utf8(&parsed.start_line).map_err(|_| ())?;
    let mut parts = start.split(' ');
    let method = parts.next().ok_or(())?;
    let target = parts.next().ok_or(())?;
    let version = parts.next().ok_or(())?;
    if parts.next().is_some()
        || method.is_empty()
        || target.is_empty()
        || (version != "HTTP/1.1" && version != "HTTP/1.0")
    {
        return Err(());
    }
    Ok(TunnelRequest {
        method: method.to_owned(),
        version: version.to_owned(),
        head: parsed,
    })
}

fn parse_tunnel_response(head: &[u8]) -> Result<TunnelResponse, ()> {
    let parsed = parse_http_head(head)?;
    let start = std::str::from_utf8(&parsed.start_line).map_err(|_| ())?;
    let mut parts = start.split_whitespace();
    let version = parts.next().ok_or(())?;
    let status = parts.next().ok_or(())?;
    if !version.starts_with("HTTP/1.") {
        return Err(());
    }
    let status: u16 = status.parse().map_err(|_| ())?;
    if !(100..600).contains(&status) {
        return Err(());
    }
    Ok(TunnelResponse {
        status,
        version: version.to_owned(),
        head: parsed,
    })
}

fn header_value<'a>(headers: &'a [HeaderLine], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case(name))
        .map(|header| header.value.as_str())
}

fn header_has_token(headers: &[HeaderLine], name: &str, token: &str) -> bool {
    headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case(name))
        .any(|header| {
            header
                .value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token))
        })
}

fn connection_close(headers: &[HeaderLine], version: &str) -> bool {
    if header_has_token(headers, "connection", "close") {
        return true;
    }
    version.eq_ignore_ascii_case("HTTP/1.0")
        && !header_has_token(headers, "connection", "keep-alive")
}

fn request_body_framing(request: &TunnelRequest) -> Result<RequestBodyFraming, ()> {
    if header_value(&request.head.headers, "transfer-encoding").is_some() {
        if header_has_token(&request.head.headers, "transfer-encoding", "chunked") {
            return Ok(RequestBodyFraming::Chunked);
        }
        return Err(());
    }
    if let Some(length) = header_value(&request.head.headers, "content-length") {
        let length: u64 = length.trim().parse().map_err(|_| ())?;
        if length == 0 {
            return Ok(RequestBodyFraming::None);
        }
        return Ok(RequestBodyFraming::ContentLength(length));
    }
    Ok(RequestBodyFraming::None)
}

fn response_body_framing(
    response: &TunnelResponse,
    request: &TunnelRequest,
) -> Result<ResponseBodyFraming, ()> {
    if request.method.eq_ignore_ascii_case("HEAD")
        || response.status == 204
        || response.status == 304
        || (100..200).contains(&response.status)
    {
        return Ok(ResponseBodyFraming::NoBody);
    }
    if header_value(&response.head.headers, "transfer-encoding").is_some() {
        if header_has_token(&response.head.headers, "transfer-encoding", "chunked") {
            return Ok(ResponseBodyFraming::Chunked);
        }
        return Ok(ResponseBodyFraming::UntilClose);
    }
    if let Some(length) = header_value(&response.head.headers, "content-length") {
        let length: u64 = length.trim().parse().map_err(|_| ())?;
        if length == 0 {
            return Ok(ResponseBodyFraming::NoBody);
        }
        return Ok(ResponseBodyFraming::ContentLength(length));
    }
    Ok(ResponseBodyFraming::UntilClose)
}

fn build_injection(rule: &SecretRule) -> Result<(String, String), ()> {
    let (name, value) = match &rule.inject {
        SecretInjection::Header { header, prefix } => {
            let header = header.trim();
            if header.is_empty()
                || header
                    .bytes()
                    .any(|byte| byte == b':' || byte.is_ascii_whitespace())
            {
                return Err(());
            }
            (
                header.to_ascii_lowercase(),
                format!("{prefix}{}", rule.value),
            )
        }
        SecretInjection::BasicAuth { username } => {
            let credentials = format!("{username}:{}", rule.value);
            let encoded = base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes());
            ("authorization".to_owned(), format!("Basic {encoded}"))
        }
    };
    if value.bytes().any(|byte| byte == b'\r' || byte == b'\n') {
        return Err(());
    }
    Ok((name, value))
}

fn forwarded_request_head(
    request: &TunnelRequest,
    rule: Option<&SecretRule>,
) -> Result<Vec<u8>, ()> {
    let injection = match rule {
        Some(rule) => Some(build_injection(rule)?),
        None => None,
    };
    let mut out = Vec::new();
    out.extend_from_slice(&request.head.start_line);
    out.extend_from_slice(b"\r\n");
    for header in &request.head.headers {
        if let Some((name, _)) = &injection
            && header.name.eq_ignore_ascii_case(name)
        {
            continue;
        }
        out.extend_from_slice(&header.raw);
        out.extend_from_slice(b"\r\n");
    }
    if let Some((name, value)) = injection {
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    Ok(out)
}

async fn copy_exact_to<S, W>(
    source: &mut HttpConn<S>,
    destination: &mut HttpConn<W>,
    mut remaining: u64,
) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    W: AsyncRead + AsyncWrite + Unpin,
{
    let mut buffer = [0_u8; 16 * 1024];
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
        let read = source.read_some(&mut buffer[..want]).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed mid-body",
            ));
        }
        destination.write_all(&buffer[..read]).await?;
        remaining -= read as u64;
    }
    Ok(())
}

async fn copy_to_eof<S, W>(
    source: &mut HttpConn<S>,
    destination: &mut HttpConn<W>,
) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    W: AsyncRead + AsyncWrite + Unpin,
{
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = source.read_some(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        destination.write_all(&buffer[..read]).await?;
    }
}

fn parse_chunk_size(line: &[u8]) -> std::io::Result<u64> {
    let line = line
        .strip_suffix(b"\r\n")
        .ok_or_else(|| invalid_data("bad chunk line"))?;
    let line = std::str::from_utf8(line).map_err(|_| invalid_data("bad chunk line"))?;
    let size = line.split(';').next().unwrap_or("").trim();
    if size.is_empty() {
        return Err(invalid_data("empty chunk size"));
    }
    u64::from_str_radix(size, 16).map_err(|_| invalid_data("bad chunk size"))
}

async fn relay_chunked<S, W>(
    source: &mut HttpConn<S>,
    destination: &mut HttpConn<W>,
) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    W: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let line = source.read_line(8192).await?;
        let size = parse_chunk_size(&line)?;
        destination.write_all(&line).await?;
        if size == 0 {
            loop {
                let trailer = source.read_line(8192).await?;
                destination.write_all(&trailer).await?;
                if trailer == b"\r\n" {
                    return Ok(());
                }
            }
        }
        copy_exact_to(source, destination, size).await?;
        let terminator = source.read_exact_bytes(2).await?;
        if terminator != b"\r\n" {
            return Err(invalid_data("bad chunk terminator"));
        }
        destination.write_all(b"\r\n").await?;
    }
}

async fn forward_body<C, U>(
    client: &mut HttpConn<C>,
    upstream: &mut HttpConn<U>,
    framing: &RequestBodyFraming,
) -> std::io::Result<()>
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    match framing {
        RequestBodyFraming::None => Ok(()),
        RequestBodyFraming::ContentLength(length) => copy_exact_to(client, upstream, *length).await,
        RequestBodyFraming::Chunked => relay_chunked(client, upstream).await,
    }
}

async fn write_tunnel_response<C>(
    client: &mut HttpConn<C>,
    status: &str,
    body: &str,
) -> std::io::Result<()>
where
    C: AsyncRead + AsyncWrite + Unpin,
{
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    client.write_all(response.as_bytes()).await?;
    client.flush().await
}

async fn handle_response<C, U>(
    upstream: &mut HttpConn<U>,
    client: &mut HttpConn<C>,
    head_bytes: Vec<u8>,
    response: &TunnelResponse,
    request: &TunnelRequest,
    force_close: bool,
) -> std::io::Result<ResponseOutcome>
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    client.write_all(&head_bytes).await?;
    client.flush().await?;
    if response.status == 101 {
        return Ok(ResponseOutcome::Upgrade);
    }
    let framing = response_body_framing(response, request)
        .map_err(|()| invalid_data("bad response framing"))?;
    match framing {
        ResponseBodyFraming::NoBody => {}
        ResponseBodyFraming::ContentLength(length) => {
            copy_exact_to(upstream, client, length).await?;
            client.flush().await?;
        }
        ResponseBodyFraming::Chunked => {
            relay_chunked(upstream, client).await?;
            client.flush().await?;
        }
        ResponseBodyFraming::UntilClose => {
            copy_to_eof(upstream, client).await?;
            client.flush().await?;
            return Ok(ResponseOutcome::Close);
        }
    }
    let close = force_close
        || connection_close(&request.head.headers, &request.version)
        || connection_close(&response.head.headers, &response.version);
    if close {
        Ok(ResponseOutcome::Close)
    } else {
        Ok(ResponseOutcome::Continue)
    }
}

async fn run_upgrade<C, U>(client: HttpConn<C>, upstream: HttpConn<U>) -> std::io::Result<()>
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    let (mut client_stream, client_leftover) = client.into_parts();
    let (mut upstream_stream, upstream_leftover) = upstream.into_parts();
    if !upstream_leftover.is_empty() {
        client_stream.write_all(&upstream_leftover).await?;
        client_stream.flush().await?;
    }
    if !client_leftover.is_empty() {
        upstream_stream.write_all(&client_leftover).await?;
        upstream_stream.flush().await?;
    }
    let _ = copy_bidirectional(&mut client_stream, &mut upstream_stream).await;
    Ok(())
}

async fn relay_secret_http<C, U>(
    computer: ComputerId,
    host: &str,
    client_stream: C,
    upstream_stream: U,
    secrets: &SecretStore,
) -> std::io::Result<()>
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    let mut client = HttpConn::new(client_stream);
    let mut upstream = HttpConn::new(upstream_stream);
    loop {
        let head_bytes = match client.read_head().await {
            Ok(head) => head,
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        };
        let request =
            parse_tunnel_request(&head_bytes).map_err(|()| invalid_data("bad request head"))?;
        let framing =
            request_body_framing(&request).map_err(|()| invalid_data("bad request framing"))?;
        let rule = secrets.matching_rule(computer, host);
        let forwarded = match forwarded_request_head(&request, rule.as_ref()) {
            Ok(head) => head,
            Err(()) => {
                write_tunnel_response(&mut client, "502 Bad Gateway", "secret injection failed\n")
                    .await?;
                return Ok(());
            }
        };
        let expect_continue = !matches!(
            framing,
            RequestBodyFraming::None | RequestBodyFraming::ContentLength(0)
        ) && header_value(&request.head.headers, "expect")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("100-continue"));
        upstream.write_all(&forwarded).await?;
        if let Some(rule) = &rule {
            secrets.record_use(computer, &rule.name, host);
        }
        upstream.flush().await?;
        if expect_continue {
            loop {
                let response_head = upstream.read_head().await?;
                let response = parse_tunnel_response(&response_head)
                    .map_err(|()| invalid_data("bad response head"))?;
                if response.status == 100 {
                    client.write_all(&response_head).await?;
                    client.flush().await?;
                    forward_body(&mut client, &mut upstream, &framing).await?;
                    upstream.flush().await?;
                    break;
                }
                if (100..200).contains(&response.status) && response.status != 101 {
                    client.write_all(&response_head).await?;
                    client.flush().await?;
                    continue;
                }
                let outcome = handle_response(
                    &mut upstream,
                    &mut client,
                    response_head,
                    &response,
                    &request,
                    true,
                )
                .await?;
                if matches!(outcome, ResponseOutcome::Upgrade) {
                    run_upgrade(client, upstream).await?;
                }
                return Ok(());
            }
        } else {
            forward_body(&mut client, &mut upstream, &framing).await?;
            upstream.flush().await?;
        }
        loop {
            let response_head = upstream.read_head().await?;
            let response = parse_tunnel_response(&response_head)
                .map_err(|()| invalid_data("bad response head"))?;
            if (100..200).contains(&response.status) && response.status != 101 {
                client.write_all(&response_head).await?;
                client.flush().await?;
                continue;
            }
            let outcome = handle_response(
                &mut upstream,
                &mut client,
                response_head,
                &response,
                &request,
                false,
            )
            .await?;
            match outcome {
                ResponseOutcome::Continue => break,
                ResponseOutcome::Close => {
                    let _ = client.shutdown().await;
                    let _ = upstream.shutdown().await;
                    return Ok(());
                }
                ResponseOutcome::Upgrade => {
                    run_upgrade(client, upstream).await?;
                    return Ok(());
                }
            }
        }
    }
}

async fn write_forbidden(
    stream: &mut Box<dyn GuestStream>,
    host: &str,
    reason: &str,
) -> std::io::Result<()> {
    let body = format!("{host}: {reason}\n");
    write_response(stream, "403 Forbidden", &body).await
}

async fn write_response(
    stream: &mut Box<dyn GuestStream>,
    status: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

async fn connect_any(addresses: &[SocketAddr]) -> std::io::Result<TcpStream> {
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect(address).await {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::other("no destination addresses")))
}

struct RawHead {
    head: Vec<u8>,
    leftover: Vec<u8>,
}

async fn read_head<S>(stream: &mut S) -> std::io::Result<RawHead>
where
    S: AsyncRead + Unpin + ?Sized,
{
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 4096];
    loop {
        if let Some(position) = find_head_end(&buffer) {
            let head_end = position + 4;
            if head_end > MAX_HEAD_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "request head too large",
                ));
            }
            let head = buffer[..head_end].to_vec();
            let leftover = buffer[head_end..].to_vec();
            return Ok(RawHead { head, leftover });
        }
        if buffer.len() >= MAX_HEAD_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request head too large",
            ));
        }
        let limit = (MAX_HEAD_BYTES - buffer.len()).min(chunk.len());
        let read = stream.read(&mut chunk[..limit]).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed before request head",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

struct ProxyRequest {
    host: String,
    port: u16,
    leftover: Vec<u8>,
    kind: RequestKind,
}

enum RequestKind {
    Connect,
    Http { forwarded_head: Vec<u8> },
}

fn parse_request(head: &[u8], leftover: Vec<u8>) -> Result<ProxyRequest, ()> {
    let Some(body) = head.strip_suffix(b"\r\n\r\n") else {
        return Err(());
    };
    let lines = split_crlf(body);
    let (request_line, header_lines) = lines.split_first().ok_or(())?;
    let request_line = std::str::from_utf8(request_line).map_err(|_| ())?;
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or(())?;
    let target = parts.next().ok_or(())?;
    let version = parts.next().ok_or(())?;
    if parts.next().is_some() || method.is_empty() || target.is_empty() {
        return Err(());
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(());
    }
    for line in header_lines {
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            return Err(());
        };
        if colon == 0 || line[..colon].iter().any(u8::is_ascii_whitespace) {
            return Err(());
        }
    }
    if method == "CONNECT" {
        let (host, port) = parse_authority(target).ok_or(())?;
        return Ok(ProxyRequest {
            host,
            port,
            leftover,
            kind: RequestKind::Connect,
        });
    }
    let url = Url::parse(target).map_err(|_| ())?;
    if !url.scheme().eq_ignore_ascii_case("http") {
        return Err(());
    }
    let host = match url.host() {
        Some(url::Host::Domain(domain)) => domain.to_owned(),
        Some(url::Host::Ipv4(address)) => address.to_string(),
        Some(url::Host::Ipv6(address)) => address.to_string(),
        None => return Err(()),
    };
    let port = url.port_or_known_default().unwrap_or(80);
    let mut origin = url.path().to_owned();
    if origin.is_empty() {
        origin.push('/');
    }
    if let Some(query) = url.query() {
        origin.push('?');
        origin.push_str(query);
    }
    let mut forwarded_head = Vec::with_capacity(head.len() + 32);
    forwarded_head.extend_from_slice(method.as_bytes());
    forwarded_head.push(b' ');
    forwarded_head.extend_from_slice(origin.as_bytes());
    forwarded_head.push(b' ');
    forwarded_head.extend_from_slice(version.as_bytes());
    forwarded_head.extend_from_slice(b"\r\n");
    for line in header_lines {
        let colon = line.iter().position(|byte| *byte == b':').ok_or(())?;
        let name = &line[..colon];
        if name.eq_ignore_ascii_case(b"connection")
            || name.eq_ignore_ascii_case(b"proxy-connection")
            || name.eq_ignore_ascii_case(b"proxy-authorization")
        {
            continue;
        }
        forwarded_head.extend_from_slice(line);
        forwarded_head.extend_from_slice(b"\r\n");
    }
    forwarded_head.extend_from_slice(b"Connection: close\r\n\r\n");
    Ok(ProxyRequest {
        host,
        port,
        leftover,
        kind: RequestKind::Http { forwarded_head },
    })
}

fn split_crlf(bytes: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b'\r' && bytes[index + 1] == b'\n' {
            lines.push(&bytes[start..index]);
            index += 2;
            start = index;
        } else {
            index += 1;
        }
    }
    if start < bytes.len() {
        lines.push(&bytes[start..]);
    }
    lines
}

fn parse_authority(authority: &str) -> Option<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        let port = after.strip_prefix(':')?.parse().ok()?;
        if host.is_empty() {
            return None;
        }
        return Some((host.to_owned(), port));
    }
    let (host, port) = authority.rsplit_once(':')?;
    if host.is_empty() || host.contains(':') {
        return None;
    }
    let port = port.parse().ok()?;
    Some((host.to_owned(), port))
}

pub(crate) fn host_allowed(policy: &EgressPolicy, host: &str) -> bool {
    if policy
        .deny_hosts
        .iter()
        .any(|rule| host_matches(rule, host))
    {
        return false;
    }
    if policy
        .allow_hosts
        .iter()
        .any(|rule| host_matches(rule, host))
    {
        return true;
    }
    matches!(policy.default, EgressDefault::Allow)
}

pub(crate) fn host_matches(rule: &str, host: &str) -> bool {
    let rule = normalize_host(rule);
    let host = normalize_host(host);
    if let Some(suffix) = rule.strip_prefix("*.") {
        if suffix.is_empty() {
            return false;
        }
        match host.strip_suffix(suffix) {
            Some(prefix) => prefix.len() > 1 && prefix.ends_with('.'),
            None => false,
        }
    } else {
        rule == host
    }
}

pub(crate) fn normalize_host(host: &str) -> String {
    let mut host = host.trim().to_ascii_lowercase();
    if let Some(stripped) = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
    {
        host = stripped.to_owned();
    }
    if host.len() > 1 && host.ends_with('.') {
        host.pop();
    }
    host
}

#[cfg(test)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr},
        sync::Arc,
        time::Duration,
    };

    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    fn test_ca(name: &str) -> Arc<CertificateAuthority> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sf-node-egress-ca-{}-{name}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let ca = CertificateAuthority::load_or_create(&dir).expect("create test ca");
        let _ = std::fs::remove_dir_all(&dir);
        Arc::new(ca)
    }

    fn test_proxy(
        policies: Arc<EgressPolicies>,
        resolver: Arc<dyn AddressResolver>,
    ) -> EgressProxy {
        EgressProxy {
            policies,
            secrets: Arc::new(SecretStore::new()),
            resolver,
            ca: test_ca("proxy"),
            upstream_connector: tls_connector().expect("build connector"),
        }
    }

    #[test]
    fn parses_ws_target_with_and_without_port() {
        assert_eq!(
            EgressTarget::parse("ws://control.example.com/ws").expect("parse ws"),
            EgressTarget::Tcp {
                host: "control.example.com".to_owned(),
                port: 80,
            }
        );
        assert_eq!(
            EgressTarget::parse("ws://control.example.com:8080/ws").expect("parse ws port"),
            EgressTarget::Tcp {
                host: "control.example.com".to_owned(),
                port: 8080,
            }
        );
    }

    #[test]
    fn parses_wss_target_with_and_without_port() {
        assert_eq!(
            EgressTarget::parse("wss://control.example.com/ws").expect("parse wss"),
            EgressTarget::Tls {
                host: "control.example.com".to_owned(),
                port: 443,
            }
        );
        assert_eq!(
            EgressTarget::parse("wss://control.example.com:8443/ws").expect("parse wss port"),
            EgressTarget::Tls {
                host: "control.example.com".to_owned(),
                port: 8443,
            }
        );
    }

    #[test]
    fn rejects_unsupported_scheme() {
        assert_eq!(
            EgressTarget::parse("http://control.example.com/ws"),
            Err(EgressTargetError::UnsupportedScheme("http".to_owned()))
        );
    }

    #[test]
    fn tls_connector_configuration_can_be_constructed() {
        let _connector = tls_connector().expect("tls connector builds");
    }

    #[test]
    fn host_matching_is_exact_case_insensitive_and_wildcard_aware() {
        let policy = EgressPolicy {
            default: EgressDefault::Deny,
            allow_hosts: vec!["Example.com".to_owned(), "*.example.org".to_owned()],
            deny_hosts: Vec::new(),
        };
        assert!(host_allowed(&policy, "example.com"));
        assert!(host_allowed(&policy, "EXAMPLE.COM"));
        assert!(!host_allowed(&policy, "api.example.com"));
        assert!(host_allowed(&policy, "a.example.org"));
        assert!(host_allowed(&policy, "a.b.example.org"));
        assert!(host_allowed(&policy, "A.EXAMPLE.ORG"));
        assert!(!host_allowed(&policy, "example.org"));
        assert!(!host_allowed(&policy, "notexample.org"));
        assert!(!host_allowed(&policy, "other.test"));
    }

    #[test]
    fn deny_hosts_win_over_allow_and_default() {
        let policy = EgressPolicy {
            default: EgressDefault::Allow,
            allow_hosts: vec!["*.example.com".to_owned()],
            deny_hosts: vec!["secret.example.com".to_owned(), "example.net".to_owned()],
        };
        assert!(!host_allowed(&policy, "secret.example.com"));
        assert!(host_allowed(&policy, "public.example.com"));
        assert!(!host_allowed(&policy, "example.net"));
        assert!(host_allowed(&policy, "sub.example.net"));
        assert!(host_allowed(&policy, "anything.test"));

        let default_deny = EgressPolicy {
            default: EgressDefault::Deny,
            allow_hosts: Vec::new(),
            deny_hosts: Vec::new(),
        };
        assert!(!host_allowed(&default_deny, "example.com"));

        let ip_literal = EgressPolicy {
            default: EgressDefault::Deny,
            allow_hosts: vec!["10.0.0.1".to_owned()],
            deny_hosts: vec![],
        };
        assert!(host_allowed(&ip_literal, "10.0.0.1"));
        assert!(!host_allowed(&ip_literal, "10.0.0.2"));
    }

    fn backend() -> FakeBackend {
        let guest: sf_compute::fake::GuestHandler = Arc::new(|_id, stream| drop(stream));
        FakeBackend::new(FakeBackend::default_capabilities(), guest)
    }

    struct TestResolver {
        addresses: HashMap<String, Vec<SocketAddr>>,
    }

    impl AddressResolver for TestResolver {
        fn resolve<'a>(
            &'a self,
            host: &'a str,
            _port: u16,
        ) -> Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send + 'a>> {
            let addresses = self
                .addresses
                .get(&host.to_ascii_lowercase())
                .cloned()
                .unwrap_or_default();
            Box::pin(async move { Ok(addresses) })
        }
    }

    async fn read_response_head(stream: &mut tokio::io::DuplexStream) -> Vec<u8> {
        let mut buffer = Vec::new();
        let mut byte = [0_u8; 1];
        loop {
            stream.read_exact(&mut byte).await.expect("read response");
            buffer.push(byte[0]);
            if buffer.ends_with(b"\r\n\r\n") {
                return buffer;
            }
        }
    }

    async fn read_response(stream: &mut tokio::io::DuplexStream) -> String {
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
            .await
            .expect("response timeout")
            .expect("read response");
        String::from_utf8(response).expect("utf-8 response")
    }

    struct TestPki {
        root_key: rcgen::KeyPair,
        root_params: rcgen::CertificateParams,
        root_der: tokio_rustls::rustls::pki_types::CertificateDer<'static>,
    }

    impl TestPki {
        fn new() -> Self {
            let root_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
                .expect("generate root key");
            let mut root_params = rcgen::CertificateParams::default();
            let mut name = rcgen::DistinguishedName::new();
            name.push(rcgen::DnType::CommonName, "test root");
            root_params.distinguished_name = name;
            root_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            root_params.key_usages = vec![
                rcgen::KeyUsagePurpose::KeyCertSign,
                rcgen::KeyUsagePurpose::CrlSign,
                rcgen::KeyUsagePurpose::DigitalSignature,
            ];
            let cert = root_params.self_signed(&root_key).expect("self sign root");
            Self {
                root_key,
                root_params,
                root_der: cert.der().clone(),
            }
        }

        fn server_config(&self, host: &str) -> Arc<tokio_rustls::rustls::ServerConfig> {
            let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
                .expect("generate leaf key");
            let mut params =
                rcgen::CertificateParams::new(vec![host.to_owned()]).expect("leaf params");
            let mut name = rcgen::DistinguishedName::new();
            name.push(rcgen::DnType::CommonName, host);
            params.distinguished_name = name;
            params.is_ca = rcgen::IsCa::ExplicitNoCa;
            params.key_usages = vec![
                rcgen::KeyUsagePurpose::DigitalSignature,
                rcgen::KeyUsagePurpose::KeyEncipherment,
            ];
            params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
            let issuer = rcgen::Issuer::new(self.root_params.clone(), &self.root_key);
            let cert = params.signed_by(&leaf_key, &issuer).expect("sign leaf");
            let key_der =
                tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der());
            #[allow(deprecated)]
            let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
            let mut config = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("versions")
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.der().clone()],
                    tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(key_der),
                )
                .expect("server config");
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            Arc::new(config)
        }

        fn connector(&self) -> TlsConnector {
            let mut roots = tokio_rustls::rustls::RootCertStore::empty();
            roots.add(self.root_der.clone()).expect("add root");
            tls_connector_with_roots(roots).expect("build connector")
        }
    }

    fn connector_trusting_ca(ca: &CertificateAuthority) -> TlsConnector {
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        roots.add(ca.cert_der().clone()).expect("add ca root");
        let mut config = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
            #[allow(deprecated)]
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        TlsConnector::from(Arc::new(config))
    }

    async fn read_tunnel_head<S>(stream: &mut S) -> Vec<u8>
    where
        S: AsyncRead + Unpin,
    {
        let mut buffer = Vec::new();
        let mut byte = [0_u8; 1];
        loop {
            stream.read_exact(&mut byte).await.expect("read head");
            buffer.push(byte[0]);
            if buffer.ends_with(b"\r\n\r\n") {
                return buffer;
            }
        }
    }

    async fn read_raw_chunked_body<S>(conn: &mut HttpConn<S>) -> Vec<u8>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut out = Vec::new();
        loop {
            let line = conn.read_line(8192).await.expect("chunk line");
            out.extend_from_slice(&line);
            let size = parse_chunk_size(&line).expect("chunk size");
            if size == 0 {
                loop {
                    let trailer = conn.read_line(8192).await.expect("trailer");
                    out.extend_from_slice(&trailer);
                    if trailer == b"\r\n" {
                        return out;
                    }
                }
            }
            let data = conn
                .read_exact_bytes(usize::try_from(size).expect("size fits"))
                .await
                .expect("chunk data");
            out.extend_from_slice(&data);
            let crlf = conn.read_exact_bytes(2).await.expect("chunk terminator");
            out.extend_from_slice(&crlf);
        }
    }

    async fn read_raw_request_body<S>(
        conn: &mut HttpConn<S>,
        framing: &RequestBodyFraming,
    ) -> Vec<u8>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        match framing {
            RequestBodyFraming::None => Vec::new(),
            RequestBodyFraming::ContentLength(length) => conn
                .read_exact_bytes(usize::try_from(*length).expect("length fits"))
                .await
                .expect("request body"),
            RequestBodyFraming::Chunked => read_raw_chunked_body(conn).await,
        }
    }

    async fn read_test_response<S>(conn: &mut HttpConn<S>) -> (TunnelResponse, Vec<u8>)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let head = conn.read_head().await.expect("response head");
        let response = parse_tunnel_response(&head).expect("parse response");
        let body = match response_body_framing(
            &response,
            &TunnelRequest {
                method: "GET".to_owned(),
                version: "HTTP/1.1".to_owned(),
                head: ParsedHead {
                    start_line: b"GET / HTTP/1.1".to_vec(),
                    headers: Vec::new(),
                },
            },
        )
        .expect("framing")
        {
            ResponseBodyFraming::NoBody => Vec::new(),
            ResponseBodyFraming::ContentLength(length) => conn
                .read_exact_bytes(usize::try_from(length).expect("length fits"))
                .await
                .expect("response body"),
            ResponseBodyFraming::Chunked => read_raw_chunked_body(conn).await,
            ResponseBodyFraming::UntilClose => {
                let mut body = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let read = conn.read_some(&mut buffer).await.expect("read body");
                    if read == 0 {
                        break;
                    }
                    body.extend_from_slice(&buffer[..read]);
                }
                body
            }
        };
        (response, body)
    }

    fn secret_rule(name: &str, host: &str, inject: SecretInjection, value: &str) -> SecretRule {
        SecretRule {
            name: name.to_owned(),
            hosts: vec![host.to_owned()],
            inject,
            value: value.to_owned(),
        }
    }

    fn allow_policy(host: &str) -> EgressPolicy {
        EgressPolicy {
            default: EgressDefault::Deny,
            allow_hosts: vec![host.to_owned()],
            deny_hosts: Vec::new(),
        }
    }

    fn resolver_for(host: &str, port: u16) -> Arc<TestResolver> {
        Arc::new(TestResolver {
            addresses: HashMap::from([(
                host.to_owned(),
                vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)],
            )]),
        })
    }

    fn proxy_for(
        computer: ComputerId,
        host: &str,
        port: u16,
        secrets: Arc<SecretStore>,
        ca: Arc<CertificateAuthority>,
        upstream_connector: TlsConnector,
    ) -> EgressProxy {
        let policies = Arc::new(EgressPolicies::new());
        policies.insert(computer, allow_policy(host));
        EgressProxy {
            policies,
            secrets,
            resolver: resolver_for(host, port),
            ca,
            upstream_connector,
        }
    }

    async fn connect_tunnel(guest: &mut tokio::io::DuplexStream, host: &str, port: u16) -> Vec<u8> {
        guest
            .write_all(
                format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n").as_bytes(),
            )
            .await
            .expect("write connect");
        read_response_head(guest).await
    }

    #[tokio::test]
    async fn relays_injected_dial_to_tcp_echo_server() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
            let port = listener.local_addr().expect("echo addr").port();
            let echo = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let (mut reader, mut writer) = socket.split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            });
            let backend = backend();
            let mut guest = backend.inject_dial(ComputerId::new(), GATEWAY_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port,
                },
                test_ca("gateway"),
                shutdown.clone(),
            ));

            guest.write_all(b"ping").await.expect("write dial");
            let mut buf = [0u8; 4];
            guest.read_exact(&mut buf).await.expect("read echo");
            assert_eq!(&buf, b"ping");

            shutdown.cancel();
            task.await.expect("egress task");
            drop(guest);
            echo.abort();
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn closes_dial_to_unsupported_port() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let backend = backend();
            let mut guest = backend.inject_dial(ComputerId::new(), EGRESS_VSOCK_PORT + 1);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                test_ca("gateway"),
                shutdown.clone(),
            ));
            let mut buf = [0u8; 1];
            let read = tokio::time::timeout(Duration::from_secs(5), guest.read(&mut buf))
                .await
                .expect("read timed out");
            assert_eq!(read.expect("read closed dial"), 0);

            shutdown.cancel();
            task.await.expect("egress task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn limits_relays_per_computer() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind hold");
            let port = listener.local_addr().expect("hold addr").port();
            let hold = tokio::spawn(async move {
                let mut sockets = Vec::new();
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        break;
                    };
                    sockets.push(socket);
                }
            });
            let backend = backend();
            let computer = ComputerId::new();
            let mut guests = Vec::new();
            for _ in 0..MAX_RELAYS_PER_COMPUTER {
                guests.push(backend.inject_dial(computer, GATEWAY_VSOCK_PORT));
            }
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port,
                },
                test_ca("gateway"),
                shutdown.clone(),
            ));

            let mut extra = backend.inject_dial(computer, GATEWAY_VSOCK_PORT);
            let mut buf = [0u8; 1];
            let read = tokio::time::timeout(Duration::from_secs(5), extra.read(&mut buf))
                .await
                .expect("read timed out");
            assert_eq!(read.expect("read rejected dial"), 0);

            shutdown.cancel();
            task.await.expect("egress task");
            drop(guests);
            hold.abort();
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn connect_relays_bytes_when_policy_allows() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
            let port = listener.local_addr().expect("echo addr").port();
            let echo = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let (mut reader, mut writer) = socket.split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            });
            let backend = backend();
            let computer = ComputerId::new();
            let policies = Arc::new(EgressPolicies::new());
            policies.insert(
                computer,
                EgressPolicy {
                    default: EgressDefault::Deny,
                    allow_hosts: vec!["echo.test".to_owned()],
                    deny_hosts: Vec::new(),
                },
            );
            let mut addresses = HashMap::new();
            addresses.insert(
                "echo.test".to_owned(),
                vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)],
            );
            let resolver = Arc::new(TestResolver { addresses });
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                test_proxy(policies, resolver),
                shutdown.clone(),
            ));

            guest
                .write_all(
                    format!("CONNECT echo.test:{port} HTTP/1.1\r\nHost: echo.test:{port}\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .expect("write connect");
            let head = read_response_head(&mut guest).await;
            assert_eq!(head, b"HTTP/1.1 200 Connection Established\r\n\r\n");
            guest.write_all(b"ping").await.expect("write payload");
            let mut buf = [0u8; 4];
            guest.read_exact(&mut buf).await.expect("read echo");
            assert_eq!(&buf, b"ping");

            shutdown.cancel();
            task.await.expect("egress task");
            drop(guest);
            echo.abort();
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn plain_http_get_is_forwarded_in_origin_form() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
            let port = listener.local_addr().expect("http addr").port();
            let (request_tx, request_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                loop {
                    let read = socket.read(&mut chunk).await.expect("read request");
                    assert!(read > 0, "request closed before head");
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = request_tx.send(request);
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
                    )
                    .await
                    .expect("write response");
                let _ = socket.shutdown().await;
            });
            let backend = backend();
            let computer = ComputerId::new();
            let policies = Arc::new(EgressPolicies::new());
            policies.insert(
                computer,
                EgressPolicy {
                    default: EgressDefault::Deny,
                    allow_hosts: vec!["web.test".to_owned()],
                    deny_hosts: Vec::new(),
                },
            );
            let mut addresses = HashMap::new();
            addresses.insert(
                "web.test".to_owned(),
                vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)],
            );
            let resolver = Arc::new(TestResolver { addresses });
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                test_proxy(policies, resolver),
                shutdown.clone(),
            ));

            guest
                .write_all(
                    b"GET http://web.test:8080/path?x=1 HTTP/1.1\r\nHost: web.test:8080\r\nProxy-Connection: keep-alive\r\nProxy-Authorization: Basic secret\r\nConnection: keep-alive\r\nX-Custom: kept\r\n\r\n",
                )
                .await
                .expect("write get");
            let response = read_response(&mut guest).await;
            assert_eq!(
                response,
                "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
            );
            let forwarded = tokio::time::timeout(Duration::from_secs(5), request_rx)
                .await
                .expect("request timeout")
                .expect("request channel");
            assert_eq!(
                String::from_utf8(forwarded).expect("utf-8 request"),
                "GET /path?x=1 HTTP/1.1\r\nHost: web.test:8080\r\nX-Custom: kept\r\nConnection: close\r\n\r\n"
            );

            shutdown.cancel();
            task.await.expect("egress task");
            drop(guest);
            server.abort();
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn denied_host_gets_403() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let backend = backend();
            let computer = ComputerId::new();
            let policies = Arc::new(EgressPolicies::new());
            policies.insert(
                computer,
                EgressPolicy {
                    default: EgressDefault::Allow,
                    allow_hosts: Vec::new(),
                    deny_hosts: vec!["blocked.test".to_owned()],
                },
            );
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                test_proxy(policies, Arc::new(PublicAddressResolver)),
                shutdown.clone(),
            ));

            guest
                .write_all(b"GET http://blocked.test/path HTTP/1.1\r\nHost: blocked.test\r\n\r\n")
                .await
                .expect("write get");
            let response = read_response(&mut guest).await;
            assert!(
                response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "response was {response:?}"
            );
            assert!(
                response.ends_with("blocked.test: denied by egress policy\n"),
                "response was {response:?}"
            );

            shutdown.cancel();
            task.await.expect("egress task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn host_resolving_to_private_address_gets_403() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let backend = backend();
            let computer = ComputerId::new();
            let policies = Arc::new(EgressPolicies::new());
            policies.insert(
                computer,
                EgressPolicy {
                    default: EgressDefault::Allow,
                    allow_hosts: Vec::new(),
                    deny_hosts: Vec::new(),
                },
            );
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                test_proxy(policies, Arc::new(PublicAddressResolver)),
                shutdown.clone(),
            ));

            guest
                .write_all(b"GET http://127.0.0.1:8080/ HTTP/1.1\r\nHost: 127.0.0.1:8080\r\n\r\n")
                .await
                .expect("write get");
            let response = read_response(&mut guest).await;
            assert!(
                response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "response was {response:?}"
            );
            assert!(
                response.ends_with("127.0.0.1: destination is not a public address\n"),
                "response was {response:?}"
            );

            shutdown.cancel();
            task.await.expect("egress task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn dial_from_unknown_computer_is_refused() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let backend = backend();
            let computer = ComputerId::new();
            let policies = Arc::new(EgressPolicies::new());
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                test_proxy(policies, Arc::new(PublicAddressResolver)),
                shutdown.clone(),
            ));

            guest
                .write_all(b"GET http://unknown.test/ HTTP/1.1\r\nHost: unknown.test\r\n\r\n")
                .await
                .expect("write get");
            let response = read_response(&mut guest).await;
            assert!(
                response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "response was {response:?}"
            );
            assert!(
                response.ends_with("unknown.test: denied by egress policy\n"),
                "response was {response:?}"
            );

            shutdown.cancel();
            task.await.expect("egress task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn oversized_head_gets_400() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let backend = backend();
            let computer = ComputerId::new();
            let policies = Arc::new(EgressPolicies::new());
            policies.insert(
                computer,
                EgressPolicy {
                    default: EgressDefault::Allow,
                    allow_hosts: Vec::new(),
                    deny_hosts: Vec::new(),
                },
            );
            let resolver = Arc::new(TestResolver {
                addresses: HashMap::new(),
            });
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                test_proxy(policies, resolver),
                shutdown.clone(),
            ));

            let mut request = b"GET http://big.test/ HTTP/1.1\r\nX-Big: ".to_vec();
            request.extend(std::iter::repeat_n(b'a', MAX_HEAD_BYTES));
            guest.write_all(&request).await.expect("write big head");
            let response = read_response(&mut guest).await;
            assert!(
                response.starts_with("HTTP/1.1 400 Bad Request\r\n"),
                "response was {response:?}"
            );

            shutdown.cancel();
            task.await.expect("egress task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn injects_bearer_header_and_replaces_computer_supplied_authorization() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let pki = TestPki::new();
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind upstream");
            let port = listener.local_addr().expect("addr").port();
            let acceptor = TlsAcceptor::from(pki.server_config("secret.test"));
            let (request_tx, request_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.expect("accept upstream");
                let tls = acceptor.accept(socket).await.expect("upstream tls");
                let mut conn = HttpConn::new(tls);
                let head = conn.read_head().await.expect("request head");
                let _ = request_tx.send(String::from_utf8_lossy(&head).into_owned());
                conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await
                    .expect("write response");
                conn.flush().await.expect("flush");
                let _ = conn.shutdown().await;
            });
            let backend = backend();
            let computer = ComputerId::new();
            let policies = Arc::new(EgressPolicies::new());
            policies.insert(
                computer,
                EgressPolicy {
                    default: EgressDefault::Deny,
                    allow_hosts: vec!["secret.test".to_owned()],
                    deny_hosts: Vec::new(),
                },
            );
            let secrets = Arc::new(SecretStore::new());
            let marker = "marker-secret-value-123";
            secrets.set_rules(
                computer,
                vec![secret_rule(
                    "token",
                    "secret.test",
                    SecretInjection::Header {
                        header: "authorization".to_owned(),
                        prefix: "Bearer ".to_owned(),
                    },
                    marker,
                )],
            );
            let ca = test_ca("bearer");
            let resolver = Arc::new(TestResolver {
                addresses: HashMap::from([(
                    "secret.test".to_owned(),
                    vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)],
                )]),
            });
            let proxy = EgressProxy {
                policies,
                secrets: Arc::clone(&secrets),
                resolver,
                ca: Arc::clone(&ca),
                upstream_connector: pki.connector(),
            };
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                proxy,
                shutdown.clone(),
            ));
            guest
                .write_all(b"CONNECT secret.test:443 HTTP/1.1\r\nHost: secret.test:443\r\n\r\n")
                .await
                .expect("write connect");
            let head = read_response_head(&mut guest).await;
            assert_eq!(head, b"HTTP/1.1 200 Connection Established\r\n\r\n");
            let connector = connector_trusting_ca(&ca);
            let server_name = ServerName::try_from("secret.test".to_owned()).expect("server name");
            let mut client = connector
                .connect(server_name, &mut guest)
                .await
                .expect("client tls");
            client
                .write_all(
                    b"GET / HTTP/1.1\r\nHost: secret.test\r\nAuthorization: Bearer client-sent\r\nX-Keep: yes\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write request");
            let mut response = Vec::new();
            client.read_to_end(&mut response).await.expect("read response");
            let response = String::from_utf8_lossy(&response);
            assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "response was {response:?}");
            assert!(response.ends_with("\r\n\r\nok"), "response was {response:?}");
            assert!(!response.contains(marker), "response echoed the secret");
            let forwarded = tokio::time::timeout(Duration::from_secs(5), request_rx)
                .await
                .expect("request timeout")
                .expect("request channel");
            assert!(
                forwarded.contains(&format!("authorization: Bearer {marker}\r\n")),
                "forwarded head was {forwarded:?}"
            );
            assert!(!forwarded.contains("client-sent"), "forwarded head was {forwarded:?}");
            assert!(forwarded.contains("X-Keep: yes\r\n"), "forwarded head was {forwarded:?}");
            let uses = secrets.remove(computer);
            assert_eq!(
                uses,
                vec![sf_proto::node::SecretUse {
                    name: "token".to_owned(),
                    host: "secret.test".to_owned(),
                    count: 1,
                }]
            );
            shutdown.cancel();
            task.await.expect("egress task");
            server.await.expect("server task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn injects_basic_auth_and_replaces_computer_supplied_authorization() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let pki = TestPki::new();
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind upstream");
            let port = listener.local_addr().expect("addr").port();
            let acceptor = TlsAcceptor::from(pki.server_config("basic.test"));
            let (request_tx, request_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.expect("accept upstream");
                let tls = acceptor.accept(socket).await.expect("upstream tls");
                let mut conn = HttpConn::new(tls);
                let head = conn.read_head().await.expect("request head");
                let _ = request_tx.send(String::from_utf8_lossy(&head).into_owned());
                conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await
                    .expect("write response");
                let _ = conn.flush().await;
                let _ = conn.shutdown().await;
            });
            let backend = backend();
            let computer = ComputerId::new();
            let marker = "basic-secret-value-456";
            let secrets = Arc::new(SecretStore::new());
            secrets.set_rules(
                computer,
                vec![secret_rule(
                    "basic",
                    "basic.test",
                    SecretInjection::BasicAuth {
                        username: "git".to_owned(),
                    },
                    marker,
                )],
            );
            let ca = test_ca("basic");
            let proxy = proxy_for(
                computer,
                "basic.test",
                port,
                Arc::clone(&secrets),
                Arc::clone(&ca),
                pki.connector(),
            );
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                proxy,
                shutdown.clone(),
            ));
            let head = connect_tunnel(&mut guest, "basic.test", 443).await;
            assert_eq!(head, b"HTTP/1.1 200 Connection Established\r\n\r\n");
            let connector = connector_trusting_ca(&ca);
            let mut client = connector
                .connect(
                    ServerName::try_from("basic.test".to_owned()).expect("server name"),
                    &mut guest,
                )
                .await
                .expect("client tls");
            client
                .write_all(
                    b"GET /repo HTTP/1.1\r\nHost: basic.test\r\nAuthorization: Basic old\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write request");
            let mut response = Vec::new();
            client.read_to_end(&mut response).await.expect("read response");
            let response = String::from_utf8_lossy(&response);
            assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "response was {response:?}");
            let forwarded = tokio::time::timeout(Duration::from_secs(5), request_rx)
                .await
                .expect("request timeout")
                .expect("request channel");
            let expected = format!("authorization: Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("git:{marker}")));
            assert!(forwarded.contains(&format!("{expected}\r\n")), "forwarded head was {forwarded:?}");
            assert!(!forwarded.contains("Basic old"), "forwarded head was {forwarded:?}");
            assert_eq!(secrets.remove(computer)[0].count, 1);
            shutdown.cancel();
            task.await.expect("egress task");
            server.await.expect("server task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn plain_http_and_non_443_connect_to_secret_host_are_refused() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let backend = backend();
            let computer = ComputerId::new();
            let marker = "refused-secret-value";
            let secrets = Arc::new(SecretStore::new());
            secrets.set_rules(
                computer,
                vec![secret_rule(
                    "token",
                    "secret.test",
                    SecretInjection::Header {
                        header: "authorization".to_owned(),
                        prefix: "Bearer ".to_owned(),
                    },
                    marker,
                )],
            );
            let ca = test_ca("plain");
            let proxy = proxy_for(
                computer,
                "secret.test",
                1,
                Arc::clone(&secrets),
                ca,
                tls_connector().expect("connector"),
            );
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                proxy,
                shutdown.clone(),
            ));
            guest
                .write_all(b"GET http://secret.test/path HTTP/1.1\r\nHost: secret.test\r\n\r\n")
                .await
                .expect("write get");
            let response = read_response(&mut guest).await;
            assert!(
                response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "response was {response:?}"
            );
            assert!(
                response
                    .contains("this host has a secret bound to it and must be reached over HTTPS"),
                "response was {response:?}"
            );
            assert!(
                !response.contains(marker),
                "response leaked secret: {response:?}"
            );
            let mut second = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let head = connect_tunnel(&mut second, "secret.test", 8443).await;
            let mut body = Vec::new();
            second.read_to_end(&mut body).await.expect("read 403");
            let head = String::from_utf8_lossy(&head);
            let body = String::from_utf8_lossy(&body);
            assert!(
                head.starts_with("HTTP/1.1 403 Forbidden\r\n"),
                "head was {head:?}"
            );
            assert!(body.contains("8443"), "body was {body:?}");
            assert!(!body.contains(marker), "response leaked secret: {body:?}");
            shutdown.cancel();
            task.await.expect("egress task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn host_without_rule_is_tunnelled_without_tls_termination() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let pki = TestPki::new();
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind upstream");
            let port = listener.local_addr().expect("addr").port();
            let acceptor = TlsAcceptor::from(pki.server_config("plain.test"));
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.expect("accept upstream");
                let tls = acceptor
                    .accept(socket)
                    .await
                    .expect("upstream sees client handshake");
                let mut conn = HttpConn::new(tls);
                let _head = conn.read_head().await.expect("request head");
                conn.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ntunnel",
                )
                .await
                .expect("write response");
                let _ = conn.flush().await;
                let _ = conn.shutdown().await;
            });
            let backend = backend();
            let computer = ComputerId::new();
            let secrets = Arc::new(SecretStore::new());
            let ca = test_ca("plain-tunnel");
            let proxy = proxy_for(
                computer,
                "plain.test",
                port,
                Arc::clone(&secrets),
                Arc::clone(&ca),
                pki.connector(),
            );
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                proxy,
                shutdown.clone(),
            ));
            let head = connect_tunnel(&mut guest, "plain.test", 443).await;
            assert_eq!(head, b"HTTP/1.1 200 Connection Established\r\n\r\n");
            let connector = pki.connector();
            let mut client = connector
                .connect(
                    ServerName::try_from("plain.test".to_owned()).expect("server name"),
                    &mut guest,
                )
                .await
                .expect("client verifies upstream cert, not node ca");
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: plain.test\r\nConnection: close\r\n\r\n")
                .await
                .expect("write request");
            let mut response = Vec::new();
            client
                .read_to_end(&mut response)
                .await
                .expect("read response");
            assert!(
                response.ends_with(b"\r\n\r\ntunnel"),
                "response was {response:?}"
            );
            assert!(secrets.remove(computer).is_empty());
            shutdown.cancel();
            task.await.expect("egress task");
            server.await.expect("server task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn upstream_bad_certificate_gets_502_and_receives_no_request() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let upstream_pki = TestPki::new();
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind upstream");
            let port = listener.local_addr().expect("addr").port();
            let acceptor = TlsAcceptor::from(upstream_pki.server_config("badcert.test"));
            let saw_request = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let saw_request_clone = Arc::clone(&saw_request);
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.expect("accept upstream");
                if let Ok(tls) = acceptor.accept(socket).await {
                    let mut conn = HttpConn::new(tls);
                    let _ = conn.read_head().await;
                    saw_request_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            });
            let backend = backend();
            let computer = ComputerId::new();
            let marker = "bad-cert-secret-marker";
            let secrets = Arc::new(SecretStore::new());
            secrets.set_rules(
                computer,
                vec![secret_rule(
                    "token",
                    "badcert.test",
                    SecretInjection::Header {
                        header: "authorization".to_owned(),
                        prefix: "Bearer ".to_owned(),
                    },
                    marker,
                )],
            );
            let ca = test_ca("badcert");
            let other_root = TestPki::new();
            let proxy = proxy_for(
                computer,
                "badcert.test",
                port,
                Arc::clone(&secrets),
                ca,
                other_root.connector(),
            );
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                proxy,
                shutdown.clone(),
            ));
            guest
                .write_all(b"CONNECT badcert.test:443 HTTP/1.1\r\nHost: badcert.test:443\r\n\r\n")
                .await
                .expect("write connect");
            let response = read_response(&mut guest).await;
            assert!(
                response.starts_with("HTTP/1.1 502 Bad Gateway\r\n"),
                "response was {response:?}"
            );
            assert!(
                !response.contains(marker),
                "response leaked secret: {response:?}"
            );
            assert!(
                !saw_request.load(std::sync::atomic::Ordering::SeqCst),
                "upstream received an http request despite a bad certificate"
            );
            assert!(secrets.remove(computer).is_empty());
            shutdown.cancel();
            task.await.expect("egress task");
            server.await.expect("server task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn keep_alive_injects_each_request_and_counts_both() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let pki = TestPki::new();
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind upstream");
            let port = listener.local_addr().expect("addr").port();
            let acceptor = TlsAcceptor::from(pki.server_config("keep.test"));
            let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.expect("accept upstream");
                let tls = acceptor.accept(socket).await.expect("upstream tls");
                let mut conn = HttpConn::new(tls);
                for index in 0..2 {
                    let head = conn.read_head().await.expect("request head");
                    let _ = request_tx.send(String::from_utf8_lossy(&head).into_owned());
                    let response = if index == 0 {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok"
                            .as_slice()
                    } else {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                            .as_slice()
                    };
                    conn.write_all(response).await.expect("write response");
                    conn.flush().await.expect("flush");
                }
                let _ = conn.shutdown().await;
            });
            let backend = backend();
            let computer = ComputerId::new();
            let marker = "keepalive-secret-marker";
            let secrets = Arc::new(SecretStore::new());
            secrets.set_rules(
                computer,
                vec![secret_rule(
                    "token",
                    "keep.test",
                    SecretInjection::Header {
                        header: "authorization".to_owned(),
                        prefix: "Bearer ".to_owned(),
                    },
                    marker,
                )],
            );
            let ca = test_ca("keep");
            let proxy = proxy_for(
                computer,
                "keep.test",
                port,
                Arc::clone(&secrets),
                Arc::clone(&ca),
                pki.connector(),
            );
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                proxy,
                shutdown.clone(),
            ));
            let head = connect_tunnel(&mut guest, "keep.test", 443).await;
            assert_eq!(head, b"HTTP/1.1 200 Connection Established\r\n\r\n");
            let connector = connector_trusting_ca(&ca);
            let tls = connector
                .connect(
                    ServerName::try_from("keep.test".to_owned()).expect("server name"),
                    &mut guest,
                )
                .await
                .expect("client tls");
            let mut client = HttpConn::new(tls);
            client
                .write_all(b"GET /one HTTP/1.1\r\nHost: keep.test\r\n\r\n")
                .await
                .expect("write first");
            client.flush().await.expect("flush first");
            let (first, body) = read_test_response(&mut client).await;
            assert_eq!(first.status, 200);
            assert_eq!(body, b"ok");
            client
                .write_all(b"GET /two HTTP/1.1\r\nHost: keep.test\r\nConnection: close\r\n\r\n")
                .await
                .expect("write second");
            client.flush().await.expect("flush second");
            let (second, body) = read_test_response(&mut client).await;
            assert_eq!(second.status, 200);
            assert_eq!(body, b"ok");
            let mut forwarded = Vec::new();
            for _ in 0..2 {
                forwarded.push(
                    tokio::time::timeout(Duration::from_secs(5), request_rx.recv())
                        .await
                        .expect("request timeout")
                        .expect("request channel"),
                );
            }
            assert!(
                forwarded
                    .iter()
                    .all(|head| head.contains(&format!("Bearer {marker}"))),
                "forwarded heads were {forwarded:?}"
            );
            assert_eq!(secrets.remove(computer)[0].count, 2);
            shutdown.cancel();
            task.await.expect("egress task");
            server.await.expect("server task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn chunked_upload_with_expect_continue_and_chunked_download_pass_intact() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let pki = TestPki::new();
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind upstream");
            let port = listener.local_addr().expect("addr").port();
            let acceptor = TlsAcceptor::from(pki.server_config("chunk.test"));
            let upload = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".to_vec();
            let download = b"4\r\nping\r\n0\r\n\r\n".to_vec();
            let upload_clone = upload.clone();
            let download_clone = download.clone();
            let (upload_tx, upload_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.expect("accept upstream");
                let tls = acceptor.accept(socket).await.expect("upstream tls");
                let mut conn = HttpConn::new(tls);
                let head = conn.read_head().await.expect("request head");
                let request = parse_tunnel_request(&head).expect("parse request");
                let framing = request_body_framing(&request).expect("framing");
                conn.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                    .await
                    .expect("write 100");
                conn.flush().await.expect("flush 100");
                let received = read_raw_request_body(&mut conn, &framing).await;
                let _ = upload_tx.send(received);
                let mut response = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
                response.extend_from_slice(&download_clone);
                conn.write_all(&response).await.expect("write response");
                conn.flush().await.expect("flush response");
                let _ = conn.shutdown().await;
            });
            let backend = backend();
            let computer = ComputerId::new();
            let marker = "chunked-secret-marker";
            let secrets = Arc::new(SecretStore::new());
            secrets.set_rules(
                computer,
                vec![secret_rule(
                    "token",
                    "chunk.test",
                    SecretInjection::Header {
                        header: "authorization".to_owned(),
                        prefix: "Bearer ".to_owned(),
                    },
                    marker,
                )],
            );
            let ca = test_ca("chunk");
            let proxy = proxy_for(
                computer,
                "chunk.test",
                port,
                Arc::clone(&secrets),
                Arc::clone(&ca),
                pki.connector(),
            );
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                proxy,
                shutdown.clone(),
            ));
            let head = connect_tunnel(&mut guest, "chunk.test", 443).await;
            assert_eq!(head, b"HTTP/1.1 200 Connection Established\r\n\r\n");
            let connector = connector_trusting_ca(&ca);
            let tls = connector
                .connect(
                    ServerName::try_from("chunk.test".to_owned()).expect("server name"),
                    &mut guest,
                )
                .await
                .expect("client tls");
            let mut client = HttpConn::new(tls);
            client
                .write_all(b"POST /upload HTTP/1.1\r\nHost: chunk.test\r\nTransfer-Encoding: chunked\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n")
                .await
                .expect("write head");
            client.flush().await.expect("flush head");
            let interim = client.read_head().await.expect("read 100");
            assert!(interim.starts_with(b"HTTP/1.1 100 Continue\r\n"), "interim was {:?}", String::from_utf8_lossy(&interim));
            client.write_all(&upload_clone).await.expect("write body");
            client.flush().await.expect("flush body");
            let (response, body) = read_test_response(&mut client).await;
            assert_eq!(response.status, 200);
            assert!(header_has_token(&response.head.headers, "transfer-encoding", "chunked"));
            assert_eq!(body, download);
            let received = tokio::time::timeout(Duration::from_secs(5), upload_rx)
                .await
                .expect("upload timeout")
                .expect("upload channel");
            assert_eq!(received, upload);
            assert_eq!(secrets.remove(computer)[0].count, 1);
            shutdown.cancel();
            task.await.expect("egress task");
            server.await.expect("server task");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn websocket_upgrade_is_relayed_without_further_injection() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let pki = TestPki::new();
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind upstream");
            let port = listener.local_addr().expect("addr").port();
            let acceptor = TlsAcceptor::from(pki.server_config("ws.test"));
            let (request_tx, request_rx) = tokio::sync::oneshot::channel();
            let (raw_tx, raw_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.expect("accept upstream");
                let tls = acceptor.accept(socket).await.expect("upstream tls");
                let mut conn = HttpConn::new(tls);
                let head = conn.read_head().await.expect("request head");
                let _ = request_tx.send(String::from_utf8_lossy(&head).into_owned());
                conn.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
                    .await
                    .expect("write 101");
                conn.flush().await.expect("flush 101");
                let (mut stream, _) = conn.into_parts();
                let mut bytes = [0_u8; 4];
                stream.read_exact(&mut bytes).await.expect("read upgraded bytes");
                let _ = raw_tx.send(bytes.to_vec());
                stream.write_all(b"pong").await.expect("write pong");
                stream.flush().await.expect("flush pong");
                let _ = stream.shutdown().await;
            });
            let backend = backend();
            let computer = ComputerId::new();
            let marker = "websocket-secret-marker";
            let secrets = Arc::new(SecretStore::new());
            secrets.set_rules(
                computer,
                vec![secret_rule(
                    "token",
                    "ws.test",
                    SecretInjection::Header {
                        header: "authorization".to_owned(),
                        prefix: "Bearer ".to_owned(),
                    },
                    marker,
                )],
            );
            let ca = test_ca("ws");
            let proxy = proxy_for(
                computer,
                "ws.test",
                port,
                Arc::clone(&secrets),
                Arc::clone(&ca),
                pki.connector(),
            );
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                proxy,
                shutdown.clone(),
            ));
            let head = connect_tunnel(&mut guest, "ws.test", 443).await;
            assert_eq!(head, b"HTTP/1.1 200 Connection Established\r\n\r\n");
            let connector = connector_trusting_ca(&ca);
            let mut client = connector
                .connect(
                    ServerName::try_from("ws.test".to_owned()).expect("server name"),
                    &mut guest,
                )
                .await
                .expect("client tls");
            client
                .write_all(b"GET /socket HTTP/1.1\r\nHost: ws.test\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
                .await
                .expect("write upgrade");
            let head = read_tunnel_head(&mut client).await;
            assert!(head.starts_with(b"HTTP/1.1 101 Switching Protocols\r\n"), "head was {:?}", String::from_utf8_lossy(&head));
            client.write_all(b"ping").await.expect("write ping");
            client.flush().await.expect("flush ping");
            let mut pong = [0_u8; 4];
            client.read_exact(&mut pong).await.expect("read pong");
            assert_eq!(&pong, b"pong");
            let forwarded = tokio::time::timeout(Duration::from_secs(5), request_rx)
                .await
                .expect("request timeout")
                .expect("request channel");
            assert!(forwarded.contains(&format!("authorization: Bearer {marker}\r\n")), "forwarded head was {forwarded:?}");
            let raw = tokio::time::timeout(Duration::from_secs(5), raw_rx)
                .await
                .expect("raw timeout")
                .expect("raw channel");
            assert_eq!(raw, b"ping");
            assert_eq!(secrets.remove(computer)[0].count, 1);
            shutdown.cancel();
            task.await.expect("egress task");
            server.await.expect("server task");
        })
        .await
        .expect("test timed out");
    }

    struct SharedLog(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for SharedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture_logs() -> Arc<Mutex<Vec<u8>>> {
        static LOGS: std::sync::OnceLock<Arc<Mutex<Vec<u8>>>> = std::sync::OnceLock::new();
        let logs = Arc::clone(LOGS.get_or_init(|| Arc::new(Mutex::new(Vec::new()))));
        let writer_logs = Arc::clone(&logs);
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || SharedLog(Arc::clone(&writer_logs)))
            .try_init();
        logs
    }

    #[tokio::test]
    async fn secret_value_never_appears_in_logs_or_proxy_error_bodies() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let logs = capture_logs();
            let pki = TestPki::new();
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind upstream");
            let port = listener.local_addr().expect("addr").port();
            let acceptor = TlsAcceptor::from(pki.server_config("logs.test"));
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.expect("accept upstream");
                let tls = acceptor.accept(socket).await.expect("upstream tls");
                let mut conn = HttpConn::new(tls);
                let _head = conn.read_head().await.expect("request head");
                conn.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                )
                .await
                .expect("write response");
                let _ = conn.flush().await;
                let _ = conn.shutdown().await;
            });
            let backend = backend();
            let computer = ComputerId::new();
            let marker = "log-secrecy-marker-789";
            let secrets = Arc::new(SecretStore::new());
            secrets.set_rules(
                computer,
                vec![secret_rule(
                    "token",
                    "logs.test",
                    SecretInjection::Header {
                        header: "authorization".to_owned(),
                        prefix: "Bearer ".to_owned(),
                    },
                    marker,
                )],
            );
            let ca = test_ca("logs");
            let proxy = proxy_for(
                computer,
                "logs.test",
                port,
                Arc::clone(&secrets),
                Arc::clone(&ca),
                pki.connector(),
            );
            let mut guest = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            let shutdown = CancellationToken::new();
            let task = tokio::spawn(run_egress_with(
                backend.guest_dials(),
                EgressTarget::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                },
                proxy,
                shutdown.clone(),
            ));
            let head = connect_tunnel(&mut guest, "logs.test", 443).await;
            assert_eq!(head, b"HTTP/1.1 200 Connection Established\r\n\r\n");
            let connector = connector_trusting_ca(&ca);
            let mut client = connector
                .connect(
                    ServerName::try_from("logs.test".to_owned()).expect("server name"),
                    &mut guest,
                )
                .await
                .expect("client tls");
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: logs.test\r\nConnection: close\r\n\r\n")
                .await
                .expect("write request");
            let mut response = Vec::new();
            client
                .read_to_end(&mut response)
                .await
                .expect("read response");
            assert!(!String::from_utf8_lossy(&response).contains(marker));
            let mut plain = backend.inject_dial(computer, EGRESS_VSOCK_PORT);
            plain
                .write_all(b"GET http://logs.test/ HTTP/1.1\r\nHost: logs.test\r\n\r\n")
                .await
                .expect("write plain");
            let response = read_response(&mut plain).await;
            assert!(response.starts_with("HTTP/1.1 403 Forbidden\r\n"));
            assert!(!response.contains(marker));
            shutdown.cancel();
            task.await.expect("egress task");
            server.await.expect("server task");
            let captured =
                String::from_utf8_lossy(&logs.lock().unwrap_or_else(PoisonError::into_inner))
                    .into_owned();
            assert!(
                !captured.contains(marker),
                "logs contained the secret: {captured}"
            );
        })
        .await
        .expect("test timed out");
    }
}
