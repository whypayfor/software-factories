//! Node agent: runs on a pool host, dials the control plane and hosts computers.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use anyhow::Context;
use clap::{Parser, ValueEnum};
use sf_compute::{ComputeBackend, fake::FakeBackend};
use sf_node::link::{LinkConfig, run};
use sf_proto::node::Capacity;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BackendKind {
    Fake,
}

#[derive(Debug, Parser)]
#[command(name = "sf-node", about = "Run computers for a control plane")]
struct Args {
    /// WebSocket URL of the control plane node link.
    #[arg(long, env = "SF_NODE_URL")]
    url: String,
    /// One-time join token for first registration.
    #[arg(long, env = "SF_NODE_JOIN_TOKEN")]
    join_token: Option<String>,
    /// Directory for persistent node state such as the identity file.
    #[arg(long, env = "SF_NODE_STATE_DIR")]
    state_dir: PathBuf,
    /// Label advertised to the scheduler, as key=value.
    #[arg(long = "label", value_name = "KEY=VALUE")]
    labels: Vec<String>,
    /// Compute backend to run computers with.
    #[arg(long, value_enum, default_value_t = BackendKind::Fake)]
    backend: BackendKind,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let mut labels = BTreeMap::new();
    for label in &args.labels {
        let (key, value) = label
            .split_once('=')
            .with_context(|| format!("label {label:?} must be key=value"))?;
        labels.insert(key.to_owned(), value.to_owned());
    }

    std::fs::create_dir_all(&args.state_dir)
        .with_context(|| format!("failed to create state dir {}", args.state_dir.display()))?;

    let backend: Arc<dyn ComputeBackend> = match args.backend {
        BackendKind::Fake => {
            let guest: sf_compute::fake::GuestHandler = Arc::new(|_id, stream| drop(stream));
            Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest))
        }
    };

    let config = LinkConfig {
        url: args.url,
        join_token: args.join_token,
        identity_path: args.state_dir.join("identity.json"),
        labels,
        capacity: Capacity {
            vcpus_total: 4,
            vcpus_free: 4,
            memory_mib_total: 8192,
            memory_mib_free: 8192,
            disk_gib_total: 100,
            disk_gib_free: 100,
        },
    };

    let shutdown = CancellationToken::new();
    let signal_shutdown = shutdown.clone();
    tokio::spawn(async move {
        if let Ok(()) = tokio::signal::ctrl_c().await {
            tracing::info!("shutdown signal received");
            signal_shutdown.cancel();
        }
    });

    run(config, backend, shutdown)
        .await
        .context("node link failed")?;
    Ok(())
}
