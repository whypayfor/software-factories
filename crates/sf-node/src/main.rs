//! Node agent: runs on a pool host, dials the control plane and hosts computers.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, anyhow, bail};
use clap::{Parser, ValueEnum};
use sf_compute::{ComputeBackend, fake::FakeBackend};
use sf_firecracker::{FirecrackerBackend, FirecrackerConfig, ImageTools};
use sf_node::{
    ca::CertificateAuthority,
    cpu_time::FirecrackerCpuTime,
    dispatch::{CpuTimeReader, NoCpuTimeReader, SuspendConfig},
    egress::{EgressTarget, run_egress_with_goal_files},
    environment::NodeEnvironmentSource,
    goal_files::{DEFAULT_GOAL_CACHE_BYTES, GoalFileRelay, GoalFileRelayConfig},
    link::{LinkConfig, run_with_suspend},
};
use sf_proto::node::Capacity;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BackendKind {
    Fake,
    Firecracker,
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
    #[arg(
        long,
        value_enum,
        env = "SF_NODE_BACKEND",
        default_value_t = BackendKind::Firecracker
    )]
    backend: BackendKind,
    /// Path to the firecracker binary, resolved on PATH when it has no directory.
    #[arg(long, env = "SF_NODE_FIRECRACKER_BIN", default_value = "firecracker")]
    firecracker_bin: PathBuf,
    /// Path to the guest kernel image, required for the firecracker backend.
    #[arg(long, env = "SF_NODE_KERNEL")]
    kernel: Option<PathBuf>,
    /// Path to the base root filesystem, required for the firecracker backend.
    #[arg(long, env = "SF_NODE_ROOTFS")]
    rootfs: Option<PathBuf>,
    /// Path to the read-only agent image attached to every computer.
    #[arg(long, env = "SF_NODE_AGENT_IMAGE")]
    agent_image: Option<PathBuf>,
    /// Path to the resize2fs binary, defaulting to a PATH lookup.
    #[arg(long, env = "SF_NODE_RESIZE2FS_BIN")]
    resize2fs_bin: Option<PathBuf>,
    /// Path to the e2fsck binary, defaulting to a PATH lookup.
    #[arg(long, env = "SF_NODE_E2FSCK_BIN")]
    e2fsck_bin: Option<PathBuf>,
    /// Path to the static sf-guest binary injected into OCI images.
    #[arg(long, env = "SF_NODE_GUEST_BIN")]
    guest_bin: Option<PathBuf>,
    /// Path to the crane binary used to pull OCI images, defaulting to a PATH lookup.
    #[arg(long, env = "SF_NODE_CRANE_BIN", default_value = "crane")]
    crane_bin: PathBuf,
    /// Total vCPUs advertised to the scheduler, defaulting to the host CPU count.
    #[arg(long, env = "SF_NODE_VCPUS")]
    vcpus: Option<u32>,
    /// Total memory in MiB advertised to the scheduler, defaulting to 75% of MemTotal.
    #[arg(long, env = "SF_NODE_MEMORY_MIB")]
    memory_mib: Option<u64>,
    /// Total disk in GiB advertised to the scheduler.
    #[arg(long, env = "SF_NODE_DISK_GIB", default_value_t = 50)]
    disk_gib: u64,
    /// Seconds of Firecracker CPU samples to cover before allowing a suspend.
    #[arg(long, env = "SF_NODE_SUSPEND_BUSY_WINDOW_SECS", default_value_t = 60)]
    suspend_busy_window_secs: u64,
    /// Maximum Firecracker CPU milliseconds allowed over the busy window.
    #[arg(long, env = "SF_NODE_SUSPEND_BUSY_CPU_MILLIS", default_value_t = 3000)]
    suspend_busy_cpu_millis: u64,
    /// Configure virtio-balloon free page reporting on cold boot.
    #[arg(
        long,
        env = "SF_NODE_FREE_PAGE_REPORTING",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    free_page_reporting: bool,
    /// Maximum bytes kept in the goal file chunk cache.
    #[arg(
        long,
        env = "SF_NODE_GOAL_CACHE_BYTES",
        default_value_t = DEFAULT_GOAL_CACHE_BYTES
    )]
    goal_cache_bytes: u64,
    /// Stop every computer when the node exits instead of leaving it running.
    #[arg(long, env = "SF_NODE_STOP_COMPUTERS_ON_EXIT", default_value_t = false)]
    stop_computers_on_exit: bool,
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
    let ca = Arc::new(
        CertificateAuthority::load_or_create(&args.state_dir)
            .context("failed to load node certificate authority")?,
    );

    let vcpus = match args.vcpus {
        Some(vcpus) => vcpus,
        None => default_vcpus()?,
    };
    let memory_mib = match args.memory_mib {
        Some(memory_mib) => memory_mib,
        None => default_memory_mib()?,
    };
    let disk_gib = args.disk_gib;

    let mut firecracker_backend: Option<Arc<FirecrackerBackend>> = None;
    let mut environment_source = NodeEnvironmentSource::default();
    let backend: Arc<dyn ComputeBackend> = match args.backend {
        BackendKind::Fake => {
            let guest: sf_compute::fake::GuestHandler = Arc::new(|_id, stream| drop(stream));
            Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest))
        }
        BackendKind::Firecracker => {
            let kernel = args.kernel.as_deref().ok_or_else(|| {
                anyhow!("missing required --kernel (or SF_NODE_KERNEL) for the firecracker backend")
            })?;
            let rootfs = args.rootfs.as_deref().ok_or_else(|| {
                anyhow!("missing required --rootfs (or SF_NODE_ROOTFS) for the firecracker backend")
            })?;
            let firecracker_bin = resolve_on_path(&args.firecracker_bin, "firecracker binary")?;
            let guest_bin = match &args.guest_bin {
                Some(path) if path.is_file() => Some(path.clone()),
                Some(path) => {
                    bail!("guest binary does not exist: {}", path.display());
                }
                None => None,
            };
            let agent_image_path = match &args.agent_image {
                Some(path) if path.is_file() => Some(path.clone()),
                Some(path) => {
                    bail!("agent image does not exist: {}", path.display());
                }
                None => None,
            };
            let config = FirecrackerConfig {
                firecracker_bin,
                kernel_path: kernel.to_path_buf(),
                rootfs_path: rootfs.to_path_buf(),
                agent_image_path,
                state_dir: args.state_dir.join("vms"),
                resize2fs_bin: args.resize2fs_bin.clone(),
                e2fsck_bin: args.e2fsck_bin.clone(),
                free_page_reporting: args.free_page_reporting,
            };
            let tools = ImageTools {
                guest_bin,
                crane_bin: Some(args.crane_bin.clone()),
                mke2fs_bin: None,
            };
            let backend = Arc::new(
                FirecrackerBackend::new_with_oci(config, tools)
                    .context("failed to create the firecracker backend")?,
            );
            let digest_backend = Arc::clone(&backend);
            environment_source = NodeEnvironmentSource::new(
                Some(backend.kernel_path().to_path_buf()),
                Some(backend.rootfs_path().to_path_buf()),
                backend.agent_image_path().map(Path::to_path_buf),
            )
            .with_boot_digest_resolver(move |computer_id| {
                digest_backend.resolved_boot_digest(computer_id)
            });
            let warm_source = environment_source.clone();
            tokio::spawn(async move {
                let _ = tokio::task::spawn_blocking(move || warm_source.warm()).await;
            });
            for computer_id in backend.take_recovered() {
                tracing::warn!(
                    computer_id = %computer_id,
                    "cleaned up computer left behind by a previous run"
                );
            }
            firecracker_backend = Some(Arc::clone(&backend));
            backend
        }
    };

    let config = LinkConfig {
        url: args.url,
        join_token: args.join_token,
        identity_path: args.state_dir.join("identity.json"),
        labels,
        capacity: Capacity {
            vcpus_total: vcpus,
            vcpus_free: vcpus,
            memory_mib_total: memory_mib,
            memory_mib_free: memory_mib,
            disk_gib_total: disk_gib,
            disk_gib_free: disk_gib,
        },
    };

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("failed to install SIGTERM handler")?;
    let shutdown = CancellationToken::new();
    let signal_shutdown = shutdown.clone();
    tokio::spawn(async move {
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                if let Err(error) = result {
                    tracing::warn!(error = %error, "failed to listen for SIGINT");
                }
            }
            _ = sigterm.recv() => {}
        }
        tracing::info!("shutdown signal received");
        signal_shutdown.cancel();
    });

    let ca_pem = ca.cert_pem().to_owned();
    let egress_target = EgressTarget::parse(&config.url)
        .context("failed to derive egress target from the control plane url")?;
    let goal_files_config = GoalFileRelayConfig::from_control_url(
        &config.url,
        config.identity_path.clone(),
        args.state_dir.join("goal-cache"),
        args.goal_cache_bytes,
    )
    .map_err(anyhow::Error::msg)
    .context("failed to configure goal file relay")?;
    let goal_files = GoalFileRelay::new(goal_files_config)
        .map_err(anyhow::Error::msg)
        .context("failed to create goal file relay")?;
    let egress_task = tokio::spawn(run_egress_with_goal_files(
        backend.guest_dials(),
        egress_target,
        ca,
        shutdown.clone(),
        Some(goal_files),
    ));
    let suspend = SuspendConfig {
        busy_window: Duration::from_secs(args.suspend_busy_window_secs),
        busy_cpu_millis: args.suspend_busy_cpu_millis,
    };
    let cpu_time: Arc<dyn CpuTimeReader> = match args.backend {
        BackendKind::Firecracker => Arc::new(FirecrackerCpuTime::new(args.state_dir.join("vms"))),
        BackendKind::Fake => Arc::new(NoCpuTimeReader),
    };
    let link_shutdown = shutdown.clone();
    let link_result = run_with_suspend(
        config,
        backend,
        link_shutdown,
        Some(ca_pem),
        environment_source,
        suspend,
        cpu_time,
    )
    .await;
    shutdown.cancel();
    let egress_result = egress_task.await;
    if let Some(backend) = firecracker_backend {
        if args.stop_computers_on_exit {
            backend.shutdown().await;
        } else {
            backend.detach().await;
        }
    }
    link_result.context("node link failed")?;
    egress_result.context("egress task panicked")?;
    Ok(())
}

fn default_vcpus() -> anyhow::Result<u32> {
    let count = std::thread::available_parallelism()
        .context("failed to determine the host CPU count")?
        .get();
    u32::try_from(count).context("host CPU count does not fit in u32")
}

fn default_memory_mib() -> anyhow::Result<u64> {
    let contents =
        std::fs::read_to_string("/proc/meminfo").context("failed to read /proc/meminfo")?;
    let total_kib = contents
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("MemTotal:")?;
            rest.split_whitespace().next()?.parse::<u64>().ok()
        })
        .ok_or_else(|| anyhow!("failed to find MemTotal in /proc/meminfo"))?;
    Ok(total_kib.saturating_mul(75) / 100 / 1024)
}

fn resolve_on_path(program: &Path, label: &str) -> anyhow::Result<PathBuf> {
    if program.components().count() > 1 || program.is_absolute() {
        if program.is_file() {
            return Ok(program.to_path_buf());
        }
        bail!("{label} does not exist: {}", program.display());
    }
    let path = std::env::var_os("PATH")
        .with_context(|| format!("PATH is not set while resolving the {label}"))?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!("{label} {:?} was not found on PATH", program.display())
}

#[cfg(test)]
mod tests {
    use super::Args;
    use clap::Parser;

    const ARGS_CHILD: &str = "SF_TEST_NODE_ARGS_CHILD";

    fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
        let mut argv = vec![
            "sf-node",
            "--url",
            "ws://127.0.0.1:8080/v1/node/connect",
            "--state-dir",
            "/tmp/sf-node-test",
        ];
        argv.extend_from_slice(extra);
        Args::try_parse_from(argv)
    }

    fn run_child(test_name: &str, mode: &str, env_value: Option<&str>) {
        let exe = std::env::current_exe().expect("current test executable");
        let mut command = std::process::Command::new(exe);
        command
            .arg("--exact")
            .arg(test_name)
            .env(ARGS_CHILD, mode)
            .env_remove("SF_NODE_FREE_PAGE_REPORTING");
        if let Some(value) = env_value {
            command.env("SF_NODE_FREE_PAGE_REPORTING", value);
        }
        let output = command.output().expect("run child test process");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child test {test_name} failed:\n{stdout}\n{stderr}"
        );
    }

    #[test]
    fn free_page_reporting_option_parses_true_false_and_defaults_on() {
        if std::env::var(ARGS_CHILD).as_deref() == Ok("cli") {
            assert!(parse(&[]).expect("default parses").free_page_reporting);
            assert!(
                parse(&["--free-page-reporting", "true"])
                    .expect("true parses")
                    .free_page_reporting
            );
            assert!(
                !parse(&["--free-page-reporting", "false"])
                    .expect("false parses")
                    .free_page_reporting
            );
            assert!(parse(&["--free-page-reporting", "maybe"]).is_err());
            return;
        }
        run_child(
            "tests::free_page_reporting_option_parses_true_false_and_defaults_on",
            "cli",
            None,
        );
    }

    #[test]
    fn free_page_reporting_option_reads_environment_variable() {
        match std::env::var(ARGS_CHILD).as_deref() {
            Ok("env-true") => {
                assert!(parse(&[]).expect("env true parses").free_page_reporting);
                return;
            }
            Ok("env-false") => {
                assert!(!parse(&[]).expect("env false parses").free_page_reporting);
                assert!(
                    parse(&["--free-page-reporting", "true"])
                        .expect("cli overrides env")
                        .free_page_reporting
                );
                return;
            }
            _ => {}
        }
        run_child(
            "tests::free_page_reporting_option_reads_environment_variable",
            "env-true",
            Some("true"),
        );
        run_child(
            "tests::free_page_reporting_option_reads_environment_variable",
            "env-false",
            Some("false"),
        );
    }
}
