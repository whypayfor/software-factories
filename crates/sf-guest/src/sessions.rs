//! Session host: launches ACP agents, drives them and turns their output into session events.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs::{File, OpenOptions, Permissions},
    io::Write as _,
    os::unix::fs::{OpenOptionsExt, PermissionsExt, chown},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sf_core::{
    ids::{ApprovalId, RunId, SessionId},
    session::{Channel, EventBody, NewSessionEvent, PlanEntry, Role, SessionStatus, StopReason},
};
use time::OffsetDateTime;
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, sleep, timeout},
};

use crate::{
    acp::{AcpClient, AcpConnection, AcpError, AgentIncoming},
    config::{AgentImage, COMPUTER_ENV_PATH, ImageDefaults, RunUser, load_computer_env, merge_env},
    exec::ensure_working_dir,
    instructions::{self, SessionInstructions},
    launch::{agent_command_with_tools, rewrite_gateway_url},
    server::{Outbox, WeakOutbox},
    tool::ToolCallState,
};

const COMMAND_CAPACITY: usize = 256;
const INTERNAL_CAPACITY: usize = 64;
const MAX_BUFFERED_EVENTS: usize = 10_000;
const MAX_STARTED_RUNS: usize = 64;
const ACP_SESSION_FILE_NAME: &str = "acp.json";
const SESSION_DIR_MODE: u32 = 0o700;
const ACP_SESSION_FILE_MODE: u32 = 0o600;
const AGENT_READY_TIMEOUT: Duration = Duration::from_secs(5);
const AGENT_READY_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Fields needed to launch a session's agent.
pub(crate) struct SessionStart {
    pub(crate) session_id: SessionId,
    pub(crate) agent: String,
    pub(crate) model: String,
    pub(crate) gateway_url: String,
    pub(crate) gateway_token: String,
    pub(crate) goal_file_token: Option<String>,
    pub(crate) gateway_api: sf_proto::GatewayApi,
    pub(crate) cwd: String,
    pub(crate) instructions: String,
    pub(crate) goal_tools: bool,
    pub(crate) memory_tools: bool,
    pub(crate) resume: bool,
    pub(crate) next_local_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredAcpSession {
    acp_session_id: String,
    cwd: String,
    agent: String,
}

const PROXY_ENV_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "http_proxy",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];
const NO_PROXY_ENV_VARS: [&str; 2] = ["NO_PROXY", "no_proxy"];
const NO_PROXY_VALUE: &str = "127.0.0.1,localhost";

/// Options for creating a [`SessionHost`].
#[derive(Debug, Clone, Default)]
pub struct SessionHostOptions {
    /// Agent name to command line (program then arguments), replacing the
    /// built-in command for that agent.
    pub agent_commands: BTreeMap<String, Vec<String>>,
    /// Address of a local gateway proxy; when set, every session's gateway URL
    /// is rewritten to `http://<address>` before its agent is launched.
    pub gateway_override: Option<String>,
    /// Address of a local egress proxy; when set, every process the guest
    /// starts gets proxy environment variables pointing at it.
    pub egress_proxy: Option<String>,
    /// Defaults loaded from the booted image's configuration.
    pub defaults: ImageDefaults,
    /// Mounted agent image, when one was attached to the computer.
    pub agent_image: AgentImage,
}

/// Owns running sessions and their agents, shared by every guest connection.
pub struct SessionHost {
    inner: Arc<Mutex<HostInner>>,
    /// Agent name to command line (program then arguments), replacing the
    /// built-in command for that agent.
    agent_commands: Arc<BTreeMap<String, Vec<String>>>,
    gateway_override: Option<String>,
    egress_proxy: Option<String>,
    defaults: ImageDefaults,
    agent_image: AgentImage,
    sessions_root: PathBuf,
    ca_bundle_ca: Mutex<Option<Vec<u8>>>,
    goal_mount: crate::goal_files::GoalMount,
}

struct HostInner {
    sessions: HashMap<SessionId, SessionSlot>,
}

enum SessionSlot {
    Starting,
    Running(Arc<SessionHandle>),
}

#[derive(Clone)]
struct SessionHandle {
    tx: mpsc::Sender<Command>,
}

enum Command {
    Attach {
        outbox: WeakOutbox,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Prompt {
        run_id: RunId,
        text: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Cancel {
        reply: oneshot::Sender<Result<(), String>>,
    },
    ApprovalRespond {
        approval_id: ApprovalId,
        allowed: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    EventsAck {
        local_seq: u64,
        reply: oneshot::Sender<()>,
    },
}

enum Internal {
    PromptFinished {
        run_id: RunId,
        result: Result<Value, AcpError>,
    },
}

struct BufferedEvent {
    local_seq: u64,
    event: NewSessionEvent,
}

struct RunState {
    run_id: RunId,
}

struct PendingApproval {
    request_id: Value,
    options: Vec<PermissionOption>,
}

struct PermissionOption {
    option_id: String,
    kind: String,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn default_sessions_root() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    #[cfg(test)]
    {
        let index = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("sf-guest-sessions-{}-{index}", std::process::id()))
    }
    #[cfg(not(test))]
    {
        let root = PathBuf::from(crate::instructions::SESSIONS_ROOT);
        match std::fs::create_dir_all(&root) {
            Ok(()) => root,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                let index = NEXT.fetch_add(1, Ordering::Relaxed);
                std::env::temp_dir()
                    .join(format!("sf-guest-sessions-{}-{index}", std::process::id()))
            }
            Err(error) => {
                tracing::warn!(
                    root = %root.display(),
                    error = %error,
                    "failed to create session directory"
                );
                root
            }
        }
    }
}

fn session_dir(root: &Path, session_id: SessionId) -> PathBuf {
    root.join(session_id.to_string())
}

fn read_acp_session(root: &Path, session_id: SessionId) -> Result<StoredAcpSession, String> {
    let path = session_dir(root, session_id).join(ACP_SESSION_FILE_NAME);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("cannot resume session: missing {}", path.display()));
        }
        Err(error) => {
            return Err(format!(
                "cannot resume session: failed to read {}: {error}",
                path.display()
            ));
        }
    };
    serde_json::from_str(&raw)
        .map_err(|error| format!("cannot resume session: invalid {}: {error}", path.display()))
}

fn write_acp_session(
    root: &Path,
    session_id: SessionId,
    stored: &StoredAcpSession,
    user: Option<RunUser>,
) -> Result<(), String> {
    let dir = session_dir(root, session_id);
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("failed to create session directory: {error}"))?;
    std::fs::set_permissions(&dir, Permissions::from_mode(SESSION_DIR_MODE))
        .map_err(|error| format!("failed to set session directory mode: {error}"))?;
    if let Some(user) = user {
        chown(&dir, Some(user.uid), Some(user.gid))
            .map_err(|error| format!("failed to set session directory owner: {error}"))?;
    }
    let path = dir.join(ACP_SESSION_FILE_NAME);
    let contents = serde_json::to_vec(stored)
        .map_err(|error| format!("failed to encode {}: {error}", path.display()))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(ACP_SESSION_FILE_MODE)
        .open(&path)
        .map_err(|error| format!("failed to create {}: {error}", path.display()))?;
    if let Some(user) = user {
        chown(&path, Some(user.uid), Some(user.gid))
            .map_err(|error| format!("failed to set {} owner: {error}", path.display()))?;
    }
    std::fs::set_permissions(&path, Permissions::from_mode(ACP_SESSION_FILE_MODE))
        .map_err(|error| format!("failed to set {} mode: {error}", path.display()))?;
    file.write_all(&contents)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("failed to sync {}: {error}", path.display()))?;
    drop(file);
    let dir_handle =
        File::open(&dir).map_err(|error| format!("failed to open session directory: {error}"))?;
    dir_handle
        .sync_all()
        .map_err(|error| format!("failed to sync session directory: {error}"))?;
    tracing::debug!(session_id = %session_id, "acp session record written");
    Ok(())
}

impl SessionHost {
    /// Creates a host with no running sessions.
    #[must_use]
    pub fn new() -> Self {
        Self::with_agent_commands(BTreeMap::new())
    }

    /// Creates a host that launches the given agents with the given command
    /// lines (program then arguments) instead of their built-in commands.
    ///
    /// The agent's environment (its gateway configuration) is unchanged. This
    /// is how tests substitute a scripted agent.
    #[must_use]
    pub fn with_agent_commands(agent_commands: BTreeMap<String, Vec<String>>) -> Self {
        Self::with_options(SessionHostOptions {
            agent_commands,
            gateway_override: None,
            egress_proxy: None,
            defaults: ImageDefaults::default(),
            agent_image: AgentImage::NotMounted,
        })
    }

    /// Creates a host with the given options.
    #[must_use]
    pub fn with_options(options: SessionHostOptions) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HostInner {
                sessions: HashMap::new(),
            })),
            agent_commands: Arc::new(options.agent_commands),
            gateway_override: options.gateway_override,
            egress_proxy: options.egress_proxy,
            defaults: options.defaults,
            agent_image: options.agent_image,
            sessions_root: default_sessions_root(),
            ca_bundle_ca: Mutex::new(None),
            goal_mount: crate::goal_files::GoalMount::new(),
        }
    }

    /// Uses an alternate root for session instruction files in tests.
    #[cfg(test)]
    pub(crate) fn with_sessions_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.sessions_root = root.into();
        self
    }

    pub(crate) fn prepare_exec(
        &self,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    ) -> (BTreeMap<String, String>, Option<String>, Option<RunUser>) {
        let request = env;
        let computer = self.computer_env();
        let proxy = self.proxy_env();
        let mut env = merge_env(&self.defaults.env, &computer, &proxy, &request);
        self.apply_ca_env(&mut env, &[&computer, &request]);
        let cwd = cwd.or_else(|| self.defaults.working_dir.clone());
        (env, cwd, self.defaults.user)
    }

    pub(crate) fn apply_ca_env(
        &self,
        env: &mut BTreeMap<String, String>,
        explicit: &[&BTreeMap<String, String>],
    ) {
        let Some(ca) = crate::ca::read_node_ca() else {
            return;
        };
        {
            let mut cached = lock(&self.ca_bundle_ca);
            if cached.as_deref() != Some(ca.as_slice()) {
                if let Err(error) = crate::ca::write_bundle(&self.defaults.env, &ca) {
                    tracing::warn!(error = %error, "failed to build ca bundle");
                    return;
                }
                *cached = Some(ca);
            }
        }
        crate::ca::apply_env(env, explicit, &crate::ca::ca_env_values());
    }

    pub(crate) fn default_user(&self) -> Option<RunUser> {
        self.defaults.user
    }

    fn computer_env(&self) -> BTreeMap<String, String> {
        match load_computer_env(Path::new(COMPUTER_ENV_PATH)) {
            Ok(env) => env,
            Err(error) => {
                tracing::warn!(error = %error, "failed to load computer environment");
                BTreeMap::new()
            }
        }
    }

    fn proxy_env(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        self.apply_egress_proxy_env(&mut env);
        env
    }

    /// Adds the egress proxy environment variables to `env` for names not
    /// already set in it.
    pub(crate) fn apply_egress_proxy_env(&self, env: &mut BTreeMap<String, String>) {
        let Some(address) = &self.egress_proxy else {
            return;
        };
        let url = format!("http://{address}");
        for name in PROXY_ENV_VARS {
            env.entry(name.to_string()).or_insert_with(|| url.clone());
        }
        for name in NO_PROXY_ENV_VARS {
            env.entry(name.to_string())
                .or_insert_with(|| NO_PROXY_VALUE.to_string());
        }
    }

    /// Mounts the goal file store at `path`.
    pub(crate) async fn mount_goal_files(&self, path: &str) -> Result<(), String> {
        self.goal_mount.mount(path).await
    }

    /// Starts a session's agent, or reattaches to it if it is already running.
    pub(crate) async fn start(&self, request: SessionStart, outbox: &Outbox) -> Result<(), String> {
        if let AgentImage::Unavailable { message } = &self.agent_image {
            return Err(message.clone());
        }
        let existing = {
            let mut inner = lock(&self.inner);
            match inner.sessions.get(&request.session_id) {
                Some(SessionSlot::Running(handle)) => Some(Ok(Arc::clone(handle))),
                Some(SessionSlot::Starting) => Some(Err("session is already starting".to_string())),
                None => {
                    inner
                        .sessions
                        .insert(request.session_id, SessionSlot::Starting);
                    None
                }
            }
        };
        match existing {
            Some(Ok(handle)) => {
                crate::goal_files::set_session_token(
                    request.session_id,
                    request.goal_file_token.as_deref(),
                );
                return attach(&handle, outbox).await;
            }
            Some(Err(message)) => return Err(message),
            None => {}
        }
        crate::goal_files::set_session_token(
            request.session_id,
            request.goal_file_token.as_deref(),
        );

        let prepared = match self.launch_and_setup(&request).await {
            Ok(prepared) => prepared,
            Err(message) => {
                let mut inner = lock(&self.inner);
                if matches!(
                    inner.sessions.get(&request.session_id),
                    Some(SessionSlot::Starting)
                ) {
                    inner.sessions.remove(&request.session_id);
                }
                crate::goal_files::clear_session_token(request.session_id);
                return Err(message);
            }
        };
        let (connection, acp_session_id, cwd, instructions, acp_agent) = prepared;
        let client = connection.client();
        let (tx, commands) = mpsc::channel::<Command>(COMMAND_CAPACITY);
        let (internal_tx, internal) = mpsc::channel::<Internal>(INTERNAL_CAPACITY);
        let handle = Arc::new(SessionHandle { tx });
        {
            let mut inner = lock(&self.inner);
            inner
                .sessions
                .insert(request.session_id, SessionSlot::Running(handle));
        }
        let first_local_seq = if request.next_local_seq == 0 {
            1
        } else {
            request.next_local_seq
        };
        let actor = SessionActor {
            session_id: request.session_id,
            acp_session_id,
            cwd,
            agent: request.agent,
            model: request.model,
            instructions,
            acp_agent,
            inner: Arc::clone(&self.inner),
            connection,
            client,
            attached: Some(outbox.downgrade()),
            buffer: VecDeque::new(),
            next_local_seq: first_local_seq,
            run: None,
            started_runs: VecDeque::new(),
            text: String::new(),
            thought: String::new(),
            tool_calls: HashMap::new(),
            approvals: HashMap::new(),
            answered_approvals: HashSet::new(),
            saw_output: false,
            internal_tx,
        };
        tokio::spawn(async move {
            actor.run(commands, internal).await;
        });
        Ok(())
    }

    async fn launch_and_setup(
        &self,
        request: &SessionStart,
    ) -> Result<
        (
            AcpConnection,
            String,
            String,
            Option<SessionInstructions>,
            Option<sf_proto::AcpAgentInfo>,
        ),
        String,
    > {
        let stored = if request.resume {
            Some(read_acp_session(&self.sessions_root, request.session_id)?)
        } else {
            None
        };
        let agent = stored
            .as_ref()
            .map_or_else(|| request.agent.clone(), |session| session.agent.clone());
        let gateway_url = match &self.gateway_override {
            Some(address) => rewrite_gateway_url(&request.gateway_url, address)?,
            None => request.gateway_url.clone(),
        };
        let instructions = if request.instructions.is_empty() {
            None
        } else {
            Some(instructions::write(
                &self.sessions_root,
                request.session_id,
                &request.instructions,
                self.defaults.user,
            )?)
        };
        let mut command = agent_command_with_tools(
            &agent,
            &request.model,
            &gateway_url,
            &request.gateway_token,
            request.gateway_api,
            instructions.as_ref().map(SessionInstructions::file),
            request.goal_tools,
            request.memory_tools,
        )
        .map_err(|error| error.to_string())?;
        if let Some(argv) = self.agent_commands.get(&agent) {
            let (program, args) = argv
                .split_first()
                .ok_or_else(|| format!("command override for agent {agent} is empty"))?;
            command.program = program.clone();
            command.args = args.to_vec();
        }
        let override_name = format!("SF_AGENT_COMMAND_{}", agent.to_uppercase());
        let has_override =
            self.agent_commands.contains_key(&agent) || std::env::var(&override_name).is_ok();
        if !has_override && let AgentImage::Available { binary } = &self.agent_image {
            command.program = binary.clone();
        }
        let request_env = std::mem::take(&mut command.env);
        let computer = self.computer_env();
        let proxy = self.proxy_env();
        command.env = merge_env(&self.defaults.env, &computer, &proxy, &request_env);
        self.apply_ca_env(&mut command.env, &[&computer, &request_env]);
        command
            .env
            .insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
        let cwd = if let Some(session) = &stored {
            session.cwd.clone()
        } else if request.cwd.is_empty() {
            self.defaults
                .working_dir
                .clone()
                .unwrap_or_else(|| "/workspace".to_owned())
        } else if request.cwd == "/workspace"
            && let Some(working_dir) = &self.defaults.working_dir
            && !Path::new(&request.cwd).exists()
        {
            working_dir.clone()
        } else {
            request.cwd.clone()
        };
        ensure_working_dir(&cwd, self.defaults.user)?;
        let mut connection = AcpConnection::spawn_with_session(
            &command,
            &cwd,
            self.defaults.user,
            Some(request.session_id),
        )
        .map_err(|error| error.to_string())?;
        let client = connection.client();
        let initialized = client
            .request("initialize", initialize_params())
            .await
            .map_err(|error| error.to_string())?;
        if initialized.get("protocolVersion").and_then(Value::as_u64) != Some(1) {
            return Err("agent does not support acp protocol version 1".to_string());
        }
        let acp_agent = initialized
            .get("agentInfo")
            .map(|info| sf_proto::AcpAgentInfo {
                name: info
                    .get("name")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                version: info
                    .get("version")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
            });
        let (created, acp_session_id) = if let Some(session) = stored {
            let capabilities = initialized.get("agentCapabilities");
            let advertises_resume = capabilities
                .and_then(|caps| caps.get("sessionCapabilities"))
                .and_then(|caps| caps.get("resume"))
                .is_some();
            let advertises_load = capabilities
                .and_then(|caps| caps.get("loadSession"))
                .and_then(Value::as_bool)
                == Some(true);
            let method = if advertises_resume {
                "session/resume"
            } else if advertises_load {
                "session/load"
            } else {
                return Err(
                    "cannot resume session: agent advertises neither session/resume nor session/load"
                        .to_string(),
                );
            };
            let params = json!({
                "sessionId": session.acp_session_id,
                "cwd": session.cwd,
                "mcpServers": [],
            });
            tracing::info!(
                session_id = %request.session_id,
                method = %method,
                "resuming acp session"
            );
            let created = request_discarding_updates(&mut connection, &client, method, params)
                .await
                .map_err(|error| error.to_string())?;
            (created, session.acp_session_id)
        } else {
            let created = client
                .request("session/new", json!({"cwd": cwd, "mcpServers": []}))
                .await
                .map_err(|error| error.to_string())?;
            let acp_session_id = created
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| "agent did not return a session id".to_string())?
                .to_string();
            let stored = StoredAcpSession {
                acp_session_id: acp_session_id.clone(),
                cwd: cwd.clone(),
                agent,
            };
            write_acp_session(
                &self.sessions_root,
                request.session_id,
                &stored,
                self.defaults.user,
            )?;
            (created, acp_session_id)
        };
        let has_model_option = created
            .get("configOptions")
            .and_then(Value::as_array)
            .is_some_and(|options| {
                options
                    .iter()
                    .any(|option| option.get("id").and_then(Value::as_str) == Some("model"))
            });
        if has_model_option {
            let value = format!("sf/{}", request.model);
            client
                .request(
                    "session/set_config_option",
                    json!({
                        "sessionId": acp_session_id,
                        "configId": "model",
                        "value": value,
                    }),
                )
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok((connection, acp_session_id, cwd, instructions, acp_agent))
    }

    /// Attaches to a running session and resends its buffered events.
    ///
    /// Never launches an agent. Answers that the session is already starting
    /// or not running when no running agent exists.
    pub(crate) async fn attach(
        &self,
        session_id: SessionId,
        outbox: &Outbox,
    ) -> Result<(), String> {
        let existing = {
            let inner = lock(&self.inner);
            match inner.sessions.get(&session_id) {
                Some(SessionSlot::Running(handle)) => Ok(Arc::clone(handle)),
                Some(SessionSlot::Starting) => Err("session is already starting".to_string()),
                None => Err("session is not running".to_string()),
            }
        };
        match existing {
            Ok(handle) => attach(&handle, outbox).await,
            Err(message) => Err(message),
        }
    }

    /// Sends a prompt to a session's agent.
    pub(crate) async fn prompt(
        &self,
        session_id: SessionId,
        run_id: RunId,
        text: String,
    ) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let (reply, response) = oneshot::channel();
        handle
            .tx
            .send(Command::Prompt {
                run_id,
                text,
                reply,
            })
            .await
            .map_err(|_| "session is not running".to_string())?;
        response
            .await
            .map_err(|_| "session is not running".to_string())?
    }

    /// Cancels the session's current run.
    pub(crate) async fn cancel(&self, session_id: SessionId) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let (reply, response) = oneshot::channel();
        handle
            .tx
            .send(Command::Cancel { reply })
            .await
            .map_err(|_| "session is not running".to_string())?;
        response
            .await
            .map_err(|_| "session is not running".to_string())?
    }

    /// Answers a pending approval request.
    pub(crate) async fn approval_respond(
        &self,
        session_id: SessionId,
        approval_id: ApprovalId,
        allowed: bool,
    ) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let (reply, response) = oneshot::channel();
        handle
            .tx
            .send(Command::ApprovalRespond {
                approval_id,
                allowed,
                reply,
            })
            .await
            .map_err(|_| "session is not running".to_string())?;
        response
            .await
            .map_err(|_| "session is not running".to_string())?
    }

    /// Drops events acknowledged by the control plane from the session buffer.
    pub(crate) async fn events_ack(&self, session_id: SessionId, local_seq: u64) {
        let Ok(handle) = self.handle(session_id) else {
            return;
        };
        let (reply, response) = oneshot::channel();
        if handle
            .tx
            .send(Command::EventsAck { local_seq, reply })
            .await
            .is_ok()
        {
            let _ = response.await;
        }
    }

    fn handle(&self, session_id: SessionId) -> Result<Arc<SessionHandle>, String> {
        let inner = lock(&self.inner);
        match inner.sessions.get(&session_id) {
            Some(SessionSlot::Running(handle)) => Ok(Arc::clone(handle)),
            _ => Err("session is not running".to_string()),
        }
    }
}

impl Default for SessionHost {
    fn default() -> Self {
        Self::new()
    }
}

async fn attach(handle: &SessionHandle, outbox: &Outbox) -> Result<(), String> {
    let (reply, response) = oneshot::channel();
    handle
        .tx
        .send(Command::Attach {
            outbox: outbox.downgrade(),
            reply,
        })
        .await
        .map_err(|_| "session is not running".to_string())?;
    response
        .await
        .map_err(|_| "session is not running".to_string())?
}

fn initialize_params() -> Value {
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
    })
}

async fn discard_setup_incoming(client: &AcpClient, event: AgentIncoming) -> Result<(), AcpError> {
    match event {
        AgentIncoming::Notification { method, .. } => {
            tracing::debug!(method = %method, "discarding acp notification during session setup");
            Ok(())
        }
        AgentIncoming::Request { id, method, .. } => {
            tracing::debug!(method = %method, "discarding acp request during session setup");
            client.respond_error(id, -32601, "method not found").await
        }
        AgentIncoming::Exited { reason } => Err(AcpError::Exited(reason)),
    }
}

async fn request_discarding_updates(
    connection: &mut AcpConnection,
    client: &AcpClient,
    method: &str,
    params: Value,
) -> Result<Value, AcpError> {
    let mut response = client.start_request(method, params).await?;
    loop {
        tokio::select! {
            result = &mut response => {
                while let Some(event) = connection.try_recv() {
                    discard_setup_incoming(client, event).await?;
                }
                return match result {
                    Ok(result) => result,
                    Err(_) => Err(AcpError::Exited("agent connection closed".to_string())),
                };
            }
            incoming = connection.recv() => {
                match incoming {
                    Some(event) => discard_setup_incoming(client, event).await?,
                    None => return Err(AcpError::Exited("agent connection closed".to_string())),
                }
            }
        }
    }
}

struct SessionActor {
    session_id: SessionId,
    acp_session_id: String,
    cwd: String,
    agent: String,
    model: String,
    instructions: Option<SessionInstructions>,
    acp_agent: Option<sf_proto::AcpAgentInfo>,
    inner: Arc<Mutex<HostInner>>,
    connection: AcpConnection,
    client: Arc<AcpClient>,
    attached: Option<WeakOutbox>,
    buffer: VecDeque<BufferedEvent>,
    next_local_seq: u64,
    run: Option<RunState>,
    started_runs: VecDeque<RunId>,
    text: String,
    thought: String,
    tool_calls: HashMap<String, ToolCallState>,
    approvals: HashMap<ApprovalId, PendingApproval>,
    answered_approvals: HashSet<ApprovalId>,
    saw_output: bool,
    internal_tx: mpsc::Sender<Internal>,
}

impl SessionActor {
    async fn run(
        mut self,
        mut commands: mpsc::Receiver<Command>,
        mut internal: mpsc::Receiver<Internal>,
    ) {
        self.emit_durable(
            None,
            EventBody::SessionStarted {
                agent: self.agent.clone(),
                model: self.model.clone(),
            },
        )
        .await;
        loop {
            tokio::select! {
                command = commands.recv() => {
                    match command {
                        Some(command) => {
                            if !self.handle_command(command).await {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                message = internal.recv() => {
                    if let Some(message) = message
                        && !self.handle_internal(message).await
                    {
                        break;
                    }
                }
                event = self.connection.recv() => {
                    match event {
                        Some(event) => {
                            if !self.handle_agent(event).await {
                                break;
                            }
                        }
                        None => {
                            self.handle_exit("agent connection closed".to_string()).await;
                            break;
                        }
                    }
                }
            }
        }
    }

    async fn handle_command(&mut self, command: Command) -> bool {
        match command {
            Command::Attach { outbox, reply } => {
                self.attached = Some(outbox);
                self.resend_buffer().await;
                let result = if self.run.is_some() {
                    Ok(())
                } else {
                    self.wait_until_agent_ready().await
                };
                let _ = reply.send(result);
                true
            }
            Command::Prompt {
                run_id,
                text,
                reply,
            } => {
                let result = self.start_prompt(run_id, &text).await;
                let _ = reply.send(result);
                true
            }
            Command::Cancel { reply } => {
                let result = self.cancel().await;
                let _ = reply.send(result);
                true
            }
            Command::ApprovalRespond {
                approval_id,
                allowed,
                reply,
            } => {
                let result = self.respond_approval(approval_id, allowed).await;
                let _ = reply.send(result);
                true
            }
            Command::EventsAck { local_seq, reply } => {
                while self
                    .buffer
                    .front()
                    .is_some_and(|buffered| buffered.local_seq <= local_seq)
                {
                    self.buffer.pop_front();
                }
                let _ = reply.send(());
                true
            }
        }
    }

    async fn handle_internal(&mut self, message: Internal) -> bool {
        match message {
            Internal::PromptFinished { run_id, result } => {
                while let Some(event) = self.connection.try_recv() {
                    if !self.handle_agent(event).await {
                        return false;
                    }
                }
                if self.run.as_ref().is_some_and(|run| run.run_id == run_id) {
                    self.finish_run(result).await;
                }
                true
            }
        }
    }

    async fn handle_agent(&mut self, event: AgentIncoming) -> bool {
        match event {
            AgentIncoming::Notification { method, params } => {
                if method == "session/update" {
                    self.handle_session_update(params).await;
                } else {
                    tracing::debug!(method = %method, "ignoring acp notification");
                }
                true
            }
            AgentIncoming::Request { id, method, params } => {
                if method == "session/request_permission" {
                    self.handle_permission(id, params).await;
                } else {
                    let _ = self
                        .client
                        .respond_error(id, -32601, "method not found")
                        .await;
                }
                true
            }
            AgentIncoming::Exited { reason } => {
                self.handle_exit(reason).await;
                false
            }
        }
    }

    async fn handle_exit(&mut self, reason: String) {
        {
            let mut inner = lock(&self.inner);
            inner.sessions.remove(&self.session_id);
        }
        crate::goal_files::clear_session_token(self.session_id);
        self.instructions = None;
        self.approvals.clear();
        let run_id = self.current_run_id();
        self.flush_messages(run_id).await;
        if let Some(run) = self.run.take() {
            self.emit_durable(
                Some(run.run_id),
                EventBody::RunFailed {
                    error: reason.clone(),
                },
            )
            .await;
        }
        self.emit_durable(
            None,
            EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(reason),
            },
        )
        .await;
    }

    async fn wait_until_agent_ready(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + AGENT_READY_TIMEOUT;
        let mut last_error = String::new();
        let mut attempts = 0_u32;
        loop {
            attempts = attempts.saturating_add(1);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::warn!(
                    session_id = %self.session_id,
                    attempts,
                    error = %last_error,
                    "agent did not become ready"
                );
                return Err(format!("agent did not become ready: {last_error}"));
            }
            let (request_id, response) = match self
                .client
                .start_request_with_id("session/list", json!({"cwd": self.cwd}))
                .await
            {
                Ok(started) => started,
                Err(error) => {
                    tracing::warn!(
                        session_id = %self.session_id,
                        attempts,
                        error = %error,
                        "agent readiness request failed"
                    );
                    return Err(format!("agent did not become ready: {error}"));
                }
            };
            match timeout(remaining, response).await {
                Ok(Ok(Ok(_result))) => return Ok(()),
                Ok(Ok(Err(error))) if is_server_unavailable(&error) => {
                    last_error = error.to_string();
                }
                Ok(Ok(Err(AcpError::Rpc { .. }))) => return Ok(()),
                Ok(Ok(Err(error))) => return Err(format!("agent did not become ready: {error}")),
                Ok(Err(_)) => {
                    return Err("agent connection closed while checking readiness".to_string());
                }
                Err(_) => {
                    self.client.forget_request(request_id);
                    last_error = "timed out waiting for session/list".to_string();
                }
            }
            tracing::debug!(
                session_id = %self.session_id,
                attempts,
                error = %last_error,
                "agent not ready; retrying"
            );
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::warn!(
                    session_id = %self.session_id,
                    attempts,
                    error = %last_error,
                    "agent did not become ready"
                );
                return Err(format!("agent did not become ready: {last_error}"));
            }
            sleep(AGENT_READY_RETRY_DELAY.min(remaining)).await;
        }
    }

    async fn start_prompt(&mut self, run_id: RunId, text: &str) -> Result<(), String> {
        if self.started_runs.contains(&run_id) {
            return Ok(());
        }
        if self.run.is_some() {
            return Err("a run is already in progress".to_string());
        }
        if self.started_runs.len() == MAX_STARTED_RUNS {
            self.started_runs.pop_front();
        }
        self.started_runs.push_back(run_id);
        self.run = Some(RunState { run_id });
        self.saw_output = false;
        self.emit_durable(Some(run_id), EventBody::RunStarted).await;
        self.emit_durable(
            Some(run_id),
            EventBody::MessageCompleted {
                role: Role::User,
                channel: Channel::Text,
                text: text.to_string(),
            },
        )
        .await;
        let params = json!({
            "sessionId": self.acp_session_id,
            "prompt": [{"type": "text", "text": text}],
        });
        match self.client.start_request("session/prompt", params).await {
            Ok(response) => {
                let internal_tx = self.internal_tx.clone();
                tokio::spawn(async move {
                    let result = match response.await {
                        Ok(result) => result,
                        Err(_) => Err(AcpError::Exited("agent connection closed".to_string())),
                    };
                    let _ = internal_tx
                        .send(Internal::PromptFinished { run_id, result })
                        .await;
                });
                Ok(())
            }
            Err(error) => {
                self.finish_run(Err(error)).await;
                Ok(())
            }
        }
    }

    async fn finish_run(&mut self, result: Result<Value, AcpError>) {
        let Some(run) = self.run.take() else {
            return;
        };
        self.flush_messages(Some(run.run_id)).await;
        match result {
            Ok(value) => match parse_stop_reason(&value) {
                Ok(StopReason::Refusal) => {
                    self.emit_durable(
                        Some(run.run_id),
                        EventBody::RunFailed {
                            error: "the model refused the request".to_owned(),
                        },
                    )
                    .await;
                }
                Ok(stop_reason)
                    if !self.saw_output
                        && !matches!(
                            stop_reason,
                            StopReason::Cancelled | StopReason::BudgetExhausted
                        ) =>
                {
                    self.emit_durable(
                        Some(run.run_id),
                        EventBody::RunFailed {
                            error: "turn produced no assistant output and no tool call".to_owned(),
                        },
                    )
                    .await;
                }
                Ok(stop_reason) => {
                    self.emit_durable(Some(run.run_id), EventBody::RunCompleted { stop_reason })
                        .await;
                }
                Err(error) => {
                    self.emit_durable(Some(run.run_id), EventBody::RunFailed { error })
                        .await;
                }
            },
            Err(error) => {
                if is_budget_error(&error) {
                    self.emit_durable(
                        Some(run.run_id),
                        EventBody::RunCompleted {
                            stop_reason: StopReason::BudgetExhausted,
                        },
                    )
                    .await;
                } else {
                    self.emit_durable(
                        Some(run.run_id),
                        EventBody::RunFailed {
                            error: error.to_string(),
                        },
                    )
                    .await;
                }
            }
        }
    }

    async fn cancel(&mut self) -> Result<(), String> {
        let params = json!({"sessionId": self.acp_session_id});
        self.client
            .notify("session/cancel", params)
            .await
            .map_err(|error| error.to_string())?;
        let approvals: Vec<PendingApproval> = self.approvals.drain().map(|(_, a)| a).collect();
        for approval in approvals {
            let _ = self
                .client
                .respond_result(
                    approval.request_id,
                    json!({"outcome": {"outcome": "cancelled"}}),
                )
                .await;
        }
        Ok(())
    }

    async fn respond_approval(
        &mut self,
        approval_id: ApprovalId,
        allowed: bool,
    ) -> Result<(), String> {
        let Some(approval) = self.approvals.remove(&approval_id) else {
            if self.answered_approvals.contains(&approval_id) {
                return Ok(());
            }
            return Err("unknown approval id".to_string());
        };
        let exact = if allowed { "allow_once" } else { "reject_once" };
        let prefix = if allowed { "allow_" } else { "reject_" };
        let selected = approval
            .options
            .iter()
            .find(|option| option.kind == exact)
            .or_else(|| {
                approval
                    .options
                    .iter()
                    .find(|option| option.kind.starts_with(prefix))
            });
        let result = match selected {
            Some(option) => json!({
                "outcome": {
                    "outcome": "selected",
                    "optionId": option.option_id.clone(),
                }
            }),
            None => json!({"outcome": {"outcome": "cancelled"}}),
        };
        self.client
            .respond_result(approval.request_id, result)
            .await
            .map_err(|error| error.to_string())?;
        self.answered_approvals.insert(approval_id);
        Ok(())
    }

    async fn handle_session_update(&mut self, params: Value) {
        let Some(update) = params.get("update") else {
            return;
        };
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return;
        };
        match kind {
            "agent_message_chunk" => {
                let run_id = self.current_run_id();
                self.flush_thought(run_id).await;
                if let Some(text) = text_content(update.get("content"))
                    && !text.is_empty()
                {
                    self.saw_output = true;
                    self.emit_live(EventBody::MessageDelta {
                        role: Role::Assistant,
                        channel: Channel::Text,
                        text: text.clone(),
                    })
                    .await;
                    self.text.push_str(&text);
                }
            }
            "agent_thought_chunk" => {
                let run_id = self.current_run_id();
                self.flush_text(run_id).await;
                if let Some(text) = text_content(update.get("content"))
                    && !text.is_empty()
                {
                    self.saw_output = true;
                    self.emit_live(EventBody::MessageDelta {
                        role: Role::Assistant,
                        channel: Channel::Thought,
                        text: text.clone(),
                    })
                    .await;
                    self.thought.push_str(&text);
                }
            }
            "tool_call" => {
                let run_id = self.current_run_id();
                self.flush_messages(run_id).await;
                self.handle_tool_call(update, false).await;
            }
            "tool_call_update" => {
                let run_id = self.current_run_id();
                self.flush_messages(run_id).await;
                self.handle_tool_call(update, true).await;
            }
            "plan" => {
                let run_id = self.current_run_id();
                self.flush_messages(run_id).await;
                self.handle_plan(update).await;
            }
            _ => {
                let run_id = self.current_run_id();
                self.flush_messages(run_id).await;
            }
        }
    }

    async fn handle_tool_call(&mut self, update: &Value, _is_update: bool) {
        let Some(tool_call_id) = update.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        self.saw_output = true;
        let entry = self.tool_calls.entry(tool_call_id.to_string()).or_default();
        entry.apply(update, &self.cwd);
        let title = entry.title.clone();
        let kind = entry.kind;
        let status = entry.status;
        let output = if entry.output.is_empty() {
            None
        } else {
            Some(entry.output.clone())
        };
        let run_id = self.current_run_id();
        self.emit_durable(
            run_id,
            EventBody::ToolCall {
                tool_call_id: tool_call_id.to_string(),
                title,
                kind,
                status,
                output,
                output_blob: None,
            },
        )
        .await;
    }

    async fn handle_plan(&mut self, update: &Value) {
        let Some(entries) = update.get("entries").and_then(Value::as_array) else {
            return;
        };
        self.saw_output = true;
        let entries: Vec<PlanEntry> = entries
            .iter()
            .map(|entry| PlanEntry {
                content: entry
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                status: entry
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("pending")
                    .to_string(),
            })
            .collect();
        let run_id = self.current_run_id();
        self.emit_durable(run_id, EventBody::PlanUpdated { entries })
            .await;
    }

    async fn handle_permission(&mut self, request_id: Value, params: Value) {
        let tool_call = params.get("toolCall");
        let tool_call_id = tool_call
            .and_then(|call| call.get("toolCallId"))
            .and_then(Value::as_str);
        let title = tool_call
            .and_then(|call| call.get("title"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .filter(|title| !title.is_empty())
            .or_else(|| {
                tool_call_id
                    .and_then(|id| self.tool_calls.get(id))
                    .map(|state| state.title.clone())
                    .filter(|title| !title.is_empty())
            })
            .unwrap_or_else(|| "tool call".to_string());
        let options: Vec<PermissionOption> = params
            .get("options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .filter_map(|option| {
                        let option_id = option.get("optionId").and_then(Value::as_str)?;
                        let kind = option.get("kind").and_then(Value::as_str)?;
                        Some(PermissionOption {
                            option_id: option_id.to_string(),
                            kind: kind.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let approval_id = ApprovalId::new();
        self.approvals.insert(
            approval_id,
            PendingApproval {
                request_id,
                options,
            },
        );
        let run_id = self.current_run_id();
        self.emit_durable(
            run_id,
            EventBody::ApprovalRequested {
                approval_id,
                summary: title,
            },
        )
        .await;
    }

    fn current_run_id(&self) -> Option<RunId> {
        self.run.as_ref().map(|run| run.run_id)
    }

    async fn flush_text(&mut self, run_id: Option<RunId>) {
        if self.text.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.text);
        self.emit_durable(
            run_id,
            EventBody::MessageCompleted {
                role: Role::Assistant,
                channel: Channel::Text,
                text,
            },
        )
        .await;
    }

    async fn flush_thought(&mut self, run_id: Option<RunId>) {
        if self.thought.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.thought);
        self.emit_durable(
            run_id,
            EventBody::MessageCompleted {
                role: Role::Assistant,
                channel: Channel::Thought,
                text,
            },
        )
        .await;
    }

    async fn flush_messages(&mut self, run_id: Option<RunId>) {
        self.flush_text(run_id).await;
        self.flush_thought(run_id).await;
    }

    async fn emit_durable(&mut self, run_id: Option<RunId>, body: EventBody) {
        let event = NewSessionEvent {
            run_id,
            ts: OffsetDateTime::now_utc(),
            body,
        };
        let local_seq = self.next_local_seq;
        self.next_local_seq += 1;
        self.buffer.push_back(BufferedEvent {
            local_seq,
            event: event.clone(),
        });
        while self.buffer.len() > MAX_BUFFERED_EVENTS {
            if let Some(dropped) = self.buffer.pop_front() {
                tracing::warn!(
                    session_id = %self.session_id,
                    local_seq = dropped.local_seq,
                    "session event buffer full; dropping oldest event"
                );
            }
        }
        let message = sf_proto::guest::GuestResponse::SessionEvents {
            session_id: self.session_id,
            first_local_seq: local_seq,
            events: vec![event],
            acp_agent: self.acp_agent.clone(),
        };
        self.send_attached(message).await;
    }

    async fn emit_live(&mut self, body: EventBody) {
        let event = NewSessionEvent {
            run_id: self.current_run_id(),
            ts: OffsetDateTime::now_utc(),
            body,
        };
        let message = sf_proto::guest::GuestResponse::SessionLive {
            session_id: self.session_id,
            event,
        };
        self.send_attached(message).await;
    }

    async fn send_attached(&mut self, message: sf_proto::guest::GuestResponse) {
        let Some(outbox) = self.attached.clone() else {
            return;
        };
        if outbox.send_message(message).await.is_err() {
            self.attached = None;
        }
    }

    async fn resend_buffer(&mut self) {
        let Some(first) = self.buffer.front() else {
            return;
        };
        let first_local_seq = first.local_seq;
        let events: Vec<NewSessionEvent> = self
            .buffer
            .iter()
            .map(|buffered| buffered.event.clone())
            .collect();
        let message = sf_proto::guest::GuestResponse::SessionEvents {
            session_id: self.session_id,
            first_local_seq,
            events,
            acp_agent: self.acp_agent.clone(),
        };
        self.send_attached(message).await;
    }
}

fn is_server_unavailable(error: &AcpError) -> bool {
    matches!(
        error,
        AcpError::Rpc { code, message }
            if *code == -32603 && message.contains("OpenCode server is unavailable")
    )
}

fn is_budget_error(error: &AcpError) -> bool {
    match error {
        AcpError::Rpc { message, .. } => {
            let lower = message.to_ascii_lowercase();
            lower.contains("budget exhausted") || lower.contains("budget_exhausted")
        }
        _ => false,
    }
}

fn parse_stop_reason(value: &Value) -> Result<StopReason, String> {
    let reason = value
        .get("stopReason")
        .and_then(Value::as_str)
        .ok_or_else(|| "agent response did not include a stop reason".to_string())?;
    match reason {
        "end_turn" => Ok(StopReason::EndTurn),
        "max_tokens" => Ok(StopReason::MaxTokens),
        "max_turn_requests" => Ok(StopReason::MaxTurnRequests),
        "refusal" => Ok(StopReason::Refusal),
        "cancelled" => Ok(StopReason::Cancelled),
        other => Err(format!("unknown stop reason {other:?}")),
    }
}

fn text_content(value: Option<&Value>) -> Option<String> {
    let content = value?;
    if content.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    content
        .get("text")
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        time::Duration,
    };

    use sf_core::ids::{RunId, SessionId};
    use sf_core::session::{EventBody, StopReason};
    use sf_proto::codec::{Incoming, MAX_DATA_CHUNK, NodeSide};
    use sf_proto::guest::{GuestRequest, GuestResponse};
    use tokio::io::DuplexStream;

    use super::*;

    const TEST_TIMEOUT: Duration = Duration::from_secs(30);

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

    fn fake_agent_command() -> Option<Vec<String>> {
        let python = find_on_path("python3")?;
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_agent.py");
        Some(vec![
            python.to_string_lossy().into_owned(),
            script.to_string_lossy().into_owned(),
        ])
    }

    async fn recv_message(node: &mut NodeSide<DuplexStream>) -> GuestResponse {
        match node.recv().await.expect("recv") {
            Some(Incoming::Message(message)) => message,
            Some(Incoming::Data { stream_id, data }) => {
                panic!(
                    "expected message, got {} bytes on stream {stream_id}",
                    data.len()
                )
            }
            None => panic!("connection closed while waiting for a message"),
        }
    }

    #[tokio::test]
    async fn budget_exhausted_prompt_completes_run_with_budget_exhausted() {
        let Some(command) = fake_agent_command() else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::with_agent_commands(
                [("opencode".to_owned(), command)].into_iter().collect(),
            ));
            let (node_io, guest_io) = tokio::io::duplex(MAX_DATA_CHUNK * 8);
            let server = tokio::spawn(crate::server::serve(guest_io, host));
            let mut node = NodeSide::new(node_io);
            let session_id = SessionId::new();
            node.send(&GuestRequest::SessionStart {
                session_id,
                agent: "opencode".into(),
                model: "test-model".into(),
                gateway_url: "http://127.0.0.1:8080".into(),
                gateway_token: "secret-gateway-token".into(),
                goal_file_token: None,
                gateway_api: sf_proto::GatewayApi::default(),
                cwd: "/tmp".into(),
                instructions: String::new(),
                goal_tools: false,
                memory_tools: false,
                resume: false,
                next_local_seq: 0,
            })
            .await
            .expect("send session start");

            loop {
                if let GuestResponse::SessionEvents { events, .. } = recv_message(&mut node).await
                    && events
                        .iter()
                        .any(|event| matches!(event.body, EventBody::SessionStarted { .. }))
                {
                    break;
                }
            }

            node.send(&GuestRequest::SessionPrompt {
                session_id,
                run_id: RunId::new(),
                text: "broke".into(),
            })
            .await
            .expect("send session prompt");

            let terminal = loop {
                if let GuestResponse::SessionEvents { events, .. } = recv_message(&mut node).await {
                    let mut found = None;
                    for event in events {
                        if matches!(
                            event.body,
                            EventBody::RunCompleted { .. }
                                | EventBody::RunFailed { .. }
                                | EventBody::SessionEnded { .. }
                        ) {
                            found = Some(event.body);
                        }
                    }
                    if let Some(body) = found {
                        break body;
                    }
                }
            };
            assert_eq!(
                terminal,
                EventBody::RunCompleted {
                    stop_reason: StopReason::BudgetExhausted
                }
            );

            drop(node);
            server
                .await
                .expect("serve task panicked")
                .expect("serve returned an error");
        })
        .await
        .expect("test timed out");
    }
}
