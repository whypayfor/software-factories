//! Guest agent: runs inside a computer, serves exec, terminals and files, and drives the ACP harness.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixListener;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
struct Args {
    /// Listen address: `unix:<path>` or `vsock:<port>`.
    #[arg(long)]
    listen: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let args = Args::parse();
    let host = Arc::new(sf_guest::SessionHost::new());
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
