import { ApiError } from '../api'
import type { CreateGithubAppManifestRequest, Whoami } from '../types'
import { hasPermission } from './settings'

export const GITHUB_PERMISSIONS = {
  instanceManage: 'instance.manage',
  githubManage: 'github.manage',
} as const

export interface GithubAppFormValues {
  name: string
  githubOrg: string
  enterprise: boolean
  host: string
  publicOrgs: boolean
}

export interface GithubAppFormErrors {
  name?: string
  host?: string
}

export interface GithubManifestForm {
  action: string
  manifest: string
}

export interface GithubCallbackQuery {
  code: string
  state: string
  installationId: number | undefined
}

export function normalizeGithubHost(raw: string): string {
  const trimmed = raw.trim().replace(/\/+$/, '')
  if (!trimmed) return ''
  if (/^https?:\/\//i.test(trimmed)) return trimmed
  return `https://${trimmed}`
}

export function validateGithubAppForm(
  values: GithubAppFormValues,
): GithubAppFormErrors {
  const errors: GithubAppFormErrors = {}
  const name = values.name.trim()
  if (!name) {
    errors.name = 'Enter an app name.'
  } else if (name.length > 100) {
    errors.name = 'App name must be 100 characters or fewer.'
  }
  if (values.enterprise) {
    const host = normalizeGithubHost(values.host)
    if (!host) {
      errors.host = 'Enter the GitHub Enterprise Server host.'
    } else {
      try {
        const parsed = new URL(host)
        const pathOk = parsed.pathname === '' || parsed.pathname === '/'
        if (
          !matchesHttp(parsed.protocol) ||
          !parsed.hostname ||
          !pathOk ||
          parsed.username ||
          parsed.password ||
          parsed.search ||
          parsed.hash
        ) {
          errors.host = 'Enter a host with no path, for example ghe.example.com.'
        }
      } catch {
        errors.host = 'Enter a valid GitHub Enterprise Server host.'
      }
    }
  }
  return errors
}

function matchesHttp(protocol: string): boolean {
  return protocol === 'http:' || protocol === 'https:'
}

export function buildGithubManifestRequest(
  values: GithubAppFormValues,
  origin: string,
): CreateGithubAppManifestRequest {
  const request: CreateGithubAppManifestRequest = {
    name: values.name.trim(),
    origin,
    public: values.publicOrgs,
  }
  const githubOrg = values.githubOrg.trim()
  if (githubOrg) request.github_org = githubOrg
  if (values.enterprise) {
    const webUrl = normalizeGithubHost(values.host)
    if (webUrl) request.web_url = webUrl
  }
  return request
}

export function buildGithubManifestForm(
  postUrl: string,
  manifest: unknown,
  state: string,
): GithubManifestForm {
  const action = new URL(postUrl)
  action.searchParams.set('state', state)
  return {
    action: action.toString(),
    manifest: JSON.stringify(manifest),
  }
}

export function githubInstallationSettingsUrl(
  webUrl: string,
  installationId: number,
): string {
  return `${webUrl.replace(/\/+$/, '')}/settings/installations/${installationId}`
}

export function githubAccountKindLabel(
  kind: 'organization' | 'user',
): string {
  return kind === 'organization' ? 'Organisation' : 'User account'
}

export function canCreateGithubApp(
  whoami: Whoami | null | undefined,
): boolean {
  if (!whoami) return false
  return (
    whoami.instance_admin ||
    hasPermission(whoami, GITHUB_PERMISSIONS.instanceManage)
  )
}

export function canManageGithub(
  whoami: Whoami | null | undefined,
): boolean {
  if (!whoami) return false
  return (
    whoami.instance_admin ||
    hasPermission(whoami, GITHUB_PERMISSIONS.githubManage)
  )
}

const LINK_REFUSAL_MESSAGES: Record<string, string> = {
  not_org_admin:
    'You need to be an admin of the GitHub organisation to link this installation.',
  already_linked: 'This installation is already linked to an organisation.',
  installation_not_visible:
    'That installation is not visible to your GitHub account.',
  wrong_user:
    'This link was started by a different user. Start again from the GitHub settings page.',
  state_expired:
    'The link request expired. Start again from the GitHub settings page.',
  state_used:
    'This link request was already used. Start again from the GitHub settings page.',
  invalid_state:
    'The link request is invalid. Start again from the GitHub settings page.',
  no_installation:
    'No GitHub App installation was found that you administer.',
  multiple_installations:
    'You administer more than one GitHub App installation, so it cannot be linked automatically.',
  not_account_owner:
    'You need to be the owner of the GitHub account to link this installation.',
  oauth_failed: 'GitHub sign-in failed. Try again.',
}

export function githubLinkRefusalMessage(
  reason: string | null | undefined,
): string {
  if (reason && Object.hasOwn(LINK_REFUSAL_MESSAGES, reason)) {
    return LINK_REFUSAL_MESSAGES[reason] ?? 'Could not link the GitHub installation. Try again.'
  }
  return 'Could not link the GitHub installation. Try again.'
}

export interface GithubOAuthCallbackOutcome {
  message: string
  action: 'link' | null
}

export function githubOAuthCallbackOutcome(
  reason: string | null | undefined,
  installationId: number | undefined,
): GithubOAuthCallbackOutcome {
  if (reason === 'missing_state' && installationId !== undefined) {
    return {
      message:
        'The GitHub App is installed, but it is not linked to this organisation yet.',
      action: 'link',
    }
  }
  return { message: githubLinkRefusalMessage(reason), action: null }
}

export type OnceCallbackGuard = <T>(
  task: () => Promise<T>,
) => Promise<T> | null

export function createOnceCallbackGuard(): OnceCallbackGuard {
  let started = false
  return (task) => {
    if (started) return null
    started = true
    return task()
  }
}

export function parseGithubCallbackQuery(search: string): GithubCallbackQuery {
  const params = new URLSearchParams(search)
  const code = params.get('code')?.trim() ?? ''
  const state = params.get('state')?.trim() ?? ''
  const rawInstallation = params.get('installation_id')?.trim() ?? ''
  let installationId: number | undefined
  if (/^\d+$/.test(rawInstallation)) {
    const parsed = Number(rawInstallation)
    if (Number.isSafeInteger(parsed)) installationId = parsed
  }
  return { code, state, installationId }
}

export function githubErrorMessage(
  error: unknown,
  fallback: string,
): string {
  if (error instanceof ApiError) {
    if (error.code === 'network') return 'Could not reach the server.'
    return error.message || fallback
  }
  return error instanceof Error && error.message ? error.message : fallback
}
