//! Relays guest-initiated connections to the control plane and the egress proxy.

use std::{
    collections::HashMap,
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use futures::{StreamExt, stream::BoxStream};
use sf_compute::{GuestDial, GuestStream};
use sf_core::{
    compute::{EgressDefault, EgressPolicy},
    ids::ComputerId,
};
use sf_proto::{EGRESS_VSOCK_PORT, GATEWAY_VSOCK_PORT};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpStream, lookup_host},
    task::JoinSet,
};
use tokio_rustls::{TlsConnector, rustls::pki_types::ServerName};
use tokio_util::sync::CancellationToken;
use url::Url;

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

/// Returns whether `address` is publicly routable.
pub fn is_public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => {
            if let Some(mapped) = address.to_ipv4_mapped() {
                return is_public_ipv4(mapped);
            }
            is_public_ipv6(address)
        }
    }
}

fn is_public_ipv4(address: Ipv4Addr) -> bool {
    if address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_unspecified()
        || address.is_multicast()
        || address.is_broadcast()
        || address.is_documentation()
    {
        return false;
    }
    let octets = address.octets();
    let first = octets[0];
    let second = octets[1];
    if first == 0 {
        return false;
    }
    if first == 100 && (second & 0b1100_0000) == 64 {
        return false;
    }
    if first == 192 && second == 0 && octets[2] == 0 {
        return false;
    }
    if first == 198 && (second == 18 || second == 19) {
        return false;
    }
    if first >= 240 {
        return false;
    }
    true
}

fn is_public_ipv6(address: Ipv6Addr) -> bool {
    if address.is_loopback() || address.is_unspecified() || address.is_multicast() {
        return false;
    }
    let segments = address.segments();
    if (segments[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    if (segments[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    if (segments[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    if segments[0] == 0x2001 && segments[1] == 0x0db8 {
        return false;
    }
    // Addresses that carry an IPv4 address are only as public as that address:
    // IPv4-compatible (::/96), NAT64 (64:ff9b::/96) and 6to4 (2002::/16).
    let embedded = if segments[..6] == [0, 0, 0, 0, 0, 0]
        || (segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2..6] == [0, 0, 0, 0])
    {
        Some((segments[6], segments[7]))
    } else if segments[0] == 0x2002 {
        Some((segments[1], segments[2]))
    } else {
        None
    };
    if let Some((high, low)) = embedded {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        return is_public_ipv4(Ipv4Addr::new(a, b, c, d));
    }
    true
}

/// Relays guest dials to the control plane until `shutdown` is cancelled.
pub async fn run_egress(
    dials: BoxStream<'static, GuestDial>,
    target: EgressTarget,
    shutdown: CancellationToken,
) {
    run_egress_with(
        dials,
        target,
        default_egress_policies(),
        Arc::new(PublicAddressResolver),
        shutdown,
    )
    .await;
}

/// Relays guest dials using explicit egress policies and address resolution.
pub async fn run_egress_with(
    mut dials: BoxStream<'static, GuestDial>,
    target: EgressTarget,
    policies: Arc<EgressPolicies>,
    resolver: Arc<dyn AddressResolver>,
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
                let policies = Arc::clone(&policies);
                let resolver = Arc::clone(&resolver);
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
                            handle_proxy(dial, &policies, resolver.as_ref()).await;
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
}

impl Decision {
    fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::DeniedByPolicy => "denied by egress policy",
            Self::NotPublicAddress => "destination is not a public address",
            Self::BadRequest => "bad request",
            Self::UpstreamFailed => "upstream connection failed",
        }
    }
}

async fn handle_proxy(dial: GuestDial, policies: &EgressPolicies, resolver: &dyn AddressResolver) {
    let computer = dial.computer;
    let mut stream = dial.stream;
    let mut host = String::new();
    let mut port = 0_u16;
    let decision = proxy_connection(
        &mut stream,
        computer,
        policies,
        resolver,
        &mut host,
        &mut port,
    )
    .await;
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
    policies: &EgressPolicies,
    resolver: &dyn AddressResolver,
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

    let Some(policy) = policies.get(computer) else {
        let _ = write_forbidden(stream, &host, "denied by egress policy").await;
        return Decision::DeniedByPolicy;
    };
    if !host_allowed(&policy, &host) {
        let _ = write_forbidden(stream, &host, "denied by egress policy").await;
        return Decision::DeniedByPolicy;
    }
    let addresses = match resolver.resolve(&host, port).await {
        Ok(addresses) if !addresses.is_empty() => addresses,
        _ => {
            let _ = write_forbidden(stream, &host, "destination is not a public address").await;
            return Decision::NotPublicAddress;
        }
    };
    let mut upstream = match tokio::time::timeout(CONNECT_TIMEOUT, connect_any(&addresses)).await {
        Ok(Ok(stream)) => stream,
        _ => {
            let _ = write_response(stream, "502 Bad Gateway", "upstream connection failed\n").await;
            return Decision::UpstreamFailed;
        }
    };

    match kind {
        RequestKind::Connect => {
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

fn host_allowed(policy: &EgressPolicy, host: &str) -> bool {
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

fn host_matches(rule: &str, host: &str) -> bool {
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

fn normalize_host(host: &str) -> String {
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
    use std::{sync::Arc, time::Duration};

    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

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
    fn tls_connector_builds() {
        // A local TLS server with a self-signed certificate is not required;
        // this only checks that the connector configuration can be constructed.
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

    #[test]
    fn public_address_check_rejects_non_public_ranges() {
        let non_public = [
            "127.0.0.1",
            "::1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "169.254.1.1",
            "fe80::1",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "::",
            "224.0.0.1",
            "ff02::1",
            "255.255.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "2001:db8::1",
            "fc00::1",
            "fd12:3456::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:172.16.0.1",
            "::ffff:192.168.1.1",
            "::ffff:169.254.169.254",
            "::ffff:100.64.0.1",
            "::ffff:0.0.0.0",
            "::ffff:224.0.0.1",
            "::ffff:255.255.255.255",
            "::ffff:192.0.2.1",
            "::ffff:198.51.100.1",
            "::ffff:203.0.113.1",
        ];
        for address in non_public {
            let parsed: IpAddr = address.parse().expect("parse address");
            assert!(!is_public_address(parsed), "{address} should not be public");
        }
    }

    #[test]
    fn public_address_check_follows_ipv4_addresses_embedded_in_ipv6() {
        for refused in [
            "::127.0.0.1",
            "::10.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::c0a8:1",
            "2002:7f00:1::1",
            "2002:a00:1::1",
            "fec0::1",
        ] {
            let address: IpAddr = refused.parse().expect("address parses");
            assert!(!is_public_address(address), "{refused}");
        }
        for allowed in ["64:ff9b::808:808", "2002:808:808::1"] {
            let address: IpAddr = allowed.parse().expect("address parses");
            assert!(is_public_address(address), "{allowed}");
        }
    }

    #[test]
    fn public_address_check_accepts_public_ipv4_and_ipv6() {
        for address in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
        ] {
            let parsed: IpAddr = address.parse().expect("parse address");
            assert!(is_public_address(parsed), "{address} should be public");
        }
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
                shutdown.clone(),
            ));

            // Keep all admitted relays alive while the next dial is rejected.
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
                policies,
                resolver,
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
                policies,
                resolver,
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
                policies,
                Arc::new(PublicAddressResolver),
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
                policies,
                Arc::new(PublicAddressResolver),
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
                policies,
                Arc::new(PublicAddressResolver),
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
                policies,
                resolver,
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
}
