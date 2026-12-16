export type Principal =
  | { kind: 'user'; id: string }
  | { kind: 'service_account'; id: string }

export interface Whoami {
  principal: Principal
  org: string | null
  instance_admin: boolean
  permissions: string[]
}

export interface LoginRequest {
  email: string
  password: string
  org?: string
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
  created_at: string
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

export interface ComputerResponse {
  id: string
  project_id: string
  name: string | null
  state: string
  reason?: string
  persistent: boolean
  resources: Resources
  image: string | null
  image_digest: string | null
  egress: EgressPolicy
  ttl_secs: number | null
  node_id: string | null
  created_at: string
  started_at: string | null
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
  created_at: string
  models: ModelPrice[]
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
}

export interface UpdateProviderRequest {
  enabled?: boolean
  api_key?: string
  models?: ModelPriceInput[]
}

export interface TestProviderResponse {
  ok: boolean
  message: string
}
