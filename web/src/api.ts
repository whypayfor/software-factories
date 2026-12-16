import type {
  ComputerResponse,
  CreateComputerRequest,
  CreateProviderRequest,
  CreateSessionRequest,
  FileListResponse,
  FileUploadResponse,
  InboxResponse,
  LoginRequest,
  LoginResponse,
  ModelInfo,
  Project,
  PromptResponse,
  Provider,
  SessionEventsResponse,
  SessionResponse,
  SetupStatus,
  StopMode,
  TestProviderResponse,
  UpdateProviderRequest,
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

export function uploadFile(
  apiKey: string,
  computerId: string,
  path: string,
  file: File,
  onProgress: (percent: number) => void,
): Promise<FileUploadResponse> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest()
    xhr.open(
      'PUT',
      `/v1/computers/${encodeURIComponent(computerId)}/files/content?path=${encodeURIComponent(path)}`,
    )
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
          resolve(JSON.parse(xhr.responseText) as FileUploadResponse)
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

export function getSetup(apiKey: string): Promise<SetupStatus> {
  return request<SetupStatus>(apiKey, '/v1/setup')
}

export async function listModels(apiKey: string): Promise<ModelInfo[]> {
  const body = await request<{ models: ModelInfo[] }>(apiKey, '/v1/models')
  return body.models
}

export async function listProviders(apiKey: string): Promise<Provider[]> {
  const body = await request<{ providers: Provider[] }>(apiKey, '/v1/providers')
  return body.providers
}

export function createProvider(
  apiKey: string,
  body: CreateProviderRequest,
): Promise<Provider> {
  return request<Provider>(
    apiKey,
    '/v1/providers',
    { method: 'POST', body: JSON.stringify(body) },
  )
}

export function updateProvider(
  apiKey: string,
  providerId: string,
  body: UpdateProviderRequest,
): Promise<Provider> {
  return request<Provider>(
    apiKey,
    `/v1/providers/${encodeURIComponent(providerId)}`,
    { method: 'PATCH', body: JSON.stringify(body) },
  )
}

export function deleteProvider(
  apiKey: string,
  providerId: string,
): Promise<void> {
  return request<void>(
    apiKey,
    `/v1/providers/${encodeURIComponent(providerId)}`,
    { method: 'DELETE' },
  )
}

export function testProvider(
  apiKey: string,
  providerId: string,
): Promise<TestProviderResponse> {
  return request<TestProviderResponse>(
    apiKey,
    `/v1/providers/${encodeURIComponent(providerId)}/test`,
    { method: 'POST' },
  )
}
