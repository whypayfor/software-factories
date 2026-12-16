//! Guest agent: runs inside a computer, serves exec, terminals and files, and drives the ACP harness.

use std::{collections::BTreeMap, net::SocketAddr, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use clap::Parser;
use sf_proto::{EGRESS_VSOCK_PORT, GATEWAY_VSOCK_PORT};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixListener;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
struct Args {
    /// Listen address: `unix:<path>` or `vsock:<port>`.
    #[arg(long, default_value = "vsock:52")]
    listen: String,
    /// Local TCP address for the gateway proxy, for example `127.0.0.1:7080`.
    #[arg(long)]
    gateway_proxy: Option<SocketAddr>,
    /// Local TCP address for the egress proxy, for example `127.0.0.1:3128`.
    #[arg(long)]
    egress_proxy: Option<SocketAddr>,
    /// Run as PID 1: mount filesystems, configure loopback and reap zombies.
    #[arg(long)]
    init: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let args = Args::parse();
    let init = args.init || std::process::id() == 1;
    let gateway_proxy = if init {
        Some(
            args.gateway_proxy.unwrap_or(
                "127.0.0.1:7080"
                    .parse()
                    .context("invalid gateway address")?,
            ),
        )
    } else {
        args.gateway_proxy
    };
    let egress_proxy = if init {
        Some(
            args.egress_proxy
                .unwrap_or("127.0.0.1:3128".parse().context("invalid egress address")?),
        )
    } else {
        args.egress_proxy
    };
    let agent_image = if init {
        sf_guest::setup_init().map_err(|message| anyhow::anyhow!(message))?;
        sf_guest::init::mount_agent_image()
    } else {
        sf_guest::AgentImage::NotMounted
    };
    if let Some(address) = gateway_proxy {
        tokio::spawn(async move {
            if let Err(error) = sf_guest::gateway_proxy::run(address, GATEWAY_VSOCK_PORT).await {
                tracing::error!(error = %error, "gateway proxy failed");
            }
        });
    }
    if let Some(address) = egress_proxy {
        tokio::spawn(async move {
            if let Err(error) = sf_guest::gateway_proxy::run(address, EGRESS_VSOCK_PORT).await {
                tracing::error!(error = %error, "egress proxy failed");
            }
        });
    }
    let defaults = match sf_guest::config::load_defaults(std::path::Path::new("/.sf/image.json")) {
        Ok(defaults) => defaults,
        Err(error) => {
            tracing::warn!(error = %error, "failed to load image defaults");
            sf_guest::ImageDefaults::default()
        }
    };
    let host = Arc::new(sf_guest::SessionHost::with_options(
        sf_guest::SessionHostOptions {
            agent_commands: BTreeMap::new(),
            gateway_override: gateway_proxy.map(|address| address.to_string()),
            egress_proxy: egress_proxy.map(|address| address.to_string()),
            defaults,
            agent_image,
        },
    ));
    if let Some(path) = args.listen.strip_prefix("unix:") {
        serve_unix(PathBuf::from(path), host).await
    } else if let Some(port) = args.listen.strip_prefix("vsock:") {
        let port = port
            .parse::<u32>()
            .with_context(|| format!("invalid vsock port {port}"))?;
        serve_vsock(port, host).await
    } else {
        bail!("listen address must be unix:<path> or vsock:<port>")
    }
}

async fn serve_unix(path: PathBuf, host: Arc<sf_guest::SessionHost>) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let listener = UnixListener::bind(&path)
        .with_context(|| format!("failed to bind unix socket {}", path.display()))?;
    tracing::info!(path = %path.display(), "listening on unix socket");
    loop {
        let (stream, _addr) = listener
            .accept()
            .await
            .context("failed to accept unix connection")?;
        spawn_connection(stream, Arc::clone(&host));
    }
}

async fn serve_vsock(port: u32, host: Arc<sf_guest::SessionHost>) -> Result<()> {
    let address = tokio_vsock::VsockAddr::new(tokio_vsock::VMADDR_CID_ANY, port);
    let listener = tokio_vsock::VsockListener::bind(address).context("failed to bind vsock")?;
    tracing::info!(port, "listening on vsock");
    loop {
        let (stream, _addr) = listener
            .accept()
            .await
            .context("failed to accept vsock connection")?;
        spawn_connection(stream, Arc::clone(&host));
    }
}

fn spawn_connection<S>(stream: S, host: Arc<sf_guest::SessionHost>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(error) = sf_guest::serve(stream, host).await {
            tracing::warn!(error = %error, "guest connection failed");
        }
    });
}
