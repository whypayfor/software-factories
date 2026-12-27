//! Boot integration tests for the Firecracker backend.

use std::{
    collections::BTreeMap,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use futures::StreamExt;
use sf_compute::{BackendError, BackendEvent, ComputeBackend, GuestStream};
use sf_core::{
    compute::{
        BootSource, ComputerSpec, ComputerState, EgressPolicy, IsolationLevel, Resources,
        Retention, StopMode,
    },
    ids::{ComputerId, SnapshotId},
};
use sf_firecracker::{
    FirecrackerBackend, FirecrackerConfig, ImageTools,
    api::{ApiError, Balloon, FirecrackerApi},
};
use sf_proto::{
    GATEWAY_VSOCK_PORT, PROTOCOL_VERSION,
    codec::{Incoming, NodeSide},
    guest::{GuestRequest, GuestResponse},
};
use sha2::{Digest, Sha256};

#[path = "support/swap.rs"]
mod swap;

const TEST_TIMEOUT: Duration = Duration::from_secs(60);
const OCI_TIMEOUT: Duration = Duration::from_secs(300);
const AGENT_TIMEOUT: Duration = Duration::from_secs(120);
const SUSPEND_TIMEOUT: Duration = Duration::from_secs(180);
const CLOCK_TIMEOUT: Duration = Duration::from_secs(180);
const REPORTING_TIMEOUT: Duration = Duration::from_secs(180);
const MIB: u64 = 1024 * 1024;

struct TempState {
    path: PathBuf,
}

impl TempState {
    fn new() -> Self {
        static NEXT_STATE_DIR: AtomicU64 = AtomicU64::new(0);
        let counter = NEXT_STATE_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("sf-t-{:x}-{counter:x}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        Self { path }
    }
}

fn firecracker_processes_using(state_dir: &Path) -> Vec<i32> {
    let needle = state_dir.to_string_lossy().into_owned();
    let needle = needle.as_bytes();
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pids;
    };
    let self_pid = i32::try_from(std::process::id()).ok();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if pid <= 0 || Some(pid) == self_pid {
            continue;
        }
        let path = entry.path();
        let Ok(comm) = std::fs::read_to_string(path.join("comm")) else {
            continue;
        };
        if comm.trim() != "firecracker" {
            continue;
        }
        let Ok(cmdline) = std::fs::read(path.join("cmdline")) else {
            continue;
        };
        if !needle.is_empty() && cmdline.windows(needle.len()).any(|window| window == needle) {
            pids.push(pid);
        }
    }
    pids
}

impl Drop for TempState {
    fn drop(&mut self) {
        for pid in firecracker_processes_using(&self.path) {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !firecracker_processes_using(&self.path).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct Harness {
    state: TempState,
    config: FirecrackerConfig,
}

fn agent_image_from_env_or_sibling(rootfs_path: &Path) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SF_TEST_FC_AGENT_IMAGE") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let sibling = rootfs_path.parent()?.join("agent.ext4");
    sibling.is_file().then_some(sibling)
}

fn harness() -> Option<Harness> {
    let firecracker_bin = std::env::var_os("SF_TEST_FC_BIN")?;
    let kernel_path = std::env::var_os("SF_TEST_FC_KERNEL")?;
    let rootfs_path = PathBuf::from(std::env::var_os("SF_TEST_FC_ROOTFS")?);
    let agent_image_path = agent_image_from_env_or_sibling(&rootfs_path);
    let state = TempState::new();
    let config = FirecrackerConfig {
        firecracker_bin: PathBuf::from(firecracker_bin),
        kernel_path: PathBuf::from(kernel_path),
        rootfs_path,
        agent_image_path,
        state_dir: state.path.clone(),
        resize2fs_bin: None,
        e2fsck_bin: None,
        free_page_reporting: true,
    };
    Some(Harness { state, config })
}

fn spec_with_memory(memory_mib: u32) -> ComputerSpec {
    let mut request = spec();
    request.resources.memory_mib = memory_mib;
    request
}

fn process_rss_bytes(pid: u32) -> u64 {
    let status =
        std::fs::read_to_string(format!("/proc/{pid}/status")).expect("read process status");
    let line = status
        .lines()
        .find(|line| line.starts_with("VmRSS:"))
        .expect("status has VmRSS");
    let kib: u64 = line
        .split_whitespace()
        .nth(1)
        .expect("VmRSS has a value")
        .parse()
        .expect("VmRSS value is a number");
    kib * 1024
}

fn spec() -> ComputerSpec {
    ComputerSpec {
        boot: BootSource::Oci {
            reference: "local".to_owned(),
            digest: "sha256:0".to_owned(),
        },
        resources: Resources {
            vcpus: 2,
            memory_mib: 512,
            disk_gib: 2,
        },
        retention: Retention::Ephemeral { ttl_secs: 60 },
        egress: EgressPolicy::default(),
        env: BTreeMap::new(),
        min_isolation: IsolationLevel::MicroVm,
        arch: None,
        node_selector: BTreeMap::new(),
    }
}

type Link = NodeSide<Box<dyn GuestStream>>;

async fn connect(backend: &FirecrackerBackend, id: ComputerId) -> Link {
    let stream = backend.connect_guest(id).await.expect("connect guest");
    let mut link = NodeSide::new(stream);
    link.send(&GuestRequest::Hello {
        protocol_version: PROTOCOL_VERSION,
    })
    .await
    .expect("send hello");
    match link.recv().await.expect("recv hello") {
        Some(Incoming::Message(GuestResponse::Hello { .. })) => link,
        other => panic!("expected hello response, got {other:?}"),
    }
}

async fn exec(link: &mut Link, stream_id: u32, argv: &[&str]) -> (Vec<u8>, Vec<u8>, i32) {
    link.send(&GuestRequest::Exec {
        stream_id,
        argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        env: BTreeMap::new(),
        cwd: None,
        pty: None,
    })
    .await
    .expect("send exec");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    loop {
        match link.recv().await.expect("recv exec") {
            Some(Incoming::Data {
                stream_id: id,
                data,
            }) if id == stream_id => {
                if !data.is_empty() {
                    stdout.extend_from_slice(&data);
                }
            }
            Some(Incoming::Data {
                stream_id: id,
                data,
            }) if id == stream_id + 1 => {
                if !data.is_empty() {
                    stderr.extend_from_slice(&data);
                }
            }
            Some(Incoming::Message(GuestResponse::Exited {
                stream_id: id,
                code,
            })) if id == stream_id => return (stdout, stderr, code),
            Some(Incoming::Message(GuestResponse::StreamError {
                stream_id: id,
                message,
            })) => panic!("unexpected stream error on {id}: {message}"),
            Some(other) => panic!("unexpected exec item: {other:?}"),
            None => panic!("connection closed before process exited"),
        }
    }
}

async fn write_file(backend: &FirecrackerBackend, id: ComputerId, path: &str, contents: &[u8]) {
    let mut link = connect(backend, id).await;
    link.send(&GuestRequest::WriteFile {
        stream_id: 2,
        path: path.to_owned(),
        mode: 0o644,
    })
    .await
    .expect("send write file");
    link.send_data(2, Bytes::copy_from_slice(contents))
        .await
        .expect("send file contents");
    link.send_data(2, Bytes::new())
        .await
        .expect("close file stream");
    match link.recv().await.expect("recv write file") {
        Some(Incoming::Data { stream_id: 2, data }) if data.is_empty() => {}
        Some(Incoming::Data { stream_id: 2, data }) => {
            panic!("unexpected data back during write: {} bytes", data.len())
        }
        Some(Incoming::Message(GuestResponse::StreamError { stream_id, message })) => {
            panic!("write file failed on stream {stream_id}: {message}")
        }
        Some(other) => panic!("unexpected write file reply: {other:?}"),
        None => panic!("connection closed during write file"),
    }
}

async fn read_file(
    backend: &FirecrackerBackend,
    id: ComputerId,
    path: &str,
) -> Result<Vec<u8>, String> {
    let mut link = connect(backend, id).await;
    link.send(&GuestRequest::ReadFile {
        stream_id: 2,
        path: path.to_owned(),
    })
    .await
    .expect("send read file");
    let mut contents = Vec::new();
    loop {
        match link.recv().await.expect("recv read file") {
            Some(Incoming::Data { stream_id: 2, data }) => {
                if data.is_empty() {
                    return Ok(contents);
                }
                contents.extend_from_slice(&data);
            }
            Some(Incoming::Message(GuestResponse::StreamError {
                stream_id: 2,
                message,
            })) => return Err(message),
            Some(other) => panic!("unexpected read file reply: {other:?}"),
            None => panic!("connection closed during read file"),
        }
    }
}

fn find_firecracker_pid(api_sock: &Path) -> Option<u32> {
    let needle = api_sock.to_string_lossy();
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if cmdline
            .split(|byte| *byte == 0)
            .any(|arg| arg == needle.as_bytes())
        {
            return Some(pid);
        }
    }
    None
}

fn api_sock(state_dir: &Path, id: ComputerId) -> PathBuf {
    state_dir.join(id.to_string()).join("api.sock")
}

fn snapshot_files(computer_dir: &Path) -> (PathBuf, PathBuf) {
    let record: serde_json::Value = serde_json::from_slice(
        &std::fs::read(computer_dir.join("computer.json")).expect("read computer record"),
    )
    .expect("record is json");
    let vmstate = record["snapshot"]["vmstate_file"]
        .as_str()
        .expect("record names vmstate file");
    let mem = record["snapshot"]["mem_file"]
        .as_str()
        .expect("record names memory file");
    (computer_dir.join(vmstate), computer_dir.join(mem))
}

fn assert_file_mode_0600(path: &Path) {
    let mode = std::fs::metadata(path)
        .expect("snapshot file metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "{} mode is {mode:o}", path.display());
}

fn file_sizes(path: &Path) -> (u64, u64) {
    let metadata = std::fs::metadata(path).expect("snapshot file metadata");
    (metadata.len(), metadata.blocks() * 512)
}

async fn guest_sleep_pid(backend: &FirecrackerBackend, id: ComputerId) -> u32 {
    let mut link = connect(backend, id).await;
    let (stdout, stderr, code) = exec(
        &mut link,
        2,
        &["sh", "-c", "sleep 3600 >/dev/null 2>&1 & echo $!"],
    )
    .await;
    assert_eq!(
        code,
        0,
        "starting sleep failed: {}",
        String::from_utf8_lossy(&stderr)
    );
    String::from_utf8(stdout)
        .expect("sleep pid is utf-8")
        .trim()
        .parse::<u32>()
        .expect("sleep pid is a number")
}

#[tokio::test]
async fn boots_and_runs_a_command_in_the_guest() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );

        let mut link = connect(&backend, id).await;
        let (stdout, stderr, code) =
            exec(&mut link, 2, &["sh", "-c", "echo hello from $(uname -s)"]).await;
        assert_eq!(stdout, b"hello from Linux\n");
        assert_eq!(stderr, b"");
        assert_eq!(code, 0);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn kernel_does_not_wait_for_a_keyboard() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");
        let mut link = connect(&backend, id).await;
        let (stdout, stderr, code) = exec(&mut link, 2, &["dmesg"]).await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stderr));
        let log = String::from_utf8_lossy(&stdout);
        let line = log
            .lines()
            .find(|line| line.contains("Run /init"))
            .expect("kernel logs when it runs init");
        let seconds: f64 = line
            .trim_start_matches('[')
            .split(']')
            .next()
            .expect("timestamp")
            .trim()
            .parse()
            .expect("timestamp in seconds");
        assert!(
            seconds < 0.4,
            "init ran {seconds}s after the kernel started"
        );
        backend.destroy(id).await.expect("destroy");
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn guest_has_a_usable_toolchain() {
    if std::env::var("SF_TEST_FC_TOOLS").as_deref() != Ok("1") {
        return;
    }
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        let mut link = connect(&backend, id).await;
        let checks: [(&[&str], Option<&[u8]>); 4] = [
            (&["git", "--version"], None),
            (&["python3", "--version"], None),
            (&["node", "--version"], None),
            (&["bash", "-c", "echo ok"], Some(b"ok\n")),
        ];
        for (index, (argv, expected_stdout)) in checks.into_iter().enumerate() {
            let stream_id = u32::try_from(index).expect("test index fits in u32") * 2 + 2;
            let (stdout, stderr, code) = exec(&mut link, stream_id, argv).await;
            assert_eq!(
                code,
                0,
                "{argv:?} failed: {}",
                String::from_utf8_lossy(&stderr)
            );
            match expected_stdout {
                Some(expected) => assert_eq!(stdout, expected, "{argv:?} stdout"),
                None => assert!(!stdout.is_empty(), "{argv:?} printed nothing"),
            }
        }
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn guest_kernel_has_fuse() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        let boot_started = Instant::now();
        backend.start(id).await.expect("start");
        let boot_elapsed = boot_started.elapsed();
        eprintln!("fuse kernel boot={boot_elapsed:?}");

        let mut link = connect(&backend, id).await;
        let (_, stderr, code) = exec(&mut link, 2, &["sh", "-c", "test -e /dev/fuse"]).await;
        assert_eq!(
            code,
            0,
            "/dev/fuse missing: {}",
            String::from_utf8_lossy(&stderr)
        );
        let (stdout, stderr, code) = exec(
            &mut link,
            4,
            &["sh", "-c", "grep -w fuse /proc/filesystems"],
        )
        .await;
        assert_eq!(
            code,
            0,
            "fuse filesystem not registered: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(String::from_utf8_lossy(&stdout).trim(), "nodev\tfuse");
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn grows_root_filesystem_to_requested_disk_size() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let base_bytes = std::fs::metadata(&config.rootfs_path)
            .expect("read base rootfs metadata")
            .len();
        let requested_gib = u32::try_from(base_bytes / (1024 * 1024 * 1024) + 1)
            .expect("requested disk size fits in u32");
        let requested_bytes = u64::from(requested_gib) * 1024 * 1024 * 1024;
        let mut request = spec();
        request.resources.disk_gib = requested_gib;

        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, request).await.expect("create");
        backend.start(id).await.expect("start");

        let mut link = connect(&backend, id).await;
        let (stdout, stderr, code) = exec(
            &mut link,
            2,
            &["sh", "-c", "df -k / | awk 'NR==2 {print $2}'"],
        )
        .await;
        assert_eq!(code, 0, "df failed: {}", String::from_utf8_lossy(&stderr));
        let reported_kib: u64 = String::from_utf8(stdout)
            .expect("df output is utf-8")
            .trim()
            .parse()
            .expect("df reports a block count");
        let reported_bytes = reported_kib * 1024;
        assert!(
            reported_bytes * 10 >= requested_bytes * 9,
            "reported root filesystem {reported_bytes} bytes is below 90% of requested {requested_bytes} bytes"
        );
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn file_written_in_one_connection_is_read_in_another() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        let contents = b"written over one connection\n";
        write_file(&backend, id, "/workspace/shared.txt", contents).await;
        let read = read_file(&backend, id, "/workspace/shared.txt")
            .await
            .expect("read file");
        assert_eq!(read, contents);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn pause_rejects_guest_connections_until_resumed() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        backend.stop(id, StopMode::Pause).await.expect("pause");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Paused
        );
        match backend.connect_guest(id).await {
            Err(BackendError::InvalidState(_)) => {}
            Err(other) => panic!("expected invalid state error, got {other:?}"),
            Ok(_) => panic!("expected invalid state error, got a stream"),
        }

        backend.start(id).await.expect("resume");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        let mut link = connect(&backend, id).await;
        let (stdout, _, code) = exec(&mut link, 2, &["sh", "-c", "echo resumed"]).await;
        assert_eq!(stdout, b"resumed\n");
        assert_eq!(code, 0);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn free_page_reporting_returns_freed_guest_pages_to_host() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(REPORTING_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(1024))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        let pid = find_firecracker_pid(&api_sock(&state_dir, id))
            .expect("firecracker process should be running");
        let mut link = connect(&backend, id).await;
        let (_, stderr, code) = exec(
            &mut link,
            2,
            &[
                "sh",
                "-c",
                "dd if=/dev/zero of=/dev/shm/sf-fpr.bin bs=1M count=400 2>/dev/null",
            ],
        )
        .await;
        assert_eq!(
            code,
            0,
            "writing tmpfs file failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let rss_with_file = process_rss_bytes(pid);
        let (_, stderr, code) = exec(
            &mut link,
            4,
            &["sh", "-c", "rm -f /dev/shm/sf-fpr.bin"],
        )
        .await;
        assert_eq!(
            code,
            0,
            "deleting tmpfs file failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        let started = Instant::now();
        let threshold = 250 * MIB;
        let mut rss_after = process_rss_bytes(pid);
        while rss_with_file.saturating_sub(rss_after) < threshold
            && started.elapsed() < Duration::from_secs(60)
        {
            tokio::time::sleep(Duration::from_millis(500)).await;
            rss_after = process_rss_bytes(pid);
        }
        let dropped = rss_with_file.saturating_sub(rss_after);
        eprintln!(
            "free_page_reporting=on rss_with_file={rss_with_file} rss_after={rss_after} dropped={dropped} waited={:?}",
            started.elapsed()
        );
        assert!(
            dropped >= threshold,
            "host RSS dropped only {dropped} bytes in {:?}; with file {rss_with_file}, after {rss_after}",
            started.elapsed()
        );
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn free_page_reporting_off_keeps_freed_pages_resident() {
    let Some(mut harness) = harness() else { return };
    harness.config.free_page_reporting = false;
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(REPORTING_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(1024))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        let pid = find_firecracker_pid(&api_sock(&state_dir, id))
            .expect("firecracker process should be running");
        let mut link = connect(&backend, id).await;
        let (_, stderr, code) = exec(
            &mut link,
            2,
            &[
                "sh",
                "-c",
                "dd if=/dev/zero of=/dev/shm/sf-fpr.bin bs=1M count=400 2>/dev/null",
            ],
        )
        .await;
        assert_eq!(
            code,
            0,
            "writing tmpfs file failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let rss_with_file = process_rss_bytes(pid);
        let (_, stderr, code) = exec(
            &mut link,
            4,
            &["sh", "-c", "rm -f /dev/shm/sf-fpr.bin"],
        )
        .await;
        assert_eq!(
            code,
            0,
            "deleting tmpfs file failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        tokio::time::sleep(Duration::from_secs(60)).await;
        let rss_after = process_rss_bytes(pid);
        eprintln!(
            "free_page_reporting=off rss_with_file={rss_with_file} rss_after={rss_after} difference={}",
            rss_after.abs_diff(rss_with_file)
        );
        assert!(
            rss_after.abs_diff(rss_with_file) <= 100 * MIB,
            "host RSS changed by {} bytes with reporting off; with file {rss_with_file}, after {rss_after}",
            rss_after.abs_diff(rss_with_file)
        );
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn balloon_free_page_reporting_defaults_on_and_is_absent_when_off() {
    let Some(harness) = harness() else { return };
    assert!(harness.config.free_page_reporting);
    let base_config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(REPORTING_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(base_config.clone()).expect("create backend");
        let on_id = ComputerId::new();
        backend.create(on_id, spec()).await.expect("create");
        backend.start(on_id).await.expect("start");
        let api = FirecrackerApi::new(api_sock(&state_dir, on_id));
        assert_eq!(
            api.get_balloon().await.expect("balloon device present"),
            Balloon {
                amount_mib: 0,
                deflate_on_oom: false,
                free_page_reporting: true,
            }
        );
        backend.destroy(on_id).await.expect("destroy on computer");

        let mut off_config = base_config;
        off_config.free_page_reporting = false;
        let backend = FirecrackerBackend::new(off_config).expect("create off backend");
        let off_id = ComputerId::new();
        backend.create(off_id, spec()).await.expect("create");
        backend.start(off_id).await.expect("start");
        let api = FirecrackerApi::new(api_sock(&state_dir, off_id));
        match api.get_balloon().await {
            Err(ApiError::Api { status, .. }) => assert_eq!(status, 400),
            other => panic!("expected no balloon device, got {other:?}"),
        }
        backend.destroy(off_id).await.expect("destroy off computer");
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn suspend_and_resume_with_free_page_reporting_keeps_guest_working() {
    let Some(mut harness) = harness() else { return };
    harness.config.free_page_reporting = true;
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(256))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        backend.stop(id, StopMode::Suspend).await.expect("suspend");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Suspended
        );
        backend.start(id).await.expect("resume");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        let mut link = connect(&backend, id).await;
        let (stdout, stderr, code) = exec(&mut link, 2, &["sh", "-c", "echo resumed"]).await;
        assert_eq!(
            code,
            0,
            "exec after resume failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(stdout, b"resumed\n");
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn suspended_computer_resumes_with_other_free_page_reporting_setting() {
    let Some(harness) = harness() else { return };
    let base_config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        for (boot_flag, resume_flag) in [(false, true), (true, false)] {
            let mut boot_config = base_config.clone();
            boot_config.free_page_reporting = boot_flag;
            let id = ComputerId::new();
            let backend = FirecrackerBackend::new(boot_config).expect("create boot backend");
            backend
                .create(id, spec_with_memory(256))
                .await
                .expect("create");
            backend.start(id).await.expect("start");
            backend.stop(id, StopMode::Suspend).await.expect("suspend");
            backend.detach().await;
            drop(backend);

            let mut resume_config = base_config.clone();
            resume_config.free_page_reporting = resume_flag;
            let resumed = FirecrackerBackend::new(resume_config).expect("create resume backend");
            assert_eq!(
                resumed.state(id).await.expect("state"),
                ComputerState::Suspended
            );
            resumed.start(id).await.expect("resume");
            assert_eq!(
                resumed.state(id).await.expect("state"),
                ComputerState::Running
            );
            let api = FirecrackerApi::new(api_sock(&state_dir, id));
            if boot_flag {
                assert_eq!(
                    api.get_balloon().await.expect("restored balloon device"),
                    Balloon {
                        amount_mib: 0,
                        deflate_on_oom: false,
                        free_page_reporting: true,
                    }
                );
            } else {
                match api.get_balloon().await {
                    Err(ApiError::Api { status, .. }) => assert_eq!(status, 400),
                    other => panic!("expected no balloon device after resume, got {other:?}"),
                }
            }
            let mut link = connect(&resumed, id).await;
            let (stdout, stderr, code) = exec(&mut link, 2, &["sh", "-c", "echo resumed"]).await;
            assert_eq!(
                code,
                0,
                "exec after resume failed: {}",
                String::from_utf8_lossy(&stderr)
            );
            assert_eq!(stdout, b"resumed\n");
            drop(link);
            resumed.destroy(id).await.expect("destroy");
            resumed.detach().await;
            drop(resumed);
        }
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn shutdown_stops_process_and_keeps_disk() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        let contents = b"survived a clean shutdown\n";
        write_file(&backend, id, "/workspace/persist.txt", contents).await;
        let mut link = connect(&backend, id).await;
        let (_, _, code) = exec(&mut link, 2, &["sync"]).await;
        assert_eq!(code, 0);
        let sock = api_sock(&state_dir, id);
        assert!(
            find_firecracker_pid(&sock).is_some(),
            "firecracker process should be running"
        );

        let stopping = Instant::now();
        backend
            .stop(id, StopMode::Shutdown)
            .await
            .expect("shutdown");
        let stopped_in = stopping.elapsed();
        assert!(
            stopped_in < Duration::from_secs(3),
            "guest ignored ctrl-alt-del: shutdown took {stopped_in:?}"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Stopped
        );
        assert!(
            find_firecracker_pid(&sock).is_none(),
            "firecracker process should be gone after shutdown"
        );

        backend.start(id).await.expect("start again");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        let read = read_file(&backend, id, "/workspace/persist.txt")
            .await
            .expect("read persisted file");
        assert_eq!(read, contents);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn kill_then_destroy_removes_state_and_unknown_destroy_succeeds() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        backend.stop(id, StopMode::Kill).await.expect("kill");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Stopped
        );
        assert!(find_firecracker_pid(&api_sock(&state_dir, id)).is_none());
        let computer_dir = state_dir.join(id.to_string());
        assert!(computer_dir.exists(), "disk should remain after kill");

        backend.destroy(id).await.expect("destroy");
        assert!(!computer_dir.exists(), "destroy removes the directory");
        assert!(matches!(
            backend.state(id).await,
            Err(BackendError::NotFound)
        ));

        backend
            .destroy(ComputerId::new())
            .await
            .expect("destroy unknown id");
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn external_kill_reports_failed_state_and_event() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        let mut events = backend.events();
        let pid = find_firecracker_pid(&api_sock(&state_dir, id))
            .expect("firecracker process should be running");
        let status = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -9 failed with {status}");

        let event = tokio::time::timeout(Duration::from_secs(10), events.next())
            .await
            .expect("event timed out")
            .expect("event stream ended");
        let expected = ComputerState::Crashed {
            reason: "firecracker exited unexpectedly".to_owned(),
        };
        assert_eq!(
            event,
            BackendEvent::StateChanged {
                id,
                state: expected.clone(),
            }
        );
        assert_eq!(backend.state(id).await.expect("state"), expected);
        assert!(
            state_dir.join(id.to_string()).join("disk.ext4").exists(),
            "crashed computer should keep its disk"
        );
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn new_backend_removes_leftover_without_record_and_reports_it() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config.clone()).expect("create first backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");
        let sock = api_sock(&state_dir, id);
        find_firecracker_pid(&sock).expect("firecracker process should be running");
        backend.detach().await;
        drop(backend);
        std::fs::remove_file(state_dir.join(id.to_string()).join("computer.json"))
            .expect("remove computer record");
        assert!(find_firecracker_pid(&sock).is_some());

        let second = FirecrackerBackend::new(config).expect("create second backend");
        assert!(
            find_firecracker_pid(&sock).is_none(),
            "leftover firecracker process should be killed"
        );
        assert!(
            !state_dir.join(id.to_string()).exists(),
            "leftover computer directory should be removed"
        );
        assert_eq!(second.take_recovered(), vec![id]);
        assert!(second.take_recovered().is_empty());
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn new_backend_adopts_live_vm_after_detach() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config.clone()).expect("create first backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        let mut link = connect(&backend, id).await;
        link.send(&GuestRequest::Exec {
            stream_id: 2,
            argv: vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "echo $$; exec sleep 3600".to_owned(),
            ],
            env: BTreeMap::new(),
            cwd: None,
            pty: None,
        })
        .await
        .expect("send exec");
        let mut output = Vec::new();
        let sleep_pid = loop {
            match link.recv().await.expect("recv exec") {
                Some(Incoming::Data { stream_id: 2, data }) => {
                    output.extend_from_slice(&data);
                    if let Some(newline) = output.iter().position(|byte| *byte == b'\n') {
                        let text = String::from_utf8_lossy(&output[..newline]);
                        break text.trim().parse::<u32>().expect("sleep pid");
                    }
                }
                Some(other) => panic!("unexpected exec reply: {other:?}"),
                None => panic!("connection closed before sleep pid arrived"),
            }
        };

        backend.detach().await;
        drop(backend);

        let new_backend = FirecrackerBackend::new(config).expect("create second backend");
        assert!(new_backend.take_recovered().is_empty());
        assert_eq!(
            new_backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        let mut new_link = connect(&new_backend, id).await;
        let check = format!("kill -0 {sleep_pid}");
        let (_, stderr, code) = exec(&mut new_link, 4, &["sh", "-c", &check]).await;
        assert_eq!(
            code,
            0,
            "sleep process {sleep_pid} is not alive: {}",
            String::from_utf8_lossy(&stderr)
        );

        let mut dials = new_backend.guest_dials();
        new_link
            .send(&GuestRequest::TcpConnect {
                stream_id: 6,
                port: 7080,
            })
            .await
            .expect("send tcp connect");
        let dial = tokio::time::timeout(Duration::from_secs(10), dials.next())
            .await
            .expect("guest dial timed out")
            .expect("guest dial stream ended");
        assert_eq!(dial.computer, id);
        assert_eq!(dial.port, GATEWAY_VSOCK_PORT);
        drop(dial);

        let mut events = new_backend.events();
        let sock = api_sock(&state_dir, id);
        let firecracker_pid =
            find_firecracker_pid(&sock).expect("adopted firecracker process should be running");
        let status = std::process::Command::new("kill")
            .arg("-9")
            .arg(firecracker_pid.to_string())
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -9 failed with {status}");
        let event = tokio::time::timeout(Duration::from_secs(10), events.next())
            .await
            .expect("event timed out")
            .expect("event stream ended");
        let expected = ComputerState::Crashed {
            reason: "firecracker exited unexpectedly".to_owned(),
        };
        assert_eq!(
            event,
            BackendEvent::StateChanged {
                id,
                state: expected.clone(),
            }
        );
        assert_eq!(new_backend.state(id).await.expect("state"), expected);
        assert!(
            state_dir.join(id.to_string()).join("disk.ext4").exists(),
            "crashed adopted computer should keep its disk"
        );
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn shutdown_kills_all_running_vms() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let first = ComputerId::new();
        let second = ComputerId::new();
        backend.create(first, spec()).await.expect("create first");
        backend.create(second, spec()).await.expect("create second");
        backend.start(first).await.expect("start first");
        backend.start(second).await.expect("start second");
        let first_sock = api_sock(&state_dir, first);
        let second_sock = api_sock(&state_dir, second);
        assert!(find_firecracker_pid(&first_sock).is_some());
        assert!(find_firecracker_pid(&second_sock).is_some());

        backend.shutdown().await;
        assert!(
            find_firecracker_pid(&first_sock).is_none(),
            "first firecracker process should be killed"
        );
        assert!(
            find_firecracker_pid(&second_sock).is_none(),
            "second firecracker process should be killed"
        );
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn two_computers_do_not_share_files() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let first = ComputerId::new();
        let second = ComputerId::new();
        backend.create(first, spec()).await.expect("create first");
        backend.create(second, spec()).await.expect("create second");
        let (first_start, second_start) = tokio::join!(backend.start(first), backend.start(second));
        first_start.expect("start first");
        second_start.expect("start second");
        assert_eq!(
            backend.state(first).await.expect("first state"),
            ComputerState::Running
        );
        assert_eq!(
            backend.state(second).await.expect("second state"),
            ComputerState::Running
        );

        write_file(&backend, first, "/workspace/from-first.txt", b"first\n").await;
        write_file(&backend, second, "/workspace/from-second.txt", b"second\n").await;

        assert_eq!(
            read_file(&backend, first, "/workspace/from-first.txt")
                .await
                .expect("read first file"),
            b"first\n"
        );
        assert_eq!(
            read_file(&backend, second, "/workspace/from-second.txt")
                .await
                .expect("read second file"),
            b"second\n"
        );
        assert!(
            read_file(&backend, second, "/workspace/from-first.txt")
                .await
                .is_err(),
            "second computer should not see the first computer's file"
        );
        assert!(
            read_file(&backend, first, "/workspace/from-second.txt")
                .await
                .is_err(),
            "first computer should not see the second computer's file"
        );
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn unsupported_operations_and_duplicate_create_are_rejected() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(256))
            .await
            .expect("create");

        let duplicate = backend
            .create(id, spec_with_memory(256))
            .await
            .expect_err("duplicate");
        assert!(
            matches!(duplicate, BackendError::InvalidState(_)),
            "expected invalid state, got {duplicate:?}"
        );

        let snapshot = backend
            .snapshot(id, SnapshotId::new(), false)
            .await
            .expect_err("snapshot unsupported");
        match snapshot {
            BackendError::Unsupported(message) => assert_eq!(message, "snapshot"),
            other => panic!("expected unsupported snapshot, got {other:?}"),
        }
        backend
            .delete_snapshot(SnapshotId::new())
            .await
            .expect("delete snapshot succeeds");

        let suspend = backend
            .stop(id, StopMode::Suspend)
            .await
            .expect_err("suspend from stopped is invalid");
        match suspend {
            BackendError::InvalidState(_) => {}
            other => panic!("expected invalid state for suspend, got {other:?}"),
        }

        let mut snapshot_spec = spec_with_memory(256);
        snapshot_spec.boot = BootSource::Snapshot {
            id: SnapshotId::new(),
        };
        let snapshot_create = backend
            .create(ComputerId::new(), snapshot_spec)
            .await
            .expect_err("snapshot boot unsupported");
        match snapshot_create {
            BackendError::Unsupported(message) => assert_eq!(message, "boot from snapshot"),
            other => panic!("expected unsupported boot from snapshot, got {other:?}"),
        }
    })
    .await
    .expect("test timed out");
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn oci_spec(reference: &str, digest: &str) -> ComputerSpec {
    let mut request = spec_with_memory(256);
    request.boot = BootSource::Oci {
        reference: reference.to_owned(),
        digest: digest.to_owned(),
    };
    request.resources = Resources {
        vcpus: 1,
        memory_mib: 512,
        disk_gib: 2,
    };
    request
}

fn oci_harness() -> Option<(Harness, FirecrackerBackend, PathBuf)> {
    let harness = harness()?;
    let guest_bin = harness.config.rootfs_path.parent()?.join("sf-guest");
    assert!(
        guest_bin.is_file(),
        "missing static guest binary at {}",
        guest_bin.display()
    );
    std::fs::create_dir_all(&harness.state.path).expect("create test state dir");
    let crane = find_program("crane").expect("crane should be on PATH");
    let counter = harness.state.path.join("crane-calls");
    let wrapper = harness.state.path.join("crane-wrapper.sh");
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> '{}'\nexec '{}' \"$@\"\n",
        counter.display(),
        crane.display()
    );
    std::fs::write(&wrapper, script).expect("write crane wrapper");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
            .expect("make crane wrapper executable");
    }
    let tools = ImageTools {
        guest_bin: Some(guest_bin),
        crane_bin: Some(wrapper),
        mke2fs_bin: None,
    };
    let backend =
        FirecrackerBackend::new_with_oci(harness.config.clone(), tools).expect("create backend");
    Some((harness, backend, counter))
}

fn crane_calls(counter: &Path) -> Vec<String> {
    std::fs::read_to_string(counter)
        .unwrap_or_default()
        .lines()
        .map(ToOwned::to_owned)
        .collect()
}

fn cached_digest(state_dir: &Path) -> String {
    let images = state_dir.join("images");
    for entry in std::fs::read_dir(&images).expect("read images cache") {
        let entry = entry.expect("read cache entry");
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(digest) = name.strip_suffix(".ext4") {
            return digest.to_owned();
        }
    }
    panic!("no cached ext4 image in {}", images.display());
}

fn cached_image_bytes(state_dir: &Path, digest: &str) -> u64 {
    std::fs::metadata(state_dir.join("images").join(format!("{digest}.ext4")))
        .expect("cached image metadata")
        .len()
}

#[tokio::test]
async fn boots_ubuntu_from_oci_image_and_reuses_cache() {
    if std::env::var("SF_TEST_FC_OCI").as_deref() != Ok("1") {
        return;
    }
    let Some((harness, backend, counter)) = oci_harness() else {
        return;
    };
    let state_dir = harness.state.path.clone();
    tokio::time::timeout(OCI_TIMEOUT, async move {
        let id = ComputerId::new();
        let create_started = Instant::now();
        backend
            .create(id, oci_spec("docker.io/library/ubuntu:24.04", ""))
            .await
            .expect("create ubuntu");
        let create_elapsed = create_started.elapsed();
        let boot_started = Instant::now();
        backend.start(id).await.expect("start ubuntu");
        let boot_elapsed = boot_started.elapsed();
        let mut link = connect(&backend, id).await;
        let (stdout, stderr, code) = exec(&mut link, 2, &["cat", "/etc/os-release"]).await;
        assert_eq!(
            code,
            0,
            "cat os-release failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(
            String::from_utf8_lossy(&stdout).contains("Ubuntu"),
            "unexpected os-release: {}",
            String::from_utf8_lossy(&stdout)
        );
        let (stdout, _, code) = exec(&mut link, 4, &["id", "-u"]).await;
        assert_eq!(code, 0);
        assert_eq!(stdout, b"0\n");
        let (stdout, _, code) =
            exec(&mut link, 6, &["stat", "-c", "%U %a", "/usr/bin/passwd"]).await;
        assert_eq!(code, 0);
        assert_eq!(
            String::from_utf8_lossy(&stdout).trim(),
            "root 4755",
            "stat output: {}",
            String::from_utf8_lossy(&stdout)
        );
        let (stdout, _, code) = exec(&mut link, 8, &["sh", "-c", "echo $PATH"]).await;
        assert_eq!(code, 0);
        let path = String::from_utf8_lossy(&stdout);
        assert!(
            path.contains("/usr/local/bin"),
            "image PATH not applied: {path}"
        );

        let first_calls = crane_calls(&counter);
        let exports = first_calls
            .iter()
            .filter(|call| call.starts_with("export "))
            .count();
        assert_eq!(exports, 1, "expected one pull, calls: {first_calls:?}");
        let digest = cached_digest(&state_dir);
        let size = cached_image_bytes(&state_dir, &digest);
        eprintln!(
            "ubuntu: create={create_elapsed:?} boot={boot_elapsed:?} cached_ext4_bytes={size}"
        );

        let second = ComputerId::new();
        let second_create_started = Instant::now();
        backend
            .create(second, oci_spec("docker.io/library/ubuntu:24.04", &digest))
            .await
            .expect("create second ubuntu");
        let second_create_elapsed = second_create_started.elapsed();
        let second_boot_started = Instant::now();
        backend.start(second).await.expect("start second ubuntu");
        let second_boot_elapsed = second_boot_started.elapsed();
        let second_calls = crane_calls(&counter);
        assert_eq!(
            second_calls, first_calls,
            "second boot should not pull or resolve again"
        );
        eprintln!("ubuntu cached: create={second_create_elapsed:?} boot={second_boot_elapsed:?}");
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn boots_python_slim_from_oci_image() {
    if std::env::var("SF_TEST_FC_OCI").as_deref() != Ok("1") {
        return;
    }
    let Some((harness, backend, counter)) = oci_harness() else {
        return;
    };
    let state_dir = harness.state.path.clone();
    tokio::time::timeout(OCI_TIMEOUT, async move {
        let id = ComputerId::new();
        let create_started = Instant::now();
        backend
            .create(id, oci_spec("docker.io/library/python:3.12-slim", ""))
            .await
            .expect("create python");
        let create_elapsed = create_started.elapsed();
        let boot_started = Instant::now();
        backend.start(id).await.expect("start python");
        let boot_elapsed = boot_started.elapsed();
        let mut link = connect(&backend, id).await;
        let (stdout, _, code) = exec(&mut link, 2, &["cat", "/etc/os-release"]).await;
        assert_eq!(code, 0);
        assert!(
            String::from_utf8_lossy(&stdout).contains("Debian"),
            "unexpected os-release: {}",
            String::from_utf8_lossy(&stdout)
        );
        let (stdout, _, code) = exec(&mut link, 4, &["id", "-u"]).await;
        assert_eq!(code, 0);
        assert_eq!(stdout, b"0\n");
        let (stdout, _, code) =
            exec(&mut link, 6, &["stat", "-c", "%U %a", "/usr/bin/passwd"]).await;
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8_lossy(&stdout).trim(), "root 4755");
        let (stdout, stderr, code) = exec(&mut link, 8, &["python3", "--version"]).await;
        assert_eq!(
            code,
            0,
            "python3 failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(
            String::from_utf8_lossy(&stdout).contains("Python 3.12"),
            "unexpected python version: {}",
            String::from_utf8_lossy(&stdout)
        );
        let (stdout, _, code) = exec(&mut link, 10, &["sh", "-c", "echo $PATH"]).await;
        assert_eq!(code, 0);
        assert!(
            String::from_utf8_lossy(&stdout).contains("/usr/local/bin"),
            "image PATH not applied: {}",
            String::from_utf8_lossy(&stdout)
        );
        let digest = cached_digest(&state_dir);
        let size = cached_image_bytes(&state_dir, &digest);
        eprintln!(
            "python: create={create_elapsed:?} boot={boot_elapsed:?} cached_ext4_bytes={size}"
        );
        let calls = crane_calls(&counter);
        let second = ComputerId::new();
        let second_create_started = Instant::now();
        backend
            .create(
                second,
                oci_spec("docker.io/library/python:3.12-slim", &digest),
            )
            .await
            .expect("create second python");
        let second_create_elapsed = second_create_started.elapsed();
        let second_boot_started = Instant::now();
        backend.start(second).await.expect("start second python");
        let second_boot_elapsed = second_boot_started.elapsed();
        assert_eq!(crane_calls(&counter), calls);
        eprintln!("python cached: create={second_create_elapsed:?} boot={second_boot_elapsed:?}");
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn boots_image_with_non_root_user() {
    if std::env::var("SF_TEST_FC_OCI").as_deref() != Ok("1") {
        return;
    }
    let Some((harness, backend, _counter)) = oci_harness() else {
        return;
    };
    let state_dir = harness.state.path.clone();
    tokio::time::timeout(OCI_TIMEOUT, async move {
        let id = ComputerId::new();
        backend
            .create(id, oci_spec("docker.io/curlimages/curl:8.11.1", ""))
            .await
            .expect("create curl");
        backend.start(id).await.expect("start curl");
        let mut link = connect(&backend, id).await;
        let (stdout, _, code) = exec(&mut link, 2, &["id", "-u"]).await;
        assert_eq!(code, 0);
        assert_eq!(stdout, b"100\n");
        let (stdout, _, code) = exec(&mut link, 4, &["pwd"]).await;
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8_lossy(&stdout).trim(), "/home/curl_user");
        let digest = cached_digest(&state_dir);
        let size = cached_image_bytes(&state_dir, &digest);
        eprintln!("curl: cached_ext4_bytes={size}");
    })
    .await
    .expect("test timed out");
}

async fn manifest_binary(link: &mut Link) -> String {
    let (stdout, stderr, code) = exec(link, 2, &["cat", "/nix/agent.json"]).await;
    assert_eq!(
        code,
        0,
        "reading manifest failed: {}",
        String::from_utf8_lossy(&stderr)
    );
    let manifest: serde_json::Value = serde_json::from_slice(&stdout).expect("manifest is json");
    manifest["path"]
        .as_str()
        .expect("manifest names path")
        .to_owned()
}

async fn assert_agent_starts_session(
    link: &mut Link,
    session_id: sf_core::ids::SessionId,
    cwd: &str,
) {
    link.send(&GuestRequest::SessionStart {
        session_id,
        agent: "opencode".into(),
        model: "test/model".into(),
        gateway_url: "http://127.0.0.1:1".into(),
        gateway_token: "test-token".into(),
        goal_file_token: None,
        gateway_api: sf_proto::GatewayApi::default(),
        cwd: cwd.into(),
        instructions: "always verify changes before finishing.".into(),
        goal_tools: false,
        memory_tools: false,
        resume: false,
        next_local_seq: 0,
    })
    .await
    .expect("send session start");
    loop {
        match link.recv().await.expect("recv session start") {
            Some(Incoming::Message(GuestResponse::SessionEvents {
                session_id: id,
                events,
                ..
            })) if id == session_id => {
                if events.iter().any(|event| {
                    matches!(
                        event.body,
                        sf_core::session::EventBody::SessionStarted { .. }
                    )
                }) {
                    return;
                }
            }
            Some(Incoming::Message(GuestResponse::SessionError {
                session_id: id,
                message,
            })) if id == session_id => panic!("session failed: {message}"),
            Some(Incoming::Data { .. }) | Some(Incoming::Message(_)) => {}
            None => panic!("guest closed before session started"),
        }
    }
}

#[tokio::test]
async fn development_image_starts_agent_from_the_agent_image() {
    let Some(harness) = harness() else { return };
    let Some(_agent_image) = harness.config.agent_image_path.clone() else {
        return;
    };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(AGENT_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");
        let mut link = connect(&backend, id).await;
        let binary = manifest_binary(&mut link).await;
        let (stdout, stderr, code) = exec(&mut link, 4, &[&binary, "--version"]).await;
        assert_eq!(
            code,
            0,
            "agent --version failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(
            String::from_utf8_lossy(&stdout).contains("opencode"),
            "unexpected version output: {}",
            String::from_utf8_lossy(&stdout)
        );
        assert_agent_starts_session(&mut link, sf_core::ids::SessionId::new(), "/workspace").await;
        drop(link);
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn python_image_has_the_agent_binary_and_initializes_acp() {
    if std::env::var("SF_TEST_FC_OCI").as_deref() != Ok("1") {
        return;
    }
    let Some((harness, backend, _counter)) = oci_harness() else {
        return;
    };
    assert!(
        harness.config.agent_image_path.is_some(),
        "agent.ext4 is required for the python image test"
    );
    tokio::time::timeout(OCI_TIMEOUT, async move {
        let id = ComputerId::new();
        backend
            .create(id, oci_spec("docker.io/library/python:3.12-slim", ""))
            .await
            .expect("create python");
        backend.start(id).await.expect("start python");
        let mut link = connect(&backend, id).await;
        let binary = manifest_binary(&mut link).await;
        let (stdout, stderr, code) = exec(&mut link, 4, &[&binary, "--version"]).await;
        assert_eq!(
            code,
            0,
            "agent --version failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert!(
            String::from_utf8_lossy(&stdout).contains("opencode"),
            "unexpected version output: {}",
            String::from_utf8_lossy(&stdout)
        );
        assert_agent_starts_session(&mut link, sf_core::ids::SessionId::new(), "/workspace").await;
        drop(link);
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn oci_pull_failure_marks_computer_failed() {
    if std::env::var("SF_TEST_FC_OCI").as_deref() != Ok("1") {
        return;
    }
    let Some((_harness, backend, _counter)) = oci_harness() else {
        return;
    };
    tokio::time::timeout(OCI_TIMEOUT, async move {
        let id = ComputerId::new();
        let reference = "docker.io/library/sf-missing-image-for-test:latest";
        backend
            .create(id, oci_spec(reference, ""))
            .await
            .expect_err("missing image should fail");
        match backend.state(id).await.expect("state") {
            ComputerState::Failed { reason } => {
                assert!(
                    reason.contains("sf-missing-image-for-test"),
                    "failure reason should name the image: {reason}"
                );
            }
            other => panic!("expected failed state, got {other:?}"),
        }
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn crashed_vm_keeps_disk_and_boots_again() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");
        let contents = b"survived a crash\n";
        let mut link = connect(&backend, id).await;
        let (_, stderr, code) = exec(
            &mut link,
            2,
            &[
                "sh",
                "-c",
                "printf 'survived a crash\\n' > /workspace/crash.txt",
            ],
        )
        .await;
        assert_eq!(
            code,
            0,
            "writing failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        let (_, stderr, code) = exec(&mut link, 4, &["sync"]).await;
        assert_eq!(code, 0, "sync failed: {}", String::from_utf8_lossy(&stderr));
        drop(link);

        let mut events = backend.events();
        let sock = api_sock(&state_dir, id);
        let pid = find_firecracker_pid(&sock).expect("firecracker process should be running");
        let status = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -9 failed with {status}");

        let event = tokio::time::timeout(Duration::from_secs(10), events.next())
            .await
            .expect("event timed out")
            .expect("event stream ended");
        let expected = ComputerState::Crashed {
            reason: "firecracker exited unexpectedly".to_owned(),
        };
        assert_eq!(
            event,
            BackendEvent::StateChanged {
                id,
                state: expected.clone(),
            }
        );
        assert_eq!(backend.state(id).await.expect("state"), expected);

        let computer_dir = state_dir.join(id.to_string());
        assert!(computer_dir.join("disk.ext4").exists(), "disk was removed");
        let record: serde_json::Value = serde_json::from_slice(
            &std::fs::read(computer_dir.join("computer.json")).expect("read computer record"),
        )
        .expect("record is json");
        assert_eq!(record["state"], "crashed");

        backend.start(id).await.expect("start crashed computer");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        let read = read_file(&backend, id, "/workspace/crash.txt")
            .await
            .expect("read file after restart");
        assert_eq!(read, contents);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn crashed_vm_after_backend_restart_reports_crashed_and_boots_again() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config.clone()).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");
        let contents = b"survived a backend restart\n";
        let mut link = connect(&backend, id).await;
        let (_, stderr, code) = exec(
            &mut link,
            2,
            &[
                "sh",
                "-c",
                "printf 'survived a backend restart\\n' > /workspace/restart.txt",
            ],
        )
        .await;
        assert_eq!(
            code,
            0,
            "writing failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        let (_, stderr, code) = exec(&mut link, 4, &["sync"]).await;
        assert_eq!(code, 0, "sync failed: {}", String::from_utf8_lossy(&stderr));
        drop(link);

        backend.detach().await;
        drop(backend);
        let sock = api_sock(&state_dir, id);
        let pid = find_firecracker_pid(&sock).expect("firecracker process should be running");
        let status = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -9 failed with {status}");
        let gone = Instant::now() + Duration::from_secs(10);
        while std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| !stat.contains(") Z "))
        {
            assert!(Instant::now() < gone, "firecracker {pid} did not exit");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let second = FirecrackerBackend::new(config).expect("create second backend");
        assert!(second.take_recovered().is_empty());
        match second.state(id).await.expect("state") {
            ComputerState::Crashed { reason } => {
                assert_eq!(reason, "firecracker process is not running");
            }
            other => panic!("expected crashed state, got {other:?}"),
        }
        let computer_dir = state_dir.join(id.to_string());
        assert!(computer_dir.join("disk.ext4").exists(), "disk was removed");

        second.start(id).await.expect("start crashed computer");
        assert_eq!(
            second.state(id).await.expect("state"),
            ComputerState::Running
        );
        let read = read_file(&second, id, "/workspace/restart.txt")
            .await
            .expect("read file after restart");
        assert_eq!(read, contents);

        let mut events = second.events();
        let pid = find_firecracker_pid(&sock).expect("firecracker process should be running");
        let status = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -9 failed with {status}");
        let event = tokio::time::timeout(Duration::from_secs(10), events.next())
            .await
            .expect("event timed out")
            .expect("event stream ended");
        let expected = ComputerState::Crashed {
            reason: "firecracker exited unexpectedly".to_owned(),
        };
        assert_eq!(
            event,
            BackendEvent::StateChanged {
                id,
                state: expected,
            }
        );
        second.destroy(id).await.expect("destroy crashed computer");
        assert!(
            !computer_dir.exists(),
            "destroy should remove the directory"
        );
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn suspend_and_resume_keep_processes_and_memory() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec_with_memory(256)).await.expect("create");
        backend.start(id).await.expect("start");
        let sleep_pid = guest_sleep_pid(&backend, id).await;
        let contents = b"kept across suspend\n";
        write_file(&backend, id, "/tmp/sf-suspend-memory.txt", contents).await;
        assert_eq!(
            read_file(&backend, id, "/tmp/sf-suspend-memory.txt")
                .await
                .expect("read temp file before suspend"),
            contents
        );

        let suspend_started = Instant::now();
        backend
            .stop(id, StopMode::Suspend)
            .await
            .expect("suspend");
        let suspend_elapsed = suspend_started.elapsed();
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Suspended
        );
        let sock = api_sock(&state_dir, id);
        assert!(
            find_firecracker_pid(&sock).is_none(),
            "firecracker process should be gone after suspend"
        );
        let computer_dir = state_dir.join(id.to_string());
        let (vmstate, mem) = snapshot_files(&computer_dir);
        assert!(vmstate.exists(), "vmstate file missing at {}", vmstate.display());
        assert!(mem.exists(), "memory file missing at {}", mem.display());
        assert_file_mode_0600(&vmstate);
        assert_file_mode_0600(&mem);
        let (vmstate_apparent, vmstate_allocated) = file_sizes(&vmstate);
        let (mem_apparent, mem_allocated) = file_sizes(&mem);

        let resume_started = Instant::now();
        backend.start(id).await.expect("resume");
        let resume_backend_elapsed = resume_started.elapsed();
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        let mut link = connect(&backend, id).await;
        let resume_guest_link_elapsed = resume_started.elapsed();
        let check = format!("kill -0 {sleep_pid}");
        let (_, stderr, code) = exec(&mut link, 2, &["sh", "-c", &check]).await;
        assert_eq!(
            code,
            0,
            "sleep process {sleep_pid} is not alive after resume: {}",
            String::from_utf8_lossy(&stderr)
        );
        let (stdout, stderr, code) = exec(&mut link, 4, &["sh", "-c", "echo resumed"]).await;
        assert_eq!(
            code,
            0,
            "exec after resume failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(stdout, b"resumed\n");
        assert_eq!(
            read_file(&backend, id, "/tmp/sf-suspend-memory.txt")
                .await
                .expect("read temp file after resume"),
            contents
        );
        eprintln!(
            "suspend={suspend_elapsed:?} resume={resume_guest_link_elapsed:?} resume_backend={resume_backend_elapsed:?} mem_apparent={mem_apparent} mem_allocated={mem_allocated} vmstate_apparent={vmstate_apparent} vmstate_allocated={vmstate_allocated}"
        );
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn suspended_memory_file_is_sparse_and_resumes_with_process_and_tmp_file() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(1024))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        let sleep_pid = guest_sleep_pid(&backend, id).await;
        let contents = b"kept in a sparse suspend\n";
        write_file(&backend, id, "/tmp/sf-sparse-suspend.txt", contents).await;

        backend
            .stop(id, StopMode::Suspend)
            .await
            .expect("first suspend");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Suspended
        );
        let computer_dir = state_dir.join(id.to_string());
        let (_, first_mem) = snapshot_files(&computer_dir);
        let (first_apparent, first_allocated) = file_sizes(&first_mem);
        assert_eq!(first_apparent, 1024 * MIB);
        assert!(
            first_allocated < first_apparent / 2,
            "first memory file allocated {first_allocated} of {first_apparent} bytes"
        );

        backend.start(id).await.expect("first resume");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        let mut link = connect(&backend, id).await;
        let check = format!("kill -0 {sleep_pid}");
        let (_, stderr, code) = exec(&mut link, 2, &["sh", "-c", &check]).await;
        assert_eq!(
            code,
            0,
            "sleep process {sleep_pid} is not alive after first resume: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(
            read_file(&backend, id, "/tmp/sf-sparse-suspend.txt")
                .await
                .expect("read temp file after first resume"),
            contents
        );
        drop(link);

        backend
            .stop(id, StopMode::Suspend)
            .await
            .expect("second suspend");
        assert!(
            !first_mem.exists(),
            "first memory file should be removed after the second suspend"
        );
        let (second_vmstate, second_mem) = snapshot_files(&computer_dir);
        assert!(
            second_vmstate.exists(),
            "second vmstate file missing at {}",
            second_vmstate.display()
        );
        assert!(
            second_mem.exists(),
            "second memory file missing at {}",
            second_mem.display()
        );
        let (second_apparent, second_allocated) = file_sizes(&second_mem);
        assert_eq!(second_apparent, 1024 * MIB);
        assert!(
            second_allocated < second_apparent / 2,
            "second memory file allocated {second_allocated} of {second_apparent} bytes"
        );

        backend.start(id).await.expect("second resume");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        let mut link = connect(&backend, id).await;
        let (_, stderr, code) = exec(&mut link, 2, &["sh", "-c", &check]).await;
        assert_eq!(
            code,
            0,
            "sleep process {sleep_pid} is not alive after second resume: {}",
            String::from_utf8_lossy(&stderr)
        );
        let (stdout, stderr, code) = exec(&mut link, 2, &["sh", "-c", "echo twice"]).await;
        assert_eq!(
            code,
            0,
            "exec after second resume failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(stdout, b"twice\n");
        assert_eq!(
            read_file(&backend, id, "/tmp/sf-sparse-suspend.txt")
                .await
                .expect("read temp file after second resume"),
            contents
        );
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn clock_after_suspend_is_within_one_second_of_host() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(CLOCK_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend.create(id, spec_with_memory(256)).await.expect("create");
        backend.start(id).await.expect("start");

        let suspend_started = Instant::now();
        backend
            .stop(id, StopMode::Suspend)
            .await
            .expect("suspend");
        tokio::time::sleep(Duration::from_secs(60)).await;
        let suspended_for = suspend_started.elapsed();
        assert!(
            suspended_for >= Duration::from_secs(60),
            "suspension lasted only {suspended_for:?}"
        );
        let resume_started = Instant::now();
        backend.start(id).await.expect("resume");
        let mut link = connect(&backend, id).await;
        let resume_elapsed = resume_started.elapsed();
        let (stdout, stderr, code) = exec(&mut link, 2, &["date", "+%s"]).await;
        assert_eq!(
            code,
            0,
            "date failed in guest: {}",
            String::from_utf8_lossy(&stderr)
        );
        let guest_epoch: u64 = String::from_utf8(stdout)
            .expect("date output is utf-8")
            .trim()
            .parse()
            .expect("date prints epoch seconds");
        let host_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("host clock after unix epoch")
            .as_secs();
        let difference = guest_epoch.abs_diff(host_epoch);
        eprintln!(
            "clock_difference_secs={difference} guest_epoch={guest_epoch} host_epoch={host_epoch} suspended={suspended_for:?} resume={resume_elapsed:?}"
        );
        assert!(
            difference <= 1,
            "guest epoch {guest_epoch} differs from host epoch {host_epoch} by {difference}s"
        );
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn resumed_snapshot_is_not_loaded_again_after_crash() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(256))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        let contents = b"only in the snapshot\n";
        write_file(&backend, id, "/tmp/sf-restore-once.txt", contents).await;

        backend.stop(id, StopMode::Suspend).await.expect("suspend");
        let computer_dir = state_dir.join(id.to_string());
        let (vmstate, mem) = snapshot_files(&computer_dir);
        assert!(vmstate.exists());
        assert!(mem.exists());
        backend.start(id).await.expect("resume");
        assert_eq!(
            read_file(&backend, id, "/tmp/sf-restore-once.txt")
                .await
                .expect("read temp file after resume"),
            contents
        );

        let mut events = backend.events();
        let sock = api_sock(&state_dir, id);
        let pid = find_firecracker_pid(&sock).expect("firecracker process should be running");
        let status = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -9 failed with {status}");
        let event = tokio::time::timeout(Duration::from_secs(10), events.next())
            .await
            .expect("event timed out")
            .expect("event stream ended");
        let expected = ComputerState::Crashed {
            reason: "firecracker exited unexpectedly".to_owned(),
        };
        assert_eq!(
            event,
            BackendEvent::StateChanged {
                id,
                state: expected.clone(),
            }
        );
        assert_eq!(backend.state(id).await.expect("state"), expected);

        backend.start(id).await.expect("start crashed computer");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert!(
            read_file(&backend, id, "/tmp/sf-restore-once.txt")
                .await
                .is_err(),
            "cold boot should not see the snapshot's /tmp file"
        );
        let mut link = connect(&backend, id).await;
        let (stdout, _, code) = exec(&mut link, 2, &["sh", "-c", "echo cold"]).await;
        assert_eq!(stdout, b"cold\n");
        assert_eq!(code, 0);
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn suspend_and_resume_can_repeat_and_removes_previous_memory_file() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(256))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        let contents = b"survives two suspends\n";
        write_file(&backend, id, "/tmp/sf-repeat.txt", contents).await;

        backend
            .stop(id, StopMode::Suspend)
            .await
            .expect("first suspend");
        let computer_dir = state_dir.join(id.to_string());
        let (first_vmstate, first_mem) = snapshot_files(&computer_dir);
        assert!(first_vmstate.exists());
        assert!(first_mem.exists());
        assert_file_mode_0600(&first_vmstate);
        assert_file_mode_0600(&first_mem);

        backend.start(id).await.expect("first resume");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert!(
            first_mem.exists(),
            "mapped memory file should remain after resume"
        );

        backend
            .stop(id, StopMode::Suspend)
            .await
            .expect("second suspend");
        assert!(
            !first_mem.exists(),
            "first memory file should be removed after the second suspend"
        );
        let (second_vmstate, second_mem) = snapshot_files(&computer_dir);
        assert!(second_vmstate.exists());
        assert!(second_mem.exists());
        assert_ne!(first_vmstate, second_vmstate);
        assert_ne!(first_mem, second_mem);
        assert_file_mode_0600(&second_vmstate);
        assert_file_mode_0600(&second_mem);

        backend.start(id).await.expect("second resume");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert_eq!(
            read_file(&backend, id, "/tmp/sf-repeat.txt")
                .await
                .expect("read temp file after second resume"),
            contents
        );
        let mut link = connect(&backend, id).await;
        let (stdout, _, code) = exec(&mut link, 2, &["sh", "-c", "echo twice"]).await;
        assert_eq!(stdout, b"twice\n");
        assert_eq!(code, 0);
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn suspended_computer_survives_backend_restart_and_resumes() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config.clone()).expect("create first backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(256))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        let contents = b"resumed after backend restart\n";
        write_file(&backend, id, "/tmp/sf-restart-suspended.txt", contents).await;
        backend.stop(id, StopMode::Suspend).await.expect("suspend");
        let computer_dir = state_dir.join(id.to_string());
        let (vmstate, mem) = snapshot_files(&computer_dir);
        assert!(vmstate.exists());
        assert!(mem.exists());

        backend.detach().await;
        drop(backend);

        let second = FirecrackerBackend::new(config).expect("create second backend");
        assert!(second.take_recovered().is_empty());
        assert_eq!(
            second.state(id).await.expect("state"),
            ComputerState::Suspended
        );
        second.start(id).await.expect("resume");
        assert_eq!(
            second.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert_eq!(
            read_file(&second, id, "/tmp/sf-restart-suspended.txt")
                .await
                .expect("read temp file after resumed backend restart"),
            contents
        );
        second.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn destroy_removes_suspended_computer_directory() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(256))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        backend.stop(id, StopMode::Suspend).await.expect("suspend");
        let computer_dir = state_dir.join(id.to_string());
        let (vmstate, mem) = snapshot_files(&computer_dir);
        assert!(vmstate.exists());
        assert!(mem.exists());
        backend.destroy(id).await.expect("destroy");
        assert!(
            !computer_dir.exists(),
            "destroy should remove the suspended computer directory"
        );
        assert!(matches!(
            backend.state(id).await,
            Err(BackendError::NotFound)
        ));
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn shutdown_suspended_deletes_snapshots_and_leaves_stopped() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let state_dir = harness.state.path.clone();
    let _state = harness.state;
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(256))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        write_file(
            &backend,
            id,
            "/tmp/sf-shutdown-suspended.txt",
            b"memory only\n",
        )
        .await;
        backend.stop(id, StopMode::Suspend).await.expect("suspend");
        let computer_dir = state_dir.join(id.to_string());
        let (vmstate, mem) = snapshot_files(&computer_dir);
        assert!(vmstate.exists());
        assert!(mem.exists());
        backend
            .stop(id, StopMode::Shutdown)
            .await
            .expect("shutdown suspended");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Stopped
        );
        assert!(!vmstate.exists(), "vmstate file should be deleted");
        assert!(!mem.exists(), "memory file should be deleted");
        assert!(computer_dir.exists(), "disk should remain after shutdown");
        backend.start(id).await.expect("cold boot after shutdown");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert!(
            read_file(&backend, id, "/tmp/sf-shutdown-suspended.txt")
                .await
                .is_err(),
            "shutdown should discard memory state"
        );
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn stopped_computer_stays_stopped_after_backend_restart_and_starts_again() {
    let Some(harness) = harness() else { return };
    let config = harness.config.clone();
    let _state = harness.state;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let backend = FirecrackerBackend::new(config.clone()).expect("create backend");
        let stopped = ComputerId::new();
        backend.create(stopped, spec()).await.expect("create");
        backend.start(stopped).await.expect("start");
        backend
            .stop(stopped, StopMode::Shutdown)
            .await
            .expect("stop");
        let never_started = ComputerId::new();
        backend
            .create(never_started, spec())
            .await
            .expect("create second");
        backend.detach().await;
        drop(backend);

        let new_backend = FirecrackerBackend::new(config).expect("create second backend");
        assert!(new_backend.take_recovered().is_empty());
        assert_eq!(
            new_backend.state(stopped).await.expect("state"),
            ComputerState::Stopped
        );
        assert_eq!(
            new_backend.state(never_started).await.expect("state"),
            ComputerState::Stopped
        );
        new_backend.start(stopped).await.expect("start again");
        assert_eq!(
            new_backend.state(stopped).await.expect("state"),
            ComputerState::Running
        );
        new_backend.destroy(stopped).await.expect("destroy");
        new_backend
            .destroy(never_started)
            .await
            .expect("destroy second");
    })
    .await
    .expect("test timed out");
}

const PAGES_FILE: &str = "/run/sf-pages/data";
const LINE_BYTES: usize = 9;

/// Collects what the backend logs on this thread.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("logs lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        let writer = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .json()
                .with_writer(move || writer.clone())
                .finish(),
        )
    }

    /// Returns the fields of the last snapshot check, and why it was not used if so.
    fn take_check(&self) -> (serde_json::Value, Option<String>) {
        let bytes = std::mem::take(&mut *self.0.lock().expect("logs lock"));
        let mut check = serde_json::Value::Null;
        let mut fallback = None;
        for line in String::from_utf8(bytes).expect("logs are utf-8").lines() {
            let entry: serde_json::Value = serde_json::from_str(line).expect("log line is json");
            let fields = &entry["fields"];
            if fields["message"] == "checked diff snapshot" {
                check = fields.clone();
            } else if let Some(reason) = fields["reason"].as_str() {
                fallback = Some(reason.to_owned());
            }
        }
        eprintln!("check: {check}, fallback: {fallback:?}");
        (check, fallback)
    }
}

/// A guest file in memory whose every page is different, and a copy to compare it with.
struct KnownPages(Vec<u8>);

impl KnownPages {
    fn lines(first: usize, count: usize) -> Vec<u8> {
        (first..first + count)
            .flat_map(|number| format!("{number}\n").into_bytes())
            .collect()
    }

    async fn create(backend: &FirecrackerBackend, id: ComputerId) -> Self {
        let mut link = connect(backend, id).await;
        let script = format!(
            "mkdir -p /run/sf-pages && mount -t tmpfs none /run/sf-pages && \
             seq 10000000 16999999 > {PAGES_FILE}"
        );
        let (_, stderr, code) = exec(&mut link, 2, &["sh", "-c", &script]).await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stderr));
        Self(Self::lines(10_000_000, 7_000_000))
    }

    async fn change(
        &mut self,
        backend: &FirecrackerBackend,
        id: ComputerId,
        at_line: usize,
        first: usize,
    ) {
        let count = 500_000;
        let offset = at_line * LINE_BYTES;
        let last = first + count - 1;
        let script = format!(
            "seq {first} {last} | dd of={PAGES_FILE} bs=1M seek={offset} oflag=seek_bytes \
             conv=notrunc status=none"
        );
        let mut link = connect(backend, id).await;
        let (_, stderr, code) = exec(&mut link, 2, &["sh", "-c", &script]).await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stderr));
        let new = Self::lines(first, count);
        self.0[offset..offset + new.len()].copy_from_slice(&new);
    }

    async fn assert_intact(&self, backend: &FirecrackerBackend, id: ComputerId) {
        let expected: String = Sha256::digest(&self.0)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let mut link = connect(backend, id).await;
        let (stdout, stderr, code) = exec(&mut link, 2, &["sha256sum", PAGES_FILE]).await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stderr));
        assert_eq!(
            String::from_utf8_lossy(&stdout).split_whitespace().next(),
            Some(expected.as_str()),
            "guest memory changed"
        );
    }
}

fn swap_harness() -> Option<Harness> {
    let mut harness = harness()?;
    harness.config.firecracker_bin =
        swap::firecracker_in_own_scope(&harness.state.path, &harness.config.firecracker_bin)?;
    Some(harness)
}

fn drop_from_page_cache(path: &Path) {
    let file = std::fs::File::open(path).expect("open memory file");
    file.sync_all().expect("sync memory file");
    nix::fcntl::posix_fadvise(
        &file,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_DONTNEED,
    )
    .expect("drop memory file from the page cache");
}

/// Suspends and resumes with swapped pages three times, each from the file before.
async fn swapped_memory_survives(memory_mib: u32) {
    let Some(harness) = swap_harness() else {
        return;
    };
    let logs = Logs::default();
    let _guard = logs.capture();
    let backend = FirecrackerBackend::new(harness.config.clone()).expect("create backend");
    let id = ComputerId::new();
    let sock = api_sock(&harness.state.path, id);
    backend
        .create(id, spec_with_memory(memory_mib))
        .await
        .expect("create");
    backend.start(id).await.expect("start");
    let mut pages = KnownPages::create(&backend, id).await;
    for round in 0..3 {
        if round > 0 {
            pages
                .change(
                    &backend,
                    id,
                    round * 2_000_000,
                    20_000_000 + round * 1_000_000,
                )
                .await;
        }
        let pid = find_firecracker_pid(&sock).expect("firecracker runs");
        if !swap::reclaim(pid, 160 * MIB) {
            return;
        }
        assert!(swap::swapped_bytes(pid) > 0, "nothing was swapped out");
        logs.take_check();
        backend.stop(id, StopMode::Suspend).await.expect("suspend");
        let (check, fallback) = logs.take_check();
        assert_eq!(fallback, None, "round {round} wrote a full snapshot");
        assert!(check["swapped"].as_u64() > Some(0), "no page was swapped");
        let (_, mem) = snapshot_files(&harness.state.path.join(id.to_string()));
        drop_from_page_cache(&mem);
        backend.start(id).await.expect("resume");
    }
    pages.assert_intact(&backend, id).await;
    backend.shutdown().await;
}

#[tokio::test]
async fn swapped_memory_survives_repeated_suspends() {
    tokio::time::timeout(SUSPEND_TIMEOUT, swapped_memory_survives(256))
        .await
        .expect("test timed out");
}

#[tokio::test]
async fn swapped_memory_above_the_three_gib_split_survives() {
    tokio::time::timeout(SUSPEND_TIMEOUT, swapped_memory_survives(4096))
        .await
        .expect("test timed out");
}

#[tokio::test]
async fn memory_survives_reclaim_during_the_suspend() {
    let Some(harness) = swap_harness() else {
        return;
    };
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let logs = Logs::default();
        let _guard = logs.capture();
        let backend = FirecrackerBackend::new(harness.config.clone()).expect("create backend");
        let id = ComputerId::new();
        let sock = api_sock(&harness.state.path, id);
        backend
            .create(id, spec_with_memory(256))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        let pages = KnownPages::create(&backend, id).await;
        for _ in 0..3 {
            let pid = find_firecracker_pid(&sock).expect("firecracker runs");
            let stop = Arc::new(AtomicBool::new(false));
            let reclaimer = std::thread::spawn({
                let stop = Arc::clone(&stop);
                move || {
                    while !stop.load(Ordering::Relaxed)
                        && Path::new(&format!("/proc/{pid}")).exists()
                        && swap::reclaim(pid, 2 * MIB)
                    {
                        std::thread::sleep(Duration::from_millis(4));
                    }
                }
            });
            tokio::time::sleep(Duration::from_millis(200)).await;
            let suspended = backend.stop(id, StopMode::Suspend).await;
            stop.store(true, Ordering::Relaxed);
            let _ = reclaimer.join();
            suspended.expect("suspend");
            logs.take_check();
            backend.start(id).await.expect("resume");
            pages.assert_intact(&backend, id).await;
        }
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn adopted_computer_with_swapped_memory_suspends_and_resumes() {
    let Some(harness) = swap_harness() else {
        return;
    };
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let logs = Logs::default();
        let _guard = logs.capture();
        let first = FirecrackerBackend::new(harness.config.clone()).expect("create first backend");
        let id = ComputerId::new();
        first
            .create(id, spec_with_memory(256))
            .await
            .expect("create");
        first.start(id).await.expect("start");
        let pages = KnownPages::create(&first, id).await;
        first.detach().await;
        drop(first);
        let second =
            FirecrackerBackend::new(harness.config.clone()).expect("create second backend");
        let pid = find_firecracker_pid(&api_sock(&harness.state.path, id))
            .expect("firecracker still runs");
        if !swap::reclaim(pid, 160 * MIB) {
            return;
        }
        assert!(swap::swapped_bytes(pid) > 0, "nothing was swapped out");
        second.stop(id, StopMode::Suspend).await.expect("suspend");
        logs.take_check();
        second.start(id).await.expect("resume");
        pages.assert_intact(&second, id).await;
        second.shutdown().await;
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn fresh_computer_suspend_writes_only_used_memory() {
    let Some(harness) = harness() else { return };
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let logs = Logs::default();
        let _guard = logs.capture();
        let backend = FirecrackerBackend::new(harness.config.clone()).expect("create backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(2048))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        connect(&backend, id).await;
        backend.stop(id, StopMode::Suspend).await.expect("suspend");
        let (_, fallback) = logs.take_check();
        assert_eq!(fallback, None, "a full snapshot was written");
        let (_, mem) = snapshot_files(&harness.state.path.join(id.to_string()));
        let (apparent, allocated) = file_sizes(&mem);
        eprintln!("allocated {} MiB", allocated / MIB);
        assert_eq!(apparent, 2048 * MIB);
        assert!(allocated < 300 * MIB, "wrote {allocated} bytes");
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}

/// A folder in the way of the hole probe makes the check impossible.
#[tokio::test]
async fn snapshot_that_cannot_be_checked_is_replaced_by_a_full_one() {
    let Some(harness) = harness() else { return };
    tokio::time::timeout(SUSPEND_TIMEOUT, async move {
        let logs = Logs::default();
        let _guard = logs.capture();
        let backend = FirecrackerBackend::new(harness.config.clone()).expect("create backend");
        let id = ComputerId::new();
        backend
            .create(id, spec_with_memory(256))
            .await
            .expect("create");
        backend.start(id).await.expect("start");
        let pages = KnownPages::create(&backend, id).await;
        std::fs::create_dir(harness.state.path.join(id.to_string()).join("hole-probe"))
            .expect("block the hole probe");
        backend.stop(id, StopMode::Suspend).await.expect("suspend");
        let (check, fallback) = logs.take_check();
        assert!(check.is_null(), "the diff was checked: {check}");
        assert!(fallback.is_some(), "no full snapshot was written");
        backend.start(id).await.expect("resume");
        pages.assert_intact(&backend, id).await;
        backend.shutdown().await;
    })
    .await
    .expect("test timed out");
}
