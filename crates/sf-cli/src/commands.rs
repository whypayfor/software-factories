//! Implementations of the `sf` client commands.

use std::{
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use futures::StreamExt;
use serde::Serialize;
use sf_core::{
    authz::{BuiltinRole, Principal},
    compute::{EgressDefault, StopMode},
    ids::{ApprovalId, ComputerId, GoalId, PoolId, SecretId, SessionId, TeamId, UserId},
    session::{EventBody, SessionStatus, StopReason},
};
use sf_db::MinionId;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::{
    client::{
        AuditFilters, Client, ClientError, ComputerResponse, CreateComputerRequest,
        CreateGoalRequest, CreateGoalTaskRequest, CreateMinionRequest, CreateSecretRequest,
        CreateSessionRequest, GoalAgentResponse, GoalFileEntryResponse, GoalMessageResponse,
        GoalResponse, GoalTaskResponse, MinionResponse, RenameGoalFileRequest, SecretInjection,
        SessionResponse, StartGoalAgentRequest, StreamItem, UpdateGoalRequest,
        UpdateGoalTaskRequest, UpdateMinionRequest,
    },
    config::{Config, ConfigError, write_config},
    exec::{self, ExecError, TunnelEnd},
    render::Renderer,
};

const STARTING_REPORT_DELAY: Duration = Duration::from_secs(60);
const STARTING_REPORT_INTERVAL: Duration = Duration::from_secs(30);

/// Errors from running a CLI command.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    /// Configuration was missing or could not be read or written.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// An API call failed.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// Writing command output failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Serializing JSON output failed.
    #[error("failed to serialize json: {0}")]
    Json(#[from] serde_json::Error),
    /// No model was supplied for a run.
    #[error("missing model: pass --model or set SF_MODEL")]
    MissingModel,
    /// An exec or shell tunnel failed.
    #[error(transparent)]
    Exec(#[from] ExecError),
    /// A command argument was invalid.
    #[error("{0}")]
    InvalidArgument(String),
}

/// Options for `sf run`.
#[derive(Debug, Clone)]
pub struct RunOptions<'a> {
    /// Project slug.
    pub project: &'a str,
    /// Model as `provider/model`, or the minion default when `None`.
    pub model: Option<&'a str>,
    /// Minion to run as.
    pub minion: Option<MinionId>,
    /// Optional session title.
    pub title: Option<&'a str>,
    /// Print the session id and return without streaming.
    pub detach: bool,
    /// Keep the session open for more prompts after the run.
    pub keep: bool,
    /// Spend cap for the session, in micro-dollars.
    pub max_cost_micros: Option<u64>,
    /// Existing running computer to attach to.
    pub computer_id: Option<ComputerId>,
    /// Working directory for the agent.
    pub cwd: Option<&'a str>,
    /// Initial prompt.
    pub prompt: &'a str,
    /// Whether to colour output.
    pub color: bool,
    /// Whether to print one usage line per model call.
    pub verbose: bool,
}

/// Checks the credentials with `/v1/whoami` and writes the config file.
pub async fn login(
    client: &Client,
    config: &Config,
    config_path: &Path,
) -> Result<(), CommandError> {
    client.whoami().await?;
    write_config(config_path, config)?;
    Ok(())
}

/// Prints the authenticated principal and permissions.
pub async fn whoami(client: &Client, out: &mut impl Write) -> Result<(), CommandError> {
    let whoami = client.whoami().await?;
    let principal = match whoami.principal {
        Principal::User(id) => format!("user {id}"),
        Principal::ServiceAccount(id) => format!("service account {id}"),
    };
    writeln!(out, "principal: {principal}")?;
    writeln!(
        out,
        "org: {}",
        whoami
            .org
            .map_or_else(|| "-".to_owned(), |org| org.to_string())
    )?;
    writeln!(out, "instance admin: {}", whoami.instance_admin)?;
    writeln!(out, "permissions: {}", whoami.permissions.join(", "))?;
    Ok(())
}

/// Creates a session, streams its events and returns the process exit code.
pub async fn run(
    client: &Client,
    options: RunOptions<'_>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<i32, CommandError> {
    let session = client
        .create_session(
            options.project,
            &CreateSessionRequest {
                model: options.model.map(str::to_owned),
                minion: options.minion.map(|id| id.to_string()),
                prompt: Some(options.prompt.to_owned()),
                title: options.title.map(str::to_owned),
                end_when_idle: (!options.keep).then_some(true),
                max_cost_micros: options.max_cost_micros,
                computer_id: options.computer_id,
                cwd: options.cwd.map(str::to_owned),
            },
        )
        .await?;
    if options.detach {
        writeln!(out, "{}", session.id)?;
        return Ok(0);
    }
    let mut renderer = Renderer::new(options.color, options.verbose);
    let stream = client.stream_events(session.id, 0);
    futures::pin_mut!(stream);
    let mut progress = starting_progress();
    let mut saw_event = false;
    let mut failure = None;
    let mut cancel_sent = false;
    let mut ctrl_c = Box::pin(tokio::signal::ctrl_c());
    let exit_code = loop {
        tokio::select! {
            _ = progress.tick() => {
                if !saw_event {
                    report_still_starting(client, session.id, err).await?;
                }
            }
            item = stream.next() => {
                let Some(item) = item else {
                    failure.get_or_insert_with(|| {
                        "session stream ended before the run completed".to_owned()
                    });
                    break 2;
                };
                match item? {
                    StreamItem::Event(event) => {
                        saw_event = true;
                        renderer.render(&event, out)?;
                        out.flush()?;
                        if let Some(reason) = failure_reason(&event.body) {
                            failure = Some(reason);
                        }
                        if let Some(code) = run_exit_code(&event.body) {
                            break code;
                        }
                    }
                }
            }
            signal = &mut ctrl_c => {
                match signal {
                    Ok(()) => {
                        if cancel_sent {
                            writeln!(err, "{}", session.id)?;
                            return Ok(130);
                        }
                        cancel_sent = true;
                        if let Err(error) = client.cancel_session(session.id).await {
                            writeln!(err, "error: {error}")?;
                        }
                        ctrl_c = Box::pin(tokio::signal::ctrl_c());
                    }
                    Err(_) => {
                        ctrl_c = Box::pin(tokio::signal::ctrl_c());
                    }
                }
            }
        }
    };
    if exit_code != 0
        && let Some(reason) = failure
    {
        writeln!(err, "{reason}")?;
    }
    renderer.write_cost_summary(err)?;
    writeln!(err, "{}", session.id)?;
    Ok(exit_code)
}

fn failure_reason(body: &EventBody) -> Option<String> {
    match body {
        EventBody::RunFailed { error } => Some(error.clone()),
        EventBody::SessionEnded { status, reason } => Some(
            reason
                .clone()
                .unwrap_or_else(|| format!("session ended: {}", session_status(*status))),
        ),
        _ => None,
    }
}

fn starting_progress() -> tokio::time::Interval {
    tokio::time::interval_at(
        tokio::time::Instant::now() + STARTING_REPORT_DELAY,
        STARTING_REPORT_INTERVAL,
    )
}

async fn report_still_starting(
    client: &Client,
    session: SessionId,
    err: &mut impl Write,
) -> Result<(), CommandError> {
    let Ok(current) = client.get_session(session).await else {
        return Ok(());
    };
    if current.status != SessionStatus::Starting {
        return Ok(());
    }
    let computer_state = match current.computer_id {
        Some(computer_id) => match client.get_computer(computer_id).await {
            Ok(computer) => computer.state,
            Err(_) => "unknown".to_owned(),
        },
        None => "none".to_owned(),
    };
    writeln!(
        err,
        "still starting: no agent event yet; computer state {computer_state}"
    )?;
    err.flush()?;
    Ok(())
}

/// Maps a terminal run event to the `sf run` exit code, if it ends the run.
#[must_use]
pub fn run_exit_code(body: &EventBody) -> Option<i32> {
    match body {
        EventBody::RunCompleted { stop_reason } => Some(if *stop_reason == StopReason::EndTurn {
            0
        } else {
            2
        }),
        EventBody::RunFailed { .. } | EventBody::SessionEnded { .. } => Some(2),
        _ => None,
    }
}

/// Lists pools and their nodes.
pub async fn nodes_list(
    client: &Client,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let response = client.list_nodes().await?;
    if json {
        return write_json(out, &response);
    }
    writeln!(
        out,
        "POOL\tPOOL_ID\tNODE\tNAME\tSTATUS\tVERSION\tVCPUS\tMEMORY_MIB\tDISK_GIB\tCOMPUTERS\tLAST_SEEN"
    )?;
    for pool in response.pools {
        if pool.nodes.is_empty() {
            writeln!(out, "{}\t{}\t-\t-\t-\t-\t-\t-\t-\t-\t-", pool.name, pool.id)?;
            continue;
        }
        for node in pool.nodes {
            let status = if node.online { "online" } else { "offline" };
            let last_seen = node
                .last_heartbeat_at
                .map_or_else(|| "-".to_owned(), |at| at.to_string());
            writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}/{}\t{}/{}\t{}/{}\t{}\t{}",
                pool.name,
                pool.id,
                node.id,
                node.name,
                status,
                node.agent_version,
                node.capacity.vcpus_free,
                node.capacity.vcpus_total,
                node.capacity.memory_mib_free,
                node.capacity.memory_mib_total,
                node.capacity.disk_gib_free,
                node.capacity.disk_gib_total,
                node.live_computers,
                last_seen
            )?;
        }
    }
    Ok(())
}

/// Issues a one-time join token for a pool and prints it once.
pub async fn nodes_join_token(
    client: &Client,
    pool: PoolId,
    ttl_minutes: u32,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let created = client
        .create_node_join_token(pool, Some(ttl_minutes))
        .await?;
    writeln!(out, "id: {}", created.id)?;
    writeln!(out, "pool: {pool}")?;
    writeln!(out, "token: {}", created.token)?;
    writeln!(out, "expires: {}", created.expires_at)?;
    Ok(())
}

/// Lists sessions in a project.
pub async fn sessions_list(
    client: &Client,
    project: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let sessions = client.list_sessions(project).await?;
    if json {
        return write_json(out, &sessions);
    }
    writeln!(out, "ID\tSTATUS\tMODEL\tTITLE")?;
    for session in sessions {
        writeln!(
            out,
            "{}\t{}\t{}\t{}",
            session.id,
            session_status(session.status),
            session.model,
            session.title
        )?;
    }
    Ok(())
}

/// Shows one session.
pub async fn sessions_show(
    client: &Client,
    session: SessionId,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let session = client.get_session(session).await?;
    if json {
        return write_json(out, &session);
    }
    print_session(&session, out)?;
    Ok(())
}

/// Prints a session's manifest as JSON.
pub async fn sessions_manifest(
    client: &Client,
    session: SessionId,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let manifest = client.get_session_manifest(session).await?;
    write_json(out, &manifest)
}

/// Creates a session without streaming.
pub async fn sessions_create(
    client: &Client,
    project: &str,
    request: &CreateSessionRequest,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let session = client.create_session(project, request).await?;
    if json {
        return write_json(out, &session);
    }
    print_session(&session, out)?;
    writeln!(out, "{}", session.id)?;
    Ok(())
}

/// Renders stored events for a session, optionally following the live stream.
pub async fn sessions_logs(
    client: &Client,
    session: SessionId,
    follow: bool,
    color: bool,
    verbose: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let mut renderer = Renderer::new(color, verbose);
    let mut after = 0_u64;
    let mut ended = false;
    loop {
        let page = client.events(session, after, Some(500)).await?;
        let last_seq = page.last_seq;
        if page.events.is_empty() {
            break;
        }
        let mut max_seq = after;
        for event in page.events {
            if matches!(event.body, EventBody::SessionEnded { .. }) {
                ended = true;
            }
            renderer.render(&event, out)?;
            max_seq = max_seq.max(event.seq);
        }
        after = max_seq;
        if after >= last_seq {
            break;
        }
    }
    if follow && !ended {
        let stream = client.stream_events(session, after);
        futures::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            match item? {
                StreamItem::Event(event) => {
                    let ended = matches!(event.body, EventBody::SessionEnded { .. });
                    renderer.render(&event, out)?;
                    out.flush()?;
                    if ended {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Sends a prompt and streams the new run's events until it ends.
pub async fn sessions_prompt(
    client: &Client,
    session: SessionId,
    text: &str,
    color: bool,
    verbose: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<i32, CommandError> {
    let before = client.events(session, 0, Some(1)).await?;
    client.send_prompt(session, text).await?;
    let mut renderer = Renderer::new(color, verbose);
    let stream = client.stream_events(session, before.last_seq);
    futures::pin_mut!(stream);
    let mut progress = starting_progress();
    let mut saw_event = false;
    let mut failure = None;
    let exit_code = loop {
        tokio::select! {
            _ = progress.tick() => {
                if !saw_event {
                    report_still_starting(client, session, err).await?;
                }
            }
            item = stream.next() => {
                let Some(item) = item else {
                    failure.get_or_insert_with(|| {
                        "session stream ended before the run completed".to_owned()
                    });
                    break 2;
                };
                match item? {
                    StreamItem::Event(event) => {
                        saw_event = true;
                        renderer.render(&event, out)?;
                        out.flush()?;
                        if let Some(reason) = failure_reason(&event.body) {
                            failure = Some(reason);
                        }
                        if let Some(code) = run_exit_code(&event.body) {
                            break code;
                        }
                    }
                }
            }
        }
    };
    if exit_code != 0
        && let Some(reason) = failure
    {
        writeln!(err, "{reason}")?;
    }
    renderer.write_cost_summary(err)?;
    Ok(exit_code)
}

/// Cancels a session's current run.
pub async fn sessions_cancel(client: &Client, session: SessionId) -> Result<(), CommandError> {
    client.cancel_session(session).await?;
    Ok(())
}

/// Answers an approval request for a session.
pub async fn sessions_answer(
    client: &Client,
    session: SessionId,
    approval_id: ApprovalId,
    allowed: bool,
) -> Result<(), CommandError> {
    client
        .answer_approval(session, approval_id, allowed)
        .await?;
    Ok(())
}

/// Lists computers in a project.
pub async fn computers_list(
    client: &Client,
    project: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let computers = client.list_computers(project).await?;
    if json {
        return write_json(out, &computers);
    }
    writeln!(out, "ID\tNAME\tSTATE\tPERSISTENT")?;
    for computer in computers {
        writeln!(
            out,
            "{}\t{}\t{}\t{}",
            computer.id,
            computer.name.as_deref().unwrap_or("-"),
            computer.state,
            computer.persistent
        )?;
    }
    Ok(())
}

/// Shows one computer.
pub async fn computers_show(
    client: &Client,
    computer: ComputerId,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let computer = client.get_computer(computer).await?;
    if json {
        return write_json(out, &computer);
    }
    print_computer(&computer, out)?;
    Ok(())
}

/// Creates a computer.
pub async fn computers_create(
    client: &Client,
    project: &str,
    request: &CreateComputerRequest,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let computer = client.create_computer(project, request).await?;
    print_computer(&computer, out)?;
    writeln!(out, "{}", computer.id)?;
    Ok(())
}

/// Stops a computer.
pub async fn computers_stop(
    client: &Client,
    computer: ComputerId,
    mode: StopMode,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let computer = client.stop_computer(computer, mode).await?;
    print_computer(&computer, out)?;
    Ok(())
}

/// Starts a computer.
pub async fn computers_start(
    client: &Client,
    computer: ComputerId,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let computer = client.start_computer(computer).await?;
    print_computer(&computer, out)?;
    Ok(())
}

/// Destroys a computer.
pub async fn computers_rm(client: &Client, computer: ComputerId) -> Result<(), CommandError> {
    client.delete_computer(computer).await?;
    Ok(())
}

/// Runs a command in a computer without a terminal and returns its exit code.
pub async fn computers_exec(
    client: &Client,
    computer: ComputerId,
    argv: &[String],
    cwd: Option<&str>,
    stdin: Option<Box<dyn AsyncRead + Unpin + Send>>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<i32, CommandError> {
    let end = exec::exec(client, computer, argv, cwd, stdin, out).await?;
    map_tunnel_end(end, err)
}

/// Opens an interactive shell in a computer and returns its exit code.
pub async fn computers_shell(
    client: &Client,
    computer: ComputerId,
    argv: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<i32, CommandError> {
    let end = exec::shell(client, computer, argv, out).await?;
    map_tunnel_end(end, err)
}

enum ComputerEndpoint {
    Local(PathBuf),
    Computer { computer: ComputerId, path: String },
}

fn parse_endpoint(value: &str) -> Result<ComputerEndpoint, CommandError> {
    if let Some((id, path)) = value.split_once(':')
        && let Ok(computer) = id.parse::<ComputerId>()
    {
        if !path.starts_with('/') {
            return Err(CommandError::InvalidArgument(format!(
                "computer path must be absolute: {path}"
            )));
        }
        return Ok(ComputerEndpoint::Computer {
            computer,
            path: path.to_owned(),
        });
    }
    Ok(ComputerEndpoint::Local(PathBuf::from(value)))
}

/// Lists a directory inside a computer.
pub async fn computers_ls(
    client: &Client,
    target: &str,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let ComputerEndpoint::Computer { computer, path } = parse_endpoint(target)? else {
        return Err(CommandError::InvalidArgument(format!(
            "expected <computer id>:/abs/path: {target}"
        )));
    };
    let listing = client.list_files(computer, &path).await?;
    writeln!(out, "NAME\tKIND\tSIZE\tMODE\tMODIFIED")?;
    for entry in listing.entries {
        writeln!(
            out,
            "{}\t{}\t{}\t{:04o}\t{}",
            entry.name, entry.kind, entry.size, entry.mode, entry.modified
        )?;
    }
    Ok(())
}

/// Lists secrets for the requested owner without values.
pub async fn secrets_list(
    client: &Client,
    owner: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let secrets = client.list_secrets(owner).await?;
    if json {
        return write_json(out, &secrets);
    }
    writeln!(out, "ID\tOWNER\tNAME\tHOSTS\tINJECTION\tLAST_USED")?;
    for secret in secrets {
        let injection = match &secret.injection {
            SecretInjection::Header { header, prefix } => {
                format!("header:{header} prefix={prefix:?}")
            }
            SecretInjection::BasicAuth { username } => format!("basic_auth:{username}"),
        };
        let last_used = secret
            .last_used_at
            .map_or_else(|| "-".to_owned(), |at| at.to_string());
        writeln!(
            out,
            "{}\t{}:{}\t{}\t{}\t{}\t{}",
            secret.id,
            secret.owner_kind,
            secret.owner_id,
            secret.name,
            secret.hosts.join(","),
            injection,
            last_used
        )?;
    }
    Ok(())
}

/// Creates a secret without ever printing its value.
pub async fn secrets_set(
    client: &Client,
    owner: &str,
    request: &CreateSecretRequest,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let secret = client.create_secret(owner, request).await?;
    writeln!(out, "id: {}", secret.id)?;
    writeln!(out, "name: {}", secret.name)?;
    writeln!(out, "owner: {}:{}", secret.owner_kind, secret.owner_id)?;
    writeln!(out, "hosts: {}", secret.hosts.join(", "))?;
    Ok(())
}

/// Deletes a secret.
pub async fn secrets_rm(client: &Client, id: SecretId) -> Result<(), CommandError> {
    client.delete_secret(id).await?;
    Ok(())
}

/// Lists audit events for the caller's org.
pub async fn audit_list(
    client: &Client,
    filters: &AuditFilters,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let response = client.list_audit(filters).await?;
    if json {
        return write_json(out, &response);
    }
    writeln!(out, "ID\tTS\tACTOR\tCREDENTIAL\tACTION\tTARGET\tIP")?;
    for item in response.events {
        let credential = item.credential.map_or_else(
            || "-".to_owned(),
            |credential| match credential.id {
                Some(id) => format!("{}:{id}", credential.kind),
                None => credential.kind,
            },
        );
        let actor = format!("{}:{}", item.actor.kind, item.actor.display);
        let ip = item.ip.unwrap_or_else(|| "-".to_owned());
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            item.id, item.ts, actor, credential, item.action, item.target, ip
        )?;
    }
    Ok(())
}

/// Exports audit events for the caller's org as JSON Lines.
pub async fn audit_export(
    client: &Client,
    filters: &AuditFilters,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    client.export_audit(filters, out).await?;
    Ok(())
}

/// Verifies the caller's org audit hash chain, exiting 1 on a break.
pub async fn audit_verify(client: &Client, out: &mut impl Write) -> Result<i32, CommandError> {
    let result = client.verify_audit().await?;
    writeln!(out, "events: {}", result.events)?;
    writeln!(out, "sealed: {}", result.sealed)?;
    writeln!(out, "unsealed: {}", result.unsealed)?;
    match result.first_break {
        Some(point) => {
            writeln!(out, "first_break: {}:{}", point.id, point.chain_seq)?;
            Ok(1)
        }
        None => {
            writeln!(out, "first_break: none")?;
            Ok(0)
        }
    }
}

/// Copies a single file between the local machine and a computer.
pub async fn computers_cp(client: &Client, src: &str, dst: &str) -> Result<(), CommandError> {
    match (parse_endpoint(src)?, parse_endpoint(dst)?) {
        (ComputerEndpoint::Local(src), ComputerEndpoint::Computer { computer, path }) => {
            let metadata = tokio::fs::metadata(&src).await?;
            if !metadata.is_file() {
                return Err(CommandError::InvalidArgument(format!(
                    "source is not a regular file: {}",
                    src.display()
                )));
            }
            let mode = metadata.permissions().mode() & 0o777;
            let file = tokio::fs::File::open(&src).await?;
            let stream = tokio_util::io::ReaderStream::new(file);
            client
                .put_file(computer, &path, mode, stream, Some(metadata.len()))
                .await?;
            Ok(())
        }
        (ComputerEndpoint::Computer { computer, path }, ComputerEndpoint::Local(dst)) => {
            client.download_file_to(computer, &path, &dst).await?;
            Ok(())
        }
        (ComputerEndpoint::Local(_), ComputerEndpoint::Local(_)) => {
            Err(CommandError::InvalidArgument(
                "one side of cp must be <computer id>:/abs/path".to_owned(),
            ))
        }
        (ComputerEndpoint::Computer { .. }, ComputerEndpoint::Computer { .. }) => Err(
            CommandError::InvalidArgument("only one side of cp may be a computer path".to_owned()),
        ),
    }
}

fn map_tunnel_end(end: TunnelEnd, err: &mut impl Write) -> Result<i32, CommandError> {
    match end {
        TunnelEnd::Exit(code) => Ok(code),
        TunnelEnd::Refused { code, reason } => {
            writeln!(
                err,
                "server refused the connection: {reason} (close code {code})"
            )?;
            Ok(2)
        }
    }
}

fn role_label(role: BuiltinRole) -> &'static str {
    match role {
        BuiltinRole::Owner => "owner",
        BuiltinRole::Admin => "admin",
        BuiltinRole::Member => "member",
        BuiltinRole::Viewer => "viewer",
    }
}

/// Lists members of the caller's org.
pub async fn members_list(
    client: &Client,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let members = client.list_members().await?;
    if json {
        return write_json(out, &members);
    }
    writeln!(out, "USER\tEMAIL\tNAME\tROLE\tTEAMS\tSTATUS")?;
    for member in members {
        let role = member.org_role.map_or("-", role_label);
        let teams = member
            .teams
            .iter()
            .map(|team| team.name.as_str())
            .collect::<Vec<_>>()
            .join(",");
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}",
            member.user,
            member.email,
            member.display_name,
            role,
            if teams.is_empty() { "-" } else { &teams },
            member.status
        )?;
    }
    Ok(())
}

/// Invites an email address to the caller's org.
pub async fn members_invite(
    client: &Client,
    email: &str,
    role: BuiltinRole,
    teams: &[TeamId],
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let invite = client.invite_member(email, role, teams).await?;
    writeln!(out, "id: {}", invite.id)?;
    writeln!(out, "role: {}", role_label(invite.role))?;
    if let Some(token) = invite.token {
        writeln!(out, "token: {token}")?;
    }
    if let Some(url) = invite.accept_url {
        writeln!(out, "accept_url: {url}")?;
    }
    Ok(())
}

/// Removes a member from the caller's org.
pub async fn members_remove(client: &Client, user: UserId) -> Result<(), CommandError> {
    client.remove_member(user).await?;
    Ok(())
}

/// Changes a member's organisation role.
pub async fn members_set_role(
    client: &Client,
    user: UserId,
    role: BuiltinRole,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let member = client.set_member_role(user, role).await?;
    writeln!(
        out,
        "{} {}",
        member.user,
        member.org_role.map_or("-", role_label)
    )?;
    Ok(())
}

/// Lists teams in the caller's org.
pub async fn teams_list(
    client: &Client,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let teams = client.list_teams().await?;
    if json {
        return write_json(out, &teams);
    }
    writeln!(out, "ID\tNAME\tMEMBERS")?;
    for team in teams {
        writeln!(out, "{}\t{}\t{}", team.id, team.name, team.members.len())?;
    }
    Ok(())
}

/// Creates a team in the caller's org.
pub async fn teams_create(
    client: &Client,
    name: &str,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let team = client.create_team(name).await?;
    writeln!(out, "{}\t{}", team.id, team.name)?;
    Ok(())
}

/// Renames a team in the caller's org.
pub async fn teams_rename(
    client: &Client,
    team: TeamId,
    name: &str,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let team = client.rename_team(team, name).await?;
    writeln!(out, "{}\t{}", team.id, team.name)?;
    Ok(())
}

/// Deletes a team in the caller's org.
pub async fn teams_delete(client: &Client, team: TeamId) -> Result<(), CommandError> {
    client.delete_team(team).await?;
    Ok(())
}

/// Adds a user to a team.
pub async fn teams_add_member(
    client: &Client,
    team: TeamId,
    user: UserId,
) -> Result<(), CommandError> {
    client.add_team_member(team, user).await?;
    Ok(())
}

/// Removes a user from a team.
pub async fn teams_remove_member(
    client: &Client,
    team: TeamId,
    user: UserId,
) -> Result<(), CommandError> {
    client.remove_team_member(team, user).await?;
    Ok(())
}

/// Creates a project in the caller's org.
pub async fn projects_create(
    client: &Client,
    slug: &str,
    name: &str,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let project = client.create_project(slug, name).await?;
    writeln!(out, "{}\t{}\t{}", project.id, project.slug, project.name)?;
    Ok(())
}

/// Archives a project in the caller's org.
pub async fn projects_archive(
    client: &Client,
    slug: &str,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let project = client.archive_project(slug).await?;
    writeln!(out, "{}\t{}\t{}", project.id, project.slug, project.name)?;
    Ok(())
}

/// Lists minions visible to the caller.
pub async fn minions_list(
    client: &Client,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let minions = client.list_minions().await?;
    if json {
        return write_json(out, &minions);
    }
    writeln!(out, "ID\tNAME\tDEFAULT\tLOCKED\tMODEL")?;
    for minion in minions {
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}",
            minion.id,
            minion.name,
            minion.is_default,
            minion.locked,
            minion.default_model.as_deref().unwrap_or("-")
        )?;
    }
    Ok(())
}

/// Shows one minion.
pub async fn minions_show(
    client: &Client,
    id: MinionId,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let minion = client.get_minion(id).await?;
    if json {
        return write_json(out, &minion);
    }
    print_minion(&minion, out)?;
    Ok(())
}

/// Creates a minion.
pub async fn minions_create(
    client: &Client,
    request: &CreateMinionRequest,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let minion = client.create_minion(request).await?;
    writeln!(out, "{}\t{}", minion.id, minion.name)?;
    Ok(())
}

/// Updates a minion.
pub async fn minions_update(
    client: &Client,
    id: MinionId,
    request: &UpdateMinionRequest,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    if request.is_empty() {
        return Err(CommandError::InvalidArgument(
            "pass at least one field to update".to_owned(),
        ));
    }
    let minion = client.update_minion(id, request).await?;
    writeln!(out, "{}\t{}", minion.id, minion.name)?;
    Ok(())
}

/// Deletes a minion.
pub async fn minions_rm(client: &Client, id: MinionId) -> Result<(), CommandError> {
    client.delete_minion(id).await?;
    Ok(())
}

/// Grants a user or team access to a minion.
pub async fn minions_grant(
    client: &Client,
    id: MinionId,
    kind: &str,
    subject: &str,
) -> Result<(), CommandError> {
    client.grant_minion_access(id, kind, subject).await?;
    Ok(())
}

/// Revokes a user or team's access to a minion.
pub async fn minions_revoke(
    client: &Client,
    id: MinionId,
    kind: &str,
    subject: &str,
) -> Result<(), CommandError> {
    client.revoke_minion_access(id, kind, subject).await?;
    Ok(())
}

/// Lists goals visible to the caller in a project.
pub async fn goals_list(
    client: &Client,
    project: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let goals = client.list_goals(project).await?;
    if json {
        return write_json(out, &goals);
    }
    writeln!(
        out,
        "ID\tNAME\tVISIBILITY\tSTATUS\tTASKS\tAGENTS\tCOST_MICROS"
    )?;
    for goal in goals {
        let tasks = goal.counts.tasks;
        let total = tasks.todo
            + tasks.in_progress
            + tasks.blocked
            + tasks.in_review
            + tasks.done
            + tasks.cancelled;
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            goal.id,
            goal.name,
            goal.visibility,
            goal.status,
            total,
            goal.counts.agents_running,
            goal.counts.cost_micros
        )?;
    }
    Ok(())
}

/// Creates a goal in a project.
pub async fn goals_create(
    client: &Client,
    project: &str,
    request: &CreateGoalRequest,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let goal = client.create_goal(project, request).await?;
    if json {
        return write_json(out, &goal);
    }
    writeln!(out, "{}\t{}\t{}", goal.id, goal.name, goal.visibility)?;
    Ok(())
}

/// Updates fields of one goal.
pub async fn goals_update(
    client: &Client,
    id: GoalId,
    request: &UpdateGoalRequest,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let goal = client.update_goal(id, request).await?;
    if json {
        return write_json(out, &goal);
    }
    print_goal(&goal, out)?;
    Ok(())
}

/// Shows one goal.
pub async fn goals_show(
    client: &Client,
    id: GoalId,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let goal = client.get_goal(id).await?;
    if json {
        return write_json(out, &goal);
    }
    print_goal(&goal, out)?;
    Ok(())
}

/// Posts a message to a goal thread.
pub async fn goals_say(
    client: &Client,
    goal: GoalId,
    text: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let message = client.post_goal_message(goal, text).await?;
    if json {
        return write_json(out, &message);
    }
    print_goal_message(&message, out)?;
    Ok(())
}

/// Prints a goal thread, optionally following its orchestrator sessions.
pub async fn goals_thread(
    client: &Client,
    goal: GoalId,
    follow: bool,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let thread = client.get_goal_thread(goal).await?;
    if json {
        write_json(out, &thread)?;
    } else {
        for session in &thread.sessions {
            writeln!(
                out,
                "session: {} {} started={} ended={}",
                session.id,
                session_status(session.status),
                session.started_at,
                session
                    .ended_at
                    .map_or_else(|| "-".to_owned(), |at| at.to_string())
            )?;
        }
        for message in &thread.pending_messages {
            writeln!(out, "pending: {}: {}", message.author_name, message.text)?;
        }
    }
    if !follow {
        if !json {
            for (index, session) in thread.sessions.iter().enumerate() {
                if index > 0 {
                    writeln!(out, "--- new orchestrator session ---")?;
                }
                sessions_logs(client, session.id, false, false, false, out).await?;
            }
        }
        return Ok(());
    }
    let mut seen_sessions: Vec<SessionId> = Vec::new();
    let mut seen_pending: Vec<i64> = thread.pending_messages.iter().map(|m| m.id).collect();
    if !json {
        for session in &thread.sessions {
            seen_sessions.push(session.id);
            if seen_sessions.len() > 1 {
                writeln!(out, "--- new orchestrator session ---")?;
            }
            sessions_logs(client, session.id, true, false, false, out).await?;
        }
    }
    loop {
        let thread = client.get_goal_thread(goal).await?;
        if !json {
            for message in &thread.pending_messages {
                if !seen_pending.contains(&message.id) {
                    seen_pending.push(message.id);
                    writeln!(out, "pending: {}: {}", message.author_name, message.text)?;
                    out.flush()?;
                }
            }
        }
        if let Some(session) = thread
            .sessions
            .iter()
            .find(|session| !seen_sessions.contains(&session.id))
        {
            seen_sessions.push(session.id);
            if !json && seen_sessions.len() > 1 {
                writeln!(out, "--- new orchestrator session ---")?;
            }
            sessions_logs(client, session.id, true, false, false, out).await?;
            continue;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn print_goal_message(
    message: &GoalMessageResponse,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    writeln!(out, "id: {}", message.id)?;
    writeln!(
        out,
        "author: {} ({})",
        message.author_name,
        message
            .author
            .map_or_else(|| "-".to_owned(), |id| id.to_string())
    )?;
    writeln!(out, "state: {}", message.state)?;
    writeln!(out, "text: {}", message.text)?;
    Ok(())
}

/// Adds a task to a goal.
pub async fn goals_tasks_add(
    client: &Client,
    goal: GoalId,
    request: &CreateGoalTaskRequest,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let task = client.create_goal_task(goal, request).await?;
    if json {
        return write_json(out, &task);
    }
    print_goal_task(&task, out)?;
    Ok(())
}

/// Lists pull requests tracked on a goal board.
pub async fn goals_prs(
    client: &Client,
    goal: GoalId,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let pull_requests = client.list_goal_pull_requests(goal).await?;
    if json {
        return write_json(out, &pull_requests);
    }
    writeln!(
        out,
        "ID\tREPOSITORY\tNUMBER\tTASK\tSTATE\tCHECKS\tREVIEW\tTITLE\tURL"
    )?;
    for pull in pull_requests {
        let number = pull
            .number
            .map_or_else(|| "-".to_owned(), |number| number.to_string());
        let task = pull
            .task
            .map_or_else(|| "-".to_owned(), |number| format!("T-{number}"));
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            pull.id,
            pull.repository,
            number,
            task,
            pull.state,
            pull.checks,
            pull.review,
            pull.title,
            pull.url
        )?;
    }
    Ok(())
}

/// Lists tasks on a goal board.
pub async fn goals_tasks_list(
    client: &Client,
    goal: GoalId,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let tasks = client.list_goal_tasks(goal).await?;
    if json {
        return write_json(out, &tasks);
    }
    writeln!(out, "NUMBER\tSTATUS\tTITLE\tDEPENDS_ON\tAGENT")?;
    for task in tasks {
        let depends = if task.depends_on.is_empty() {
            "-".to_owned()
        } else {
            task.depends_on
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        };
        let agent = task
            .agent
            .as_ref()
            .map_or_else(|| "-".to_owned(), |agent| agent.session_id.to_string());
        writeln!(
            out,
            "T-{}\t{}\t{}\t{}\t{}",
            task.number, task.status, task.title, depends, agent
        )?;
    }
    Ok(())
}

/// Updates one task on a goal board.
pub async fn goals_tasks_set(
    client: &Client,
    goal: GoalId,
    number: i32,
    request: &UpdateGoalTaskRequest,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    if request.is_empty() {
        return Err(CommandError::InvalidArgument(
            "pass at least one field to update".to_owned(),
        ));
    }
    let task = client.update_goal_task(goal, number, request).await?;
    if json {
        return write_json(out, &task);
    }
    print_goal_task(&task, out)?;
    Ok(())
}

/// Starts an agent on a goal.
pub async fn goals_agents_start(
    client: &Client,
    goal: GoalId,
    request: &StartGoalAgentRequest,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let agent = client.start_goal_agent(goal, request).await?;
    if json {
        return write_json(out, &agent);
    }
    print_goal_agent(&agent, out)?;
    Ok(())
}

/// Lists one directory in a goal's file store.
pub async fn goals_files_ls(
    client: &Client,
    goal: GoalId,
    dir: &str,
    cursor: Option<&str>,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let listing = client.list_goal_files(goal, dir, cursor).await?;
    if json {
        return write_json(out, &listing);
    }
    writeln!(out, "KIND\tSIZE\tVERSION\tPATH\tMODIFIED_BY")?;
    for entry in &listing.entries {
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}",
            entry.kind,
            entry.size,
            entry.version,
            entry.path,
            goal_file_modified_by(entry)
        )?;
    }
    writeln!(
        out,
        "usage: {}/{} bytes, {}/{} entries",
        listing.usage.used_bytes,
        listing.usage.quota_bytes,
        listing.usage.used_entries,
        listing.usage.quota_entries
    )?;
    if let Some(cursor) = listing.next_cursor {
        writeln!(out, "next_cursor: {cursor}")?;
    }
    Ok(())
}

/// Streams a goal file to `out`.
pub async fn goals_files_cat(
    client: &Client,
    goal: GoalId,
    path: &str,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let response = client.download_goal_file(goal, path).await?;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(ClientError::from)?;
        out.write_all(&chunk)?;
    }
    Ok(())
}

/// Uploads a local file or standard input to a goal path.
pub async fn goals_files_put(
    client: &Client,
    goal: GoalId,
    path: &str,
    source: Option<&Path>,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let bytes = match source {
        Some(source) if source != Path::new("-") => tokio::fs::read(source).await?,
        _ => {
            let mut buffer = Vec::new();
            tokio::io::stdin().read_to_end(&mut buffer).await?;
            buffer
        }
    };
    let entry = client.put_goal_file(goal, path, bytes).await?;
    if json {
        return write_json(out, &entry);
    }
    writeln!(out, "{}\t{}\t{}", entry.path, entry.size, entry.version)?;
    Ok(())
}

/// Deletes a file or empty directory in a goal.
pub async fn goals_files_rm(client: &Client, goal: GoalId, path: &str) -> Result<(), CommandError> {
    client.delete_goal_file(goal, path).await?;
    Ok(())
}

/// Renames a file or directory in a goal.
pub async fn goals_files_mv(
    client: &Client,
    goal: GoalId,
    from: &str,
    to: &str,
    replace: bool,
    json: bool,
    out: &mut impl Write,
) -> Result<(), CommandError> {
    let entry = client
        .rename_goal_file(
            goal,
            &RenameGoalFileRequest {
                from: from.to_owned(),
                to: to.to_owned(),
                replace,
            },
        )
        .await?;
    if json {
        return write_json(out, &entry);
    }
    writeln!(out, "{}\t{}", entry.path, entry.version)?;
    Ok(())
}

fn goal_file_modified_by(entry: &GoalFileEntryResponse) -> String {
    match &entry.modified_by {
        Some(modified) if modified.kind == "agent" => {
            let session = modified
                .session_id
                .map_or_else(|| "-".to_owned(), |id| id.to_string());
            match modified.task_number {
                Some(number) => format!("agent {session} T-{number}"),
                None => format!("agent {session}"),
            }
        }
        Some(modified) if modified.kind == "user" => modified
            .user_id
            .map_or_else(|| "user -".to_owned(), |id| format!("user {id}")),
        Some(modified) if modified.kind == "computer" => modified
            .computer_id
            .map_or_else(|| "computer -".to_owned(), |id| format!("computer {id}")),
        Some(modified) => modified.kind.clone(),
        None => "-".to_owned(),
    }
}

fn print_goal(goal: &GoalResponse, out: &mut impl Write) -> Result<(), CommandError> {
    writeln!(out, "id: {}", goal.id)?;
    writeln!(out, "name: {}", goal.name)?;
    writeln!(out, "visibility: {}", goal.visibility)?;
    writeln!(out, "status: {}", goal.status)?;
    writeln!(out, "project: {}", goal.project_id)?;
    writeln!(out, "minion: {}", goal.minion_id.as_deref().unwrap_or("-"))?;
    writeln!(out, "image: {}", goal.image.as_deref().unwrap_or("-"))?;
    writeln!(
        out,
        "orchestrator_model: {}",
        goal.orchestrator_model.as_deref().unwrap_or("default")
    )?;
    writeln!(out, "default_placement: {}", goal.default_placement)?;
    writeln!(out, "max_agents: {}", goal.max_agents)?;
    writeln!(
        out,
        "max_cost_micros: {}",
        goal.max_cost_micros
            .map_or_else(|| "-".to_owned(), |value| value.to_string())
    )?;
    writeln!(
        out,
        "max_run_cost_micros: {}",
        goal.max_run_cost_micros
            .map_or_else(|| "-".to_owned(), |value| value.to_string())
    )?;
    writeln!(
        out,
        "current_run: {}",
        goal.current_run.as_ref().map_or_else(
            || "-".to_owned(),
            |run| format!(
                "{} ({}) cost_micros={}",
                run.number, run.title, run.cost_micros
            )
        )
    )?;
    writeln!(out, "run_count: {}", goal.run_count)?;
    writeln!(
        out,
        "next_run_at: {}",
        goal.next_run_at
            .map_or_else(|| "-".to_owned(), |at| at.to_string())
    )?;
    writeln!(
        out,
        "shared_computer: {}",
        goal.shared_computer_id
            .map_or_else(|| "-".to_owned(), |id| id.to_string())
    )?;
    writeln!(
        out,
        "tasks: todo={} in_progress={} blocked={} in_review={} done={} cancelled={}",
        goal.counts.tasks.todo,
        goal.counts.tasks.in_progress,
        goal.counts.tasks.blocked,
        goal.counts.tasks.in_review,
        goal.counts.tasks.done,
        goal.counts.tasks.cancelled
    )?;
    writeln!(out, "agents_running: {}", goal.counts.agents_running)?;
    writeln!(out, "cost_micros: {}", goal.counts.cost_micros)?;
    for member in &goal.members {
        writeln!(out, "member: {} ({})", member.user, member.display_name)?;
    }
    Ok(())
}

fn print_goal_task(task: &GoalTaskResponse, out: &mut impl Write) -> Result<(), CommandError> {
    writeln!(out, "id: {}", task.id)?;
    writeln!(out, "number: T-{}", task.number)?;
    writeln!(out, "title: {}", task.title)?;
    writeln!(out, "status: {}", task.status)?;
    writeln!(out, "result: {}", task.result)?;
    writeln!(
        out,
        "run: {}",
        task.run_number
            .map_or_else(|| "-".to_owned(), |number| number.to_string())
    )?;
    writeln!(
        out,
        "session: {}",
        task.session_id
            .map_or_else(|| "-".to_owned(), |id| id.to_string())
    )?;
    writeln!(out, "depends_on: {:?}", task.depends_on)?;
    Ok(())
}

fn print_goal_agent(agent: &GoalAgentResponse, out: &mut impl Write) -> Result<(), CommandError> {
    writeln!(out, "id: {}", agent.id)?;
    writeln!(out, "goal: {}", agent.goal_id)?;
    writeln!(out, "role: {}", agent.role)?;
    writeln!(out, "title: {}", agent.title)?;
    writeln!(out, "status: {}", session_status(agent.status))?;
    writeln!(out, "model: {}", agent.model)?;
    writeln!(
        out,
        "task: {}",
        agent
            .task_number
            .map_or_else(|| "-".to_owned(), |number| format!("T-{number}"))
    )?;
    writeln!(
        out,
        "computer: {}",
        agent
            .computer_id
            .map_or_else(|| "-".to_owned(), |id| id.to_string())
    )?;
    writeln!(out, "placement: {}", agent.placement)?;
    writeln!(out, "cost_micros: {}", agent.cost_micros)?;
    Ok(())
}

fn print_minion(minion: &MinionResponse, out: &mut impl Write) -> Result<(), CommandError> {
    writeln!(out, "id: {}", minion.id)?;
    writeln!(out, "name: {}", minion.name)?;
    writeln!(out, "description: {}", minion.description)?;
    writeln!(out, "service_account: {}", minion.service_account_id)?;
    writeln!(
        out,
        "default_model: {}",
        minion.default_model.as_deref().unwrap_or("-")
    )?;
    writeln!(out, "default: {}", minion.is_default)?;
    writeln!(out, "locked: {}", minion.locked)?;
    writeln!(out, "can_edit: {}", minion.can_edit)?;
    writeln!(
        out,
        "instructions: {} characters",
        minion.instructions.chars().count()
    )?;
    for entry in &minion.access {
        writeln!(
            out,
            "access: {} {} ({})",
            entry.subject_kind, entry.subject_id, entry.display_name
        )?;
    }
    for editor in &minion.editors {
        writeln!(out, "editor: {} ({})", editor.user, editor.display_name)?;
    }
    Ok(())
}

fn write_json<T: Serialize>(out: &mut impl Write, value: &T) -> Result<(), CommandError> {
    let text = serde_json::to_string_pretty(value)?;
    writeln!(out, "{text}")?;
    Ok(())
}

fn print_session(session: &SessionResponse, out: &mut impl Write) -> Result<(), CommandError> {
    writeln!(out, "id: {}", session.id)?;
    writeln!(out, "status: {}", session_status(session.status))?;
    writeln!(out, "title: {}", session.title)?;
    writeln!(out, "model: {}", session.model)?;
    writeln!(out, "agent: {}", session.agent)?;
    writeln!(
        out,
        "computer: {}",
        session
            .computer_id
            .map_or_else(|| "-".to_owned(), |id| id.to_string())
    )?;
    writeln!(out, "created: {}", session.created_at)?;
    Ok(())
}

fn print_computer(computer: &ComputerResponse, out: &mut impl Write) -> Result<(), CommandError> {
    writeln!(out, "id: {}", computer.id)?;
    writeln!(out, "name: {}", computer.name.as_deref().unwrap_or("-"))?;
    writeln!(out, "state: {}", computer.state)?;
    if let Some(reason) = &computer.reason {
        writeln!(out, "reason: {reason}")?;
    }
    writeln!(out, "persistent: {}", computer.persistent)?;
    writeln!(
        out,
        "resources: {} vcpus, {} MiB memory, {} GiB disk",
        computer.resources.vcpus, computer.resources.memory_mib, computer.resources.disk_gib
    )?;
    writeln!(out, "image: {}", computer.image.as_deref().unwrap_or("-"))?;
    if let Some(digest) = &computer.image_digest {
        writeln!(out, "image digest: {digest}")?;
    }
    let egress_default = match computer.egress.default {
        EgressDefault::Allow => "allow",
        EgressDefault::Deny => "deny",
    };
    writeln!(out, "egress default: {egress_default}")?;
    if !computer.egress.allow_hosts.is_empty() {
        writeln!(
            out,
            "allow hosts: {}",
            computer.egress.allow_hosts.join(", ")
        )?;
    }
    if !computer.egress.deny_hosts.is_empty() {
        writeln!(out, "deny hosts: {}", computer.egress.deny_hosts.join(", "))?;
    }
    if let Some(ttl_secs) = computer.ttl_secs {
        writeln!(out, "ttl: {ttl_secs}s")?;
    }
    writeln!(
        out,
        "node: {}",
        computer
            .node_id
            .map_or_else(|| "-".to_owned(), |id| id.to_string())
    )?;
    writeln!(out, "created: {}", computer.created_at)?;
    Ok(())
}

fn session_status(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Starting => "starting",
        SessionStatus::Running => "running",
        SessionStatus::Idle => "idle",
        SessionStatus::AwaitingApproval => "awaiting_approval",
        SessionStatus::Completed => "completed",
        SessionStatus::Cancelled => "cancelled",
        SessionStatus::Failed => "failed",
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::{Arc, Mutex},
        time::{SystemTime, UNIX_EPOCH},
    };

    use axum::{
        Router,
        body::{Body, to_bytes},
        extract::{Request, State},
        http::header,
        response::Response,
    };
    use bytes::Bytes;
    use futures::StreamExt;
    use serde::Serialize;
    use serde_json::{Value, json};
    use sf_core::{
        compute::{EgressDefault, EgressPolicy, StopMode},
        ids::{ApprovalId, ComputerId, GoalId, OrgId, ProjectId, RunId, SessionId, UserId},
        session::{
            Channel, EventBody, PlanEntry, Role, SessionEvent, StopReason, TokenUsage, ToolKind,
            ToolStatus,
        },
    };
    use time::OffsetDateTime;
    use tokio::net::TcpListener;

    use super::*;
    use crate::{
        client::{CreateComputerRequest, CreateComputerResources},
        config::{self, ConfigValues},
    };

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        query: Option<String>,
        headers: HashMap<String, String>,
        body: String,
    }

    #[derive(Clone)]
    struct MockReply {
        status: u16,
        content_type: Option<&'static str>,
        chunks: Vec<String>,
    }

    impl MockReply {
        fn json(status: u16, value: impl Serialize) -> Self {
            Self {
                status,
                content_type: Some("application/json"),
                chunks: vec![serde_json::to_string(&value).expect("serializes")],
            }
        }

        fn sse(chunks: Vec<String>) -> Self {
            Self {
                status: 200,
                content_type: Some("text/event-stream"),
                chunks,
            }
        }

        fn empty(status: u16) -> Self {
            Self {
                status,
                content_type: None,
                chunks: Vec::new(),
            }
        }
    }

    type Responder = Arc<dyn Fn(&RecordedRequest) -> MockReply + Send + Sync>;

    #[derive(Clone)]
    struct MockState {
        recorded: Arc<Mutex<Vec<RecordedRequest>>>,
        responder: Responder,
    }

    async fn mock_handler(State(state): State<MockState>, request: Request) -> Response {
        let method = request.method().to_string();
        let uri = request.uri().clone();
        let headers: HashMap<String, String> = request
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_owned(), value.to_owned()))
            })
            .collect();
        let body_bytes = to_bytes(request.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        let recorded = RecordedRequest {
            method,
            path: uri.path().to_owned(),
            query: uri.query().map(str::to_owned),
            headers,
            body: String::from_utf8_lossy(&body_bytes).into_owned(),
        };
        state
            .recorded
            .lock()
            .expect("recorded lock")
            .push(recorded.clone());
        let reply = (state.responder)(&recorded);
        let stream = futures::stream::iter(
            reply
                .chunks
                .into_iter()
                .map(|chunk| Ok::<Bytes, std::io::Error>(Bytes::from(chunk))),
        );
        let mut builder = Response::builder().status(reply.status);
        if let Some(content_type) = reply.content_type {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }
        builder
            .body(Body::from_stream(stream))
            .expect("response builds")
    }

    async fn start_mock<F>(responder: F) -> (String, Arc<Mutex<Vec<RecordedRequest>>>)
    where
        F: Fn(&RecordedRequest) -> MockReply + Send + Sync + 'static,
    {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let state = MockState {
            recorded: Arc::clone(&recorded),
            responder: Arc::new(responder),
        };
        let app = Router::new().fallback(mock_handler).with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds listener");
        let address = listener.local_addr().expect("listener address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}"), recorded)
    }

    fn session_json(id: SessionId) -> Value {
        json!({
            "id": id.to_string(),
            "org_id": OrgId::new().to_string(),
            "project_id": ProjectId::new().to_string(),
            "created_by": {"kind": "user", "id": UserId::new().to_string()},
            "computer_id": null,
            "agent": "opencode",
            "model": "anthropic/claude",
            "status": "running",
            "title": "Test",
            "requested_by_user_id": null,
            "instructions": "",
            "created_at": "2026-01-01T00:00:00Z",
        })
    }

    fn computer_json(id: ComputerId, state: &str) -> Value {
        json!({
            "id": id.to_string(),
            "project_id": ProjectId::new().to_string(),
            "name": "dev",
            "state": state,
            "persistent": false,
            "resources": {"vcpus": 2, "memory_mib": 1024, "disk_gib": 10},
            "image": "sf/dev",
            "image_digest": null,
            "egress": {"default": "deny", "allow_hosts": [], "deny_hosts": []},
            "ttl_secs": 3600,
            "node_id": null,
            "created_at": "2026-01-01T00:00:00Z",
            "started_at": null,
        })
    }

    fn event(seq: u64, session: SessionId, body: EventBody) -> SessionEvent {
        SessionEvent {
            session_id: session,
            seq,
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body,
        }
    }

    fn sse(event: &SessionEvent, with_id: bool) -> String {
        let value = serde_json::to_value(event).expect("serializes");
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .expect("event type");
        let data = serde_json::to_string(event).expect("serializes");
        let mut text = String::new();
        if with_id {
            text.push_str(&format!("id: {}\n", event.seq));
        }
        text.push_str(&format!("event: {kind}\ndata: {data}\n\n"));
        text
    }

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        std::env::temp_dir().join(format!("sf-cli-test-{}-{name}-{nanos}", std::process::id()))
    }

    #[tokio::test]
    async fn login_checks_key_and_writes_0600_file() {
        let user_id = UserId::new();
        let org_id = OrgId::new();
        let (base, recorded) = start_mock(move |request| {
            if request.method == "GET"
                && request.path == "/v1/whoami"
                && request.headers.get("authorization").map(String::as_str) == Some("Bearer good")
            {
                MockReply::json(
                    200,
                    json!({
                        "principal": {"kind": "user", "id": user_id.to_string()},
                        "org": org_id.to_string(),
                        "instance_admin": false,
                        "permissions": ["sessions.create"],
                    }),
                )
            } else {
                MockReply::json(
                    401,
                    json!({"error": {"code": "unauthorized", "message": "unauthorized"}}),
                )
            }
        })
        .await;
        let dir = temp_dir("login");
        let path = dir.join("config.json");
        let config = config::resolve_config(
            ConfigValues {
                url: Some(base.clone()),
                api_key: Some("good".to_owned()),
                project: Some("web".to_owned()),
            },
            ConfigValues::default(),
            ConfigValues::default(),
            &path,
        )
        .expect("resolves");
        let client = Client::new(config.url.clone(), config.api_key.clone());
        login(&client, &config, &path).await.expect("login");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let stored: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
        assert_eq!(
            stored,
            json!({"url": base, "api_key": "good", "project": "web"})
        );

        let bad_path = dir.join("bad").join("config.json");
        let bad_config = config::resolve_config(
            ConfigValues {
                url: Some(base.clone()),
                api_key: Some("bad".to_owned()),
                project: None,
            },
            ConfigValues::default(),
            ConfigValues::default(),
            &bad_path,
        )
        .expect("resolves");
        let bad_client = Client::new(bad_config.url.clone(), bad_config.api_key.clone());
        let error = login(&bad_client, &bad_config, &bad_path)
            .await
            .expect_err("bad key rejected");
        assert!(error.to_string().contains("unauthorized"), "error {error}");
        assert!(!bad_path.exists());
        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer good")
        );
        assert_eq!(
            requests[1].headers.get("authorization").map(String::as_str),
            Some("Bearer bad")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_sends_request_and_renders_exact_stream() {
        let session_id = SessionId::new();
        let events = vec![
            event(
                1,
                session_id,
                EventBody::MessageDelta {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text: "Hel".to_owned(),
                },
            ),
            event(
                2,
                session_id,
                EventBody::MessageDelta {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text: "lo".to_owned(),
                },
            ),
            event(
                3,
                session_id,
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text: "Hello".to_owned(),
                },
            ),
            event(
                4,
                session_id,
                EventBody::ToolCall {
                    tool_call_id: "call-1".to_owned(),
                    title: "cargo test".to_owned(),
                    kind: ToolKind::Execute,
                    status: ToolStatus::InProgress,
                    output: None,
                    output_blob: None,
                },
            ),
            event(
                5,
                session_id,
                EventBody::ToolCall {
                    tool_call_id: "call-1".to_owned(),
                    title: "cargo test".to_owned(),
                    kind: ToolKind::Execute,
                    status: ToolStatus::InProgress,
                    output: None,
                    output_blob: None,
                },
            ),
            event(
                6,
                session_id,
                EventBody::ToolCall {
                    tool_call_id: "call-1".to_owned(),
                    title: "cargo test".to_owned(),
                    kind: ToolKind::Execute,
                    status: ToolStatus::Completed,
                    output: None,
                    output_blob: None,
                },
            ),
            event(
                7,
                session_id,
                EventBody::PlanUpdated {
                    entries: vec![
                        PlanEntry {
                            content: "read".to_owned(),
                            status: "completed".to_owned(),
                        },
                        PlanEntry {
                            content: "write".to_owned(),
                            status: "pending".to_owned(),
                        },
                    ],
                },
            ),
            event(
                8,
                session_id,
                EventBody::ModelUsage {
                    model: "anthropic/claude".to_owned(),
                    usage: TokenUsage {
                        input_tokens: 10,
                        cached_input_tokens: 0,
                        output_tokens: 5,
                        cost_micros: 1500,
                    },
                },
            ),
            event(
                9,
                session_id,
                EventBody::RunCompleted {
                    stop_reason: StopReason::EndTurn,
                },
            ),
        ];
        let sse_body: String = events.iter().map(|event| sse(event, true)).collect();
        let (base, recorded) = start_mock(move |request| {
            if request.method == "POST" && request.path == "/v1/projects/web/sessions" {
                MockReply::json(201, session_json(session_id))
            } else if request.method == "GET"
                && request.path == format!("/v1/sessions/{session_id}/events/stream")
            {
                MockReply::sse(vec![sse_body.clone()])
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &client,
            RunOptions {
                project: "web",
                model: Some("anthropic/claude"),
                minion: None,
                title: Some("T"),
                detach: false,
                keep: false,
                max_cost_micros: None,
                computer_id: None,
                cwd: None,
                prompt: "hi",
                color: false,
                verbose: false,
            },
            &mut out,
            &mut err,
        )
        .await
        .expect("run");
        assert_eq!(code, 0);
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "Hello\n▸ cargo test [in_progress]\n▸ cargo test [completed]\nplan: read (completed) write (pending)\n"
        );
        assert_eq!(
            String::from_utf8(err).expect("utf8"),
            format!("cost: $0.0015 (1 model calls)\n{session_id}\n")
        );
        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/v1/projects/web/sessions");
        let body: Value = serde_json::from_str(&requests[0].body).expect("json body");
        assert_eq!(
            body,
            json!({
                "model": "anthropic/claude",
                "prompt": "hi",
                "title": "T",
                "end_when_idle": true,
            })
        );
        assert_eq!(requests[1].method, "GET");
        assert_eq!(
            requests[1].path,
            format!("/v1/sessions/{session_id}/events/stream")
        );
        assert_eq!(requests[1].query.as_deref(), Some("after_seq=0"));
    }

    #[tokio::test]
    async fn run_sends_computer_and_cwd_when_given() {
        let session_id = SessionId::new();
        let computer_id = ComputerId::new();
        let (base, recorded) = start_mock(move |request| {
            if request.method == "POST" && request.path == "/v1/projects/web/sessions" {
                MockReply::json(201, session_json(session_id))
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &client,
            RunOptions {
                project: "web",
                model: Some("m"),
                minion: None,
                title: None,
                detach: true,
                keep: false,
                max_cost_micros: None,
                computer_id: Some(computer_id),
                cwd: Some("/app"),
                prompt: "p",
                color: false,
                verbose: false,
            },
            &mut out,
            &mut err,
        )
        .await
        .expect("run");
        assert_eq!(code, 0);
        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).expect("json body");
        assert_eq!(
            body,
            json!({
                "model": "m",
                "prompt": "p",
                "end_when_idle": true,
                "computer_id": computer_id.to_string(),
                "cwd": "/app",
            })
        );
    }

    #[tokio::test]
    async fn run_detach_prints_session_id_without_streaming() {
        let session_id = SessionId::new();
        let (base, recorded) = start_mock(move |request| {
            if request.method == "POST" && request.path == "/v1/projects/web/sessions" {
                MockReply::json(201, session_json(session_id))
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &client,
            RunOptions {
                project: "web",
                model: Some("m"),
                minion: None,
                title: None,
                detach: true,
                keep: false,
                max_cost_micros: None,
                computer_id: None,
                cwd: None,
                prompt: "p",
                color: false,
                verbose: false,
            },
            &mut out,
            &mut err,
        )
        .await
        .expect("run");
        assert_eq!(code, 0);
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            format!("{session_id}\n")
        );
        assert!(err.is_empty());
        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).expect("json body");
        assert_eq!(
            body,
            json!({"model": "m", "prompt": "p", "end_when_idle": true})
        );
    }

    #[tokio::test]
    async fn run_keep_omits_end_when_idle() {
        let session_id = SessionId::new();
        let (base, recorded) = start_mock(move |request| {
            if request.method == "POST" && request.path == "/v1/projects/web/sessions" {
                MockReply::json(201, session_json(session_id))
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &client,
            RunOptions {
                project: "web",
                model: Some("m"),
                minion: None,
                title: None,
                detach: true,
                keep: true,
                max_cost_micros: None,
                computer_id: None,
                cwd: None,
                prompt: "p",
                color: false,
                verbose: false,
            },
            &mut out,
            &mut err,
        )
        .await
        .expect("run");
        assert_eq!(code, 0);
        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).expect("json body");
        assert_eq!(body, json!({"model": "m", "prompt": "p"}));
    }

    #[tokio::test]
    async fn sessions_prompt_reports_conflict_for_ended_session() {
        let session_id = SessionId::new();
        let (base, _) = start_mock(move |request| {
            if request.method == "GET"
                && request.path == format!("/v1/sessions/{session_id}/events")
            {
                MockReply::json(200, json!({"events": [], "last_seq": 0}))
            } else if request.method == "POST"
                && request.path == format!("/v1/sessions/{session_id}/prompts")
            {
                MockReply::json(
                    409,
                    json!({"error": {"code": "conflict", "message": "session has ended"}}),
                )
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let error = sessions_prompt(
            &client, session_id, "hello", false, false, &mut out, &mut err,
        )
        .await
        .expect_err("ended session is rejected");
        let message = error.to_string();
        assert!(message.contains("409"), "error was {message}");
        assert!(message.contains("session has ended"), "error was {message}");
    }

    #[tokio::test]
    async fn run_returns_exit_code_two_for_other_outcomes() {
        let session_id = SessionId::new();
        let events = [event(
            1,
            session_id,
            EventBody::RunCompleted {
                stop_reason: StopReason::BudgetExhausted,
            },
        )];
        let sse_body: String = events.iter().map(|event| sse(event, true)).collect();
        let (base, _) = start_mock(move |request| {
            if request.method == "POST" && request.path == "/v1/projects/web/sessions" {
                MockReply::json(201, session_json(session_id))
            } else {
                MockReply::sse(vec![sse_body.clone()])
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &client,
            RunOptions {
                project: "web",
                model: Some("m"),
                minion: None,
                title: None,
                detach: false,
                keep: false,
                max_cost_micros: None,
                computer_id: None,
                cwd: None,
                prompt: "p",
                color: false,
                verbose: false,
            },
            &mut out,
            &mut err,
        )
        .await
        .expect("run");
        assert_eq!(code, 2);
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "run stopped: the budget is exhausted. The session reached its cost cap, or the organisation has no credit and no model provider of its own.\n"
        );
        assert_eq!(
            String::from_utf8(err).expect("utf8"),
            format!("{session_id}\n")
        );
    }

    #[tokio::test]
    async fn run_prints_reason_and_exits_two_when_session_ends_failed() {
        let session_id = SessionId::new();
        let events = [event(
            1,
            session_id,
            EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some("agent failed to start".to_owned()),
            },
        )];
        let sse_body: String = events.iter().map(|event| sse(event, true)).collect();
        let (base, _) = start_mock(move |request| {
            if request.method == "POST" && request.path == "/v1/projects/web/sessions" {
                MockReply::json(201, session_json(session_id))
            } else {
                MockReply::sse(vec![sse_body.clone()])
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &client,
            RunOptions {
                project: "web",
                model: Some("m"),
                minion: None,
                title: None,
                detach: false,
                keep: false,
                max_cost_micros: None,
                computer_id: None,
                cwd: None,
                prompt: "p",
                color: false,
                verbose: false,
            },
            &mut out,
            &mut err,
        )
        .await
        .expect("run");
        assert_eq!(code, 2);
        let stderr = String::from_utf8(err).expect("utf8");
        assert!(
            stderr.contains("agent failed to start"),
            "stderr was {stderr:?}"
        );
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "session ended: failed: agent failed to start\n"
        );
    }

    #[tokio::test]
    async fn sessions_prompt_prints_reason_and_exits_two_when_session_ends_failed() {
        let session_id = SessionId::new();
        let events = [event(
            1,
            session_id,
            EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some("agent failed to start".to_owned()),
            },
        )];
        let sse_body: String = events.iter().map(|event| sse(event, true)).collect();
        let (base, _) = start_mock(move |request| {
            if request.method == "GET"
                && request.path == format!("/v1/sessions/{session_id}/events")
            {
                MockReply::json(200, json!({"events": [], "last_seq": 0}))
            } else if request.method == "POST"
                && request.path == format!("/v1/sessions/{session_id}/prompts")
            {
                MockReply::json(202, json!({"run_id": RunId::new().to_string()}))
            } else if request.method == "GET"
                && request.path == format!("/v1/sessions/{session_id}/events/stream")
            {
                MockReply::sse(vec![sse_body.clone()])
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = sessions_prompt(
            &client, session_id, "hello", false, false, &mut out, &mut err,
        )
        .await
        .expect("prompt");
        assert_eq!(code, 2);
        let stderr = String::from_utf8(err).expect("utf8");
        assert!(
            stderr.contains("agent failed to start"),
            "stderr was {stderr:?}"
        );
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "session ended: failed: agent failed to start\n"
        );
    }

    #[test]
    fn exit_code_mapping_matches_stop_reason() {
        assert_eq!(
            run_exit_code(&EventBody::RunCompleted {
                stop_reason: StopReason::EndTurn
            }),
            Some(0)
        );
        for reason in [
            StopReason::MaxTokens,
            StopReason::MaxTurnRequests,
            StopReason::Refusal,
            StopReason::Cancelled,
            StopReason::BudgetExhausted,
        ] {
            assert_eq!(
                run_exit_code(&EventBody::RunCompleted {
                    stop_reason: reason
                }),
                Some(2)
            );
        }
        assert_eq!(
            run_exit_code(&EventBody::RunFailed {
                error: "boom".to_owned()
            }),
            Some(2)
        );
        assert_eq!(
            run_exit_code(&EventBody::SessionEnded {
                status: SessionStatus::Completed,
                reason: None
            }),
            Some(2)
        );
        assert_eq!(run_exit_code(&EventBody::RunStarted), None);
    }

    #[tokio::test]
    async fn stream_reconnects_with_last_event_id_without_duplicates() {
        let session_id = SessionId::new();
        let first = event(
            1,
            session_id,
            EventBody::MessageCompleted {
                role: Role::Assistant,
                channel: Channel::Text,
                text: "one".to_owned(),
            },
        );
        let second = event(
            2,
            session_id,
            EventBody::MessageCompleted {
                role: Role::Assistant,
                channel: Channel::Text,
                text: "two".to_owned(),
            },
        );
        let ended = event(
            3,
            session_id,
            EventBody::SessionEnded {
                status: SessionStatus::Completed,
                reason: None,
            },
        );
        let first_body = sse(&first, true);
        let second_body = format!(
            "{}{}{}",
            sse(&first, true),
            sse(&second, true),
            sse(&ended, true)
        );
        let (base, recorded) = start_mock(move |request| {
            if request.headers.get("last-event-id").map(String::as_str) == Some("1") {
                MockReply::sse(vec![second_body.clone()])
            } else {
                MockReply::sse(vec![first_body.clone()])
            }
        })
        .await;
        let client = Client::new(base, "key");
        let stream = client.stream_events(session_id, 0);
        futures::pin_mut!(stream);
        let mut seqs = Vec::new();
        while let Some(item) = stream.next().await {
            match item.expect("stream item") {
                StreamItem::Event(event) => seqs.push(event.seq),
            }
        }
        assert_eq!(seqs, vec![1, 2, 3]);
        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].headers.get("last-event-id"), None);
        assert_eq!(
            requests[1].headers.get("last-event-id").map(String::as_str),
            Some("1")
        );
        assert_eq!(requests[1].query.as_deref(), Some("after_seq=1"));
    }

    #[tokio::test]
    async fn api_errors_surface_message() {
        let (base, _) = start_mock(|_| {
            MockReply::json(
                404,
                json!({"error": {"code": "not_found", "message": "session missing"}}),
            )
        })
        .await;
        let client = Client::new(base, "key");
        let error = client
            .get_session(SessionId::new())
            .await
            .expect_err("request fails");
        match error {
            ClientError::Api {
                status,
                code,
                message,
            } => {
                assert_eq!(status, 404);
                assert_eq!(code, "not_found");
                assert_eq!(message, "session missing");
            }
            other => panic!("unexpected error {other:?}"),
        }
        let mut out = Vec::new();
        let error = sessions_show(&client, SessionId::new(), false, &mut out)
            .await
            .expect_err("command fails");
        assert!(error.to_string().contains("session missing"));
    }

    #[tokio::test]
    async fn sessions_commands_send_expected_requests() {
        let session_id = SessionId::new();
        let approval_id = ApprovalId::new();
        let run_id = RunId::new();
        let stored = event(
            1,
            session_id,
            EventBody::MessageCompleted {
                role: Role::Assistant,
                channel: Channel::Text,
                text: "stored".to_owned(),
            },
        );
        let stream_body = format!(
            "{}{}",
            sse(&event(2, session_id, EventBody::RunStarted), true),
            sse(
                &event(
                    3,
                    session_id,
                    EventBody::RunCompleted {
                        stop_reason: StopReason::EndTurn,
                    }
                ),
                true
            )
        );
        let (base, recorded) = start_mock(move |request| {
            if request.method == "GET" && request.path == "/v1/projects/web/sessions" {
                MockReply::json(200, json!([session_json(session_id)]))
            } else if request.method == "GET"
                && request.path == format!("/v1/sessions/{session_id}")
            {
                MockReply::json(200, session_json(session_id))
            } else if request.method == "GET"
                && request.path == format!("/v1/sessions/{session_id}/events")
            {
                if request.query.as_deref().unwrap_or("").contains("limit=1") {
                    MockReply::json(200, json!({"events": [], "last_seq": 0}))
                } else {
                    MockReply::json(200, json!({"events": [stored], "last_seq": 1}))
                }
            } else if request.method == "GET"
                && request.path == format!("/v1/sessions/{session_id}/events/stream")
            {
                MockReply::sse(vec![stream_body.clone()])
            } else if request.method == "POST"
                && request.path == format!("/v1/sessions/{session_id}/prompts")
            {
                MockReply::json(202, json!({"run_id": run_id.to_string()}))
            } else if request.method == "POST"
                && (request.path == format!("/v1/sessions/{session_id}/cancel")
                    || request.path == format!("/v1/sessions/{session_id}/approvals/{approval_id}"))
            {
                MockReply::empty(204)
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        sessions_list(&client, "web", false, &mut out)
            .await
            .expect("list");
        sessions_show(&client, session_id, false, &mut out)
            .await
            .expect("show");
        sessions_logs(&client, session_id, false, false, false, &mut out)
            .await
            .expect("logs");
        let mut err = Vec::new();
        let code = sessions_prompt(
            &client, session_id, "hello", false, false, &mut out, &mut err,
        )
        .await
        .expect("prompt");
        assert_eq!(code, 0);
        assert!(err.is_empty());
        sessions_cancel(&client, session_id).await.expect("cancel");
        sessions_answer(&client, session_id, approval_id, true)
            .await
            .expect("approve");
        sessions_answer(&client, session_id, approval_id, false)
            .await
            .expect("deny");

        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 9);
        assert_eq!(
            (requests[0].method.as_str(), requests[0].path.as_str()),
            ("GET", "/v1/projects/web/sessions")
        );
        assert_eq!(
            (requests[1].method.as_str(), requests[1].path.as_str()),
            ("GET", format!("/v1/sessions/{session_id}").as_str())
        );
        assert_eq!(
            (requests[2].method.as_str(), requests[2].path.as_str()),
            ("GET", format!("/v1/sessions/{session_id}/events").as_str())
        );
        assert_eq!(requests[2].query.as_deref(), Some("after_seq=0&limit=500"));
        assert_eq!(
            (requests[3].method.as_str(), requests[3].path.as_str()),
            ("GET", format!("/v1/sessions/{session_id}/events").as_str())
        );
        assert_eq!(requests[3].query.as_deref(), Some("after_seq=0&limit=1"));
        assert_eq!(requests[4].method, "POST");
        assert_eq!(
            requests[4].path,
            format!("/v1/sessions/{session_id}/prompts")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&requests[4].body).expect("json"),
            json!({"text": "hello"})
        );
        assert_eq!(requests[5].method, "GET");
        assert_eq!(
            requests[5].path,
            format!("/v1/sessions/{session_id}/events/stream")
        );
        assert_eq!(requests[5].query.as_deref(), Some("after_seq=0"));
        assert_eq!(
            (requests[6].method.as_str(), requests[6].path.as_str()),
            ("POST", format!("/v1/sessions/{session_id}/cancel").as_str())
        );
        assert_eq!(requests[6].body, "");
        assert_eq!(requests[7].method, "POST");
        assert_eq!(
            requests[7].path,
            format!("/v1/sessions/{session_id}/approvals/{approval_id}")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&requests[7].body).expect("json"),
            json!({"allowed": true})
        );
        assert_eq!(requests[8].method, "POST");
        assert_eq!(
            requests[8].path,
            format!("/v1/sessions/{session_id}/approvals/{approval_id}")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&requests[8].body).expect("json"),
            json!({"allowed": false})
        );
        for request in &requests {
            assert_eq!(
                request.headers.get("authorization").map(String::as_str),
                Some("Bearer key")
            );
        }
    }

    #[tokio::test]
    async fn computers_commands_send_expected_requests() {
        let computer_id = ComputerId::new();
        let (base, recorded) = start_mock(move |request| {
            if request.method == "GET" && request.path == "/v1/projects/web/computers" {
                MockReply::json(200, json!([computer_json(computer_id, "pending")]))
            } else if request.method == "GET"
                && request.path == format!("/v1/computers/{computer_id}")
            {
                MockReply::json(200, computer_json(computer_id, "running"))
            } else if request.method == "POST" && request.path == "/v1/projects/web/computers" {
                MockReply::json(201, computer_json(computer_id, "pending"))
            } else if request.method == "POST"
                && request.path == format!("/v1/computers/{computer_id}/stop")
            {
                MockReply::json(200, computer_json(computer_id, "stopped"))
            } else if request.method == "POST"
                && request.path == format!("/v1/computers/{computer_id}/start")
            {
                MockReply::json(200, computer_json(computer_id, "running"))
            } else if request.method == "DELETE"
                && request.path == format!("/v1/computers/{computer_id}")
            {
                MockReply::empty(204)
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        computers_list(&client, "web", false, &mut out)
            .await
            .expect("list");
        computers_show(&client, computer_id, false, &mut out)
            .await
            .expect("show");
        computers_create(
            &client,
            "web",
            &CreateComputerRequest {
                name: Some("dev".to_owned()),
                resources: Some(CreateComputerResources {
                    vcpus: Some(2),
                    memory_mib: Some(1024),
                    disk_gib: Some(10),
                }),
                persistent: Some(true),
                image: Some("ghcr.io/acme/dev:1".to_owned()),
                egress: Some(EgressPolicy {
                    default: EgressDefault::Allow,
                    allow_hosts: vec!["example.com".to_owned()],
                    deny_hosts: vec!["evil.example".to_owned()],
                }),
                env: Some(std::collections::BTreeMap::from([(
                    "FOO".to_owned(),
                    "bar".to_owned(),
                )])),
                ttl_secs: Some(7200),
                minion: None,
            },
            &mut out,
        )
        .await
        .expect("create");
        computers_stop(&client, computer_id, StopMode::Shutdown, &mut out)
            .await
            .expect("stop");
        computers_start(&client, computer_id, &mut out)
            .await
            .expect("start");
        computers_rm(&client, computer_id).await.expect("rm");

        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 6);
        assert_eq!(
            (requests[0].method.as_str(), requests[0].path.as_str()),
            ("GET", "/v1/projects/web/computers")
        );
        assert_eq!(
            (requests[1].method.as_str(), requests[1].path.as_str()),
            ("GET", format!("/v1/computers/{computer_id}").as_str())
        );
        assert_eq!(requests[2].method, "POST");
        assert_eq!(requests[2].path, "/v1/projects/web/computers");
        assert_eq!(
            serde_json::from_str::<Value>(&requests[2].body).expect("json"),
            json!({
                "name": "dev",
                "resources": {"vcpus": 2, "memory_mib": 1024, "disk_gib": 10},
                "persistent": true,
                "image": "ghcr.io/acme/dev:1",
                "egress": {
                    "default": "allow",
                    "allow_hosts": ["example.com"],
                    "deny_hosts": ["evil.example"],
                },
                "env": {"FOO": "bar"},
                "ttl_secs": 7200,
            })
        );
        assert_eq!(requests[3].method, "POST");
        assert_eq!(
            requests[3].path,
            format!("/v1/computers/{computer_id}/stop")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&requests[3].body).expect("json"),
            json!({"mode": "shutdown"})
        );
        assert_eq!(requests[4].method, "POST");
        assert_eq!(
            requests[4].path,
            format!("/v1/computers/{computer_id}/start")
        );
        assert_eq!(requests[4].body, "");
        assert_eq!(requests[5].method, "DELETE");
        assert_eq!(requests[5].path, format!("/v1/computers/{computer_id}"));
        assert_eq!(requests[5].body, "");
    }

    #[tokio::test]
    async fn computers_create_omits_unset_fields_and_prints_id_last() {
        let computer_id = ComputerId::new();
        let (base, recorded) = start_mock(move |request| {
            if request.method == "POST" && request.path == "/v1/projects/web/computers" {
                MockReply::json(201, computer_json(computer_id, "pending"))
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let id_text = computer_id.to_string();

        let mut out = Vec::new();
        computers_create(
            &client,
            "web",
            &CreateComputerRequest {
                name: None,
                resources: None,
                persistent: None,
                image: None,
                egress: None,
                env: None,
                ttl_secs: None,
                minion: None,
            },
            &mut out,
        )
        .await
        .expect("create without options");
        let text = String::from_utf8(out).expect("utf8 output");
        assert_eq!(text.lines().last(), Some(id_text.as_str()));

        let mut out = Vec::new();
        computers_create(
            &client,
            "web",
            &CreateComputerRequest {
                name: Some("dev".to_owned()),
                resources: Some(CreateComputerResources {
                    vcpus: Some(4),
                    memory_mib: None,
                    disk_gib: None,
                }),
                persistent: Some(true),
                image: None,
                egress: None,
                env: None,
                ttl_secs: None,
                minion: None,
            },
            &mut out,
        )
        .await
        .expect("create with some options");
        let text = String::from_utf8(out).expect("utf8 output");
        assert_eq!(text.lines().last(), Some(id_text.as_str()));

        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            serde_json::from_str::<Value>(&requests[0].body).expect("json"),
            json!({})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&requests[1].body).expect("json"),
            json!({
                "name": "dev",
                "resources": {"vcpus": 4},
                "persistent": true,
            })
        );
    }

    #[tokio::test]
    async fn json_flags_print_valid_json() {
        let session_id = SessionId::new();
        let computer_id = ComputerId::new();
        let session = session_json(session_id);
        let computer = computer_json(computer_id, "running");
        let session_for_mock = session.clone();
        let computer_for_mock = computer.clone();
        let (base, _) = start_mock(move |request| {
            if request.method == "GET" && request.path == "/v1/projects/web/sessions" {
                MockReply::json(200, json!([session_for_mock.clone()]))
            } else if request.method == "GET"
                && request.path == format!("/v1/sessions/{session_id}")
            {
                MockReply::json(200, session_for_mock.clone())
            } else if request.method == "GET" && request.path == "/v1/projects/web/computers" {
                MockReply::json(200, json!([computer_for_mock.clone()]))
            } else if request.method == "GET"
                && request.path == format!("/v1/computers/{computer_id}")
            {
                MockReply::json(200, computer_for_mock.clone())
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");

        let mut out = Vec::new();
        sessions_list(&client, "web", true, &mut out)
            .await
            .expect("sessions list");
        assert_eq!(
            serde_json::from_slice::<Value>(&out).expect("json"),
            json!([session.clone()])
        );

        let mut out = Vec::new();
        sessions_show(&client, session_id, true, &mut out)
            .await
            .expect("sessions show");
        assert_eq!(
            serde_json::from_slice::<Value>(&out).expect("json"),
            session
        );

        let mut out = Vec::new();
        computers_list(&client, "web", true, &mut out)
            .await
            .expect("computers list");
        assert_eq!(
            serde_json::from_slice::<Value>(&out).expect("json"),
            json!([computer.clone()])
        );

        let mut out = Vec::new();
        computers_show(&client, computer_id, true, &mut out)
            .await
            .expect("computers show");
        assert_eq!(
            serde_json::from_slice::<Value>(&out).expect("json"),
            computer
        );
    }

    #[tokio::test]
    async fn audit_entity_reads_use_activity_endpoint_and_paginate() {
        let item_one = json!({
            "id": 1,
            "ts": "2026-01-01T00:00:00Z",
            "actor": {"kind": "user", "id": "usr_1", "display": "Ada"},
            "on_behalf_of": null,
            "credential": null,
            "action": "session.created",
            "target": "ses_1",
            "detail": {"model": "test/model"},
            "ip": null,
            "user_agent": null,
        });
        let item_two = json!({
            "id": 2,
            "ts": "2025-12-31T00:00:00Z",
            "actor": {"kind": "user", "id": "usr_1", "display": "Ada"},
            "on_behalf_of": null,
            "credential": null,
            "action": "session.ended",
            "target": "ses_1",
            "detail": {"status": "completed", "reason": null},
            "ip": null,
            "user_agent": null,
        });
        let (base, recorded) = start_mock(move |request| {
            if request.method == "GET" && request.path == "/v1/activity" {
                let query = request.query.as_deref().unwrap_or("");
                if query.contains("cursor=") {
                    MockReply::json(
                        200,
                        json!({"events": [item_two.clone()], "next_cursor": null}),
                    )
                } else {
                    MockReply::json(
                        200,
                        json!({
                            "events": [item_one.clone()],
                            "next_cursor": "1700000000000000:1",
                        }),
                    )
                }
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let filters = AuditFilters {
            entity: Some("session:ses_1".to_owned()),
            include_agents: Some(true),
            limit: Some(1),
            cursor: Some("1699999999999999:9".to_owned()),
            ..AuditFilters::default()
        };
        let mut out = Vec::new();
        audit_list(&client, &filters, true, &mut out)
            .await
            .expect("lists activity");
        let response: Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(response["events"][0]["action"], "session.ended");

        let export_filters = AuditFilters {
            entity: Some("session:ses_1".to_owned()),
            include_agents: Some(true),
            ..AuditFilters::default()
        };
        let mut out = Vec::new();
        audit_export(&client, &export_filters, &mut out)
            .await
            .expect("exports activity");
        let text = String::from_utf8(out).expect("utf8");
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("json line"))
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["action"], "session.created");
        assert_eq!(lines[1]["action"], "session.ended");

        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 3);
        for request in &requests {
            assert_eq!(request.path, "/v1/activity");
            let query = request.query.as_deref().unwrap_or("");
            assert!(query.contains("entity=session%3Ases_1"));
            assert!(query.contains("include_agents=true"));
        }
        assert!(
            requests[0]
                .query
                .as_deref()
                .unwrap_or("")
                .contains("limit=1")
        );
        assert!(
            requests[1]
                .query
                .as_deref()
                .unwrap_or("")
                .contains("limit=500")
        );
        assert!(
            requests[2]
                .query
                .as_deref()
                .unwrap_or("")
                .contains("cursor=")
        );
    }

    #[tokio::test]
    async fn computers_ls_and_cp_transfer_files_and_send_expected_requests() {
        let computer_id = ComputerId::new();
        let (base, recorded) = start_mock(move |request| {
            if request.method == "GET"
                && request.path == format!("/v1/computers/{computer_id}/files")
            {
                MockReply::json(
                    200,
                    json!({
                        "path": "/workspace",
                        "entries": [{
                            "name": "a.txt",
                            "kind": "file",
                            "size": 3,
                            "mode": 420,
                            "modified": "2026-01-01T00:00:00Z",
                        }],
                        "truncated": false,
                    }),
                )
            } else if request.method == "PUT"
                && request.path == format!("/v1/computers/{computer_id}/files/content")
            {
                MockReply::json(200, json!({"size": 12, "sha256": "abc"}))
            } else if request.method == "GET"
                && request.path == format!("/v1/computers/{computer_id}/files/content")
            {
                MockReply {
                    status: 200,
                    content_type: Some("application/octet-stream"),
                    chunks: vec!["downloaded".to_owned()],
                }
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");

        let mut out = Vec::new();
        computers_ls(&client, &format!("{computer_id}:/workspace"), &mut out)
            .await
            .expect("ls");
        let text = String::from_utf8(out).expect("utf8 output");
        assert_eq!(
            text,
            "NAME\tKIND\tSIZE\tMODE\tMODIFIED\na.txt\tfile\t3\t0644\t2026-01-01T00:00:00Z\n"
        );

        let dir = temp_dir("cp");
        std::fs::create_dir_all(&dir).expect("creates temp dir");
        let source = dir.join("source.txt");
        std::fs::write(&source, b"hello upload").expect("writes source");
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644))
            .expect("sets source mode");
        let destination = dir.join("destination.txt");
        computers_cp(
            &client,
            &source.to_string_lossy(),
            &format!("{computer_id}:/workspace/remote.txt"),
        )
        .await
        .expect("upload");
        computers_cp(
            &client,
            &format!("{computer_id}:/workspace/remote.txt"),
            &destination.to_string_lossy(),
        )
        .await
        .expect("download");
        assert_eq!(
            std::fs::read(&destination).expect("reads download"),
            b"downloaded"
        );
        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(
            requests[0].path,
            format!("/v1/computers/{computer_id}/files")
        );
        assert_eq!(requests[0].query.as_deref(), Some("path=%2Fworkspace"));
        assert_eq!(requests[1].method, "PUT");
        assert_eq!(
            requests[1].path,
            format!("/v1/computers/{computer_id}/files/content")
        );
        assert_eq!(
            requests[1].query.as_deref(),
            Some("path=%2Fworkspace%2Fremote.txt&mode=0644")
        );
        assert_eq!(requests[1].body, "hello upload");
        assert_eq!(requests[2].method, "GET");
        assert_eq!(
            requests[2].path,
            format!("/v1/computers/{computer_id}/files/content")
        );
        assert_eq!(
            requests[2].query.as_deref(),
            Some("path=%2Fworkspace%2Fremote.txt")
        );

        let error = computers_cp(&client, "local-a", "local-b")
            .await
            .expect_err("two local paths are rejected");
        assert!(error.to_string().contains("computer id"));
        let error = computers_cp(
            &client,
            &format!("{computer_id}:/a"),
            &format!("{computer_id}:/b"),
        )
        .await
        .expect_err("two computer paths are rejected");
        assert!(error.to_string().contains("one side"));
        let mut out = Vec::new();
        let error = computers_ls(&client, "/local/path", &mut out)
            .await
            .expect_err("local path is rejected");
        assert!(error.to_string().contains("computer id"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn secrets_commands_never_print_values() {
        let secret_id = SecretId::new();
        let org_id = OrgId::new();
        let marker = "MARKER-cli-secret-value";
        let secret = json!({
            "id": secret_id.to_string(),
            "org_id": org_id.to_string(),
            "owner_kind": "org",
            "owner_id": org_id.to_string(),
            "name": "API_KEY",
            "hosts": ["api.example.com"],
            "injection": {"kind": "header", "header": "authorization", "prefix": "Bearer "},
            "created_by": UserId::new().to_string(),
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "last_used_at": null,
        });
        let list_secret = secret.clone();
        let (base, recorded) = start_mock(move |request| {
            if request.method == "POST"
                && request.path == "/v1/secrets"
                && request.query.as_deref() == Some("owner=org")
            {
                MockReply::json(201, secret.clone())
            } else if request.method == "GET"
                && request.path == "/v1/secrets"
                && request.query.as_deref() == Some("owner=org")
            {
                MockReply::json(200, json!({"secrets": [list_secret.clone()]}))
            } else if request.method == "DELETE"
                && request.path == format!("/v1/secrets/{secret_id}")
            {
                MockReply::empty(204)
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let request = CreateSecretRequest {
            name: "API_KEY".to_owned(),
            value: marker.to_owned(),
            hosts: vec!["api.example.com".to_owned()],
            injection: SecretInjection::Header {
                header: "authorization".to_owned(),
                prefix: "Bearer ".to_owned(),
            },
        };
        let mut out = Vec::new();
        secrets_set(&client, "org", &request, &mut out)
            .await
            .expect("sets secret");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains(&secret_id.to_string()));
        assert!(!text.contains(marker));

        let mut out = Vec::new();
        secrets_list(&client, "org", false, &mut out)
            .await
            .expect("lists secrets");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("API_KEY"));
        assert!(!text.contains(marker));

        let mut out = Vec::new();
        secrets_list(&client, "org", true, &mut out)
            .await
            .expect("lists json secrets");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains(&secret_id.to_string()));
        assert!(!text.contains(marker));

        secrets_rm(&client, secret_id)
            .await
            .expect("deletes secret");
        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 4);
        let body: Value = serde_json::from_str(&requests[0].body).expect("json body");
        assert_eq!(body["value"], marker);
        assert_eq!(body["name"], "API_KEY");
    }

    #[tokio::test]
    async fn goals_say_posts_message_and_thread_prints_pending_messages() {
        let goal = GoalId::new();
        let message = json!({
            "id": 7,
            "author": UserId::new().to_string(),
            "author_name": "Owner",
            "text": "hello",
            "state": "pending",
            "created_at": "2026-01-01T00:00:00Z",
        });
        let thread = json!({
            "sessions": [],
            "pending_messages": [message.clone()],
        });
        let message_reply = message.clone();
        let (base, recorded) = start_mock(move |request| {
            if request.method == "POST" && request.path == format!("/v1/goals/{goal}/messages") {
                MockReply::json(201, message_reply.clone())
            } else if request.method == "GET" && request.path == format!("/v1/goals/{goal}/thread")
            {
                MockReply::json(200, thread.clone())
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        goals_say(&client, goal, "hello", false, &mut out)
            .await
            .expect("posts message");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("state: pending"));
        assert!(text.contains("text: hello"));

        let mut out = Vec::new();
        goals_thread(&client, goal, false, false, &mut out)
            .await
            .expect("prints thread");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("pending: Owner: hello"));
        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, format!("/v1/goals/{goal}/messages"));
        let body: Value = serde_json::from_str(&requests[0].body).expect("json body");
        assert_eq!(body, json!({"text": "hello"}));
    }

    #[tokio::test]
    async fn manifest_command_prints_both_halves_and_verify_exits_non_zero_on_break() {
        let session_id = SessionId::new();
        let manifest = json!({
            "session_id": session_id.to_string(),
            "requested": {"model": "test/model", "agent": "opencode"},
            "requested_at": "2026-01-01T00:00:00Z",
            "resolved": {"node_id": "nod_1"},
            "resolved_at": "2026-01-01T00:00:01Z",
            "sha256": "ab".repeat(32),
        });
        let (base, recorded) = start_mock(move |request| {
            if request.method == "GET"
                && request.path == format!("/v1/sessions/{session_id}/manifest")
            {
                MockReply::json(200, manifest.clone())
            } else if request.method == "GET" && request.path == "/v1/audit/verify" {
                MockReply::json(
                    200,
                    json!({
                        "events": 3,
                        "sealed": 3,
                        "unsealed": 0,
                        "first_break": {"id": 2, "chain_seq": 2},
                    }),
                )
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        sessions_manifest(&client, session_id, &mut out)
            .await
            .expect("prints manifest");
        let printed: Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(printed["requested"]["model"], "test/model");
        assert_eq!(printed["resolved"]["node_id"], "nod_1");
        let mut out = Vec::new();
        let code = audit_verify(&client, &mut out).await.expect("runs verify");
        assert_eq!(code, 1);
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("events: 3"));
        assert!(text.contains("first_break: 2:2"));
        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test]
    async fn goals_prs_prints_table_and_json() {
        let goal = GoalId::new();
        let pull_id = sf_core::ids::PullRequestId::new();
        let pull = json!({
            "id": pull_id.to_string(),
            "goal_id": goal.to_string(),
            "repository": "acme/site",
            "number": 12,
            "title": "Add checkout",
            "state": "open",
            "draft": false,
            "checks": "success",
            "review": "approved",
            "task": 1,
            "task_id": null,
            "session_id": null,
            "url": "https://github.com/acme/site/pull/12",
            "head": "feature",
            "base": "main",
            "head_sha": "abc",
            "request_id": "req",
            "failure_reason": null,
            "created_at": "2026-01-01T00:00:00Z",
            "synced_at": "2026-01-01T00:00:01Z",
        });
        let response = json!({"pull_requests": [pull]});
        let (base, recorded) = start_mock(move |request| {
            if request.method == "GET" && request.path == format!("/v1/goals/{goal}/pull-requests")
            {
                MockReply::json(200, response.clone())
            } else {
                MockReply::empty(404)
            }
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        goals_prs(&client, goal, false, &mut out)
            .await
            .expect("lists pulls");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("REPOSITORY"));
        assert!(text.contains("acme/site"));
        assert!(text.contains("open"));
        assert!(text.contains("https://github.com/acme/site/pull/12"));
        let mut out = Vec::new();
        goals_prs(&client, goal, true, &mut out)
            .await
            .expect("lists pulls json");
        let printed: Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(printed[0]["id"], pull_id.to_string());
        assert_eq!(printed[0]["number"], 12);
        let requests = recorded.lock().expect("recorded lock").clone();
        assert_eq!(requests.len(), 2);
    }
}
