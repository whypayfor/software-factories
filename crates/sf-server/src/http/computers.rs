//! Computer HTTP handlers.

use std::{collections::BTreeMap, time::Duration};

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sf_core::{
    authz::{Permission, Principal},
    compute::{
        BootSource, ComputerSpec, ComputerState, EgressDefault, EgressPolicy, IsolationLevel,
        Resources, Retention, StopMode,
    },
    ids::{ComputerId, NodeId, ProjectId, UserId},
};
use sf_db::{AuditAction, AuditActor, ComputerRow, MinionComputer};
use sf_proto::node::{Command, CommandOutcome};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError, minions};
use crate::nodes::NodeHub;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const LIST_LIMIT: u32 = 100;
const DEFAULT_IMAGE: &str = "sf/dev";
const DEFAULT_TTL_SECS: u64 = 3600;
const MIN_TTL_SECS: u64 = 60;
const MAX_TTL_SECS: u64 = 43_200;
const MAX_EGRESS_HOSTS: usize = 256;
const MAX_ENV_ENTRIES: usize = 64;
const MAX_ENV_BYTES: usize = 32 * 1024;

#[derive(Deserialize)]
pub(super) struct CreateComputerRequest {
    name: Option<String>,
    resources: Option<ResourcesRequest>,
    persistent: Option<bool>,
    image: Option<String>,
    egress: Option<EgressRequest>,
    env: Option<BTreeMap<String, String>>,
    ttl_secs: Option<u64>,
    minion: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct EgressRequest {
    default: EgressDefault,
    #[serde(default)]
    allow_hosts: Vec<String>,
    #[serde(default)]
    deny_hosts: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct ResourcesRequest {
    vcpus: Option<i64>,
    memory_mib: Option<i64>,
    disk_gib: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct StopComputerRequest {
    mode: StopMode,
}

#[derive(Serialize)]
pub(super) struct ComputerResponse {
    id: ComputerId,
    project_id: ProjectId,
    name: Option<String>,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    persistent: bool,
    resources: Resources,
    image: Option<String>,
    image_digest: Option<String>,
    egress: EgressPolicy,
    ttl_secs: Option<u64>,
    node_id: Option<NodeId>,
    node_online: Option<bool>,
    requested_by_user_id: Option<UserId>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    started_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    suspended_at: Option<OffsetDateTime>,
    active_compute_ms: Option<i64>,
    suspended_ms: Option<i64>,
}

impl ComputerResponse {
    fn from_row(row: ComputerRow, hub: &NodeHub) -> Self {
        let node_online = row
            .node_id
            .filter(|_| row.state != ComputerState::Destroyed)
            .map(|node| hub.is_connected(node));
        let (state, reason) = match &row.state {
            ComputerState::Pending => ("pending", None),
            ComputerState::Creating => ("creating", None),
            ComputerState::Running => ("running", None),
            ComputerState::Paused => ("paused", None),
            ComputerState::Suspended => ("suspended", None),
            ComputerState::Stopped => ("stopped", None),
            ComputerState::Destroyed => ("destroyed", None),
            ComputerState::Failed { reason } => ("failed", Some(reason.clone())),
            ComputerState::Crashed { reason } => ("failed", Some(reason.clone())),
        };
        let (image, image_digest) = match &row.spec.boot {
            BootSource::Oci { reference, digest } => (
                Some(reference.clone()),
                (!digest.is_empty()).then(|| digest.clone()),
            ),
            BootSource::Snapshot { .. } => (None, None),
        };
        let ttl_secs = match row.spec.retention {
            Retention::Ephemeral { ttl_secs } => Some(ttl_secs),
            Retention::Persistent { .. } => None,
        };
        let suspended_at = if matches!(&row.state, ComputerState::Suspended) {
            row.suspended_at
        } else {
            None
        };
        Self {
            id: row.id,
            project_id: row.project_id,
            name: row.name,
            state,
            reason,
            persistent: row.persistent,
            resources: row.spec.resources,
            image,
            image_digest,
            egress: row.spec.egress,
            ttl_secs,
            node_id: row.node_id,
            node_online,
            requested_by_user_id: row.requested_by,
            created_at: row.created_at,
            started_at: row.started_at,
            suspended_at,
            active_compute_ms: row.active_compute_ms,
            suspended_ms: row.suspended_ms,
        }
    }

    fn with_state(mut self, state: &'static str) -> Self {
        self.state = state;
        self.reason = None;
        if state == "suspended" {
            if self.suspended_at.is_none() {
                self.suspended_at = Some(OffsetDateTime::now_utc());
            }
        } else {
            self.suspended_at = None;
        }
        self
    }
}

async fn resolve_project(
    state: &AppState,
    auth: &Auth,
    slug: &str,
) -> Result<sf_db::Project, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    state
        .tenancy
        .get_project_by_slug(org, slug)
        .await?
        .ok_or(ApiError::NotFound)
}

async fn load_computer(
    state: &AppState,
    auth: &Auth,
    raw_id: &str,
) -> Result<ComputerRow, ApiError> {
    let id = raw_id
        .parse::<ComputerId>()
        .map_err(|_| ApiError::BadRequest("invalid computer id".to_owned()))?;
    let row = state.computers.get(id).await?.ok_or(ApiError::NotFound)?;
    if Some(row.org_id) != auth.0.org {
        return Err(ApiError::NotFound);
    }
    Ok(row)
}

async fn require_manage(
    state: &AppState,
    auth: &Auth,
    action: AuditAction,
    target: &str,
    project: ProjectId,
) -> Result<(), ApiError> {
    if !auth.0.can(Permission::ComputersManage, Some(project)) {
        crate::audit::record_denied(
            &state.audit,
            auth.0.org,
            AuditActor::from_principal(auth.0.principal),
            action,
            target,
            &auth.audit_context(None, None),
            "computers.manage",
        )
        .await?;
        return Err(ApiError::Forbidden);
    }
    Ok(())
}

const DEFAULT_VCPUS: i64 = 2;
const DEFAULT_MEMORY_MIB: i64 = 2048;
const DEFAULT_DISK_GIB: i64 = 10;

fn validate_resources(resources: Option<ResourcesRequest>) -> Result<Resources, ApiError> {
    let resources = resources.unwrap_or(ResourcesRequest {
        vcpus: None,
        memory_mib: None,
        disk_gib: None,
    });
    let vcpus = resources.vcpus.unwrap_or(DEFAULT_VCPUS);
    let memory_mib = resources.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB);
    let disk_gib = resources.disk_gib.unwrap_or(DEFAULT_DISK_GIB);
    if !(1..=64).contains(&vcpus) {
        return Err(ApiError::BadRequest(
            "vcpus must be between 1 and 64".to_owned(),
        ));
    }
    if !(128..=262_144).contains(&memory_mib) {
        return Err(ApiError::BadRequest(
            "memory_mib must be between 128 and 262144".to_owned(),
        ));
    }
    if !(1..=1024).contains(&disk_gib) {
        return Err(ApiError::BadRequest(
            "disk_gib must be between 1 and 1024".to_owned(),
        ));
    }
    let vcpus = u16::try_from(vcpus)
        .map_err(|_| ApiError::BadRequest("vcpus must be between 1 and 64".to_owned()))?;
    let memory_mib = u32::try_from(memory_mib)
        .map_err(|_| ApiError::BadRequest("memory_mib is out of range".to_owned()))?;
    let disk_gib = u32::try_from(disk_gib)
        .map_err(|_| ApiError::BadRequest("disk_gib is out of range".to_owned()))?;
    Ok(Resources {
        vcpus,
        memory_mib,
        disk_gib,
    })
}

/// Validates computer defaults stored on a minion.
pub(super) fn validate_minion_computer(
    computer: &MinionComputer,
) -> Result<MinionComputer, ApiError> {
    if let Some(image) = &computer.image {
        validate_image(Some(image.clone()))?;
    }
    if let Some(resources) = &computer.resources {
        let _ = validate_resources(Some(ResourcesRequest {
            vcpus: resources.vcpus,
            memory_mib: resources.memory_mib,
            disk_gib: resources.disk_gib,
        }))?;
    }
    if let Some(egress) = &computer.egress {
        validate_hosts("allow_hosts", &egress.allow_hosts)?;
        validate_hosts("deny_hosts", &egress.deny_hosts)?;
    }
    Ok(computer.clone())
}

fn merge_resources(
    request: Option<ResourcesRequest>,
    minion: Option<&MinionComputer>,
) -> Result<Resources, ApiError> {
    let mut vcpus = DEFAULT_VCPUS;
    let mut memory_mib = DEFAULT_MEMORY_MIB;
    let mut disk_gib = DEFAULT_DISK_GIB;
    if let Some(defaults) = minion.and_then(|computer| computer.resources.as_ref()) {
        if let Some(value) = defaults.vcpus {
            vcpus = value;
        }
        if let Some(value) = defaults.memory_mib {
            memory_mib = value;
        }
        if let Some(value) = defaults.disk_gib {
            disk_gib = value;
        }
    }
    if let Some(request) = request {
        if let Some(value) = request.vcpus {
            vcpus = value;
        }
        if let Some(value) = request.memory_mib {
            memory_mib = value;
        }
        if let Some(value) = request.disk_gib {
            disk_gib = value;
        }
    }
    validate_resources(Some(ResourcesRequest {
        vcpus: Some(vcpus),
        memory_mib: Some(memory_mib),
        disk_gib: Some(disk_gib),
    }))
}

fn merge_image(
    request: Option<String>,
    minion: Option<&MinionComputer>,
) -> Result<(String, String), ApiError> {
    let image = request.or_else(|| minion.and_then(|computer| computer.image.clone()));
    validate_image(image)
}

pub(super) fn validate_image(image: Option<String>) -> Result<(String, String), ApiError> {
    let Some(image) = image else {
        return Ok((DEFAULT_IMAGE.to_owned(), String::new()));
    };
    let (reference, digest) = match image.split_once('@') {
        Some((reference, digest)) => {
            if !is_valid_digest(digest) {
                return Err(ApiError::BadRequest(
                    "image digest must be sha256 followed by 64 hex characters".to_owned(),
                ));
            }
            (reference, digest.to_owned())
        }
        None => (image.as_str(), String::new()),
    };
    if !is_valid_image_reference(reference) {
        return Err(ApiError::BadRequest(format!(
            "invalid image reference: {reference}"
        )));
    }
    Ok((reference.to_owned(), digest))
}

fn is_valid_digest(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_valid_image_reference(reference: &str) -> bool {
    if reference.is_empty() || reference.len() > 512 {
        return false;
    }
    let (name, tag) = match reference.rfind(':') {
        Some(colon) if reference.rfind('/').is_none_or(|slash| colon > slash) => {
            (&reference[..colon], Some(&reference[colon + 1..]))
        }
        _ => (reference, None),
    };
    if let Some(tag) = tag
        && !is_valid_tag(tag)
    {
        return false;
    }
    if name.is_empty() {
        return false;
    }
    let components: Vec<&str> = name.split('/').collect();
    if components.is_empty() || components.iter().any(|component| component.is_empty()) {
        return false;
    }
    let first = components[0];
    if first.contains('.') || first.contains(':') || first == "localhost" {
        if !is_valid_registry(first) {
            return false;
        }
        if components.len() < 2 {
            return false;
        }
        components[1..]
            .iter()
            .all(|component| is_valid_repo_component(component))
    } else {
        components
            .iter()
            .all(|component| is_valid_repo_component(component))
    }
}

fn is_valid_registry(registry: &str) -> bool {
    let host = match registry.rsplit_once(':') {
        Some((host, port)) => {
            if port.is_empty()
                || !port.bytes().all(|byte| byte.is_ascii_digit())
                || port.parse::<u16>().is_err()
            {
                return false;
            }
            host
        }
        None => registry,
    };
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn is_valid_repo_component(component: &str) -> bool {
    let Some(first) = component.bytes().next() else {
        return false;
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    let mut previous_separator = false;
    for byte in component.bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
            previous_separator = false;
        } else if matches!(byte, b'.' | b'_' | b'-') {
            if previous_separator {
                return false;
            }
            previous_separator = true;
        } else {
            return false;
        }
    }
    !previous_separator
}

fn is_valid_tag(tag: &str) -> bool {
    let Some(first) = tag.bytes().next() else {
        return false;
    };
    tag.len() <= 128
        && (first.is_ascii_alphanumeric() || first == b'_')
        && tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn validate_egress(
    egress: Option<EgressRequest>,
    default: EgressDefault,
) -> Result<EgressPolicy, ApiError> {
    let Some(egress) = egress else {
        return Ok(EgressPolicy {
            default,
            allow_hosts: Vec::new(),
            deny_hosts: Vec::new(),
        });
    };
    validate_hosts("allow_hosts", &egress.allow_hosts)?;
    validate_hosts("deny_hosts", &egress.deny_hosts)?;
    Ok(EgressPolicy {
        default: egress.default,
        allow_hosts: egress.allow_hosts,
        deny_hosts: egress.deny_hosts,
    })
}

fn validate_hosts(field: &str, hosts: &[String]) -> Result<(), ApiError> {
    if hosts.len() > MAX_EGRESS_HOSTS {
        return Err(ApiError::BadRequest(format!(
            "{field} must have at most {MAX_EGRESS_HOSTS} entries"
        )));
    }
    for host in hosts {
        if !is_valid_egress_host(host) {
            return Err(ApiError::BadRequest(format!(
                "invalid host in {field}: {host}"
            )));
        }
    }
    Ok(())
}

fn is_valid_egress_host(host: &str) -> bool {
    let hostname = host.strip_prefix("*.").unwrap_or(host);
    if hostname.is_empty() || hostname.len() > 253 {
        return false;
    }
    if hostname.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    hostname.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

fn validate_env(
    env: Option<BTreeMap<String, String>>,
) -> Result<BTreeMap<String, String>, ApiError> {
    let Some(env) = env else {
        return Ok(BTreeMap::new());
    };
    if env.len() > MAX_ENV_ENTRIES {
        return Err(ApiError::BadRequest(format!(
            "env must have at most {MAX_ENV_ENTRIES} entries"
        )));
    }
    let mut total_bytes = 0usize;
    for (name, value) in &env {
        if !is_valid_env_name(name) {
            return Err(ApiError::BadRequest(format!(
                "invalid environment variable name: {name}"
            )));
        }
        if name.starts_with("SF_") {
            return Err(ApiError::BadRequest(format!(
                "environment variable names may not start with SF_: {name}"
            )));
        }
        total_bytes = total_bytes
            .saturating_add(name.len())
            .saturating_add(value.len());
    }
    if total_bytes > MAX_ENV_BYTES {
        return Err(ApiError::BadRequest(format!(
            "env exceeds {MAX_ENV_BYTES} bytes"
        )));
    }
    Ok(env)
}

fn is_valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn validate_ttl(ttl_secs: Option<u64>) -> Result<u64, ApiError> {
    let ttl_secs = ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
    if !(MIN_TTL_SECS..=MAX_TTL_SECS).contains(&ttl_secs) {
        return Err(ApiError::BadRequest(format!(
            "ttl_secs must be between {MIN_TTL_SECS} and {MAX_TTL_SECS}"
        )));
    }
    Ok(ttl_secs)
}

/// Creates a pending computer in the project's default pool.
pub(super) async fn create(
    State(state): State<AppState>,
    auth: Auth,
    Path(project_slug): Path<String>,
    payload: Result<Json<CreateComputerRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ComputerResponse>), ApiError> {
    let project = resolve_project(&state, &auth, &project_slug).await?;
    if project.archived_at.is_some() {
        return Err(ApiError::Conflict("project is archived".to_owned()));
    }
    let target = project.id.to_string();
    require_manage(
        &state,
        &auth,
        AuditAction::ComputerCreated,
        &target,
        project.id,
    )
    .await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let minion_id = match request.minion.as_deref() {
        Some(raw) => Some(minions::parse_minion_id(raw)?),
        None => None,
    };
    let minion = match minion_id {
        Some(id) => Some(
            minions::authorize_use(
                &state,
                &auth,
                org,
                id,
                AuditAction::ComputerCreated,
                &target,
            )
            .await?,
        ),
        None => None,
    };
    let minion_computer = minion.as_ref().map(|record| &record.computer);
    let resources = merge_resources(request.resources, minion_computer)?;
    let (image_reference, image_digest) = merge_image(request.image, minion_computer)?;
    let egress = match request.egress {
        Some(egress) => validate_egress(Some(egress), state.default_egress)?,
        None => match minion_computer.and_then(|computer| computer.egress.clone()) {
            Some(egress) => egress,
            None => EgressPolicy {
                default: state.default_egress,
                allow_hosts: Vec::new(),
                deny_hosts: Vec::new(),
            },
        },
    };
    let env = validate_env(request.env)?;
    let ttl_secs = validate_ttl(request.ttl_secs)?;
    let pool_id = state
        .pools
        .default_pool_for_org(org)
        .await?
        .ok_or_else(|| ApiError::Conflict("no pool available for org".to_owned()))?;
    let persistent = request.persistent.unwrap_or(false);
    let retention = if persistent {
        Retention::Persistent {
            idle_suspend_secs: 1800,
        }
    } else {
        Retention::Ephemeral { ttl_secs }
    };
    let spec = ComputerSpec {
        boot: BootSource::Oci {
            reference: image_reference,
            digest: image_digest,
        },
        resources,
        retention,
        egress,
        env,
        min_isolation: IsolationLevel::MicroVm,
        arch: None,
        node_selector: BTreeMap::new(),
    };
    let created_by = minion.as_ref().map_or(auth.0.principal, |record| {
        Principal::ServiceAccount(record.service_account_id)
    });
    let requested_by = if minion.is_some() {
        match auth.0.principal {
            Principal::User(id) => Some(id),
            Principal::ServiceAccount(_) => None,
        }
    } else {
        None
    };
    let row = state
        .computers
        .create_audited(
            sf_db::NewComputer {
                org_id: org,
                project_id: project.id,
                pool_id,
                name: request.name,
                spec,
                created_by,
                requested_by,
            },
            &auth.audit_context(None, None),
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(ComputerResponse::from_row(row, &state.hub)),
    ))
}

/// Lists up to 100 computers in the project, newest first.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
    Path(project_slug): Path<String>,
) -> Result<Json<Vec<ComputerResponse>>, ApiError> {
    let project = resolve_project(&state, &auth, &project_slug).await?;
    auth.require(Permission::ComputersView, Some(project.id))?;
    let rows = state
        .computers
        .list_for_project(project.id, LIST_LIMIT)
        .await?;
    Ok(Json(
        rows.into_iter()
            .map(|row| ComputerResponse::from_row(row, &state.hub))
            .collect(),
    ))
}

/// Returns one computer in the caller's org.
pub(super) async fn get(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<ComputerResponse>, ApiError> {
    let row = load_computer(&state, &auth, &raw_id).await?;
    auth.require(Permission::ComputersView, Some(row.project_id))?;
    Ok(Json(ComputerResponse::from_row(row, &state.hub)))
}

/// Stops a computer by sending a command to its node.
pub(super) async fn stop(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<StopComputerRequest>, JsonRejection>,
) -> Result<Json<ComputerResponse>, ApiError> {
    let row = load_computer(&state, &auth, &raw_id).await?;
    let target = row.id.to_string();
    require_manage(
        &state,
        &auth,
        AuditAction::ComputerStopped,
        &target,
        row.project_id,
    )
    .await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let mode_name = match request.mode {
        StopMode::Pause => "pause",
        StopMode::Suspend => "suspend",
        StopMode::Shutdown => "shutdown",
        StopMode::Kill => "kill",
    };
    let command = Command::StopComputer {
        computer_id: row.id,
        mode: request.mode,
    };
    send_lifecycle_command(&state, &row, command).await?;
    crate::audit::record_now(
        &state.audit,
        auth.0.org,
        AuditActor::from_principal(auth.0.principal),
        AuditAction::ComputerStopped,
        &target,
        serde_json::json!({"mode": mode_name}),
        &auth.audit_context(None, Some(row.id)),
    )
    .await?;
    let implied_state = match request.mode {
        StopMode::Pause => "paused",
        StopMode::Suspend => "suspended",
        StopMode::Shutdown | StopMode::Kill => "stopped",
    };
    Ok(Json(
        ComputerResponse::from_row(row, &state.hub).with_state(implied_state),
    ))
}

/// Starts a computer by sending a command to its node.
pub(super) async fn start(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<ComputerResponse>, ApiError> {
    let row = load_computer(&state, &auth, &raw_id).await?;
    let target = row.id.to_string();
    require_manage(
        &state,
        &auth,
        AuditAction::ComputerStarted,
        &target,
        row.project_id,
    )
    .await?;
    let command = Command::StartComputer {
        computer_id: row.id,
    };
    send_lifecycle_command(&state, &row, command).await?;
    crate::audit::record_now(
        &state.audit,
        auth.0.org,
        AuditActor::from_principal(auth.0.principal),
        AuditAction::ComputerStarted,
        &target,
        serde_json::json!({}),
        &auth.audit_context(None, Some(row.id)),
    )
    .await?;
    Ok(Json(
        ComputerResponse::from_row(row, &state.hub).with_state("running"),
    ))
}

async fn send_lifecycle_command(
    state: &AppState,
    row: &ComputerRow,
    command: Command,
) -> Result<(), ApiError> {
    let node = row
        .node_id
        .ok_or_else(|| ApiError::Conflict("computer has no node".to_owned()))?;
    if !state.hub.is_connected(node) {
        return Err(ApiError::Conflict("node_offline".to_owned()));
    }
    let outcome = state
        .hub
        .send_command(node, command, COMMAND_TIMEOUT)
        .await
        .map_err(|error| match error {
            crate::nodes::HubError::NotConnected | crate::nodes::HubError::Disconnected => {
                ApiError::Conflict("node_offline".to_owned())
            }
            other => ApiError::Conflict(other.to_string()),
        })?;
    match outcome {
        CommandOutcome::Ok => Ok(()),
        CommandOutcome::Error { message, .. } => Err(ApiError::Conflict(message)),
        CommandOutcome::Snapshot(_) => {
            Err(ApiError::Conflict("unexpected snapshot outcome".to_owned()))
        }
    }
}

/// Destroys a computer through its node, refusing when the node is offline.
pub(super) async fn delete(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let row = load_computer(&state, &auth, &raw_id).await?;
    let target = row.id.to_string();
    require_manage(
        &state,
        &auth,
        AuditAction::ComputerDeleted,
        &target,
        row.project_id,
    )
    .await?;
    if row.state == ComputerState::Destroyed {
        return Ok(StatusCode::NO_CONTENT);
    }
    if let Some(node) = row.node_id {
        if !state.hub.is_connected(node) {
            return Err(ApiError::Conflict("node_offline".to_owned()));
        }
        match state
            .hub
            .send_command(
                node,
                Command::DestroyComputer {
                    computer_id: row.id,
                },
                COMMAND_TIMEOUT,
            )
            .await
        {
            Ok(CommandOutcome::Ok | CommandOutcome::Snapshot(_)) => {}
            Ok(CommandOutcome::Error { message, .. }) => {
                tracing::warn!(
                    computer_id = %row.id,
                    node_id = %node,
                    message = %message,
                    "node failed to destroy computer"
                );
            }
            Err(error) => {
                tracing::warn!(
                    computer_id = %row.id,
                    node_id = %node,
                    error = %error,
                    "failed to send destroy command to node"
                );
                return Err(ApiError::Conflict("node_offline".to_owned()));
            }
        }
    }
    state
        .computers
        .delete_audited(
            row.id,
            serde_json::json!({}),
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, Some(row.id)),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    use crate::{
        control::{
            ingest::ControlEvents,
            scheduler::Scheduler,
            test_support::{IdentityFile, RunningNode, WAIT_TIMEOUT, spawn_node, wait_until},
        },
        http::{
            AppState,
            test_support::{RouteEnv, request, send_json, test_env},
        },
        nodes::{HubConfig, NodeHub, NodeRegistry, router as node_router},
    };
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        compute::{
            BootSource, ComputerState, EgressDefault, EgressPolicy, IsolationLevel, Retention,
        },
        ids::ComputerId,
    };
    use sf_db::{Computers, Sessions, insert_test_node};
    use tokio::{net::TcpListener, task::JoinHandle};

    fn create_body(name: Option<&str>, persistent: Option<bool>) -> Value {
        let mut body = json!({
            "resources": {"vcpus": 2, "memory_mib": 1024, "disk_gib": 10},
        });
        if let Some(name) = name {
            body["name"] = json!(name);
        }
        if let Some(persistent) = persistent {
            body["persistent"] = json!(persistent);
        }
        body
    }

    async fn create_pool(env: &RouteEnv) -> sf_core::ids::PoolId {
        env.state
            .pools
            .create_pool(None, "default")
            .await
            .expect("creates pool")
    }

    async fn create_computer(env: &RouteEnv, body: &Value) -> ComputerId {
        let (status, value) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {value}");
        value["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("id parses")
    }

    async fn set_created_at(env: &RouteEnv, id: ComputerId, at: time::OffsetDateTime) {
        sqlx::query("UPDATE computers SET created_at = $2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(at)
            .execute(env.db.pool())
            .await
            .expect("sets created_at");
    }

    struct Server {
        task: JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    struct NodeEnv {
        env: RouteEnv,
        backend: Arc<FakeBackend>,
        _identity: IdentityFile,
        node: RunningNode,
        _server: Server,
    }

    impl NodeEnv {
        async fn start(env: RouteEnv) -> Self {
            let pool = env
                .state
                .pools
                .create_pool(None, "default")
                .await
                .expect("creates pool");
            let join_token = env
                .state
                .pools
                .create_join_token(pool, time::Duration::minutes(5))
                .await
                .expect("creates join token");
            let registry: Arc<dyn NodeRegistry> = env.state.pools.clone();
            let control_events = Arc::new(ControlEvents::new(
                Computers::new(env.db.clone()),
                Sessions::new(env.db.clone()),
                Arc::clone(&env.state.events),
                Arc::clone(&env.state.bus),
                Duration::from_millis(200),
            ));
            let hub = NodeHub::new(
                registry.clone(),
                control_events.clone(),
                HubConfig {
                    heartbeat_secs: 1,
                    lease_secs: 120,
                },
            );
            control_events.set_hub(hub.clone());
            let app = node_router(hub.clone());
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds listener");
            let addr = listener.local_addr().expect("listener address");
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let mut capabilities = FakeBackend::default_capabilities();
            capabilities.isolation = IsolationLevel::MicroVm;
            let guest: sf_compute::fake::GuestHandler = Arc::new(|_id, stream| drop(stream));
            let backend = Arc::new(FakeBackend::new(capabilities, guest));
            let identity = IdentityFile::new("http-computers");
            let node = spawn_node(
                format!("ws://{addr}/v1/node/connect"),
                &identity,
                Some(join_token),
                Arc::clone(&backend),
            );
            wait_until(
                || async {
                    let listed = env.state.pools.list().await.expect("lists nodes");
                    listed
                        .iter()
                        .any(|node| node.online && hub.is_connected(node.node_id))
                },
                WAIT_TIMEOUT,
            )
            .await;
            let state = AppState {
                authenticator: Arc::clone(&env.state.authenticator),
                db: env.state.db.clone(),
                audit: env.state.audit.clone(),
                tenancy: Arc::clone(&env.state.tenancy),
                providers: Arc::clone(&env.state.providers),
                secrets: Arc::clone(&env.state.secrets),
                secret_delivery: Arc::clone(&env.state.secret_delivery),
                allow_private_providers: env.state.allow_private_providers,
                computers: Arc::clone(&env.state.computers),
                sessions: Arc::clone(&env.state.sessions),
                login_tokens: Arc::clone(&env.state.login_tokens),
                login_limiter: env.state.login_limiter.clone(),
                pools: Arc::clone(&env.state.pools),
                events: Arc::clone(&env.state.events),
                bus: Arc::clone(&env.state.bus),
                hub: hub.clone(),
                blob_store: Arc::clone(&env.state.blob_store),
                orchestrator: Arc::clone(&env.state.orchestrator),
                default_min_isolation: env.state.default_min_isolation,
                default_egress: env.state.default_egress,
                voice_dir: env.state.voice_dir.clone(),
                voice_dir_override: env.state.voice_dir_override,
                voice_manifest: env.state.voice_manifest,
            };
            let env = RouteEnv { state, ..env };
            Self {
                env,
                backend,
                _identity: identity,
                node,
                _server: Server { task },
            }
        }
    }

    #[tokio::test]
    async fn create_list_get_and_delete_computer_round_trip() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&create_body(Some("dev"), None)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let id: ComputerId = created["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("id parses");
        assert_eq!(created["project_id"], json!(env.project.to_string()));
        assert_eq!(created["name"], "dev");
        assert_eq!(created["state"], "pending");
        assert!(created.get("reason").is_none());
        assert_eq!(created["persistent"], false);
        assert_eq!(
            created["resources"],
            json!({"vcpus": 2, "memory_mib": 1024, "disk_gib": 10})
        );
        assert!(created["node_id"].is_null());
        assert!(created["created_at"].is_string());
        assert!(created["started_at"].is_null());
        assert!(created["suspended_at"].is_null());
        assert_eq!(created["active_compute_ms"], json!(0));
        assert_eq!(created["suspended_ms"], json!(0));
        assert!(created.get("spec").is_none());
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            stored.spec.boot,
            BootSource::Oci {
                reference: "sf/dev".to_owned(),
                digest: String::new(),
            }
        );
        assert_eq!(
            stored.spec.retention,
            Retention::Ephemeral { ttl_secs: 3600 }
        );
        assert_eq!(stored.spec.egress, EgressPolicy::default());
        assert_eq!(stored.spec.min_isolation, IsolationLevel::MicroVm);
        assert_eq!(stored.spec.arch, None);
        assert!(stored.spec.node_selector.is_empty());
        assert_eq!(
            stored.created_by,
            sf_core::authz::Principal::User(env.owner_user)
        );

        let (status, persistent) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&create_body(Some("keep"), Some(true))),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {persistent}");
        let persistent_id: ComputerId = persistent["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("id parses");
        assert_eq!(persistent["persistent"], true);
        let stored_persistent = env
            .state
            .computers
            .get(persistent_id)
            .await
            .expect("gets persistent")
            .expect("persistent exists");
        assert_eq!(
            stored_persistent.spec.retention,
            Retention::Persistent {
                idle_suspend_secs: 1800
            }
        );

        let base = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        set_created_at(&env, id, base).await;
        set_created_at(&env, persistent_id, base + time::Duration::seconds(10)).await;
        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ids: Vec<String> = listed
            .as_array()
            .expect("list is array")
            .iter()
            .map(|item| item["id"].as_str().expect("id is string").to_owned())
            .collect();
        assert_eq!(ids, vec![persistent_id.to_string(), id.to_string()]);

        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["id"], id.to_string());
        assert_eq!(fetched["name"], "dev");

        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{persistent_id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let destroyed = env
            .state
            .computers
            .get(persistent_id)
            .await
            .expect("gets destroyed")
            .expect("destroyed exists");
        assert_eq!(destroyed.state, ComputerState::Destroyed);
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{persistent_id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let listed = listed.as_array().expect("list is array");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], id.to_string());

        env.state
            .computers
            .set_state(
                id,
                &ComputerState::Failed {
                    reason: "out of memory".to_owned(),
                },
            )
            .await
            .expect("marks failed");
        let (status, failed) = send_json(
            &env.state,
            "GET",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["reason"], "out of memory");
    }

    #[tokio::test]
    async fn computer_responses_expose_durations_and_suspended_since() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        let id = create_computer(&env, &create_body(Some("dev"), None)).await;
        let base = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        set_created_at(&env, id, base).await;
        env.state
            .computers
            .set_state(id, &ComputerState::Running)
            .await
            .expect("sets running");
        env.state
            .computers
            .set_state(id, &ComputerState::Suspended)
            .await
            .expect("sets suspended");
        let period_ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM computer_state_periods
             WHERE computer_id = $1
             ORDER BY id",
        )
        .bind(id.as_uuid())
        .fetch_all(env.db.pool())
        .await
        .expect("lists periods");
        assert_eq!(period_ids.len(), 2);
        sqlx::query(
            "UPDATE computer_state_periods
             SET started_at = $2, ended_at = $3
             WHERE id = $1",
        )
        .bind(period_ids[0])
        .bind(base)
        .bind(base + time::Duration::seconds(10))
        .execute(env.db.pool())
        .await
        .expect("sets running window");
        sqlx::query(
            "UPDATE computer_state_periods
             SET started_at = $2, ended_at = NULL
             WHERE id = $1",
        )
        .bind(period_ids[1])
        .bind(base + time::Duration::seconds(10))
        .execute(env.db.pool())
        .await
        .expect("sets suspended window");

        let (status, detail) = send_json(
            &env.state,
            "GET",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail["active_compute_ms"], json!(10_000));
        assert!(detail["suspended_ms"].as_i64().expect("suspended_ms") >= 10_000);
        assert!(detail["suspended_at"].is_string());

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let item = listed
            .as_array()
            .expect("list is array")
            .iter()
            .find(|item| item["id"] == id.to_string())
            .expect("computer is listed");
        assert_eq!(item["active_compute_ms"], json!(10_000));
        assert!(item["suspended_ms"].as_i64().expect("suspended_ms") >= 10_000);
        assert!(item["suspended_at"].is_string());

        env.state
            .computers
            .set_state(id, &ComputerState::Running)
            .await
            .expect("resumes running");
        let (status, resumed) = send_json(
            &env.state,
            "GET",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            resumed["active_compute_ms"]
                .as_i64()
                .expect("active_compute_ms")
                >= 10_000
        );
        assert!(resumed["suspended_ms"].as_i64().expect("suspended_ms") >= 10_000);
        assert!(resumed["suspended_at"].is_null());
    }

    #[tokio::test]
    async fn create_computer_defaults_resources_when_omitted() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        assert!(created["name"].is_null());
        assert_eq!(
            created["resources"],
            json!({"vcpus": 2, "memory_mib": 2048, "disk_gib": 10})
        );

        let (status, partial) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({"resources": {"vcpus": 4}})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {partial}");
        assert_eq!(
            partial["resources"],
            json!({"vcpus": 4, "memory_mib": 2048, "disk_gib": 10})
        );
    }

    #[tokio::test]
    async fn create_computer_uses_configured_default_egress() {
        let Some(mut env) = test_env().await else {
            return;
        };
        let _pool = create_pool(&env).await;
        env.state.default_egress = EgressDefault::Allow;
        let id = create_computer(&env, &create_body(Some("dev"), None)).await;
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            stored.spec.egress,
            EgressPolicy {
                default: EgressDefault::Allow,
                allow_hosts: Vec::new(),
                deny_hosts: Vec::new(),
            }
        );
    }

    #[tokio::test]
    async fn create_computer_validates_resource_ranges_and_body() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        let invalid = [
            json!({"resources": {"vcpus": 0, "memory_mib": 512, "disk_gib": 1}}),
            json!({"resources": {"vcpus": 65, "memory_mib": 512, "disk_gib": 1}}),
            json!({"resources": {"vcpus": 1, "memory_mib": 127, "disk_gib": 1}}),
            json!({"resources": {"vcpus": 1, "memory_mib": 262145, "disk_gib": 1}}),
            json!({"resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 0}}),
            json!({"resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1025}}),
        ];
        for body in invalid {
            let (status, response) = send_json(
                &env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&env.owner_key),
                Some(&body),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "body {body} gave {response}"
            );
            assert_eq!(response["error"]["code"], "bad_request");
        }

        let response = request(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({"resources": "nope"})),
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            None,
            Some(&create_body(None, None)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn create_computer_stores_and_echoes_image_egress_env_and_ttl() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        let digest = format!("sha256:{}", "a".repeat(64));
        let image = format!("ghcr.io/acme/dev:1.2@{digest}");
        let body = json!({
            "image": image,
            "egress": {
                "default": "allow",
                "allow_hosts": ["example.com", "*.github.com"],
                "deny_hosts": ["evil.example"],
            },
            "env": {"FOO": "bar", "WITH_EQUALS": "x=y"},
            "ttl_secs": 7200,
        });
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        assert_eq!(created["image"], "ghcr.io/acme/dev:1.2");
        assert_eq!(created["image_digest"], digest);
        assert_eq!(
            created["egress"],
            json!({
                "default": "allow",
                "allow_hosts": ["example.com", "*.github.com"],
                "deny_hosts": ["evil.example"],
            })
        );
        assert_eq!(created["ttl_secs"], 7200);

        let id: ComputerId = created["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("id parses");
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            stored.spec.boot,
            BootSource::Oci {
                reference: "ghcr.io/acme/dev:1.2".to_owned(),
                digest: digest.clone(),
            }
        );
        assert_eq!(
            stored.spec.egress,
            EgressPolicy {
                default: EgressDefault::Allow,
                allow_hosts: vec!["example.com".to_owned(), "*.github.com".to_owned()],
                deny_hosts: vec!["evil.example".to_owned()],
            }
        );
        assert_eq!(
            stored.spec.env,
            BTreeMap::from([
                ("FOO".to_owned(), "bar".to_owned()),
                ("WITH_EQUALS".to_owned(), "x=y".to_owned()),
            ])
        );
        assert_eq!(
            stored.spec.retention,
            Retention::Ephemeral { ttl_secs: 7200 }
        );

        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["image"], "ghcr.io/acme/dev:1.2");
        assert_eq!(fetched["image_digest"], digest);
        assert_eq!(fetched["ttl_secs"], 7200);

        let (status, tagged) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({"image": "localhost:5000/acme/dev:latest"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {tagged}");
        assert_eq!(tagged["image"], "localhost:5000/acme/dev:latest");
        assert!(tagged["image_digest"].is_null());
        assert_eq!(tagged["ttl_secs"], 3600);
        let tagged_id: ComputerId = tagged["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("id parses");
        let tagged_stored = env
            .state
            .computers
            .get(tagged_id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            tagged_stored.spec.boot,
            BootSource::Oci {
                reference: "localhost:5000/acme/dev:latest".to_owned(),
                digest: String::new(),
            }
        );

        let (status, defaulted) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {defaulted}");
        assert_eq!(defaulted["image"], "sf/dev");
        assert!(defaulted["image_digest"].is_null());
        assert_eq!(
            defaulted["egress"],
            json!({
                "default": "deny",
                "allow_hosts": [],
                "deny_hosts": [],
            })
        );
        assert_eq!(defaulted["ttl_secs"], 3600);
    }

    #[tokio::test]
    async fn create_computer_rejects_invalid_image_references() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        let invalid = [
            "".to_owned(),
            "https://ghcr.io/acme/dev".to_owned(),
            "ghcr.io/acme/dev@sha256:abc".to_owned(),
            format!("ghcr.io/acme/dev@sha512:{}", "a".repeat(64)),
            "ghcr.io/acme/dev:".to_owned(),
            "ghcr.io//dev".to_owned(),
            "UPPER/repo".to_owned(),
            "ghcr.io/acme/dev@sha256:".to_owned(),
            format!("ghcr.io/acme/dev@sha256:{}", "a".repeat(63)),
            "ghcr.io:bad/acme".to_owned(),
            "ghcr.io".to_owned(),
            "bad tag".to_owned(),
        ];
        for image in invalid {
            let (status, response) = send_json(
                &env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&env.owner_key),
                Some(&json!({"image": image})),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "image {image:?} gave {response}"
            );
            assert_eq!(response["error"]["code"], "bad_request");
        }
    }

    #[tokio::test]
    async fn create_computer_rejects_invalid_egress_hosts() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        let too_many: Vec<String> = (0..257).map(|index| format!("h{index}.example")).collect();
        let bodies = [
            json!({"egress": {"default": "deny", "allow_hosts": too_many}}),
            json!({"egress": {"default": "deny", "deny_hosts": too_many}}),
            json!({"egress": {"default": "deny", "allow_hosts": ["http://example.com"]}}),
            json!({"egress": {"default": "deny", "allow_hosts": ["bad host"]}}),
            json!({"egress": {"default": "deny", "allow_hosts": ["*."]}}),
            json!({"egress": {"default": "deny", "allow_hosts": ["*"]}}),
            json!({"egress": {"default": "deny", "allow_hosts": ["foo.*"]}}),
            json!({"egress": {"default": "deny", "allow_hosts": ["10.0.0.1"]}}),
            json!({"egress": {"default": "deny", "allow_hosts": ["example.com:443"]}}),
            json!({"egress": {"default": "deny", "allow_hosts": ["-bad.example"]}}),
            json!({"egress": {"default": "deny", "allow_hosts": ["bad-.example"]}}),
            json!({"egress": {"default": "deny", "allow_hosts": ["a..b"]}}),
            json!({"egress": {"default": "deny", "allow_hosts": [""]}}),
            json!({"egress": {"allow_hosts": ["example.com"]}}),
        ];
        for body in bodies {
            let (status, response) = send_json(
                &env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&env.owner_key),
                Some(&body),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "body {body} gave {response}"
            );
            assert_eq!(response["error"]["code"], "bad_request");
        }
    }

    #[tokio::test]
    async fn create_computer_rejects_invalid_env() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        let too_many: serde_json::Map<String, Value> = (0..65)
            .map(|index| (format!("VAR_{index}"), json!("value")))
            .collect();
        let bodies = [
            json!({"env": too_many}),
            json!({"env": {"1BAD": "x"}}),
            json!({"env": {"BAD-NAME": "x"}}),
            json!({"env": {"": "x"}}),
            json!({"env": {"A B": "x"}}),
            json!({"env": {"lower-case": "x"}}),
            json!({"env": {"SF_SECRET": "x"}}),
            json!({"env": {"BIG": "x".repeat(32 * 1024)}}),
            json!({"env": {"A": 1}}),
        ];
        for body in bodies {
            let (status, response) = send_json(
                &env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&env.owner_key),
                Some(&body),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "body {body} gave {response}"
            );
            assert_eq!(response["error"]["code"], "bad_request");
        }

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({"env": {"A": "x".repeat(32 * 1024 - 1)}})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
    }

    #[tokio::test]
    async fn create_computer_validates_ttl_bounds() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        for ttl in [0, 59, 43_201] {
            let (status, response) = send_json(
                &env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&env.owner_key),
                Some(&json!({"ttl_secs": ttl})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "ttl {ttl} gave {response}");
            assert_eq!(response["error"]["code"], "bad_request");
        }
        for ttl in [60, 43_200] {
            let (status, created) = send_json(
                &env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&env.owner_key),
                Some(&json!({"ttl_secs": ttl})),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "ttl {ttl} gave {created}");
            assert_eq!(created["ttl_secs"], ttl);
        }
    }

    #[tokio::test]
    async fn create_computer_without_pool_conflicts() {
        let Some(env) = test_env().await else { return };
        let (status, body) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&create_body(None, None)),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let message = body["error"]["message"]
            .as_str()
            .expect("message is string");
        assert!(message.contains("pool"), "message was {message:?}");
    }

    #[tokio::test]
    async fn viewer_cannot_create_or_delete_computers() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        let id = create_computer(&env, &create_body(Some("dev"), None)).await;

        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.viewer_key),
            Some(&create_body(None, None)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{id}"),
            Some(&env.viewer_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.viewer_key),
            Some(&json!({"mode": "pause"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(stored.state, ComputerState::Pending);

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/computers",
            Some(&env.viewer_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed.as_array().expect("array").len(), 1);
    }

    #[tokio::test]
    async fn key_from_another_org_gets_not_found_for_computer_and_project() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        let id = create_computer(&env, &create_body(Some("dev"), None)).await;

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/computers/{id}"),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/computers",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.other_org_key),
            Some(&create_body(None, None)),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{id}"),
            Some(&env.other_org_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/projects/unknown/computers",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn stop_and_start_without_node_or_connection_conflict() {
        let Some(env) = test_env().await else { return };
        let pool = create_pool(&env).await;
        let id = create_computer(&env, &create_body(Some("dev"), None)).await;

        let (status, body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.owner_key),
            Some(&json!({"mode": "pause"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["message"], "computer has no node");
        let (status, body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/start"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["message"], "computer has no node");
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.owner_key),
            Some(&json!({"mode": "explode"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let node = insert_test_node(&env.db, pool).await;
        assert!(
            env.state
                .computers
                .assign_node(id, node)
                .await
                .expect("assigns node")
        );
        let (status, body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.owner_key),
            Some(&json!({"mode": "kill"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["message"], "node_offline");
        let (status, body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/start"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["message"], "node_offline");
    }

    #[tokio::test]
    async fn stop_returns_conflict_with_the_node_error_message() {
        let Some(env) = test_env().await else { return };
        let node_env = NodeEnv::start(env).await;
        let env = &node_env.env;
        let id = create_computer(env, &create_body(Some("dev"), None)).await;
        let node_id = env
            .state
            .pools
            .list()
            .await
            .expect("lists nodes")
            .into_iter()
            .find(|node| env.state.hub.is_connected(node.node_id))
            .expect("node is connected")
            .node_id;
        assert!(
            env.state
                .computers
                .assign_node(id, node_id)
                .await
                .expect("assigns node")
        );

        let (status, body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.owner_key),
            Some(&json!({"mode": "pause"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "conflict");
        assert_eq!(body["error"]["message"], "not found");

        node_env.node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn stop_and_start_responses_carry_the_implied_state_for_each_mode() {
        let Some(env) = test_env().await else { return };
        let node_env = NodeEnv::start(env).await;
        let env = &node_env.env;
        let id = create_computer(env, &create_body(Some("dev"), None)).await;

        let scheduler = Scheduler::new(
            Computers::new(env.db.clone()),
            Arc::clone(&env.state.pools) as Arc<dyn NodeRegistry>,
            env.state.hub.clone(),
        );
        assert_eq!(scheduler.run_once().await.expect("runs scheduler"), 1);
        wait_until(
            || async {
                env.state
                    .computers
                    .get(id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Running)
            },
            WAIT_TIMEOUT,
        )
        .await;

        for (mode, expected_name, expected_state) in [
            ("pause", "paused", ComputerState::Paused),
            ("suspend", "suspended", ComputerState::Suspended),
            ("shutdown", "stopped", ComputerState::Stopped),
            ("kill", "stopped", ComputerState::Stopped),
        ] {
            let (status, stopped) = send_json(
                &env.state,
                "POST",
                &format!("/v1/computers/{id}/stop"),
                Some(&env.owner_key),
                Some(&json!({"mode": mode})),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "mode {mode} gave {stopped}");
            assert_eq!(
                stopped["state"], expected_name,
                "mode {mode} response was {stopped}"
            );
            assert!(stopped["active_compute_ms"].is_i64());
            assert!(stopped["suspended_ms"].is_i64());
            if mode == "suspend" {
                assert!(stopped["suspended_at"].is_string());
            } else {
                assert!(stopped["suspended_at"].is_null());
            }
            let state_for_wait = expected_state.clone();
            wait_until(
                move || {
                    let state = state_for_wait.clone();
                    async move {
                        env.state
                            .computers
                            .get(id)
                            .await
                            .expect("gets computer")
                            .is_some_and(|row| row.state == state)
                    }
                },
                WAIT_TIMEOUT,
            )
            .await;

            let (status, started) = send_json(
                &env.state,
                "POST",
                &format!("/v1/computers/{id}/start"),
                Some(&env.owner_key),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "start gave {started}");
            assert_eq!(started["state"], "running");
            assert!(started["active_compute_ms"].is_i64());
            assert!(started["suspended_ms"].is_i64());
            assert!(started["suspended_at"].is_null());
            wait_until(
                || async {
                    env.state
                        .computers
                        .get(id)
                        .await
                        .expect("gets computer")
                        .is_some_and(|row| row.state == ComputerState::Running)
                },
                WAIT_TIMEOUT,
            )
            .await;
        }

        node_env.node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn delete_destroys_a_suspended_computer() {
        let Some(env) = test_env().await else { return };
        let node_env = NodeEnv::start(env).await;
        let env = &node_env.env;
        let id = create_computer(env, &create_body(Some("sleeping"), Some(true))).await;
        let scheduler = Scheduler::new(
            Computers::new(env.db.clone()),
            Arc::clone(&env.state.pools) as Arc<dyn NodeRegistry>,
            env.state.hub.clone(),
        );
        assert_eq!(scheduler.run_once().await.expect("runs scheduler"), 1);
        wait_until(
            || async {
                env.state
                    .computers
                    .get(id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Running)
            },
            WAIT_TIMEOUT,
        )
        .await;
        node_env
            .backend
            .stop(id, sf_core::compute::StopMode::Suspend)
            .await
            .expect("suspends backend computer");
        env.state
            .computers
            .set_state(id, &ComputerState::Suspended)
            .await
            .expect("sets suspended");
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            node_env.backend.state(id).await.is_err(),
            "destroy command removes the suspended computer from the node"
        );
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets destroyed")
            .expect("destroyed exists");
        assert_eq!(stored.state, ComputerState::Destroyed);

        node_env.node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn stop_start_and_delete_round_trip_through_real_node() {
        let Some(env) = test_env().await else { return };
        let node_env = NodeEnv::start(env).await;
        let env = &node_env.env;
        let id = create_computer(env, &create_body(Some("dev"), None)).await;

        let scheduler = Scheduler::new(
            Computers::new(env.db.clone()),
            Arc::clone(&env.state.pools) as Arc<dyn NodeRegistry>,
            env.state.hub.clone(),
        );
        assert_eq!(scheduler.run_once().await.expect("runs scheduler"), 1);
        wait_until(
            || async {
                env.state
                    .computers
                    .get(id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Running)
            },
            WAIT_TIMEOUT,
        )
        .await;
        let (_, running) = send_json(
            &env.state,
            "GET",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(running["node_online"], true);

        let (status, stopped) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.owner_key),
            Some(&json!({"mode": "pause"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {stopped}");
        wait_until(
            || async {
                env.state
                    .computers
                    .get(id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Paused)
            },
            WAIT_TIMEOUT,
        )
        .await;
        assert_eq!(
            node_env
                .backend
                .state(id)
                .await
                .expect("reads backend state"),
            ComputerState::Paused
        );

        let (status, started) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/start"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {started}");
        wait_until(
            || async {
                env.state
                    .computers
                    .get(id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Running)
            },
            WAIT_TIMEOUT,
        )
        .await;
        assert_eq!(
            node_env
                .backend
                .state(id)
                .await
                .expect("reads backend state"),
            ComputerState::Running
        );

        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            node_env.backend.state(id).await.is_err(),
            "destroy command removes the computer from the node"
        );
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets destroyed")
            .expect("destroyed exists");
        assert_eq!(stored.state, ComputerState::Destroyed);
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        node_env.node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn delete_returns_conflict_when_node_is_offline() {
        let Some(env) = test_env().await else { return };
        let pool = create_pool(&env).await;
        let id = create_computer(&env, &create_body(Some("dev"), None)).await;
        let node = insert_test_node(&env.db, pool).await;
        let path = format!("/v1/computers/{id}");
        let (_, unassigned) = send_json(&env.state, "GET", &path, Some(&env.owner_key), None).await;
        assert_eq!(unassigned["node_online"], Value::Null);
        assert!(
            env.state
                .computers
                .assign_node(id, node)
                .await
                .expect("assigns node")
        );
        let (_, assigned) = send_json(&env.state, "GET", &path, Some(&env.owner_key), None).await;
        assert_eq!(assigned["node_online"], false);

        let (status, body) =
            send_json(&env.state, "DELETE", &path, Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["message"], "node_offline");
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(stored.state, ComputerState::Creating);
    }
}
