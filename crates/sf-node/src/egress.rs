//! Relays guest-initiated connections to the control plane.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use futures::{StreamExt, stream::BoxStream};
use sf_compute::GuestDial;
use sf_core::ids::ComputerId;
use sf_proto::GATEWAY_VSOCK_PORT;
use tokio::{io::copy_bidirectional, net::TcpStream, task::JoinSet};
use tokio_rustls::{TlsConnector, rustls::pki_types::ServerName};
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_RELAYS_PER_COMPUTER: usize = 64;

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

/// Relays guest dials to the control plane until `shutdown` is cancelled.
pub async fn run_egress(
    mut dials: BoxStream<'static, GuestDial>,
    target: EgressTarget,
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
                if dial.port != GATEWAY_VSOCK_PORT {
                    tracing::warn!(
                        computer_id = %dial.computer,
                        port = dial.port,
                        "closing guest dial to unsupported port"
                    );
                    continue;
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
                        "closing guest dial because the relay limit was reached"
                    );
                    continue;
                }
                let target = target.clone();
                let active = Arc::clone(&active);
                relays.spawn(async move {
                    let _guard = RelayGuard { computer, active };
                    if let Err(error) = relay(dial, &target).await {
                        tracing::warn!(
                            computer_id = %computer,
                            error = %error,
                            "gateway relay failed"
                        );
                    }
                });
            }
            result = relays.join_next(), if !relays.is_empty() => {
                if let Some(Err(error)) = result
                    && !error.is_cancelled()
                {
                    tracing::warn!(error = %error, "gateway relay task failed");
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

    fn backend() -> FakeBackend {
        let guest: sf_compute::fake::GuestHandler = Arc::new(|_id, stream| drop(stream));
        FakeBackend::new(FakeBackend::default_capabilities(), guest)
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
            let mut guest = backend.inject_dial(ComputerId::new(), GATEWAY_VSOCK_PORT + 1);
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
}
