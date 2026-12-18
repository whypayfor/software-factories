import type {
  ComputerResponse,
  CreateComputerRequest,
  EgressDefault,
  EgressPolicy,
} from '../types'

export const DEFAULT_VCPUS = 2
export const DEFAULT_MEMORY_MIB = 2048
export const DEFAULT_DISK_GIB = 10
export const DEFAULT_TTL_SECS = 3600
export const MIN_TTL_SECS = 60
export const MAX_TTL_SECS = 43_200
export const MAX_EGRESS_HOSTS = 256
export const MAX_ENV_ENTRIES = 64
export const MAX_ENV_BYTES = 32 * 1024
export const DEFAULT_IMAGE = 'sf/dev'

export interface EnvRow {
  id: string
  key: string
  value: string
}

export interface ComputerFormValues {
  name: string
  image: string
  vcpus: string
  memoryMib: string
  diskGib: string
  persistent: boolean
  ttlSecs: string
  env: EnvRow[]
  egressDefault: EgressDefault
  allowHosts: string
  denyHosts: string
}

export interface ComputerFormErrors {
  image?: string
  vcpus?: string
  memory_mib?: string
  disk_gib?: string
  ttl_secs?: string
  env?: string
  envRows?: Record<string, string>
  allow_hosts?: string
  deny_hosts?: string
  form?: string
}

export type ComputerFormField =
  | 'image'
  | 'vcpus'
  | 'memory_mib'
  | 'disk_gib'
  | 'ttl_secs'
  | 'env'
  | 'allow_hosts'
  | 'deny_hosts'
  | 'form'

/** Returns a blank computer creation form. */
export function emptyComputerForm(): ComputerFormValues {
  return {
    name: '',
    image: '',
    vcpus: '',
    memoryMib: '',
    diskGib: '',
    persistent: false,
    ttlSecs: '',
    env: [],
    egressDefault: 'deny',
    allowHosts: '',
    denyHosts: '',
  }
}

/** Appends an empty environment variable row. */
export function appendEnvRow(rows: EnvRow[], id: string): EnvRow[] {
  return [...rows, { id, key: '', value: '' }]
}

/** Edits one field of an environment variable row. */
export function editEnvRow(
  rows: EnvRow[],
  id: string,
  field: 'key' | 'value',
  value: string,
): EnvRow[] {
  return rows.map((row) =>
    row.id === id ? { ...row, [field]: value } : row,
  )
}

/** Removes an environment variable row. */
export function removeEnvRow(rows: EnvRow[], id: string): EnvRow[] {
  return rows.filter((row) => row.id !== id)
}

/** Parses a comma or newline separated host list. */
export function parseHostList(text: string): string[] {
  return text
    .split(/[\n,]+/)
    .map((host) => host.trim())
    .filter((host) => host.length > 0)
}

/** Formats the remaining lifetime of an ephemeral computer. */
export function formatLifetimeRemaining(
  ttlSecs: number,
  createdAt: string,
  nowMs: number,
): string {
  const createdMs = Date.parse(createdAt)
  if (Number.isNaN(createdMs)) return 'unknown'
  const remainingMs = createdMs + ttlSecs * 1000 - nowMs
  if (remainingMs <= 0) return 'expired'
  const totalSeconds = Math.floor(remainingMs / 1000)
  const hours = Math.floor(totalSeconds / 3600)
  const minutes = Math.floor((totalSeconds % 3600) / 60)
  const seconds = totalSeconds % 60
  if (hours > 0) {
    return minutes > 0 ? `${hours}h ${minutes}m` : `${hours}h`
  }
  if (minutes > 0) return `${minutes}m`
  return `${seconds}s`
}

/** Formats a computer's retention for the list. */
export function formatComputerLifetime(
  computer: Pick<ComputerResponse, 'persistent' | 'ttl_secs' | 'created_at'>,
  nowMs: number,
): string {
  if (computer.persistent) return 'Persistent'
  if (computer.ttl_secs === null) return 'unknown'
  const remaining = formatLifetimeRemaining(
    computer.ttl_secs,
    computer.created_at,
    nowMs,
  )
  if (remaining === 'expired') return 'expired'
  if (remaining === 'unknown') return 'unknown'
  return `${remaining} left`
}

/** Maps a computer state to its dither dot density. */
export function computerStateDot(state: string): number {
  switch (state) {
    case 'running':
      return 1
    case 'pending':
    case 'creating':
    case 'crashed':
      return 0.65
    case 'paused':
    case 'suspended':
      return 0.45
    case 'failed':
      return 0.35
    case 'stopped':
    case 'destroyed':
      return 0.25
    default:
      return 0.25
  }
}

export function parseOptionalInteger(value: string): number | null | 'invalid' {
  const trimmed = value.trim()
  if (trimmed === '') return null
  if (!/^\d+$/.test(trimmed)) return 'invalid'
  const parsed = Number(trimmed)
  if (!Number.isSafeInteger(parsed)) return 'invalid'
  return parsed
}

function isValidDigest(digest: string): boolean {
  const hex = digest.startsWith('sha256:') ? digest.slice(7) : ''
  return hex.length === 64 && /^[0-9a-fA-F]+$/.test(hex)
}

function isValidTag(tag: string): boolean {
  return /^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$/.test(tag)
}

function isValidRegistry(registry: string): boolean {
  const colon = registry.lastIndexOf(':')
  let host = registry
  if (colon !== -1) {
    const port = registry.slice(colon + 1)
    if (!/^\d+$/.test(port) || Number(port) > 65_535) return false
    host = registry.slice(0, colon)
  }
  if (host.length === 0 || host.length > 253) return false
  return host.split('.').every(
    (label) =>
      label.length > 0 &&
      label.length <= 63 &&
      !label.startsWith('-') &&
      !label.endsWith('-') &&
      /^[A-Za-z0-9-]+$/.test(label),
  )
}

function isValidRepoComponent(component: string): boolean {
  if (!/^[a-z0-9][a-z0-9._-]*$/.test(component)) return false
  if (/[._-]$/.test(component)) return false
  if (/[._-]{2}/.test(component)) return false
  return true
}

function isValidImageReference(reference: string): boolean {
  if (reference.length === 0 || reference.length > 512) return false
  const colon = reference.lastIndexOf(':')
  const slash = reference.lastIndexOf('/')
  let name = reference
  if (colon !== -1 && (slash === -1 || colon > slash)) {
    const tag = reference.slice(colon + 1)
    if (!isValidTag(tag)) return false
    name = reference.slice(0, colon)
  }
  if (name.length === 0) return false
  const components = name.split('/')
  if (components.length === 0 || components.some((part) => part.length === 0)) {
    return false
  }
  const first = components[0]!
  if (first.includes('.') || first.includes(':') || first === 'localhost') {
    if (!isValidRegistry(first)) return false
    if (components.length < 2) return false
    return components.slice(1).every(isValidRepoComponent)
  }
  return components.every(isValidRepoComponent)
}

function validateImage(value: string): string | undefined {
  const trimmed = value.trim()
  if (trimmed === '') return undefined
  const at = trimmed.indexOf('@')
  let reference = trimmed
  if (at !== -1) {
    const digest = trimmed.slice(at + 1)
    reference = trimmed.slice(0, at)
    if (!isValidDigest(digest)) {
      return 'image digest must be sha256 followed by 64 hex characters'
    }
  }
  if (!isValidImageReference(reference)) {
    return `invalid image reference: ${reference}`
  }
  return undefined
}

function isValidEnvName(name: string): boolean {
  return /^[A-Za-z_][A-Za-z0-9_]*$/.test(name)
}

function isIpv4(hostname: string): boolean {
  const parts = hostname.split('.')
  if (parts.length !== 4) return false
  return parts.every(
    (part) =>
      /^\d{1,3}$/.test(part) &&
      !(part.length > 1 && part.startsWith('0')) &&
      Number(part) <= 255,
  )
}

/** Checks whether a host is accepted by the server's egress validator. */
export function isValidEgressHost(host: string): boolean {
  const hostname = host.startsWith('*.') ? host.slice(2) : host
  if (hostname.length === 0 || hostname.length > 253) return false
  if (isIpv4(hostname)) return false
  return hostname.split('.').every(
    (label) =>
      label.length > 0 &&
      label.length <= 63 &&
      !label.startsWith('-') &&
      !label.endsWith('-') &&
      /^[A-Za-z0-9-]+$/.test(label),
  )
}

function validateHosts(
  field: 'allow_hosts' | 'deny_hosts',
  hosts: string[],
): string | undefined {
  if (hosts.length > MAX_EGRESS_HOSTS) {
    return `${field} must have at most ${MAX_EGRESS_HOSTS} entries`
  }
  for (const host of hosts) {
    if (!isValidEgressHost(host)) {
      return `invalid host in ${field}: ${host}`
    }
  }
  return undefined
}

/** Validates the computer form using the server's rules. */
export function validateComputerForm(
  values: ComputerFormValues,
): ComputerFormErrors {
  const errors: ComputerFormErrors = {}

  const imageError = validateImage(values.image)
  if (imageError) errors.image = imageError

  const vcpus = parseOptionalInteger(values.vcpus)
  if (vcpus === 'invalid' || (vcpus !== null && (vcpus < 1 || vcpus > 64))) {
    errors.vcpus = 'vcpus must be between 1 and 64'
  }
  const memory = parseOptionalInteger(values.memoryMib)
  if (
    memory === 'invalid' ||
    (memory !== null && (memory < 128 || memory > 262_144))
  ) {
    errors.memory_mib = 'memory_mib must be between 128 and 262144'
  }
  const disk = parseOptionalInteger(values.diskGib)
  if (
    disk === 'invalid' ||
    (disk !== null && (disk < 1 || disk > 1024))
  ) {
    errors.disk_gib = 'disk_gib must be between 1 and 1024'
  }

  if (!values.persistent) {
    const ttl = parseOptionalInteger(values.ttlSecs)
    if (
      ttl === 'invalid' ||
      (ttl !== null && (ttl < MIN_TTL_SECS || ttl > MAX_TTL_SECS))
    ) {
      errors.ttl_secs = `ttl_secs must be between ${MIN_TTL_SECS} and ${MAX_TTL_SECS}`
    }
  }

  const seen = new Set<string>()
  const rowErrors: Record<string, string> = {}
  let envCount = 0
  let envBytes = 0
  for (const row of values.env) {
    if (row.key === '' && row.value === '') continue
    if (row.key === '') {
      rowErrors[row.id] = 'environment variable name is required'
      continue
    }
    if (!isValidEnvName(row.key)) {
      rowErrors[row.id] = `invalid environment variable name: ${row.key}`
      continue
    }
    if (row.key.startsWith('SF_')) {
      rowErrors[row.id] =
        `environment variable names may not start with SF_: ${row.key}`
      continue
    }
    if (seen.has(row.key)) {
      rowErrors[row.id] = `duplicate environment variable: ${row.key}`
      continue
    }
    seen.add(row.key)
    envCount += 1
    envBytes += row.key.length + row.value.length
  }
  if (envCount > MAX_ENV_ENTRIES) {
    errors.env = `env must have at most ${MAX_ENV_ENTRIES} entries`
  } else if (envBytes > MAX_ENV_BYTES) {
    errors.env = `env exceeds ${MAX_ENV_BYTES} bytes`
  }
  if (Object.keys(rowErrors).length > 0) errors.envRows = rowErrors

  const allowError = validateHosts(
    'allow_hosts',
    parseHostList(values.allowHosts),
  )
  if (allowError) errors.allow_hosts = allowError
  const denyError = validateHosts('deny_hosts', parseHostList(values.denyHosts))
  if (denyError) errors.deny_hosts = denyError

  return errors
}

/** Builds the create-computer request from a valid form. */
export function buildCreateComputerRequest(
  values: ComputerFormValues,
): CreateComputerRequest {
  const request: CreateComputerRequest = {}
  const name = values.name.trim()
  if (name !== '') request.name = name
  const image = values.image.trim()
  if (image !== '') request.image = image

  const resources: NonNullable<CreateComputerRequest['resources']> = {}
  const vcpus = parseOptionalInteger(values.vcpus)
  if (typeof vcpus === 'number') resources.vcpus = vcpus
  const memory = parseOptionalInteger(values.memoryMib)
  if (typeof memory === 'number') resources.memory_mib = memory
  const disk = parseOptionalInteger(values.diskGib)
  if (typeof disk === 'number') resources.disk_gib = disk
  if (Object.keys(resources).length > 0) request.resources = resources

  request.persistent = values.persistent
  if (!values.persistent) {
    const ttl = parseOptionalInteger(values.ttlSecs)
    if (typeof ttl === 'number') request.ttl_secs = ttl
  }

  const env: Record<string, string> = {}
  for (const row of values.env) {
    if (row.key === '' && row.value === '') continue
    env[row.key] = row.value
  }
  if (Object.keys(env).length > 0) request.env = env

  const egress: EgressPolicy = {
    default: values.egressDefault,
    allow_hosts: parseHostList(values.allowHosts),
    deny_hosts: parseHostList(values.denyHosts),
  }
  request.egress = egress
  return request
}

/** Maps a server error message to the form field it concerns. */
export function computerErrorField(message: string): ComputerFormField {
  if (message.includes('vcpus')) return 'vcpus'
  if (message.includes('memory_mib')) return 'memory_mib'
  if (message.includes('disk_gib')) return 'disk_gib'
  if (message.includes('image')) return 'image'
  if (message.includes('ttl_secs')) return 'ttl_secs'
  if (message.includes('allow_hosts')) return 'allow_hosts'
  if (message.includes('deny_hosts')) return 'deny_hosts'
  if (message.includes('environment variable') || message.includes('env')) {
    return 'env'
  }
  return 'form'
}
