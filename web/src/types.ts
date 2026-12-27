export type Principal =
  | { kind: 'user'; id: string }
  | { kind: 'service_account'; id: string }

export interface Whoami {
  principal: Principal
  org: string | null
  org_name: string | null
  user: { email: string; name: string | null } | null
  instance_admin: boolean
  permissions: string[]
}

export interface LoginRequest {
  email: string
  password: string
  org?: string
}

export interface DesktopInstance {
  url: string
  label: string
  email: string
}

export interface DesktopState {
  instances: DesktopInstance[]
  active: string | null
  connected: boolean
}

export interface OrgSummary {
  id: string
  slug: string
  name: string
}

export interface LoginResponse {
  token: string
  expires_at: string
  org: OrgSummary
}

export interface GithubAppSummary {
  slug: string
  web_url: string
}

export interface GithubInstallationSummary {
  installation_id: number
  account_login: string
  account_kind: 'organization' | 'user'
  suspended: boolean
}

export interface GithubStatus {
  app: GithubAppSummary | null
  installation: GithubInstallationSummary | null
}

export interface VoiceModelFile {
  name: string
  bytes: number
  sha256: string
  path: string
}

export interface VoiceModel {
  id: string
  name: string
  revision: string
  license: string
  attribution: string
  total_bytes: number
  files: VoiceModelFile[]
}

export interface VoiceStatus {
  enabled: boolean
  installed: boolean
  model: VoiceModel
}

export interface GithubRepositorySummary {
  full_name: string
  default_branch: string
  private: boolean
}

export interface GithubRepositoriesResponse {
  repositories: GithubRepositorySummary[]
}

export interface CreateGithubAppManifestRequest {
  name: string
  github_org?: string
  web_url?: string
  public?: boolean
  origin: string
}

export interface GithubManifestResponse {
  post_url: string
  manifest: unknown
  state: string
}

export interface GithubUrlResponse {
  url: string
}

export interface GithubAppCallbackRequest {
  code: string
  state: string
}

export interface GithubOAuthCallbackRequest {
  code?: string
  state?: string
  installation_id?: number
}

export interface Project {
  id: string
  slug: string
  name: string
}

export type SessionStatus =
  | 'starting'
  | 'running'
  | 'idle'
  | 'awaiting_approval'
  | 'completed'
  | 'cancelled'
  | 'failed'

export type GoalRole = 'orchestrator' | 'agent'

export interface SessionResponse {
  id: string
  org_id: string
  project_id: string
  created_by: Principal
  computer_id: string | null
  agent: string
  model: string
  status: SessionStatus
  title: string
  requested_by_user_id?: string | null
  instructions?: string
  goal_id?: string | null
  goal_role?: GoalRole | null
  goal_task_number?: number | null
  created_at: string
  cost_micros: number
  active_compute_ms: number | null
  resuming_computer?: boolean
}

export type InboxKind = 'approval' | 'failed' | 'done'

export interface InboxItem {
  kind: InboxKind
  session_id: string
  title: string
  summary: string
  seq: number
  ts: string
  approval_id?: string
}

export interface InboxResponse {
  blocking: number
  items: InboxItem[]
}

export interface CreateSessionRequest {
  model: string
  minion?: string
  prompt?: string
  title?: string
  end_when_idle?: boolean
  max_cost_micros?: number
}

export interface PromptResponse {
  run_id: string
}

export interface Resources {
  vcpus: number
  memory_mib: number
  disk_gib: number
}

export type EgressDefault = 'allow' | 'deny'

export interface EgressPolicy {
  default: EgressDefault
  allow_hosts: string[]
  deny_hosts: string[]
}

export type ComputerState =
  | 'pending'
  | 'creating'
  | 'running'
  | 'paused'
  | 'suspended'
  | 'stopped'
  | 'destroyed'
  | 'failed'
  | 'crashed'

export interface ComputerResponse {
  id: string
  project_id: string
  name: string | null
  state: ComputerState
  reason?: string
  persistent: boolean
  resources: Resources
  image: string | null
  image_digest: string | null
  egress: EgressPolicy
  ttl_secs: number | null
  node_id: string | null
  node_online: boolean | null
  created_at: string
  started_at: string | null
  suspended_at: string | null
  active_compute_ms: number | null
  suspended_ms: number | null
}

export interface CreateComputerRequest {
  name?: string
  image?: string
  resources?: Partial<Resources>
  persistent?: boolean
  ttl_secs?: number
  env?: Record<string, string>
  egress?: EgressPolicy
}

export type FileKind = 'file' | 'dir' | 'symlink' | 'other'

export interface FileEntry {
  name: string
  kind: FileKind
  size: number
  mode: number
  modified: string
  target?: string
}

export interface FileListResponse {
  path: string
  entries: FileEntry[]
  truncated: boolean
}

export interface FileUploadResponse {
  size: number
  sha256: string
}

export type GoalFileKind = 'file' | 'dir'

export type GoalFileModifiedByKind = 'user' | 'agent' | 'computer'

export interface GoalFileModifiedBy {
  kind: GoalFileModifiedByKind
  user_id?: string
  session_id?: string
  task_number?: number
  computer_id?: string
}

export interface GoalFileEntry {
  path: string
  name: string
  kind: GoalFileKind
  object_id: string | null
  size: number
  sha256: string | null
  mode: number
  version: number
  modified_at: string
  modified_by: GoalFileModifiedBy | null
}

export interface GoalFileUsage {
  used_bytes: number
  used_entries: number
  quota_bytes: number
  quota_entries: number
}

export interface GoalFileListResponse {
  entries: GoalFileEntry[]
  next_cursor: string | null
  usage: GoalFileUsage
}

export type StopMode = 'pause' | 'suspend' | 'shutdown' | 'kill'

export type Role = 'user' | 'assistant'
export type Channel = 'text' | 'thought'

export type ToolKind =
  | 'read'
  | 'edit'
  | 'delete'
  | 'move'
  | 'search'
  | 'execute'
  | 'think'
  | 'fetch'
  | 'other'

export type ToolStatus = 'pending' | 'in_progress' | 'completed' | 'failed'

export type StopReason =
  | 'end_turn'
  | 'max_tokens'
  | 'max_turn_requests'
  | 'refusal'
  | 'cancelled'
  | 'budget_exhausted'

export type ArtifactKind = 'file' | 'diff' | 'pull_request' | 'link'

export interface TokenUsage {
  input_tokens: number
  cached_input_tokens: number
  output_tokens: number
  cost_micros: number
}

export interface PlanEntry {
  content: string
  status: string
}

interface SessionEventBase {
  session_id: string
  seq: number
  run_id: string | null
  ts: string
}

export interface SessionEventsResponse {
  events: SessionEvent[]
  last_seq: number
}

export type SessionEvent = SessionEventBase &
  (
    | {
        type: 'session.started'
        payload: { agent: string; model: string }
      }
    | {
        type: 'session.resumed'
        payload: { computer_id: string }
      }
    | {
        type: 'session.ended'
        payload: { status: SessionStatus; reason: string | null }
      }
    | { type: 'run.started' }
    | {
        type: 'run.completed'
        payload: { stop_reason: StopReason }
      }
    | {
        type: 'run.failed'
        payload: { error: string }
      }
    | {
        type: 'message.completed'
        payload: { role: Role; channel: Channel; text: string }
      }
    | {
        type: 'message.user'
        payload: {
          text: string
          parts: Array<{ author?: string; text: string }>
        }
      }
    | {
        type: 'message.delta'
        payload: { role: Role; channel: Channel; text: string }
      }
    | {
        type: 'plan.updated'
        payload: { entries: PlanEntry[] }
      }
    | {
        type: 'tool.call'
        payload: {
          tool_call_id: string
          title: string
          kind: ToolKind
          status: ToolStatus
          output: string | null
          output_blob: string | null
        }
      }
    | {
        type: 'approval.requested'
        payload: { approval_id: string; summary: string }
      }
    | {
        type: 'approval.resolved'
        payload: { approval_id: string; allowed: boolean; decided_by: Principal }
      }
    | {
        type: 'model.usage'
        payload: { model: string; usage: TokenUsage }
      }
    | {
        type: 'artifact.created'
        payload: {
          artifact_id: string
          kind: ArtifactKind
          name: string
          location: string
        }
      }
  )

export interface SetupStatus {
  provider_configured: boolean
  node_online: boolean
  can_manage: boolean
}

export type ProviderKind =
  | 'anthropic'
  | 'openai'
  | 'openai-compatible'
  | 'bedrock'

export type CreatableProviderKind = Exclude<ProviderKind, 'bedrock'>

export interface ModelPrice {
  model: string
  input: number
  cached_input: number
  output: number
}

export interface ModelPriceInput {
  model: string
  input: number
  cached_input?: number
  output: number
}

export interface Provider {
  id: string
  name: string
  kind: ProviderKind
  base_url: string | null
  enabled: boolean
  all_orgs: boolean
  created_at: string
  models: ModelPrice[]
}

export interface OrgProvider {
  id: string
  name: string
  kind: ProviderKind
  created_at: string
  models: ModelPrice[]
}

export interface ProviderAccessOrg {
  org_id: string
  name: string
  slug: string
  models: string[] | null
}

export interface ProviderAccessOrgInput {
  org_id: string
  models: string[] | null
}

export interface ProviderAccess {
  all_orgs: boolean
  orgs: ProviderAccessOrg[]
  available_orgs: OrgSummary[]
}

export interface SetProviderAccessRequest {
  all_orgs: boolean
  orgs: ProviderAccessOrgInput[]
}

export interface ModelInfo {
  id: string
  provider: string
  model: string
}

export interface CreateProviderRequest {
  name: string
  kind: CreatableProviderKind
  base_url?: string | null
  api_key: string
  models: ModelPriceInput[]
  all_orgs?: boolean
}

export interface UpdateProviderRequest {
  enabled?: boolean
  api_key?: string
  models?: ModelPriceInput[]
  all_orgs?: boolean
}

export interface TestProviderResponse {
  ok: boolean
  message: string
}

export type OrgRole = 'owner' | 'admin' | 'member' | 'viewer'

export interface TeamRef {
  id: string
  name: string
}

export interface Member {
  user: string
  email: string
  display_name: string
  org_role: OrgRole | null
  teams: TeamRef[]
  last_active: string | null
  status: string
}

export type AccessSource =
  | { kind: 'org_role' }
  | { kind: 'project_binding' }
  | { kind: 'team'; team_id: string; team_name: string }

export interface ProjectAccess {
  project_id: string
  slug: string
  name: string
  role: OrgRole | null
  source: AccessSource | null
}

export interface EffectiveAccess {
  user: string
  org_role: OrgRole | null
  projects: ProjectAccess[]
}

export interface Team {
  id: string
  name: string
  created_at: string
  members: string[]
}

export type BindingSubject =
  | { kind: 'user'; id: string }
  | { kind: 'team'; id: string }
  | { kind: 'service_account'; id: string }

export type BindingScope =
  | { kind: 'org'; id: string }
  | { kind: 'project'; id: string }

export interface RoleBinding {
  id: string
  subject: BindingSubject
  scope: BindingScope
  role: OrgRole
}

export interface RoleBindingRequest {
  subject: BindingSubject
  scope: BindingScope
  role: OrgRole
}

export interface Invite {
  id: string
  email: string
  role: OrgRole
  teams: TeamRef[]
  created_at: string
  expires_at: string
}

export interface CreatedInvite extends Invite {
  token: string
  accept_url: string
}

export interface CreateInviteRequest {
  email: string
  role: OrgRole
  teams: string[]
}

export interface AcceptInviteRequest {
  token: string
  display_name?: string
  password?: string
}

export interface AcceptedInvite {
  user: {
    id: string
    email: string
    display_name: string
  }
  org: string
  role: OrgRole
  teams: TeamRef[]
}

export interface ServiceAccount {
  id: string
  name: string
  created_at: string
}

export interface ApiKeyRecord {
  id: string
  name: string
  prefix: string
  scopes: string[] | null
  expires_at: string | null
  last_used_at: string | null
  created_at: string
  key?: string
}

export interface CreateApiKeyRequest {
  name: string
  scopes?: string[]
  expires_at?: string
}

export interface OwnApiKey extends ApiKeyRecord {
  current: boolean
}

export interface CreateOwnApiKeyRequest {
  name: string
  expires_at?: string
}

export type SecretInjection =
  | { kind: 'header'; header: string; prefix: string }
  | { kind: 'basic_auth'; username: string }

export type SecretOwner =
  | 'me'
  | 'org'
  | `service_account:${string}`

export interface SecretRecord {
  id: string
  org_id: string
  owner_kind: string
  owner_id: string
  name: string
  hosts: string[]
  injection: SecretInjection
  created_by: string
  created_at: string
  updated_at: string
  last_used_at: string | null
}

export interface CreateSecretRequest {
  name: string
  value: string
  hosts: string[]
  injection: SecretInjection
}

export interface UpdateSecretRequest {
  value?: string
  hosts?: string[]
  injection?: SecretInjection
}

export interface MinionComputerDefaults {
  image?: string
  resources?: Partial<Resources>
  egress?: EgressPolicy
}

export interface MinionAccessEntry {
  subject_kind: 'user' | 'team'
  subject_id: string
  display_name: string
}

export interface MinionEditor {
  user: string
  display_name: string
}

export interface MinionRecord {
  id: string
  org_id: string
  service_account_id: string
  name: string
  description: string
  default_model: string | null
  instructions: string
  computer: MinionComputerDefaults
  locked: boolean
  is_default: boolean
  created_by: string | null
  created_at: string
  updated_at: string
  access: MinionAccessEntry[]
  editors: MinionEditor[]
  can_edit: boolean
}

export interface MinionCandidateMember {
  id: string
  display_name: string
  email: string
}

export interface MinionCandidateTeam {
  id: string
  name: string
}

export interface MinionCandidates {
  members: MinionCandidateMember[]
  teams: MinionCandidateTeam[]
}

export interface CreateMinionRequest {
  name: string
  description?: string
  default_model?: string | null
  instructions?: string
  computer?: MinionComputerDefaults
  locked?: boolean
}

export interface UpdateMinionRequest {
  name?: string
  description?: string
  default_model?: string | null
  instructions?: string
  computer?: MinionComputerDefaults
  locked?: boolean
}

export interface AuditActor {
  kind: string
  id: string | null
  display: string
}

export interface AuditCredential {
  kind: string
  id: string | null
}

export interface AuditEvent {
  id: number
  ts: string
  org_id?: string | null
  actor: AuditActor
  on_behalf_of: Principal | null
  credential: AuditCredential | null
  action: string
  target: string
  detail: unknown
  ip: string | null
  user_agent: string | null
  session_id?: string | null
  computer_id?: string | null
  chain_seq?: number | null
  prev_hash?: string | null
  hash?: string | null
}

export interface AuditChainBreak {
  id: number
  chain_seq: number
}

export interface AuditVerifyResponse {
  events: number
  sealed: number
  unsealed: number
  first_break: AuditChainBreak | null
}

export interface SessionManifest {
  session_id: string
  requested: Record<string, unknown>
  requested_at: string
  resolved: Record<string, unknown> | null
  resolved_at: string | null
  sha256: string | null
}

export interface AuditResponse {
  events: AuditEvent[]
  next_cursor: string | null
}

export interface ActivityFilters {
  entity: string
  include_agents?: boolean
  limit?: number
  cursor?: string
}

export interface AuditFilters {
  actor?: string
  actor_kind?: string
  on_behalf_of?: string
  include_agents?: boolean
  action?: string
  target?: string
  session?: string
  computer?: string
  since?: string
  until?: string
  limit?: number
  cursor?: string
}

export interface NodeCapabilities {
  backend: string
  arch: string
}

export interface NodeCapacity {
  vcpus_total: number
  vcpus_free: number
  memory_mib_total: number
  memory_mib_free: number
  disk_gib_total: number
  disk_gib_free: number
}

export interface NodeRecord {
  id: string
  name: string
  online: boolean
  agent_version: string
  last_heartbeat_at: string | null
  capabilities: NodeCapabilities
  capacity: NodeCapacity
  labels: Record<string, string>
  live_computers: number
}

export interface NodePool {
  id: string
  name: string
  org_id: string | null
  instance: boolean
  nodes: NodeRecord[]
}

export interface NodesResponse {
  server_version: string
  pools: NodePool[]
}

export interface CreatedJoinToken {
  id: string
  token: string
  created_at: string
  expires_at: string
}

export interface JoinTokenRecord {
  id: string
  created_at: string
  expires_at: string
}

export type GoalVisibility = 'private' | 'shared'

export type GoalStatus = 'active' | 'paused' | 'done' | 'archived'

export type Placement = 'fresh' | 'shared'

export type GoalTaskStatus =
  | 'todo'
  | 'in_progress'
  | 'blocked'
  | 'in_review'
  | 'done'
  | 'cancelled'

export interface GoalTaskCounts {
  todo: number
  in_progress: number
  blocked: number
  in_review: number
  done: number
  cancelled: number
}

export interface GoalCounts {
  tasks: GoalTaskCounts
  agents_running: number
  cost_micros: number
  active_compute_ms: number | null
}

export interface GoalMember {
  user: string
  display_name: string
  email: string
  added_by: string | null
  added_at: string
}

export interface GoalCurrentRun {
  number: number
  title: string
  started_at: string
  cost_micros: number
  active_compute_ms: number | null
}

export interface Goal {
  id: string
  org_id: string
  project_id: string
  name: string
  visibility: GoalVisibility
  minion_id: string | null
  status: GoalStatus
  image: string | null
  orchestrator_model: string | null
  default_placement: Placement
  max_agents: number
  max_cost_micros: number | null
  max_run_cost_micros: number | null
  shared_computer_id: string | null
  next_task_number: number
  created_by: string
  created_at: string
  updated_at: string
  closed_at: string | null
  members: GoalMember[]
  counts: GoalCounts
  current_run: GoalCurrentRun | null
  run_count: number
  next_run_at: string | null
}

export interface CreateGoalRequest {
  name: string
  visibility: GoalVisibility
  minion?: string
  image?: string | null
  orchestrator_model?: string | null
  default_placement?: Placement
  max_agents?: number
  max_cost_micros?: number | null
  max_run_cost_micros?: number | null
}

export interface UpdateGoalRequest {
  name?: string
  status?: GoalStatus
  default_placement?: Placement
  max_agents?: number
  max_cost_micros?: number | null
  max_run_cost_micros?: number | null
  image?: string | null
  orchestrator_model?: string | null
}

export type GoalMessageKind = 'message' | 'schedule'

export interface GoalMessage {
  id: number
  kind: GoalMessageKind
  author: string | null
  author_name: string
  text: string
  state: string
  schedule_id?: string
  schedule_title?: string
  title?: string
  created_at: string
}

export interface GoalThreadSession {
  id: string
  status: SessionStatus
  started_at: string
  ended_at: string | null
}

export interface GoalThread {
  sessions: GoalThreadSession[]
  pending_messages: GoalMessage[]
}

export interface AddGoalMemberRequest {
  user?: string
  user_id?: string
  email?: string
}

export interface GoalTaskAgent {
  session_id: string
  status: SessionStatus
}

export type GoalPullRequestState =
  | 'opening'
  | 'unknown'
  | 'open'
  | 'closed'
  | 'merged'
  | 'failed'

export type GoalPullRequestChecks =
  | 'none'
  | 'pending'
  | 'success'
  | 'failure'

export type GoalPullRequestReview =
  | 'none'
  | 'review_required'
  | 'approved'
  | 'changes_requested'

/** What happens when an agent's pull request changes a protected file. */
export type ProtectedPathsMode = 'allow' | 'ask' | 'deny'

/** One pattern of protected files. */
export interface ProtectedPathRule {
  pattern: string
  allow_additions: boolean
}

/** The protected files of an organisation. */
export interface ProtectedPathsSettings {
  rules: ProtectedPathRule[]
  on_match: ProtectedPathsMode
  is_default: boolean
}

/** How a pull request changes one protected file. */
export interface ProtectedFile {
  path: string
  previous_path?: string
  removed: boolean
  additions: number
  deletions: number
}

export interface GoalPullRequest {
  id: string
  goal_id: string
  repository: string
  number: number | null
  title: string
  state: GoalPullRequestState
  draft: boolean
  checks: GoalPullRequestChecks
  review: GoalPullRequestReview
  task: number | null
  task_id: string | null
  session_id: string | null
  url: string
  head: string
  base: string
  head_sha: string
  protected_files: ProtectedFile[]
  request_id: string
  failure_reason: string | null
  created_at: string
  synced_at: string
}

export interface GoalTaskPullRequest {
  id: string
  repository: string
  number: number | null
  title: string
  state: GoalPullRequestState
  url: string
}

export interface GoalTask {
  id: string
  goal_id: string
  number: number
  title: string
  description: string
  status: GoalTaskStatus
  position: number
  result: string
  session_id: string | null
  created_by_user_id: string | null
  created_by_session_id: string | null
  created_at: string
  updated_at: string
  depends_on: number[]
  agent: GoalTaskAgent | null
  pull_request: GoalTaskPullRequest | null
  run_number: number | null
}

export interface CreateGoalTaskRequest {
  title: string
  description?: string
  depends_on?: number[]
  after?: number
}

export interface UpdateGoalTaskRequest {
  title?: string
  description?: string
  status?: GoalTaskStatus
  result?: string
  depends_on?: number[]
  after?: number
}

export interface GoalAgent {
  id: string
  goal_id: string
  role: GoalRole
  title: string
  status: SessionStatus
  model: string
  task_number: number | null
  computer_id: string | null
  placement: Placement
  cost_micros: number
  created_at: string
  ended_at: string | null
}

export interface StartGoalAgentRequest {
  task?: number
  prompt?: string
  title?: string
  model?: string
  placement?: Placement
  instructions?: string
}

export type GoalScheduleDisabledReason =
  | 'user'
  | 'goal_archived'
  | 'repeated_failures'
  | 'owner_inactive'

export type GoalScheduleCreatedVia = 'person' | 'orchestrator'

export type GoalScheduleTrigger = 'schedule' | 'manual' | 'webhook' | 'github'

export type GithubEventKind =
  | 'issue_opened'
  | 'pull_request_opened'
  | 'ci_failed'

export interface GithubTrigger {
  repository: string
  events: GithubEventKind[]
}

export type GoalScheduleOutcome =
  | 'delivered'
  | 'skipped_pending'
  | 'skipped_budget'
  | 'skipped_goal_inactive'
  | 'skipped_running'
  | 'failed'

export interface GoalScheduleRun {
  id: number
  schedule_id: string
  fired_at: string
  trigger: GoalScheduleTrigger
  outcome: GoalScheduleOutcome
  wakeup_id: number | null
  detail: string | null
}

export interface GoalSchedule {
  id: string
  goal_id: string
  title: string
  prompt: string
  cron: string | null
  webhook_enabled: boolean
  github: GithubTrigger | null
  webhook_path?: string
  enabled: boolean
  disabled_reason: GoalScheduleDisabledReason | null
  created_by: string
  created_via: GoalScheduleCreatedVia
  next_run_at: string | null
  consecutive_misses: number
  created_at: string
  updated_at: string
  runs: GoalScheduleRun[]
}


export type GoalRunStatus =
  | 'running'
  | 'done'
  | 'needs_person'
  | 'unfinished'
  | 'limit_reached'

export type GoalRunTrigger = 'schedule' | 'manual' | 'webhook' | 'github'

export interface GoalRun {
  id: string
  number: number
  schedule_id: string | null
  title: string
  trigger: GoalRunTrigger
  status: GoalRunStatus
  summary: string
  started_at: string
  ended_at: string | null
  cost_micros: number
  active_compute_ms: number | null
  task_counts: GoalTaskCounts
}

export interface GoalRunDetail extends GoalRun {
  report: string
  tasks: GoalTask[]
}

export interface GoalRunPage {
  runs: GoalRun[]
  next_before: number | null
}

export interface CreateGoalScheduleRequest {
  title: string
  cron?: string | null
  webhook?: boolean
  github?: GithubTrigger | null
  prompt: string
}

export interface UpdateGoalScheduleRequest {
  title?: string
  cron?: string | null
  prompt?: string
  enabled?: boolean
  webhook?: boolean
  github?: GithubTrigger | null
}

export type MemoryScope = 'user' | 'org'

export interface MemoryAuthor {
  id: string
  name: string
}

export type MemoryKind = 'manual' | 'generated'

export interface MemoryRecord {
  id: string
  scope: MemoryScope
  kind: MemoryKind
  text: string
  author: MemoryAuthor | null
  source_session_id: string | null
  created_at: string
  updated_at: string
}

export interface MemoryListQuery {
  q?: string
  limit?: number
  before?: string
}

export interface MemorySettings {
  instance_enabled: boolean
  organisation_enabled: boolean
  enabled: boolean
}

export type MemoryDigestStatus = 'running' | 'completed' | 'skipped' | 'failed'

export interface MemoryDigestRun {
  id: string
  status: MemoryDigestStatus
  started_at: string
  finished_at: string | null
  memories_written: number
  detail: string | null
  session_id: string | null
}

export interface MemoryDigestSettings {
  enabled: boolean
  model: string | null
  last_run: MemoryDigestRun | null
}

export type MemoryExportScope = 'user' | 'organisation'

export interface MemoryExportItem {
  id: string
  text: string
  created_at: string
  updated_at: string
  source_session_id: string | null
  author?: MemoryAuthor | null
}

export interface MemoryExport {
  exported_at: string
  scope: MemoryExportScope
  memories: MemoryExportItem[]
}

export interface DeleteAllMemoriesResponse {
  deleted: number
}
