import type {
  AcceptInviteRequest,
  AcceptedInvite,
  ActivityFilters,
  AddGoalMemberRequest,
  ApiKeyRecord,
  AuditFilters,
  AuditResponse,
  AuditVerifyResponse,
  ComputerResponse,
  CreateApiKeyRequest,
  CreateComputerRequest,
  CreateGithubAppManifestRequest,
  CreateGoalRequest,
  CreateGoalScheduleRequest,
  CreateGoalTaskRequest,
  CreateInviteRequest,
  CreateMinionRequest,
  CreateOwnApiKeyRequest,
  CreateProviderRequest,
  CreateSecretRequest,
  CreateSessionRequest,
  CreatedInvite,
  CreatedJoinToken,
  DeleteAllMemoriesResponse,
  DesktopState,
  EffectiveAccess,
  FileListResponse,
  FileUploadResponse,
  GithubAppCallbackRequest,
  GithubManifestResponse,
  GithubOAuthCallbackRequest,
  GithubRepositoriesResponse,
  GithubStatus,
  GithubUrlResponse,
  Goal,
  GoalAgent,
  GoalFileEntry,
  GoalFileListResponse,
  GoalMember,
  GoalMessage,
  GoalPullRequest,
  GoalRunDetail,
  GoalRunPage,
  GoalSchedule,
  GoalScheduleRun,
  GoalTask,
  GoalThread,
  InboxResponse,
  Invite,
  JoinTokenRecord,
  LoginRequest,
  LoginResponse,
  Member,
  MemoryDigestRun,
  MemoryDigestSettings,
  MemoryListQuery,
  MemoryRecord,
  MemorySettings,
  MinionCandidates,
  MinionRecord,
  ModelInfo,
  NodesResponse,
  OrgProvider,
  OrgRole,
  OwnApiKey,
  Project,
  PromptResponse,
  ProtectedPathsSettings,
  Provider,
  ProviderAccess,
  RoleBinding,
  RoleBindingRequest,
  SecretOwner,
  SecretRecord,
  ServiceAccount,
  SessionEventsResponse,
  SessionManifest,
  SessionResponse,
  SetProviderAccessRequest,
  SetupStatus,
  StartGoalAgentRequest,
  StopMode,
  Team,
  TestProviderResponse,
  UpdateGoalRequest,
  UpdateGoalScheduleRequest,
  UpdateGoalTaskRequest,
  UpdateMinionRequest,
  UpdateProviderRequest,
  UpdateSecretRequest,
  VoiceStatus,
  Whoami,
} from './types'

export class ApiError extends Error {
  status: number
  code: string

  constructor(status: number, code: string, message: string) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.code = code
  }
}

interface ErrorEnvelope {
  error?: {
    code?: string
    message?: string
  }
}

async function parseError(response: Response): Promise<ApiError> {
  let code = 'error'
  let message = `request failed with status ${response.status}`
  try {
    const body = (await response.json()) as ErrorEnvelope
    if (body.error?.code) code = body.error.code
    if (body.error?.message) message = body.error.message
  } catch {
    const text = await response.text().catch(() => '')
    if (text.trim()) message = text.trim()
  }
  if (message === 'node_offline') {
    message = "This computer's node is offline. Try again when it is back."
  }
  return new ApiError(response.status, code, message)
}

interface RequestOptions {
  notifyUnauthorized?: boolean
}

async function request<T>(
  credential: string | null,
  path: string,
  init: RequestInit = {},
  options: RequestOptions = {},
): Promise<T> {
  const headers = new Headers(init.headers)
  if (credential !== null) {
    headers.set('Authorization', `Bearer ${credential}`)
  }
  if (init.body !== undefined && !headers.has('Content-Type')) {
    headers.set('Content-Type', 'application/json')
  }

  let response: Response
  try {
    response = await fetch(path, { ...init, headers })
  } catch (error) {
    throw new ApiError(
      0,
      'network',
      error instanceof Error ? error.message : 'network request failed',
    )
  }

  if (
    response.status === 401 &&
    options.notifyUnauthorized !== false
  ) {
    window.dispatchEvent(new Event('sf:unauthorized'))
  }
  if (!response.ok) {
    throw await parseError(response)
  }
  if (response.status === 204) {
    return undefined as T
  }
  return (await response.json()) as T
}

async function parseDesktopError(response: Response): Promise<ApiError> {
  const text = await response.text().catch(() => '')
  let code = 'error'
  let message = text.trim() || `request failed with status ${response.status}`
  if (text.trim()) {
    try {
      const body = JSON.parse(text) as {
        error?: string | { code?: string; message?: string }
      }
      if (typeof body.error === 'string') {
        code = body.error
        message = body.error
      } else if (body.error && typeof body.error === 'object') {
        if (body.error.code) code = body.error.code
        if (body.error.message) message = body.error.message
      }
    } catch {
      message = text.trim()
    }
  }
  return new ApiError(response.status, code, message)
}

async function desktopRequest<T>(
  path: string,
  init: RequestInit = {},
): Promise<T> {
  const headers = new Headers(init.headers)
  if (init.body !== undefined && !headers.has('Content-Type')) {
    headers.set('Content-Type', 'application/json')
  }
  let response: Response
  try {
    response = await fetch(path, { ...init, headers })
  } catch (error) {
    throw new ApiError(
      0,
      'network',
      error instanceof Error ? error.message : 'network request failed',
    )
  }
  if (!response.ok) {
    throw await parseDesktopError(response)
  }
  if (response.status === 204) {
    return undefined as T
  }
  return (await response.json()) as T
}

export function getDesktopState(): Promise<DesktopState> {
  return desktopRequest<DesktopState>('/desktop/state')
}

export function setDesktopInstance(
  url: string,
  label: string,
): Promise<DesktopState> {
  return desktopRequest<DesktopState>('/desktop/instance', {
    method: 'POST',
    body: JSON.stringify({ url, label }),
  })
}

export function setDesktopToken(token: string): Promise<DesktopState> {
  return desktopRequest<DesktopState>('/desktop/token', {
    method: 'POST',
    body: JSON.stringify({ token }),
  })
}

export function removeDesktopInstance(url: string): Promise<DesktopState> {
  return desktopRequest<DesktopState>(
    `/desktop/instance?url=${encodeURIComponent(url)}`,
    { method: 'DELETE' },
  )
}

export function login(body: LoginRequest): Promise<LoginResponse> {
  return request<LoginResponse>(
    null,
    '/v1/auth/login',
    { method: 'POST', body: JSON.stringify(body) },
    { notifyUnauthorized: false },
  )
}

export function logout(token: string): Promise<void> {
  return request<void>(
    token,
    '/v1/auth/logout',
    { method: 'POST' },
    { notifyUnauthorized: false },
  )
}

export function whoami(apiKey: string): Promise<Whoami> {
  return request<Whoami>(apiKey, '/v1/whoami')
}

export async function listProjects(apiKey: string): Promise<Project[]> {
  const body = await request<{ projects: Project[] }>(apiKey, '/v1/projects')
  return body.projects
}

export function listSessions(
  apiKey: string,
  slug: string,
): Promise<SessionResponse[]> {
  return request<SessionResponse[]>(
    apiKey,
    `/v1/projects/${encodeURIComponent(slug)}/sessions`,
  )
}

export function getInbox(
  apiKey: string,
  slug: string,
): Promise<InboxResponse> {
  return request<InboxResponse>(
    apiKey,
    `/v1/projects/${encodeURIComponent(slug)}/inbox`,
  )
}

export function dismissInbox(
  apiKey: string,
  sessionId: string,
  uptoSeq: number,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/sessions/${encodeURIComponent(sessionId)}/inbox/dismiss`,
    { method: 'POST', body: JSON.stringify({ upto_seq: uptoSeq }) },
  )
}

export function getSession(
  apiKey: string,
  sessionId: string,
): Promise<SessionResponse> {
  return request<SessionResponse>(
    apiKey,
    `/v1/sessions/${encodeURIComponent(sessionId)}`,
  )
}

export function getSessionManifest(
  apiKey: string,
  sessionId: string,
): Promise<SessionManifest> {
  return request<SessionManifest>(
    apiKey,
    `/v1/sessions/${encodeURIComponent(sessionId)}/manifest`,
  )
}

export function createSession(
  apiKey: string,
  slug: string,
  body: CreateSessionRequest,
): Promise<SessionResponse> {
  return request<SessionResponse>(
    apiKey,
    `/v1/projects/${encodeURIComponent(slug)}/sessions`,
    { method: 'POST', body: JSON.stringify(body) },
  )
}

export function sendPrompt(
  apiKey: string,
  sessionId: string,
  text: string,
): Promise<PromptResponse> {
  return request<PromptResponse>(
    apiKey,
    `/v1/sessions/${encodeURIComponent(sessionId)}/prompts`,
    { method: 'POST', body: JSON.stringify({ text }) },
  )
}

export function cancelSession(apiKey: string, sessionId: string): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/sessions/${encodeURIComponent(sessionId)}/cancel`,
    { method: 'POST' },
  )
}

export function decideApproval(
  apiKey: string,
  sessionId: string,
  approvalId: string,
  allowed: boolean,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/sessions/${encodeURIComponent(sessionId)}/approvals/${encodeURIComponent(approvalId)}`,
    { method: 'POST', body: JSON.stringify({ allowed }) },
  )
}

export function listComputers(
  apiKey: string,
  slug: string,
): Promise<ComputerResponse[]> {
  return request<ComputerResponse[]>(
    apiKey,
    `/v1/projects/${encodeURIComponent(slug)}/computers`,
  )
}

export function createComputer(
  apiKey: string,
  slug: string,
  body: CreateComputerRequest,
): Promise<ComputerResponse> {
  return request<ComputerResponse>(
    apiKey,
    `/v1/projects/${encodeURIComponent(slug)}/computers`,
    { method: 'POST', body: JSON.stringify(body) },
  )
}


export function getComputer(
  apiKey: string,
  computerId: string,
): Promise<ComputerResponse> {
  return request<ComputerResponse>(
    apiKey,
    `/v1/computers/${encodeURIComponent(computerId)}`,
  )
}

export function listSessionEvents(
  apiKey: string,
  sessionId: string,
  limit = 1000,
): Promise<SessionEventsResponse> {
  return request<SessionEventsResponse>(
    apiKey,
    `/v1/sessions/${encodeURIComponent(sessionId)}/events?limit=${limit}`,
  )
}


export function stopComputer(
  apiKey: string,
  computerId: string,
  mode: StopMode,
): Promise<ComputerResponse> {
  return request<ComputerResponse>(
    apiKey,
    `/v1/computers/${encodeURIComponent(computerId)}/stop`,
    { method: 'POST', body: JSON.stringify({ mode }) },
  )
}

export function startComputer(
  apiKey: string,
  computerId: string,
): Promise<ComputerResponse> {
  return request<ComputerResponse>(
    apiKey,
    `/v1/computers/${encodeURIComponent(computerId)}/start`,
    { method: 'POST' },
  )
}

export function deleteComputer(
  apiKey: string,
  computerId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/computers/${encodeURIComponent(computerId)}`,
    { method: 'DELETE' },
  )
}

export function listFiles(
  apiKey: string,
  computerId: string,
  path: string,
): Promise<FileListResponse> {
  return request<FileListResponse>(
    apiKey,
    `/v1/computers/${encodeURIComponent(computerId)}/files?path=${encodeURIComponent(path)}`,
  )
}

export interface FileContentResult {
  bytes: Uint8Array
  contentRange: string | null
  mode: string | null
}

async function fetchFile(
  apiKey: string,
  computerId: string,
  path: string,
  range?: string,
): Promise<Response> {
  const headers = new Headers({ Authorization: `Bearer ${apiKey}` })
  if (range) headers.set('Range', range)
  let response: Response
  try {
    response = await fetch(
      `/v1/computers/${encodeURIComponent(computerId)}/files/content?path=${encodeURIComponent(path)}`,
      { headers },
    )
  } catch (error) {
    throw new ApiError(
      0,
      'network',
      error instanceof Error ? error.message : 'network request failed',
    )
  }
  if (response.status === 401) {
    window.dispatchEvent(new Event('sf:unauthorized'))
  }
  if (!response.ok) {
    throw await parseError(response)
  }
  return response
}

export async function fetchFileBytes(
  apiKey: string,
  computerId: string,
  path: string,
  range?: string,
): Promise<FileContentResult> {
  const response = await fetchFile(apiKey, computerId, path, range)
  const buffer = await response.arrayBuffer()
  return {
    bytes: new Uint8Array(buffer),
    contentRange: response.headers.get('Content-Range'),
    mode: response.headers.get('x-sf-mode'),
  }
}

export async function fetchFileBlob(
  apiKey: string,
  computerId: string,
  path: string,
): Promise<Blob> {
  const response = await fetchFile(apiKey, computerId, path)
  return response.blob()
}

async function fetchGoalFile(
  apiKey: string,
  goalId: string,
  path: string,
  range?: string,
): Promise<Response> {
  const headers = new Headers({ Authorization: `Bearer ${apiKey}` })
  if (range) headers.set('Range', range)
  let response: Response
  try {
    response = await fetch(
      `/v1/goals/${encodeURIComponent(goalId)}/files/content?path=${encodeURIComponent(path)}`,
      { headers },
    )
  } catch (error) {
    throw new ApiError(
      0,
      'network',
      error instanceof Error ? error.message : 'network request failed',
    )
  }
  if (response.status === 401) {
    window.dispatchEvent(new Event('sf:unauthorized'))
  }
  if (!response.ok) {
    throw await parseError(response)
  }
  return response
}

export async function fetchGoalFileBytes(
  apiKey: string,
  goalId: string,
  path: string,
  range?: string,
): Promise<FileContentResult> {
  const response = await fetchGoalFile(apiKey, goalId, path, range)
  const buffer = await response.arrayBuffer()
  return {
    bytes: new Uint8Array(buffer),
    contentRange: response.headers.get('Content-Range'),
    mode: null,
  }
}

export async function fetchGoalFileBlob(
  apiKey: string,
  goalId: string,
  path: string,
): Promise<Blob> {
  const response = await fetchGoalFile(apiKey, goalId, path)
  return response.blob()
}

export function deleteFile(
  apiKey: string,
  computerId: string,
  path: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/computers/${encodeURIComponent(computerId)}/files?path=${encodeURIComponent(path)}`,
    { method: 'DELETE' },
  )
}

function uploadWithProgress<T>(
  url: string,
  apiKey: string,
  file: File,
  onProgress: (percent: number) => void,
): Promise<T> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest()
    xhr.open('PUT', url)
    xhr.setRequestHeader('Authorization', `Bearer ${apiKey}`)
    xhr.setRequestHeader('Content-Type', 'application/octet-stream')
    xhr.upload.onprogress = (event) => {
      if (event.lengthComputable && event.total > 0) {
        onProgress(Math.min(100, Math.round((event.loaded / event.total) * 100)))
      }
    }
    xhr.onload = () => {
      if (xhr.status >= 200 && xhr.status < 300) {
        try {
          resolve(JSON.parse(xhr.responseText) as T)
        } catch {
          reject(new ApiError(xhr.status, 'error', 'invalid upload response'))
        }
        return
      }
      if (xhr.status === 401) {
        window.dispatchEvent(new Event('sf:unauthorized'))
      }
      let code = 'error'
      let message = `request failed with status ${xhr.status}`
      try {
        const body = JSON.parse(xhr.responseText) as ErrorEnvelope
        if (body.error?.code) code = body.error.code
        if (body.error?.message) message = body.error.message
      } catch {
        const text = xhr.responseText.trim()
        if (text) message = text
      }
      reject(new ApiError(xhr.status, code, message))
    }
    xhr.onerror = () => {
      reject(new ApiError(0, 'network', 'network request failed'))
    }
    xhr.onabort = () => {
      reject(new ApiError(0, 'network', 'upload aborted'))
    }
    xhr.send(file)
  })
}

export function uploadFile(
  apiKey: string,
  computerId: string,
  path: string,
  file: File,
  onProgress: (percent: number) => void,
): Promise<FileUploadResponse> {
  return uploadWithProgress<FileUploadResponse>(
    `/v1/computers/${encodeURIComponent(computerId)}/files/content?path=${encodeURIComponent(path)}`,
    apiKey,
    file,
    onProgress,
  )
}

export function getSetup(apiKey: string): Promise<SetupStatus> {
  return request<SetupStatus>(apiKey, '/v1/setup')
}

export async function listModels(apiKey: string): Promise<ModelInfo[]> {
  const body = await request<{ models: ModelInfo[] }>(apiKey, '/v1/models')
  return body.models
}

export async function listOrgProviders(
  apiKey: string,
): Promise<OrgProvider[]> {
  const body = await request<{ providers: OrgProvider[] }>(
    apiKey,
    '/v1/providers',
  )
  return body.providers
}

export async function listInstanceProviders(
  apiKey: string,
): Promise<Provider[]> {
  const body = await request<{ providers: Provider[] }>(
    apiKey,
    '/v1/instance/providers',
  )
  return body.providers
}

export function createInstanceProvider(
  apiKey: string,
  body: CreateProviderRequest,
): Promise<Provider> {
  return request<Provider>(
    apiKey,
    '/v1/instance/providers',
    { method: 'POST', body: JSON.stringify(body) },
  )
}

export function updateInstanceProvider(
  apiKey: string,
  providerId: string,
  body: UpdateProviderRequest,
): Promise<Provider> {
  return request<Provider>(
    apiKey,
    `/v1/instance/providers/${encodeURIComponent(providerId)}`,
    { method: 'PATCH', body: JSON.stringify(body) },
  )
}

export function deleteInstanceProvider(
  apiKey: string,
  providerId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/instance/providers/${encodeURIComponent(providerId)}`,
    { method: 'DELETE' },
  )
}

export function testInstanceProvider(
  apiKey: string,
  providerId: string,
): Promise<TestProviderResponse> {
  return request<TestProviderResponse>(
    apiKey,
    `/v1/instance/providers/${encodeURIComponent(providerId)}/test`,
    { method: 'POST' },
  )
}

export function getProviderAccess(
  apiKey: string,
  providerId: string,
): Promise<ProviderAccess> {
  return request<ProviderAccess>(
    apiKey,
    `/v1/instance/providers/${encodeURIComponent(providerId)}/access`,
  )
}

export function setProviderAccess(
  apiKey: string,
  providerId: string,
  body: SetProviderAccessRequest,
): Promise<ProviderAccess> {
  return request<ProviderAccess>(
    apiKey,
    `/v1/instance/providers/${encodeURIComponent(providerId)}/access`,
    { method: 'PUT', body: JSON.stringify(body) },
  )
}

export async function listMembers(apiKey: string): Promise<Member[]> {
  const body = await request<{ members: Member[] }>(apiKey, '/v1/members')
  return body.members
}

export function updateMemberRole(
  apiKey: string,
  userId: string,
  role: OrgRole,
): Promise<Member> {
  return request<Member>(
    apiKey,
    `/v1/members/${encodeURIComponent(userId)}`,
    { method: 'PATCH', body: JSON.stringify({ role }) },
  )
}

export function removeMember(apiKey: string, userId: string): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/members/${encodeURIComponent(userId)}`,
    { method: 'DELETE' },
  )
}

export function getMemberAccess(
  apiKey: string,
  userId: string,
): Promise<EffectiveAccess> {
  return request<EffectiveAccess>(
    apiKey,
    `/v1/members/${encodeURIComponent(userId)}/access`,
  )
}

export async function listTeams(apiKey: string): Promise<Team[]> {
  const body = await request<{ teams: Team[] }>(apiKey, '/v1/teams')
  return body.teams
}

export function createTeam(apiKey: string, name: string): Promise<Team> {
  return request<Team>(apiKey, '/v1/teams', {
    method: 'POST',
    body: JSON.stringify({ name }),
  })
}

export function renameTeam(
  apiKey: string,
  teamId: string,
  name: string,
): Promise<Team> {
  return request<Team>(apiKey, `/v1/teams/${encodeURIComponent(teamId)}`, {
    method: 'PATCH',
    body: JSON.stringify({ name }),
  })
}

export function deleteTeam(apiKey: string, teamId: string): Promise<void> {
  return request<void>(apiKey, `/v1/teams/${encodeURIComponent(teamId)}`, {
    method: 'DELETE',
  })
}

export function addTeamMember(
  apiKey: string,
  teamId: string,
  userId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/teams/${encodeURIComponent(teamId)}/members/${encodeURIComponent(userId)}`,
    { method: 'PUT' },
  )
}

export function removeTeamMember(
  apiKey: string,
  teamId: string,
  userId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/teams/${encodeURIComponent(teamId)}/members/${encodeURIComponent(userId)}`,
    { method: 'DELETE' },
  )
}

export async function listRoleBindings(
  apiKey: string,
  project?: string,
): Promise<RoleBinding[]> {
  const query = project ? `?project=${encodeURIComponent(project)}` : ''
  const body = await request<{ role_bindings: RoleBinding[] }>(
    apiKey,
    `/v1/role-bindings${query}`,
  )
  return body.role_bindings
}

export function setRoleBinding(
  apiKey: string,
  body: RoleBindingRequest,
): Promise<RoleBinding> {
  return request<RoleBinding>(apiKey, '/v1/role-bindings', {
    method: 'PUT',
    body: JSON.stringify(body),
  })
}

export function removeRoleBinding(
  apiKey: string,
  body: RoleBindingRequest,
): Promise<void> {
  return request<void>(apiKey, '/v1/role-bindings', {
    method: 'DELETE',
    body: JSON.stringify(body),
  })
}

export async function listInvites(apiKey: string): Promise<Invite[]> {
  const body = await request<{ invites: Invite[] }>(apiKey, '/v1/invites')
  return body.invites
}

export function createInvite(
  apiKey: string,
  body: CreateInviteRequest,
): Promise<CreatedInvite> {
  return request<CreatedInvite>(apiKey, '/v1/invites', {
    method: 'POST',
    body: JSON.stringify(body),
  })
}

export function revokeInvite(apiKey: string, inviteId: string): Promise<void> {
  return request<void>(apiKey, `/v1/invites/${encodeURIComponent(inviteId)}`, {
    method: 'DELETE',
  })
}

export function acceptInvite(
  body: AcceptInviteRequest,
): Promise<AcceptedInvite> {
  return request<AcceptedInvite>(
    null,
    '/v1/invites/accept',
    { method: 'POST', body: JSON.stringify(body) },
    { notifyUnauthorized: false },
  )
}

export async function listServiceAccounts(
  apiKey: string,
): Promise<ServiceAccount[]> {
  const body = await request<{ service_accounts: ServiceAccount[] }>(
    apiKey,
    '/v1/service-accounts',
  )
  return body.service_accounts
}

export function createServiceAccount(
  apiKey: string,
  name: string,
): Promise<ServiceAccount> {
  return request<ServiceAccount>(apiKey, '/v1/service-accounts', {
    method: 'POST',
    body: JSON.stringify({ name }),
  })
}

export function renameServiceAccount(
  apiKey: string,
  accountId: string,
  name: string,
): Promise<ServiceAccount> {
  return request<ServiceAccount>(
    apiKey,
    `/v1/service-accounts/${encodeURIComponent(accountId)}`,
    { method: 'PATCH', body: JSON.stringify({ name }) },
  )
}

export function deleteServiceAccount(
  apiKey: string,
  accountId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/service-accounts/${encodeURIComponent(accountId)}`,
    { method: 'DELETE' },
  )
}

export async function listServiceAccountKeys(
  apiKey: string,
  accountId: string,
): Promise<ApiKeyRecord[]> {
  const body = await request<{ api_keys: ApiKeyRecord[] }>(
    apiKey,
    `/v1/service-accounts/${encodeURIComponent(accountId)}/api-keys`,
  )
  return body.api_keys
}

export function createServiceAccountKey(
  apiKey: string,
  accountId: string,
  body: CreateApiKeyRequest,
): Promise<ApiKeyRecord> {
  return request<ApiKeyRecord>(
    apiKey,
    `/v1/service-accounts/${encodeURIComponent(accountId)}/api-keys`,
    { method: 'POST', body: JSON.stringify(body) },
  )
}

export function revokeServiceAccountKey(
  apiKey: string,
  accountId: string,
  keyId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/service-accounts/${encodeURIComponent(accountId)}/api-keys/${encodeURIComponent(keyId)}`,
    { method: 'DELETE' },
  )
}

export async function listOwnApiKeys(apiKey: string): Promise<OwnApiKey[]> {
  const body = await request<{ api_keys: OwnApiKey[] }>(apiKey, '/v1/api-keys')
  return body.api_keys
}

export function createOwnApiKey(
  apiKey: string,
  body: CreateOwnApiKeyRequest,
): Promise<OwnApiKey> {
  return request<OwnApiKey>(apiKey, '/v1/api-keys', {
    method: 'POST',
    body: JSON.stringify(body),
  })
}

export function revokeOwnApiKey(
  apiKey: string,
  keyId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/api-keys/${encodeURIComponent(keyId)}`,
    { method: 'DELETE' },
  )
}

export function listNodes(apiKey: string): Promise<NodesResponse> {
  return request<NodesResponse>(apiKey, '/v1/nodes')
}

export function createJoinToken(
  apiKey: string,
  poolId: string,
  ttlMinutes?: number,
): Promise<CreatedJoinToken> {
  const body: { ttl_minutes?: number } = {}
  if (ttlMinutes !== undefined) body.ttl_minutes = ttlMinutes
  return request<CreatedJoinToken>(
    apiKey,
    `/v1/pools/${encodeURIComponent(poolId)}/join-tokens`,
    { method: 'POST', body: JSON.stringify(body) },
  )
}

export async function listJoinTokens(
  apiKey: string,
  poolId: string,
): Promise<JoinTokenRecord[]> {
  const body = await request<{ join_tokens: JoinTokenRecord[] }>(
    apiKey,
    `/v1/pools/${encodeURIComponent(poolId)}/join-tokens`,
  )
  return body.join_tokens
}

export async function listSecrets(
  apiKey: string,
  owner: SecretOwner,
): Promise<SecretRecord[]> {
  const body = await request<{ secrets: SecretRecord[] }>(
    apiKey,
    `/v1/secrets?owner=${encodeURIComponent(owner)}`,
  )
  return body.secrets
}

export function createSecret(
  apiKey: string,
  owner: SecretOwner,
  body: CreateSecretRequest,
): Promise<SecretRecord> {
  return request<SecretRecord>(
    apiKey,
    `/v1/secrets?owner=${encodeURIComponent(owner)}`,
    {
      method: 'POST',
      body: JSON.stringify(body),
    },
  )
}

export function updateSecret(
  apiKey: string,
  secretId: string,
  body: UpdateSecretRequest,
): Promise<SecretRecord> {
  return request<SecretRecord>(
    apiKey,
    `/v1/secrets/${encodeURIComponent(secretId)}`,
    { method: 'PATCH', body: JSON.stringify(body) },
  )
}

export function deleteSecret(
  apiKey: string,
  secretId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/secrets/${encodeURIComponent(secretId)}`,
    { method: 'DELETE' },
  )
}

export async function listMinions(apiKey: string): Promise<MinionRecord[]> {
  const body = await request<{ minions: MinionRecord[] }>(
    apiKey,
    '/v1/minions',
  )
  return body.minions
}

export function createMinion(
  apiKey: string,
  body: CreateMinionRequest,
): Promise<MinionRecord> {
  return request<MinionRecord>(apiKey, '/v1/minions', {
    method: 'POST',
    body: JSON.stringify(body),
  })
}

export function getMinion(
  apiKey: string,
  minionId: string,
): Promise<MinionRecord> {
  return request<MinionRecord>(
    apiKey,
    `/v1/minions/${encodeURIComponent(minionId)}`,
  )
}

export function getMinionCandidates(
  apiKey: string,
  minionId: string,
): Promise<MinionCandidates> {
  return request<MinionCandidates>(
    apiKey,
    `/v1/minions/${encodeURIComponent(minionId)}/candidates`,
  )
}

export function updateMinion(
  apiKey: string,
  minionId: string,
  body: UpdateMinionRequest,
): Promise<MinionRecord> {
  return request<MinionRecord>(
    apiKey,
    `/v1/minions/${encodeURIComponent(minionId)}`,
    { method: 'PATCH', body: JSON.stringify(body) },
  )
}

export function deleteMinion(
  apiKey: string,
  minionId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/minions/${encodeURIComponent(minionId)}`,
    { method: 'DELETE' },
  )
}

export function grantMinionAccess(
  apiKey: string,
  minionId: string,
  subjectKind: 'user' | 'team',
  subjectId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/minions/${encodeURIComponent(minionId)}/access/${subjectKind}/${encodeURIComponent(subjectId)}`,
    { method: 'PUT' },
  )
}

export function revokeMinionAccess(
  apiKey: string,
  minionId: string,
  subjectKind: 'user' | 'team',
  subjectId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/minions/${encodeURIComponent(minionId)}/access/${subjectKind}/${encodeURIComponent(subjectId)}`,
    { method: 'DELETE' },
  )
}

export function addMinionEditor(
  apiKey: string,
  minionId: string,
  userId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/minions/${encodeURIComponent(minionId)}/editors/${encodeURIComponent(userId)}`,
    { method: 'PUT' },
  )
}

export function removeMinionEditor(
  apiKey: string,
  minionId: string,
  userId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/minions/${encodeURIComponent(minionId)}/editors/${encodeURIComponent(userId)}`,
    { method: 'DELETE' },
  )
}

export async function listGoals(
  apiKey: string,
  slug: string,
): Promise<Goal[]> {
  const body = await request<{ goals: Goal[] }>(
    apiKey,
    `/v1/projects/${encodeURIComponent(slug)}/goals`,
  )
  return body.goals
}

export function createGoal(
  apiKey: string,
  slug: string,
  body: CreateGoalRequest,
): Promise<Goal> {
  return request<Goal>(
    apiKey,
    `/v1/projects/${encodeURIComponent(slug)}/goals`,
    { method: 'POST', body: JSON.stringify(body) },
  )
}

export function getGoal(apiKey: string, goalId: string): Promise<Goal> {
  return request<Goal>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}`,
  )
}

export function updateGoal(
  apiKey: string,
  goalId: string,
  body: UpdateGoalRequest,
): Promise<Goal> {
  return request<Goal>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}`,
    { method: 'PATCH', body: JSON.stringify(body) },
  )
}

export function addGoalMember(
  apiKey: string,
  goalId: string,
  body: AddGoalMemberRequest,
): Promise<GoalMember> {
  return request<GoalMember>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/members`,
    { method: 'POST', body: JSON.stringify(body) },
  )
}

export function removeGoalMember(
  apiKey: string,
  goalId: string,
  userId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/members/${encodeURIComponent(userId)}`,
    { method: 'DELETE' },
  )
}

export async function listGoalTasks(
  apiKey: string,
  goalId: string,
): Promise<GoalTask[]> {
  const body = await request<{ tasks: GoalTask[] }>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/tasks`,
  )
  return body.tasks
}

export function createGoalTask(
  apiKey: string,
  goalId: string,
  body: CreateGoalTaskRequest,
): Promise<GoalTask> {
  return request<GoalTask>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/tasks`,
    { method: 'POST', body: JSON.stringify(body) },
  )
}

export function updateGoalTask(
  apiKey: string,
  goalId: string,
  taskNumber: number,
  body: UpdateGoalTaskRequest,
): Promise<GoalTask> {
  return request<GoalTask>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/tasks/${taskNumber}`,
    { method: 'PATCH', body: JSON.stringify(body) },
  )
}

export async function listGoalRuns(
  apiKey: string,
  goalId: string,
  before?: number,
): Promise<GoalRunPage> {
  const params = new URLSearchParams()
  if (before !== undefined) params.set('before', String(before))
  const query = params.toString()
  return request<GoalRunPage>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/runs${query ? `?${query}` : ''}`,
  )
}

export function getGoalRun(
  apiKey: string,
  goalId: string,
  number: number,
): Promise<GoalRunDetail> {
  return request<GoalRunDetail>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/runs/${number}`,
  )
}

export async function listGoalAgents(
  apiKey: string,
  goalId: string,
): Promise<GoalAgent[]> {
  const body = await request<{ agents: GoalAgent[] }>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/agents`,
  )
  return body.agents
}

export async function listGoalPullRequests(
  apiKey: string,
  goalId: string,
): Promise<GoalPullRequest[]> {
  const body = await request<{ pull_requests: GoalPullRequest[] }>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/pull-requests`,
  )
  return body.pull_requests
}

export function refreshGoalPullRequest(
  apiKey: string,
  goalId: string,
  pullRequestId: string,
): Promise<GoalPullRequest> {
  return request<GoalPullRequest>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/pull-requests/${encodeURIComponent(pullRequestId)}/refresh`,
    { method: 'POST' },
  )
}

export function startGoalAgent(
  apiKey: string,
  goalId: string,
  body: StartGoalAgentRequest,
): Promise<GoalAgent> {
  return request<GoalAgent>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/agents`,
    { method: 'POST', body: JSON.stringify(body) },
  )
}

export function getGoalThread(
  apiKey: string,
  goalId: string,
): Promise<GoalThread> {
  return request<GoalThread>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/thread`,
  )
}

export function postGoalMessage(
  apiKey: string,
  goalId: string,
  text: string,
): Promise<GoalMessage> {
  return request<GoalMessage>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/messages`,
    { method: 'POST', body: JSON.stringify({ text }) },
  )
}

export function cancelGoalThread(
  apiKey: string,
  goalId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/thread/cancel`,
    { method: 'POST' },
  )
}

export async function listGoalSchedules(
  apiKey: string,
  goalId: string,
): Promise<GoalSchedule[]> {
  const body = await request<{ schedules: GoalSchedule[] }>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/schedules`,
  )
  return body.schedules
}

export function createGoalSchedule(
  apiKey: string,
  goalId: string,
  body: CreateGoalScheduleRequest,
): Promise<GoalSchedule> {
  return request<GoalSchedule>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/schedules`,
    { method: 'POST', body: JSON.stringify(body) },
  )
}

export function updateGoalSchedule(
  apiKey: string,
  goalId: string,
  scheduleId: string,
  body: UpdateGoalScheduleRequest,
): Promise<GoalSchedule> {
  return request<GoalSchedule>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/schedules/${encodeURIComponent(scheduleId)}`,
    { method: 'PATCH', body: JSON.stringify(body) },
  )
}

export function rotateGoalScheduleWebhook(
  apiKey: string,
  goalId: string,
  scheduleId: string,
): Promise<GoalSchedule> {
  return request<GoalSchedule>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/schedules/${encodeURIComponent(scheduleId)}/webhook/rotate`,
    { method: 'POST' },
  )
}

export function deleteGoalSchedule(
  apiKey: string,
  goalId: string,
  scheduleId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/schedules/${encodeURIComponent(scheduleId)}`,
    { method: 'DELETE' },
  )
}

export function runGoalSchedule(
  apiKey: string,
  goalId: string,
  scheduleId: string,
): Promise<GoalScheduleRun> {
  return request<GoalScheduleRun>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/schedules/${encodeURIComponent(scheduleId)}/run`,
    { method: 'POST' },
  )
}

export function listGoalFiles(
  apiKey: string,
  goalId: string,
  dir: string,
  cursor?: string,
): Promise<GoalFileListResponse> {
  const params = new URLSearchParams()
  params.set('dir', dir)
  if (cursor) params.set('cursor', cursor)
  return request<GoalFileListResponse>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/files?${params.toString()}`,
  )
}

export function uploadGoalFile(
  apiKey: string,
  goalId: string,
  path: string,
  file: File,
  onProgress: (percent: number) => void,
): Promise<GoalFileEntry> {
  return uploadWithProgress<GoalFileEntry>(
    `/v1/goals/${encodeURIComponent(goalId)}/files/content?path=${encodeURIComponent(path)}`,
    apiKey,
    file,
    onProgress,
  )
}

export function createGoalDirectory(
  apiKey: string,
  goalId: string,
  path: string,
): Promise<GoalFileEntry> {
  return request<GoalFileEntry>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/files/mkdir`,
    { method: 'POST', body: JSON.stringify({ path }) },
  )
}

export function renameGoalFile(
  apiKey: string,
  goalId: string,
  from: string,
  to: string,
  replace = false,
): Promise<GoalFileEntry> {
  return request<GoalFileEntry>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/files/rename`,
    { method: 'POST', body: JSON.stringify({ from, to, replace }) },
  )
}

export function deleteGoalFile(
  apiKey: string,
  goalId: string,
  path: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/goals/${encodeURIComponent(goalId)}/files?path=${encodeURIComponent(path)}`,
    { method: 'DELETE' },
  )
}

export function listActivity(
  apiKey: string,
  filters: ActivityFilters,
): Promise<AuditResponse> {
  const params = new URLSearchParams()
  params.set('entity', filters.entity)
  if (filters.include_agents !== undefined) {
    params.set('include_agents', String(filters.include_agents))
  }
  if (filters.limit !== undefined) params.set('limit', String(filters.limit))
  if (filters.cursor) params.set('cursor', filters.cursor)
  return request<AuditResponse>(apiKey, `/v1/activity?${params.toString()}`)
}

export function listAuditEvents(
  apiKey: string,
  filters: AuditFilters = {},
): Promise<AuditResponse> {
  const params = new URLSearchParams()
  for (const [key, value] of Object.entries(filters)) {
    if (value === undefined || value === null || value === '') continue
    params.set(key, String(value))
  }
  const query = params.size > 0 ? `?${params.toString()}` : ''
  return request<AuditResponse>(apiKey, `/v1/audit${query}`)
}

export function getGithubStatus(apiKey: string): Promise<GithubStatus> {
  return request<GithubStatus>(apiKey, '/v1/github')
}

export function getProtectedPaths(
  apiKey: string,
): Promise<ProtectedPathsSettings> {
  return request<ProtectedPathsSettings>(apiKey, '/v1/github/protected-paths')
}

export function saveProtectedPaths(
  apiKey: string,
  settings: Pick<ProtectedPathsSettings, 'rules' | 'on_match'>,
): Promise<ProtectedPathsSettings> {
  return request<ProtectedPathsSettings>(apiKey, '/v1/github/protected-paths', {
    method: 'PUT',
    body: JSON.stringify(settings),
  })
}

export function resetProtectedPaths(
  apiKey: string,
): Promise<ProtectedPathsSettings> {
  return request<ProtectedPathsSettings>(apiKey, '/v1/github/protected-paths', {
    method: 'DELETE',
  })
}

export function getVoice(apiKey: string): Promise<VoiceStatus> {
  return request<VoiceStatus>(apiKey, '/v1/voice')
}

export function setVoiceEnabled(
  apiKey: string,
  enabled: boolean,
): Promise<VoiceStatus> {
  return request<VoiceStatus>(apiKey, '/v1/instance/voice', {
    method: 'PUT',
    body: JSON.stringify({ enabled }),
  })
}

export function listGithubRepositories(
  apiKey: string,
): Promise<GithubRepositoriesResponse> {
  return request<GithubRepositoriesResponse>(
    apiKey,
    '/v1/github/repositories?per_page=100',
  )
}

export function createGithubAppManifest(
  apiKey: string,
  body: CreateGithubAppManifestRequest,
): Promise<GithubManifestResponse> {
  return request<GithubManifestResponse>(apiKey, '/v1/github/app/manifest', {
    method: 'POST',
    body: JSON.stringify(body),
  })
}

export function completeGithubAppCallback(
  apiKey: string,
  body: GithubAppCallbackRequest,
): Promise<GithubStatus> {
  return request<GithubStatus>(apiKey, '/v1/github/app/callback', {
    method: 'POST',
    body: JSON.stringify(body),
  })
}

export function startGithubInstall(apiKey: string): Promise<GithubUrlResponse> {
  return request<GithubUrlResponse>(apiKey, '/v1/github/install', {
    method: 'POST',
  })
}

export function startGithubLink(apiKey: string): Promise<GithubUrlResponse> {
  return request<GithubUrlResponse>(apiKey, '/v1/github/link', {
    method: 'POST',
  })
}

export function completeGithubOAuthCallback(
  apiKey: string,
  body: GithubOAuthCallbackRequest,
): Promise<GithubStatus> {
  return request<GithubStatus>(apiKey, '/v1/github/oauth/callback', {
    method: 'POST',
    body: JSON.stringify(body),
  })
}

export function disconnectGithubInstallation(apiKey: string): Promise<void> {
  return request<void>(apiKey, '/v1/github/installation', {
    method: 'DELETE',
  })
}

export function removeGithubApp(apiKey: string): Promise<void> {
  return request<void>(apiKey, '/v1/github/app', { method: 'DELETE' })
}

export function verifyAudit(apiKey: string): Promise<AuditVerifyResponse> {
  return request<AuditVerifyResponse>(apiKey, '/v1/audit/verify')
}

function memoryListPath(base: string, query: MemoryListQuery): string {
  const params = new URLSearchParams()
  if (query.q) params.set('q', query.q)
  if (query.limit !== undefined) params.set('limit', String(query.limit))
  if (query.before) params.set('before', query.before)
  const search = params.toString()
  return search ? `${base}?${search}` : base
}

async function listMemoriesAt(
  apiKey: string,
  base: string,
  query: MemoryListQuery,
): Promise<MemoryRecord[]> {
  const body = await request<{ memories: MemoryRecord[] }>(
    apiKey,
    memoryListPath(base, query),
  )
  return body.memories
}

export function listPersonalMemories(
  apiKey: string,
  query: MemoryListQuery = {},
): Promise<MemoryRecord[]> {
  return listMemoriesAt(apiKey, '/v1/memories', query)
}

export function createPersonalMemory(
  apiKey: string,
  text: string,
): Promise<MemoryRecord> {
  return request<MemoryRecord>(apiKey, '/v1/memories', {
    method: 'POST',
    body: JSON.stringify({ text }),
  })
}

export function updatePersonalMemory(
  apiKey: string,
  memoryId: string,
  text: string,
): Promise<MemoryRecord> {
  return request<MemoryRecord>(
    apiKey,
    `/v1/memories/${encodeURIComponent(memoryId)}`,
    { method: 'PATCH', body: JSON.stringify({ text }) },
  )
}

export function deletePersonalMemory(
  apiKey: string,
  memoryId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/memories/${encodeURIComponent(memoryId)}`,
    { method: 'DELETE' },
  )
}

export function listOrganisationMemories(
  apiKey: string,
  query: MemoryListQuery = {},
): Promise<MemoryRecord[]> {
  return listMemoriesAt(apiKey, '/v1/organisation/memories', query)
}

export function createOrganisationMemory(
  apiKey: string,
  text: string,
): Promise<MemoryRecord> {
  return request<MemoryRecord>(apiKey, '/v1/organisation/memories', {
    method: 'POST',
    body: JSON.stringify({ text }),
  })
}

export function updateOrganisationMemory(
  apiKey: string,
  memoryId: string,
  text: string,
): Promise<MemoryRecord> {
  return request<MemoryRecord>(
    apiKey,
    `/v1/organisation/memories/${encodeURIComponent(memoryId)}`,
    { method: 'PATCH', body: JSON.stringify({ text }) },
  )
}

export function deleteOrganisationMemory(
  apiKey: string,
  memoryId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/organisation/memories/${encodeURIComponent(memoryId)}`,
    { method: 'DELETE' },
  )
}

async function fetchMemoryExport(
  apiKey: string,
  path: string,
): Promise<Blob> {
  const headers = new Headers({ Authorization: `Bearer ${apiKey}` })
  let response: Response
  try {
    response = await fetch(path, { headers })
  } catch (error) {
    throw new ApiError(
      0,
      'network',
      error instanceof Error ? error.message : 'network request failed',
    )
  }
  if (response.status === 401) {
    window.dispatchEvent(new Event('sf:unauthorized'))
  }
  if (!response.ok) {
    throw await parseError(response)
  }
  return response.blob()
}

export function exportPersonalMemories(apiKey: string): Promise<Blob> {
  return fetchMemoryExport(apiKey, '/v1/memories/export')
}

export function exportOrganisationMemories(apiKey: string): Promise<Blob> {
  return fetchMemoryExport(apiKey, '/v1/organisation/memories/export')
}

export function deleteAllPersonalMemories(
  apiKey: string,
): Promise<DeleteAllMemoriesResponse> {
  return request<DeleteAllMemoriesResponse>(apiKey, '/v1/memories', {
    method: 'DELETE',
    body: JSON.stringify({ confirm: 'delete all' }),
  })
}

export function deleteAllOrganisationMemories(
  apiKey: string,
): Promise<DeleteAllMemoriesResponse> {
  return request<DeleteAllMemoriesResponse>(
    apiKey,
    '/v1/organisation/memories',
    {
      method: 'DELETE',
      body: JSON.stringify({ confirm: 'delete all' }),
    },
  )
}

export function getMemorySettings(apiKey: string): Promise<MemorySettings> {
  return request<MemorySettings>(apiKey, '/v1/memories/settings')
}

export function setOrganisationMemoriesEnabled(
  apiKey: string,
  enabled: boolean,
): Promise<MemorySettings> {
  return request<MemorySettings>(
    apiKey,
    '/v1/organisation/memories/settings',
    { method: 'PUT', body: JSON.stringify({ enabled }) },
  )
}

export function setInstanceMemoriesEnabled(
  apiKey: string,
  enabled: boolean,
): Promise<MemorySettings> {
  return request<MemorySettings>(apiKey, '/v1/instance/memories', {
    method: 'PUT',
    body: JSON.stringify({ enabled }),
  })
}

export function getOrganisationDigest(
  apiKey: string,
): Promise<MemoryDigestSettings> {
  return request<MemoryDigestSettings>(
    apiKey,
    '/v1/organisation/memories/digest',
  )
}

export function setOrganisationDigest(
  apiKey: string,
  enabled: boolean,
  model: string | null,
): Promise<MemoryDigestSettings> {
  return request<MemoryDigestSettings>(
    apiKey,
    '/v1/organisation/memories/digest',
    { method: 'PUT', body: JSON.stringify({ enabled, model }) },
  )
}

export function runOrganisationDigest(
  apiKey: string,
): Promise<MemoryDigestRun> {
  return request<MemoryDigestRun>(
    apiKey,
    '/v1/organisation/memories/digest/run',
    { method: 'POST' },
  )
}
