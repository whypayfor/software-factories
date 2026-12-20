//! Minimal Agent Client Protocol client over a child process.

use std::{
    collections::HashMap,
    process::Stdio,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use sf_core::ids::SessionId;

use crate::children::TrackedChild;
use crate::config::RunUser;
use crate::launch::AgentCommand;

const OUTGOING_CAPACITY: usize = 64;
const INCOMING_CAPACITY: usize = 256;

type PendingMap = HashMap<u64, oneshot::Sender<Result<Value, AcpError>>>;

/// Why an ACP request or process operation failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AcpError {
    /// The agent process could not be spawned.
    #[error("failed to spawn {program}: {source}")]
    Spawn {
        /// Program that was launched.
        program: String,
        /// Underlying spawn error.
        #[source]
        source: std::io::Error,
    },
    /// Writing to the agent failed because its input is closed.
    #[error("agent input is closed")]
    InputClosed,
    /// The agent process exited or its output closed.
    #[error("{0}")]
    Exited(String),
    /// The agent returned a JSON-RPC error.
    #[error("json-rpc error {code}: {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// Human-readable error message.
        message: String,
    },
    /// The agent's standard streams were unavailable.
    #[error("agent standard streams are unavailable")]
    MissingStdio,
}

/// A message from the agent process.
pub(crate) enum AgentIncoming {
    /// A JSON-RPC notification.
    Notification {
        /// Method name.
        method: String,
        /// Parameters.
        params: Value,
    },
    /// A JSON-RPC request from the agent to the client.
    Request {
        /// Request id.
        id: Value,
        /// Method name.
        method: String,
        /// Parameters.
        params: Value,
    },
    /// The agent process exited.
    Exited {
        /// Human-readable reason.
        reason: String,
    },
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A running agent process and its incoming message channel.
pub(crate) struct AcpConnection {
    client: Arc<AcpClient>,
    events: mpsc::Receiver<AgentIncoming>,
    tasks: Vec<JoinHandle<()>>,
    pid: Option<u32>,
    attributed_pid: Option<u32>,
}

impl AcpConnection {
    /// Spawns an agent process in `cwd` with piped standard streams.
    #[cfg(test)]
    pub(crate) fn spawn(
        command: &AgentCommand,
        cwd: &str,
        user: Option<RunUser>,
    ) -> Result<Self, AcpError> {
        Self::spawn_with_session(command, cwd, user, None)
    }

    /// Spawns an agent process attributed to `session_id`.
    pub(crate) fn spawn_with_session(
        command: &AgentCommand,
        cwd: &str,
        user: Option<RunUser>,
        session_id: Option<SessionId>,
    ) -> Result<Self, AcpError> {
        let mut cmd = Command::new(&command.program);
        cmd.args(&command.args)
            .envs(&command.env)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(user) = user {
            cmd.uid(user.uid).gid(user.gid);
        }
        let mut child = cmd.spawn().map_err(|source| AcpError::Spawn {
            program: command.program.clone(),
            source,
        })?;
        let pid = child.id();
        let attributed_pid = match (pid, session_id) {
            (Some(pid), Some(session_id)) => {
                crate::goal_files::register_agent(pid, session_id);
                Some(pid)
            }
            _ => None,
        };
        let tracked = pid.map(TrackedChild::new);
        let stdin = child.stdin.take().ok_or(AcpError::MissingStdio)?;
        let stdout = child.stdout.take().ok_or(AcpError::MissingStdio)?;
        let stderr = child.stderr.take().ok_or(AcpError::MissingStdio)?;

        let (out_tx, mut out_rx) = mpsc::channel::<Value>(OUTGOING_CAPACITY);
        let writer = tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(message) = out_rx.recv().await {
                let Ok(mut line) = serde_json::to_vec(&message) else {
                    break;
                };
                line.push(b'\n');
                if stdin.write_all(&line).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        tracing::debug!(message = %line.trim_end(), "acp agent stderr");
                    }
                }
            }
        });

        let pending = Arc::new(Mutex::new(PendingMap::new()));
        let pending_reader = Arc::clone(&pending);
        let (events_tx, events_rx) = mpsc::channel::<AgentIncoming>(INCOMING_CAPACITY);
        let reader = tokio::spawn(async move {
            let _tracked = tracked;
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
                            tracing::debug!("acp agent wrote invalid json");
                            continue;
                        };
                        if let Some(method) = message.get("method").and_then(Value::as_str) {
                            let params = message.get("params").cloned().unwrap_or(Value::Null);
                            let incoming = match message.get("id").cloned() {
                                Some(id) => AgentIncoming::Request {
                                    id,
                                    method: method.to_string(),
                                    params,
                                },
                                None => AgentIncoming::Notification {
                                    method: method.to_string(),
                                    params,
                                },
                            };
                            if events_tx.send(incoming).await.is_err() {
                                break;
                            }
                        } else if let Some(id) = message.get("id").and_then(Value::as_u64) {
                            let outcome = match message.get("error") {
                                Some(error) => {
                                    let code =
                                        error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
                                    let message = error
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown error")
                                        .to_string();
                                    Err(AcpError::Rpc { code, message })
                                }
                                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                            };
                            let sender = lock(&pending_reader).remove(&id);
                            if let Some(sender) = sender {
                                let _ = sender.send(outcome);
                            }
                        } else {
                            tracing::debug!("acp agent wrote an unrecognized message");
                        }
                    }
                }
            }
            let reason = match child.wait().await {
                Ok(status) => format!("agent exited with {status}"),
                Err(error) => format!("failed to wait for agent: {error}"),
            };
            let _ = events_tx
                .send(AgentIncoming::Exited {
                    reason: reason.clone(),
                })
                .await;
            let waiters: Vec<_> = {
                let mut pending = lock(&pending_reader);
                pending.drain().map(|(_, sender)| sender).collect()
            };
            for waiter in waiters {
                let _ = waiter.send(Err(AcpError::Exited(reason.clone())));
            }
        });

        let client = Arc::new(AcpClient {
            outgoing: out_tx,
            pending,
            next_id: AtomicU64::new(1),
        });
        Ok(Self {
            client,
            events: events_rx,
            tasks: vec![writer, stderr_task, reader],
            pid,
            attributed_pid,
        })
    }

    /// Returns a clone of the request handle.
    pub(crate) fn client(&self) -> Arc<AcpClient> {
        Arc::clone(&self.client)
    }

    /// Receives the next message from the agent.
    pub(crate) async fn recv(&mut self) -> Option<AgentIncoming> {
        self.events.recv().await
    }

    /// Receives a queued message from the agent without waiting.
    pub(crate) fn try_recv(&mut self) -> Option<AgentIncoming> {
        self.events.try_recv().ok()
    }
}

impl Drop for AcpConnection {
    fn drop(&mut self) {
        if let Some(pid) = self.attributed_pid.take() {
            crate::goal_files::unregister_agent(pid);
        }
        for task in &self.tasks {
            task.abort();
        }
        if let Some(pid) = self.pid
            && let Ok(pid) = i32::try_from(pid)
        {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

/// Request, notification and response handle for an agent connection.
pub(crate) struct AcpClient {
    outgoing: mpsc::Sender<Value>,
    pending: Arc<Mutex<PendingMap>>,
    next_id: AtomicU64,
}

impl AcpClient {
    async fn send(&self, message: Value) -> Result<(), AcpError> {
        self.outgoing
            .send(message)
            .await
            .map_err(|_| AcpError::InputClosed)
    }

    /// Sends a request and returns its id and a receiver for its response.
    pub(crate) async fn start_request_with_id(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(u64, oneshot::Receiver<Result<Value, AcpError>>), AcpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(error) = self.send(message).await {
            lock(&self.pending).remove(&id);
            return Err(error);
        }
        Ok((id, rx))
    }

    /// Sends a request and returns a receiver for its response.
    pub(crate) async fn start_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<oneshot::Receiver<Result<Value, AcpError>>, AcpError> {
        self.start_request_with_id(method, params)
            .await
            .map(|(_, rx)| rx)
    }

    /// Stops waiting for a response to a request that timed out.
    pub(crate) fn forget_request(&self, id: u64) {
        lock(&self.pending).remove(&id);
    }

    /// Sends a request and waits for its response.
    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value, AcpError> {
        let rx = self.start_request(method, params).await?;
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(AcpError::Exited("agent connection closed".to_string())),
        }
    }

    /// Sends a JSON-RPC notification.
    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), AcpError> {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await
    }

    /// Answers an agent request with a result.
    pub(crate) async fn respond_result(&self, id: Value, result: Value) -> Result<(), AcpError> {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
        .await
    }

    /// Answers an agent request with a JSON-RPC error.
    pub(crate) async fn respond_error(
        &self,
        id: Value,
        code: i64,
        message: &str,
    ) -> Result<(), AcpError> {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        }))
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;

    fn find_on_path(program: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(metadata) = candidate.metadata()
                        && metadata.permissions().mode() & 0o111 != 0
                    {
                        return Some(candidate);
                    }
                }
                #[cfg(not(unix))]
                {
                    return Some(candidate);
                }
            }
        }
        None
    }

    #[tokio::test]
    async fn opencode_acp_initializes_and_creates_a_session() {
        let Some(program) = find_on_path("opencode") else {
            return;
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            let command = AgentCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec!["acp".to_string()],
                env: BTreeMap::new(),
            };
            let connection =
                AcpConnection::spawn(&command, "/tmp", None).expect("spawn opencode acp");
            let client = connection.client();
            let initialized = client
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": 1,
                        "clientCapabilities": {
                            "fs": {"readTextFile": false, "writeTextFile": false},
                            "terminal": false,
                        },
                        "clientInfo": {
                            "name": "sf-guest",
                            "version": crate::VERSION,
                        },
                    }),
                )
                .await
                .expect("initialize");
            assert_eq!(initialized["protocolVersion"], 1);

            let created = client
                .request("session/new", json!({"cwd": "/tmp", "mcpServers": []}))
                .await
                .expect("session/new");
            assert!(
                created["sessionId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
            );
            drop(connection);
        })
        .await
        .expect("opencode test timed out");
    }

    #[tokio::test]
    async fn opencode_acp_starts_a_session_with_instructions_configured() {
        let Some(program) = find_on_path("opencode") else {
            return;
        };
        let base = std::env::temp_dir().join(format!(
            "sf-guest-opencode-instructions-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos())
        ));
        std::fs::create_dir_all(&base).expect("create temp dir");
        let instructions_path = base.join("instructions.md");
        std::fs::write(
            &instructions_path,
            "always verify changes before finishing.",
        )
        .expect("write instructions");
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut command = crate::launch::agent_command(
                "opencode",
                "test-model",
                "http://127.0.0.1:1",
                "test-token",
                sf_proto::GatewayApi::default(),
                Some(&instructions_path),
            )
            .expect("opencode command builds");
            command.program = program.to_string_lossy().into_owned();
            let connection =
                AcpConnection::spawn(&command, "/tmp", None).expect("spawn opencode acp");
            let client = connection.client();
            let initialized = client
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": 1,
                        "clientCapabilities": {
                            "fs": {"readTextFile": false, "writeTextFile": false},
                            "terminal": false,
                        },
                        "clientInfo": {
                            "name": "sf-guest",
                            "version": crate::VERSION,
                        },
                    }),
                )
                .await
                .expect("initialize");
            assert_eq!(initialized["protocolVersion"], 1);

            let created = client
                .request("session/new", json!({"cwd": "/tmp", "mcpServers": []}))
                .await
                .expect("session/new");
            let session_id = created["sessionId"]
                .as_str()
                .expect("session id string")
                .to_owned();
            assert!(!session_id.is_empty());
            let has_model_option = created
                .get("configOptions")
                .and_then(|options| options.as_array())
                .is_some_and(|options| {
                    options
                        .iter()
                        .any(|option| option.get("id").and_then(|id| id.as_str()) == Some("model"))
                });
            if has_model_option {
                client
                    .request(
                        "session/set_config_option",
                        json!({
                            "sessionId": session_id,
                            "configId": "model",
                            "value": "sf/test-model",
                        }),
                    )
                    .await
                    .expect("session/set_config_option");
            }
            drop(connection);
        })
        .await
        .expect("opencode test timed out");
        let _ = std::fs::remove_dir_all(&base);
    }
}
