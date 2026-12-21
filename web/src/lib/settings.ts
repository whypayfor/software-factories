import {
  Bot,
  Box,
  Cloud,
  GitBranch,
  KeyRound,
  Lock,
  Mic,
  Palette,
  Plug,
  ScrollText,
  Server,
  Users,
  type LucideIcon,
} from 'lucide-react'
import type { Whoami } from '../types'

export type SettingsPageId =
  | 'appearance'
  | 'api-keys'
  | 'people'
  | 'providers'
  | 'models'
  | 'audit'
  | 'minions'
  | 'secrets'
  | 'integrations'
  | 'nodes'
  | 'github'
  | 'voice'

export type SettingsGroupId = 'you' | 'organisation' | 'instance'

export interface SettingsNavItem {
  id: SettingsPageId
  label: string
  icon: LucideIcon
}

export interface SettingsNavGroup {
  id: SettingsGroupId
  label: string
  items: SettingsNavItem[]
}

export const SETTINGS_RETURN_KEY = 'sf.settings.return'

export const SETTINGS_PERMISSIONS = {
  membersView: 'members.view',
  membersManage: 'members.manage',
  providersManage: 'providers.manage',
  auditView: 'audit.view',
  serviceAccountsManage: 'service_accounts.manage',
  secretsManage: 'secrets.manage',
  poolsView: 'pools.view',
  poolsManage: 'pools.manage',
  apiKeysManageAll: 'api_keys.manage_all',
  apiKeysManageOwn: 'api_keys.manage_own',
} as const

export function hasPermission(
  whoami: Whoami | null | undefined,
  permission: string,
): boolean {
  return whoami?.permissions.includes(permission) ?? false
}

export function canSeeSettingsPage(
  whoami: Whoami | null | undefined,
  pageId: SettingsPageId,
): boolean {
  if (!whoami) return false
  switch (pageId) {
    case 'appearance':
    case 'api-keys':
      return true
    case 'people':
      return hasPermission(whoami, SETTINGS_PERMISSIONS.membersView)
    case 'providers':
      return whoami.instance_admin === true
    case 'models':
      return hasPermission(whoami, SETTINGS_PERMISSIONS.providersManage)
    case 'audit':
      return hasPermission(whoami, SETTINGS_PERMISSIONS.auditView)
    case 'minions':
    case 'secrets':
    case 'integrations':
      return true
    case 'github':
      return (
        whoami.instance_admin ||
        hasPermission(whoami, 'instance.manage')
      )
    case 'nodes':
      return (
        whoami.instance_admin ||
        hasPermission(whoami, SETTINGS_PERMISSIONS.poolsView)
      )
    case 'voice':
      return whoami.instance_admin === true
  }
}

export function settingsGroups(
  whoami: Whoami | null | undefined,
): SettingsNavGroup[] {
  const groups: SettingsNavGroup[] = [
    {
      id: 'you',
      label: 'You',
      items: [
        { id: 'appearance', label: 'Appearance', icon: Palette },
        { id: 'api-keys', label: 'API keys', icon: KeyRound },
      ],
    },
  ]
  const organisation: SettingsNavItem[] = []
  if (canSeeSettingsPage(whoami, 'people')) {
    organisation.push({ id: 'people', label: 'People', icon: Users })
  }
  if (canSeeSettingsPage(whoami, 'minions')) {
    organisation.push({ id: 'minions', label: 'Minions', icon: Bot })
  }
  if (canSeeSettingsPage(whoami, 'secrets')) {
    organisation.push({ id: 'secrets', label: 'Secrets', icon: Lock })
  }
  if (canSeeSettingsPage(whoami, 'models')) {
    organisation.push({ id: 'models', label: 'Models', icon: Box })
  }
  if (canSeeSettingsPage(whoami, 'integrations')) {
    organisation.push({
      id: 'integrations',
      label: 'Integrations',
      icon: Plug,
    })
  }
  if (canSeeSettingsPage(whoami, 'audit')) {
    organisation.push({ id: 'audit', label: 'Audit log', icon: ScrollText })
  }
  if (organisation.length > 0) {
    groups.push({
      id: 'organisation',
      label: 'Organisation',
      items: organisation,
    })
  }
  const instance: SettingsNavItem[] = []
  if (canSeeSettingsPage(whoami, 'providers')) {
    instance.push({
      id: 'providers',
      label: 'Model providers',
      icon: Cloud,
    })
  }
  if (canSeeSettingsPage(whoami, 'nodes')) {
    instance.push({ id: 'nodes', label: 'Nodes', icon: Server })
  }
  if (canSeeSettingsPage(whoami, 'github')) {
    instance.push({ id: 'github', label: 'GitHub', icon: GitBranch })
  }
  if (canSeeSettingsPage(whoami, 'voice')) {
    instance.push({ id: 'voice', label: 'Voice dictation', icon: Mic })
  }
  if (instance.length > 0) {
    groups.push({
      id: 'instance',
      label: 'Instance',
      items: instance,
    })
  }
  return groups
}

export function settingsPath(slug: string, pageId: SettingsPageId): string {
  if (pageId === 'github') return '/settings/github'
  if (pageId === 'integrations') return '/settings/integrations'
  return `/p/${slug}/settings/${pageId}`
}

export function settingsPageForPath(
  slug: string,
  pathname: string,
): SettingsPageId | null {
  const base = `/p/${slug}/settings`
  const normalized = pathname.replace(/\/+$/, '')
  if (normalized === '/settings/github') return 'github'
  if (normalized === '/settings/integrations') return 'integrations'
  if (normalized === base || normalized === `${base}/appearance`) {
    return 'appearance'
  }
  const rest = normalized.startsWith(`${base}/`)
    ? normalized.slice(base.length + 1).split('/')[0]
    : null
  switch (rest) {
    case 'appearance':
    case 'api-keys':
    case 'people':
    case 'providers':
    case 'models':
    case 'audit':
    case 'minions':
    case 'secrets':
    case 'integrations':
    case 'nodes':
    case 'github':
    case 'voice':
      return rest
    default:
      return null
  }
}

export function settingsBackTarget(
  slug: string,
  stored: string | null | undefined,
): string {
  const prefix = `/p/${slug}`
  if (
    stored &&
    (stored === prefix || stored.startsWith(`${prefix}/`)) &&
    !stored.startsWith(`${prefix}/settings`)
  ) {
    return stored
  }
  return prefix
}
