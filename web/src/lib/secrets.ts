import type { SecretInjection, SecretRecord } from '../types'
import { formatRelativeTime } from './format'

export const SECRET_NAME_PATTERN = /^[A-Z_][A-Z0-9_]{0,127}$/
export const SECRET_NAME_MESSAGE =
  'name must match ^[A-Z_][A-Z0-9_]{0,127}$'
export const SECRET_VALUE_MESSAGE =
  'value must be between 1 and 10000 characters'
export const SECRET_HOSTS_MESSAGE = 'hosts must have between 1 and 32 entries'

export type SecretFormMode = 'create' | 'edit'

export type SecretInjectionKind = 'bearer' | 'header' | 'basic_auth'

export interface SecretFormValues {
  name: string
  value: string
  hosts: string
  injectionKind: SecretInjectionKind
  header: string
  prefix: string
  username: string
}

export type SecretFormField =
  | 'name'
  | 'value'
  | 'hosts'
  | 'header'
  | 'prefix'
  | 'username'

export type SecretFormErrors = Partial<Record<SecretFormField, string>>

export interface SecretFormPayload {
  name: string
  value: string
  hosts: string[]
  injection: SecretInjection
}

export type SecretFormResult =
  | { ok: true; payload: SecretFormPayload }
  | { ok: false; errors: SecretFormErrors }

const PUBLIC_SUFFIXES = new Set([
  'co.uk',
  'org.uk',
  'ac.uk',
  'gov.uk',
  'com.au',
  'net.au',
  'org.au',
  'edu.au',
  'co.jp',
  'ne.jp',
  'or.jp',
  'com.br',
  'com.cn',
  'com.mx',
  'co.in',
  'co.nz',
  'co.za',
  'com.sg',
  'com.hk',
  'com.tw',
  'co.kr',
  'github.io',
  'appspot.com',
  'herokuapp.com',
])

const FORBIDDEN_HEADERS = new Set([
  'host',
  'content-length',
  'transfer-encoding',
  'connection',
])

const HEADER_TOKEN_PATTERN = /^[a-z0-9!#$%&'*+\-.^_`|~]+$/

function hasControlCharacter(value: string): boolean {
  for (const char of value) {
    const code = char.codePointAt(0) ?? 0
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) return true
  }
  return false
}

function isIpAddress(value: string): boolean {
  return /^\d{1,3}(\.\d{1,3}){3}$/.test(value) || value.includes(':')
}

function isValidSecretHost(host: string): boolean {
  if (host.length === 0 || host.length > 253) return false
  let hostname = host
  if (host.startsWith('*.')) {
    const suffix = host.slice(2)
    if (
      !suffix.includes('.') ||
      PUBLIC_SUFFIXES.has(suffix) ||
      isIpAddress(suffix)
    ) {
      return false
    }
    hostname = suffix
  } else if (host.includes('*') || isIpAddress(host)) {
    return false
  }
  if (hostname.length === 0 || hostname.length > 253) return false
  return hostname.split('.').every((label) => {
    if (
      label.length === 0 ||
      label.length > 63 ||
      label.startsWith('-') ||
      label.endsWith('-')
    ) {
      return false
    }
    return [...label].every(
      (char) => (char >= 'a' && char <= 'z') || (char >= '0' && char <= '9') || char === '-',
    )
  })
}

export function parseSecretHosts(text: string): string[] {
  return text
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line !== '')
}

export function validateSecretForm(
  values: SecretFormValues,
  mode: SecretFormMode,
): SecretFormResult {
  const errors: SecretFormErrors = {}

  if (mode === 'create' && !SECRET_NAME_PATTERN.test(values.name)) {
    errors.name = SECRET_NAME_MESSAGE
  }

  if (mode === 'create' || values.value.length > 0) {
    const length = [...values.value].length
    if (length < 1 || length > 10000) {
      errors.value = SECRET_VALUE_MESSAGE
    }
  }

  const hosts = parseSecretHosts(values.hosts)
  if (hosts.length < 1 || hosts.length > 32) {
    errors.hosts = SECRET_HOSTS_MESSAGE
  } else {
    const invalid = hosts.find((host) => !isValidSecretHost(host))
    if (invalid !== undefined) {
      errors.hosts = `invalid host: ${invalid}`
    }
  }

  let injection: SecretInjection
  if (values.injectionKind === 'bearer') {
    injection = {
      kind: 'header',
      header: 'authorization',
      prefix: 'Bearer ',
    }
  } else if (values.injectionKind === 'header') {
    const header = values.header
    if (!HEADER_TOKEN_PATTERN.test(header)) {
      errors.header = 'header must be a valid lowercase token'
    } else if (FORBIDDEN_HEADERS.has(header)) {
      errors.header = `header is not allowed: ${header}`
    }
    if (hasControlCharacter(values.prefix)) {
      errors.prefix = 'header prefix must not contain control characters'
    }
    injection = { kind: 'header', header, prefix: values.prefix }
  } else {
    injection = { kind: 'basic_auth', username: values.username }
  }

  if (Object.keys(errors).length > 0) {
    return { ok: false, errors }
  }
  return {
    ok: true,
    payload: {
      name: values.name,
      value: values.value,
      hosts,
      injection,
    },
  }
}

export interface SecretApiErrorMapping {
  errors: SecretFormErrors
  formError: string | null
}

export function mapSecretApiError(error: unknown): SecretApiErrorMapping {
  const message =
    error instanceof Error && error.message
      ? error.message
      : 'Could not save the secret.'
  const lower = message.toLowerCase()
  if (lower.startsWith('name ')) {
    return { errors: { name: message }, formError: null }
  }
  if (lower.startsWith('value ')) {
    return { errors: { value: message }, formError: null }
  }
  if (lower.startsWith('hosts ') || lower.startsWith('invalid host:')) {
    return { errors: { hosts: message }, formError: null }
  }
  if (lower.startsWith('header prefix')) {
    return { errors: { prefix: message }, formError: null }
  }
  if (lower.startsWith('header ')) {
    return { errors: { header: message }, formError: null }
  }
  return { errors: {}, formError: message }
}

export function overriddenOrgSecretIds(
  orgSecrets: readonly Pick<SecretRecord, 'id' | 'name'>[],
  personalSecrets: readonly Pick<SecretRecord, 'id' | 'name'>[],
): Set<string> {
  const personalNames = new Set(personalSecrets.map((secret) => secret.name))
  return new Set(
    orgSecrets
      .filter((secret) => personalNames.has(secret.name))
      .map((secret) => secret.id),
  )
}

export function describeSecretInjection(injection: SecretInjection): string {
  if (injection.kind === 'basic_auth') {
    return `Basic auth as ${injection.username}`
  }
  if (
    injection.header === 'authorization' &&
    injection.prefix === 'Bearer '
  ) {
    return 'Bearer'
  }
  if (injection.prefix === '') return `Header ${injection.header}`
  return `Header ${injection.header} with prefix ${JSON.stringify(injection.prefix)}`
}

export function describeSecretLastUsed(
  lastUsedAt: string | null,
  now = Date.now(),
): string {
  return lastUsedAt ? formatRelativeTime(lastUsedAt, now) : 'never'
}

export function injectionFormValues(
  injection: SecretInjection,
): Pick<SecretFormValues, 'injectionKind' | 'header' | 'prefix' | 'username'> {
  if (injection.kind === 'basic_auth') {
    return {
      injectionKind: 'basic_auth',
      header: '',
      prefix: '',
      username: injection.username,
    }
  }
  if (
    injection.header === 'authorization' &&
    injection.prefix === 'Bearer '
  ) {
    return {
      injectionKind: 'bearer',
      header: 'authorization',
      prefix: 'Bearer ',
      username: '',
    }
  }
  return {
    injectionKind: 'header',
    header: injection.header,
    prefix: injection.prefix,
    username: '',
  }
}
