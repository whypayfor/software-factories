import { describe, expect, it } from 'vitest'
import type { Whoami } from '../types'
import {
  canSeeSettingsPage,
  settingsBackTarget,
  settingsGroups,
  settingsPageForPath,
  settingsPath,
} from './settings'

function whoami(
  permissions: string[],
  instanceAdmin = false,
): Whoami {
  return {
    principal: { kind: 'user', id: 'usr_1' },
    org: 'org_1',
    instance_admin: instanceAdmin,
    permissions,
  }
}

const ownerPermissions = [
  'audit.view',
  'members.manage',
  'members.view',
  'pools.manage',
  'pools.view',
  'providers.manage',
  'secrets.manage',
  'service_accounts.manage',
]

const adminPermissions = [
  'members.manage',
  'members.view',
  'pools.manage',
  'pools.view',
  'providers.manage',
  'secrets.manage',
  'service_accounts.manage',
]

const memberPermissions = [
  'api_keys.manage_own',
  'pools.view',
  'sessions.create',
  'sessions.view_own',
]

const viewerPermissions = [
  'members.view',
  'pools.view',
  'sessions.view_all',
  'sessions.view_own',
]

describe('settings navigation permissions', () => {
  it('shows every group to an owner or instance admin', () => {
    const groups = settingsGroups(whoami(ownerPermissions))
    expect(groups.map((group) => group.label)).toEqual([
      'You',
      'Organisation',
      'Identity',
      'Instance',
    ])
    expect(groups[0]?.items.map((item) => item.id)).toEqual([
      'appearance',
      'api-keys',
    ])
    expect(groups[1]?.items.map((item) => item.id)).toEqual([
      'people',
      'providers',
      'audit',
    ])
    expect(groups[2]?.items.map((item) => item.id)).toEqual([
      'minions',
      'secrets',
    ])
    expect(groups[3]?.items.map((item) => item.id)).toEqual([
      'nodes',
      'github',
    ])
    expect(settingsGroups(whoami([], true)).map((group) => group.id)).toEqual(
      ['you', 'identity', 'instance'],
    )
  })

  it('shows organisation pages except audit log to an admin', () => {
    const groups = settingsGroups(whoami(adminPermissions))
    expect(groups.map((group) => group.id)).toEqual([
      'you',
      'organisation',
      'identity',
      'instance',
    ])
    expect(groups[1]?.items.map((item) => item.id)).toEqual([
      'people',
      'providers',
    ])
    expect(canSeeSettingsPage(whoami(adminPermissions), 'audit')).toBe(false)
  })

  it('hides restricted organisation entries from members but keeps minions, personal secrets and nodes', () => {
    const groups = settingsGroups(whoami(memberPermissions))
    expect(groups.map((group) => group.id)).toEqual([
      'you',
      'identity',
      'instance',
    ])
    expect(groups[1]?.items.map((item) => item.id)).toEqual([
      'minions',
      'secrets',
    ])
    expect(groups[2]?.items.map((item) => item.id)).toEqual([
      'nodes',
      'github',
    ])
    expect(canSeeSettingsPage(whoami(memberPermissions), 'people')).toBe(false)
    expect(canSeeSettingsPage(whoami(memberPermissions), 'providers')).toBe(
      false,
    )
    expect(canSeeSettingsPage(whoami(memberPermissions), 'audit')).toBe(false)
    expect(canSeeSettingsPage(whoami(memberPermissions), 'minions')).toBe(true)
    expect(canSeeSettingsPage(whoami(memberPermissions), 'secrets')).toBe(true)
    expect(canSeeSettingsPage(whoami(memberPermissions), 'nodes')).toBe(true)
    expect(canSeeSettingsPage(whoami(memberPermissions), 'github')).toBe(true)
  })

  it('shows People, minions, personal secrets and nodes to a viewer with pools.view', () => {
    const groups = settingsGroups(whoami(viewerPermissions))
    expect(groups.map((group) => group.id)).toEqual([
      'you',
      'organisation',
      'identity',
      'instance',
    ])
    expect(groups[1]?.items.map((item) => item.id)).toEqual(['people'])
    expect(groups[2]?.items.map((item) => item.id)).toEqual([
      'minions',
      'secrets',
    ])
    expect(groups[3]?.items.map((item) => item.id)).toEqual([
      'nodes',
      'github',
    ])
    expect(canSeeSettingsPage(whoami(viewerPermissions), 'people')).toBe(true)
    expect(canSeeSettingsPage(whoami(viewerPermissions), 'minions')).toBe(true)
    expect(canSeeSettingsPage(whoami(viewerPermissions), 'secrets')).toBe(true)
    expect(canSeeSettingsPage(whoami(viewerPermissions), 'nodes')).toBe(true)
    expect(canSeeSettingsPage(whoami(viewerPermissions), 'audit')).toBe(false)
  })

  it('shows minions, personal settings and GitHub when there are no permissions', () => {
    const groups = settingsGroups(whoami([]))
    expect(groups.map((group) => group.id)).toEqual([
      'you',
      'identity',
      'instance',
    ])
    expect(groups[1]?.items.map((item) => item.id)).toEqual([
      'minions',
      'secrets',
    ])
    expect(groups[2]?.items.map((item) => item.id)).toEqual(['github'])
    expect(settingsGroups(null).map((group) => group.id)).toEqual(['you'])
  })
})

describe('settings routing helpers', () => {
  it('maps settings paths to pages', () => {
    expect(settingsPageForPath('web', '/p/web/settings')).toBe('appearance')
    expect(settingsPageForPath('web', '/p/web/settings/appearance')).toBe(
      'appearance',
    )
    expect(settingsPageForPath('web', '/p/web/settings/people')).toBe('people')
    expect(settingsPageForPath('web', '/p/web/settings/providers')).toBe(
      'providers',
    )
    expect(settingsPageForPath('web', '/p/web/settings/api-keys')).toBe(
      'api-keys',
    )
    expect(settingsPageForPath('web', '/p/web/settings/github')).toBe(
      'github',
    )
    expect(settingsPageForPath('web', '/settings/github')).toBe('github')
    expect(settingsPath('web', 'github')).toBe('/settings/github')
    expect(settingsPageForPath('web', '/p/web/chats')).toBeNull()
  })

  it('returns to the stored in-app page and falls back to the project', () => {
    expect(settingsBackTarget('web', '/p/web/chats')).toBe('/p/web/chats')
    expect(settingsBackTarget('web', '/p/other/chats')).toBe('/p/web')
    expect(settingsBackTarget('web', '/p/web/settings/people')).toBe('/p/web')
    expect(settingsBackTarget('web', null)).toBe('/p/web')
  })
})
