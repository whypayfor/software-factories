//! Typed client for the Firecracker HTTP API over a Unix domain socket.

use std::path::PathBuf;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper::header::{CONTENT_TYPE, HOST, HeaderValue};
use hyper::{Method, Request, Uri};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;

/// Error returned by a Firecracker API call.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// The API socket could not be reached.
    #[error("failed to connect to firecracker api socket: {0}")]
    Connect(#[source] std::io::Error),
    /// The HTTP exchange over the socket failed.
    #[error("http error: {0}")]
    Http(#[source] hyper::Error),
    /// Firecracker rejected the request with a non-success status.
    #[error("firecracker api error ({status}): {message}")]
    Api {
        /// HTTP status code returned by Firecracker.
        status: u16,
        /// Fault message from the response body.
        message: String,
    },
    /// A JSON body could not be encoded or decoded.
    #[error("json error: {0}")]
    Decode(#[source] serde_json::Error),
}

/// Machine configuration sent to `PUT /machine-config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MachineConfig {
    /// Number of vCPUs.
    pub vcpu_count: u32,
    /// Memory size in MiB.
    pub mem_size_mib: u32,
    /// Whether simultaneous multithreading is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smt: Option<bool>,
    /// Whether dirty page tracking is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_dirty_pages: Option<bool>,
}

/// Balloon device configuration sent to `PUT /balloon` and returned by `GET /balloon`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Balloon {
    /// Target balloon size in MiB.
    pub amount_mib: u32,
    /// Whether the balloon deflates when the guest is out of memory.
    pub deflate_on_oom: bool,
    /// Whether free page reporting is enabled.
    pub free_page_reporting: bool,
}

/// Boot source sent to `PUT /boot-source`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BootSource {
    /// Host path to the kernel image.
    pub kernel_image_path: String,
    /// Kernel command line arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_args: Option<String>,
    /// Host path to the initrd image.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initrd_path: Option<String>,
}

/// Drive configuration sent to `PUT /drives/{drive_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Drive {
    /// Identifier of the drive.
    pub drive_id: String,
    /// Host path backing the drive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_on_host: Option<String>,
    /// Whether the drive is the root device.
    pub is_root_device: bool,
    /// Whether the drive is read-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_read_only: Option<bool>,
}

/// Network interface configuration sent to `PUT /network-interfaces/{iface_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NetworkInterface {
    /// Identifier of the interface.
    pub iface_id: String,
    /// Host tap device name.
    pub host_dev_name: String,
    /// MAC address assigned to the guest interface.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_mac: Option<String>,
}

/// Vsock device configuration sent to `PUT /vsock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Vsock {
    /// Guest context id.
    pub guest_cid: u32,
    /// Host Unix domain socket path.
    pub uds_path: String,
}

/// Kind of snapshot to create.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SnapshotType {
    /// Full snapshot containing all guest memory.
    Full,
    /// Diff snapshot containing memory dirtied since the previous snapshot.
    Diff,
}

/// Snapshot creation request sent to `PUT /snapshot/create`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotCreate {
    /// Type of snapshot to create.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_type: Option<SnapshotType>,
    /// Host path for the snapshot state file.
    pub snapshot_path: String,
    /// Host path for the guest memory file.
    pub mem_file_path: String,
}

/// Backend used to load guest memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum BackendType {
    /// Load guest memory from a file.
    File,
    /// Serve guest memory through userfaultfd.
    Uffd,
}

/// Memory backend configuration for loading a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryBackend {
    /// Kind of memory backend.
    pub backend_type: BackendType,
    /// Path to the memory file or UFFD socket.
    pub backend_path: String,
}

/// Override for the vsock device's Unix domain socket path on snapshot restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VsockOverride {
    /// Host path of the vsock Unix domain socket.
    pub uds_path: String,
}

/// Snapshot load request sent to `PUT /snapshot/load`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotLoad {
    /// Host path of the snapshot state file.
    pub snapshot_path: String,
    /// Backend that supplies guest memory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_backend: Option<MemoryBackend>,
    /// Whether diff snapshots are enabled after loading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_diff_snapshots: Option<bool>,
    /// Whether the VM is resumed after loading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_vm: Option<bool>,
    /// Whether kvmclock advances by host wall-clock time on restore.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock_realtime: Option<bool>,
    /// Override for the vsock device's Unix domain socket path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vsock_override: Option<VsockOverride>,
}

/// State reported by the Firecracker instance info endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum InstanceState {
    /// The microVM has not started.
    #[serde(rename = "Not started")]
    NotStarted,
    /// The microVM is running.
    Running,
    /// The microVM is paused.
    Paused,
}

/// Response from `GET /`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InstanceInfo {
    /// MicroVM instance id.
    pub id: String,
    /// Current microVM state.
    pub state: InstanceState,
    /// Hypervisor build version.
    pub vmm_version: String,
    /// Application name.
    pub app_name: String,
}

/// Client that talks to one Firecracker API socket.
#[derive(Debug, Clone)]
pub struct FirecrackerApi {
    socket_path: PathBuf,
}

impl FirecrackerApi {
    /// Creates a client for the API socket at `socket_path`.
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
        }
    }

    /// Updates the machine configuration.
    pub async fn put_machine_config(&self, config: &MachineConfig) -> Result<(), ApiError> {
        let body = encode_json(config)?;
        self.send(Method::PUT, "/machine-config", Some(body))
            .await?;
        Ok(())
    }

    /// Creates or updates the boot source.
    pub async fn put_boot_source(&self, source: &BootSource) -> Result<(), ApiError> {
        let body = encode_json(source)?;
        self.send(Method::PUT, "/boot-source", Some(body)).await?;
        Ok(())
    }

    /// Creates or updates a drive.
    pub async fn put_drive(&self, drive: &Drive) -> Result<(), ApiError> {
        let body = encode_json(drive)?;
        let path = format!("/drives/{}", drive.drive_id);
        self.send(Method::PUT, &path, Some(body)).await?;
        Ok(())
    }

    /// Creates or updates a network interface.
    pub async fn put_network_interface(
        &self,
        interface: &NetworkInterface,
    ) -> Result<(), ApiError> {
        let body = encode_json(interface)?;
        let path = format!("/network-interfaces/{}", interface.iface_id);
        self.send(Method::PUT, &path, Some(body)).await?;
        Ok(())
    }

    /// Creates or updates the vsock device.
    pub async fn put_vsock(&self, vsock: &Vsock) -> Result<(), ApiError> {
        let body = encode_json(vsock)?;
        self.send(Method::PUT, "/vsock", Some(body)).await?;
        Ok(())
    }

    /// Creates the balloon device before the microVM starts.
    pub async fn put_balloon(&self, balloon: &Balloon) -> Result<(), ApiError> {
        let body = encode_json(balloon)?;
        self.send(Method::PUT, "/balloon", Some(body)).await?;
        Ok(())
    }

    /// Fetches the balloon device configuration.
    pub async fn get_balloon(&self) -> Result<Balloon, ApiError> {
        let body = self.send(Method::GET, "/balloon", None).await?;
        serde_json::from_slice(&body).map_err(ApiError::Decode)
    }

    /// Starts the microVM.
    pub async fn start_instance(&self) -> Result<(), ApiError> {
        let body = encode_json(&Action {
            action_type: "InstanceStart",
        })?;
        self.send(Method::PUT, "/actions", Some(body)).await?;
        Ok(())
    }

    /// Sends Ctrl-Alt-Del to the guest.
    pub async fn send_ctrl_alt_del(&self) -> Result<(), ApiError> {
        let body = encode_json(&Action {
            action_type: "SendCtrlAltDel",
        })?;
        self.send(Method::PUT, "/actions", Some(body)).await?;
        Ok(())
    }

    /// Pauses the microVM.
    pub async fn pause(&self) -> Result<(), ApiError> {
        let body = encode_json(&VmState { state: "Paused" })?;
        self.send(Method::PATCH, "/vm", Some(body)).await?;
        Ok(())
    }

    /// Resumes the microVM.
    pub async fn resume(&self) -> Result<(), ApiError> {
        let body = encode_json(&VmState { state: "Resumed" })?;
        self.send(Method::PATCH, "/vm", Some(body)).await?;
        Ok(())
    }

    /// Creates a snapshot of the microVM.
    pub async fn create_snapshot(&self, snapshot: &SnapshotCreate) -> Result<(), ApiError> {
        let body = encode_json(snapshot)?;
        self.send(Method::PUT, "/snapshot/create", Some(body))
            .await?;
        Ok(())
    }

    /// Loads a snapshot into the microVM.
    pub async fn load_snapshot(&self, snapshot: &SnapshotLoad) -> Result<(), ApiError> {
        let body = encode_json(snapshot)?;
        self.send(Method::PUT, "/snapshot/load", Some(body)).await?;
        Ok(())
    }

    /// Fetches general information about the instance.
    pub async fn instance_info(&self) -> Result<InstanceInfo, ApiError> {
        let body = self.send(Method::GET, "/", None).await?;
        serde_json::from_slice(&body).map_err(ApiError::Decode)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Bytes>,
    ) -> Result<Bytes, ApiError> {
        let stream = UnixStream::connect(&self.socket_path)
            .await
            .map_err(ApiError::Connect)?;
        let io = TokioIo::new(stream);
        let (mut sender, connection) = http1::handshake(io).await.map_err(ApiError::Http)?;
        let connection_task = tokio::spawn(async move {
            let _ = connection.await;
        });

        let uri: Uri = path.parse().map_err(|error| {
            ApiError::Connect(std::io::Error::new(std::io::ErrorKind::InvalidInput, error))
        })?;
        let has_body = body.is_some();
        let mut request = Request::new(Full::new(body.unwrap_or_default()));
        *request.method_mut() = method;
        *request.uri_mut() = uri;
        request
            .headers_mut()
            .insert(HOST, HeaderValue::from_static("localhost"));
        if has_body {
            request
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }

        let response = sender.send_request(request).await.map_err(ApiError::Http)?;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(ApiError::Http)?
            .to_bytes();

        drop(sender);
        connection_task.abort();

        if !status.is_success() {
            let message = match serde_json::from_slice::<ErrorResponse>(&body) {
                Ok(error) => error.fault_message,
                Err(_) => String::from_utf8_lossy(&body).into_owned(),
            };
            return Err(ApiError::Api {
                status: status.as_u16(),
                message,
            });
        }

        Ok(body)
    }
}

#[derive(Serialize)]
struct Action<'a> {
    action_type: &'a str,
}

#[derive(Serialize)]
struct VmState<'a> {
    state: &'a str,
}

#[derive(Deserialize)]
struct ErrorResponse {
    fault_message: String,
}

fn encode_json<T: Serialize>(value: &T) -> Result<Bytes, ApiError> {
    serde_json::to_vec(value)
        .map(Bytes::from)
        .map_err(ApiError::Decode)
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicU64, Ordering};

    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::server::conn::http1 as server_http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use serde_json::{Value, json};
    use tokio::net::UnixListener;
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use super::*;

    static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);

    struct RecordedRequest {
        method: Method,
        path: String,
        host: Option<String>,
        body: Vec<u8>,
    }

    struct MockServer {
        path: PathBuf,
        requests: mpsc::UnboundedReceiver<RecordedRequest>,
        task: JoinHandle<()>,
    }

    impl MockServer {
        async fn start(status: StatusCode, response_body: &str) -> Self {
            let id = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "sf-firecracker-test-{}-{id}.sock",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path).expect("bind mock socket");
            let (sender, requests) = mpsc::unbounded_channel();
            let response_body = response_body.to_owned();
            let task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.expect("accept connection");
                let io = TokioIo::new(stream);
                let service = service_fn(move |request: Request<Incoming>| {
                    let sender = sender.clone();
                    let response_body = response_body.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body
                            .collect()
                            .await
                            .expect("read request body")
                            .to_bytes()
                            .to_vec();
                        let host = parts
                            .headers
                            .get(HOST)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned);
                        let _ = sender.send(RecordedRequest {
                            method: parts.method,
                            path: parts.uri.path().to_owned(),
                            host,
                            body,
                        });
                        let response = Response::builder()
                            .status(status)
                            .header(CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from(response_body)))
                            .expect("build mock response");
                        Ok::<_, Infallible>(response)
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(io, service)
                    .await;
            });
            Self {
                path,
                requests,
                task,
            }
        }

        async fn next_request(&mut self) -> RecordedRequest {
            self.requests.recv().await.expect("request recorded")
        }

        async fn finish(self) {
            self.task.abort();
            let _ = self.task.await;
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn assert_request(
        request: &RecordedRequest,
        expected_method: Method,
        expected_path: &str,
        expected_body: Value,
    ) {
        assert_eq!(request.method, expected_method);
        assert_eq!(request.path, expected_path);
        assert_eq!(request.host.as_deref(), Some("localhost"));
        let actual: Value = serde_json::from_slice(&request.body).expect("request body is json");
        assert_eq!(actual, expected_body);
    }

    #[tokio::test]
    async fn put_machine_config_sends_put_with_config() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.put_machine_config(&MachineConfig {
            vcpu_count: 2,
            mem_size_mib: 512,
            smt: Some(true),
            track_dirty_pages: Some(false),
        })
        .await
        .expect("machine config accepted");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/machine-config",
            json!({
                "vcpu_count": 2,
                "mem_size_mib": 512,
                "smt": true,
                "track_dirty_pages": false
            }),
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn put_boot_source_sends_put_with_source() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.put_boot_source(&BootSource {
            kernel_image_path: "/vmlinux".to_owned(),
            boot_args: Some("console=ttyS0".to_owned()),
            initrd_path: None,
        })
        .await
        .expect("boot source accepted");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/boot-source",
            json!({
                "kernel_image_path": "/vmlinux",
                "boot_args": "console=ttyS0"
            }),
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn put_drive_sends_put_to_drive_path() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.put_drive(&Drive {
            drive_id: "rootfs".to_owned(),
            path_on_host: Some("/disks/rootfs.ext4".to_owned()),
            is_root_device: true,
            is_read_only: Some(false),
        })
        .await
        .expect("drive accepted");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/drives/rootfs",
            json!({
                "drive_id": "rootfs",
                "path_on_host": "/disks/rootfs.ext4",
                "is_root_device": true,
                "is_read_only": false
            }),
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn put_network_interface_sends_put_to_interface_path() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.put_network_interface(&NetworkInterface {
            iface_id: "eth0".to_owned(),
            host_dev_name: "tap0".to_owned(),
            guest_mac: Some("06:00:AC:10:00:02".to_owned()),
        })
        .await
        .expect("network interface accepted");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/network-interfaces/eth0",
            json!({
                "iface_id": "eth0",
                "host_dev_name": "tap0",
                "guest_mac": "06:00:AC:10:00:02"
            }),
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn put_vsock_sends_put_with_vsock() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.put_vsock(&Vsock {
            guest_cid: 3,
            uds_path: "/run/vsock.sock".to_owned(),
        })
        .await
        .expect("vsock accepted");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/vsock",
            json!({
                "guest_cid": 3,
                "uds_path": "/run/vsock.sock"
            }),
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn put_balloon_sends_put_with_free_page_reporting() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.put_balloon(&Balloon {
            amount_mib: 0,
            deflate_on_oom: false,
            free_page_reporting: true,
        })
        .await
        .expect("balloon accepted");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/balloon",
            json!({
                "amount_mib": 0,
                "deflate_on_oom": false,
                "free_page_reporting": true
            }),
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn get_balloon_decodes_response() {
        let mut server = MockServer::start(
            StatusCode::OK,
            r#"{"amount_mib":0,"deflate_on_oom":false,"free_page_reporting":true}"#,
        )
        .await;
        let api = FirecrackerApi::new(server.path.clone());
        let balloon = api.get_balloon().await.expect("balloon decoded");
        assert_eq!(
            balloon,
            Balloon {
                amount_mib: 0,
                deflate_on_oom: false,
                free_page_reporting: true,
            }
        );
        let request = server.next_request().await;
        assert_eq!(request.method, Method::GET);
        assert_eq!(request.path, "/balloon");
        assert_eq!(request.host.as_deref(), Some("localhost"));
        assert!(request.body.is_empty());
        server.finish().await;
    }

    #[tokio::test]
    async fn start_instance_sends_instance_start_action() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.start_instance().await.expect("instance started");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/actions",
            json!({"action_type": "InstanceStart"}),
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn send_ctrl_alt_del_sends_action() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.send_ctrl_alt_del().await.expect("ctrl alt del sent");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/actions",
            json!({"action_type": "SendCtrlAltDel"}),
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn pause_sends_patch_vm_paused() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.pause().await.expect("paused");
        let request = server.next_request().await;
        assert_request(&request, Method::PATCH, "/vm", json!({"state": "Paused"}));
        server.finish().await;
    }

    #[tokio::test]
    async fn resume_sends_patch_vm_resumed() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.resume().await.expect("resumed");
        let request = server.next_request().await;
        assert_request(&request, Method::PATCH, "/vm", json!({"state": "Resumed"}));
        server.finish().await;
    }

    #[tokio::test]
    async fn create_snapshot_sends_put_with_snapshot() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.create_snapshot(&SnapshotCreate {
            snapshot_type: Some(SnapshotType::Diff),
            snapshot_path: "/snap/state".to_owned(),
            mem_file_path: "/snap/mem".to_owned(),
        })
        .await
        .expect("snapshot created");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/snapshot/create",
            json!({
                "snapshot_type": "Diff",
                "snapshot_path": "/snap/state",
                "mem_file_path": "/snap/mem"
            }),
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn load_snapshot_sends_put_with_snapshot() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.load_snapshot(&SnapshotLoad {
            snapshot_path: "/snap/state".to_owned(),
            mem_backend: Some(MemoryBackend {
                backend_type: BackendType::File,
                backend_path: "/snap/mem".to_owned(),
            }),
            enable_diff_snapshots: Some(true),
            resume_vm: Some(false),
            clock_realtime: Some(true),
            vsock_override: Some(VsockOverride {
                uds_path: "/snap/v.sock".to_owned(),
            }),
        })
        .await
        .expect("snapshot loaded");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/snapshot/load",
            json!({
                "snapshot_path": "/snap/state",
                "mem_backend": {
                    "backend_type": "File",
                    "backend_path": "/snap/mem"
                },
                "enable_diff_snapshots": true,
                "resume_vm": false,
                "clock_realtime": true,
                "vsock_override": {"uds_path": "/snap/v.sock"}
            }),
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn none_fields_are_absent_from_json() {
        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.put_machine_config(&MachineConfig {
            vcpu_count: 1,
            mem_size_mib: 128,
            smt: None,
            track_dirty_pages: None,
        })
        .await
        .expect("machine config accepted");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/machine-config",
            json!({"vcpu_count": 1, "mem_size_mib": 128}),
        );
        server.finish().await;

        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.put_boot_source(&BootSource {
            kernel_image_path: "/vmlinux".to_owned(),
            boot_args: None,
            initrd_path: None,
        })
        .await
        .expect("boot source accepted");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/boot-source",
            json!({"kernel_image_path": "/vmlinux"}),
        );
        server.finish().await;

        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.put_drive(&Drive {
            drive_id: "rootfs".to_owned(),
            path_on_host: None,
            is_root_device: true,
            is_read_only: None,
        })
        .await
        .expect("drive accepted");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/drives/rootfs",
            json!({"drive_id": "rootfs", "is_root_device": true}),
        );
        server.finish().await;

        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.put_network_interface(&NetworkInterface {
            iface_id: "eth0".to_owned(),
            host_dev_name: "tap0".to_owned(),
            guest_mac: None,
        })
        .await
        .expect("network interface accepted");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/network-interfaces/eth0",
            json!({"iface_id": "eth0", "host_dev_name": "tap0"}),
        );
        server.finish().await;

        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.create_snapshot(&SnapshotCreate {
            snapshot_type: None,
            snapshot_path: "/snap/state".to_owned(),
            mem_file_path: "/snap/mem".to_owned(),
        })
        .await
        .expect("snapshot created");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/snapshot/create",
            json!({"snapshot_path": "/snap/state", "mem_file_path": "/snap/mem"}),
        );
        server.finish().await;

        let mut server = MockServer::start(StatusCode::NO_CONTENT, "").await;
        let api = FirecrackerApi::new(server.path.clone());
        api.load_snapshot(&SnapshotLoad {
            snapshot_path: "/snap/state".to_owned(),
            mem_backend: None,
            enable_diff_snapshots: None,
            resume_vm: None,
            clock_realtime: None,
            vsock_override: None,
        })
        .await
        .expect("snapshot loaded");
        let request = server.next_request().await;
        assert_request(
            &request,
            Method::PUT,
            "/snapshot/load",
            json!({"snapshot_path": "/snap/state"}),
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn instance_info_decodes_response() {
        let mut server = MockServer::start(
            StatusCode::OK,
            r#"{"id":"vm-1","state":"Running","vmm_version":"1.18.0","app_name":"Firecracker"}"#,
        )
        .await;
        let api = FirecrackerApi::new(server.path.clone());
        let info = api.instance_info().await.expect("instance info decoded");
        assert_eq!(
            info,
            InstanceInfo {
                id: "vm-1".to_owned(),
                state: InstanceState::Running,
                vmm_version: "1.18.0".to_owned(),
                app_name: "Firecracker".to_owned(),
            }
        );
        let request = server.next_request().await;
        assert_eq!(request.method, Method::GET);
        assert_eq!(request.path, "/");
        assert_eq!(request.host.as_deref(), Some("localhost"));
        assert!(request.body.is_empty());
        server.finish().await;
    }

    #[tokio::test]
    async fn api_error_reads_fault_message() {
        let mut server =
            MockServer::start(StatusCode::BAD_REQUEST, r#"{"fault_message":"boom"}"#).await;
        let api = FirecrackerApi::new(server.path.clone());
        let error = api.start_instance().await.expect_err("request rejected");
        match error {
            ApiError::Api { status, message } => {
                assert_eq!(status, 400);
                assert_eq!(message, "boom");
            }
            other => panic!("expected api error, got {other:?}"),
        }
        let _ = server.next_request().await;
        server.finish().await;
    }

    #[tokio::test]
    async fn api_error_uses_raw_body_when_not_json() {
        let mut server = MockServer::start(StatusCode::BAD_REQUEST, "not json").await;
        let api = FirecrackerApi::new(server.path.clone());
        let error = api.pause().await.expect_err("request rejected");
        match error {
            ApiError::Api { status, message } => {
                assert_eq!(status, 400);
                assert_eq!(message, "not json");
            }
            other => panic!("expected api error, got {other:?}"),
        }
        let _ = server.next_request().await;
        server.finish().await;
    }

    #[tokio::test]
    async fn missing_socket_is_connect_error() {
        let id = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "sf-firecracker-missing-{}-{id}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let api = FirecrackerApi::new(path);
        let error = api.start_instance().await.expect_err("socket is missing");
        assert!(matches!(error, ApiError::Connect(_)));
    }
}
