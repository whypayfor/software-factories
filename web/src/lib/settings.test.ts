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
  orgName: string | null = 'Acme',
): Whoami {
  return {
    principal: { kind: 'user', id: 'usr_1' },
    org: 'org_1',
    org_name: orgName,
    user: { email: 'user@example.com', name: 'User' },
    instance_admin: instanceAdmin,
    permissions,
  }
}

const serviceAccountWhoami = (
  permissions: string[],
  instanceAdmin = false,
): Whoami => ({
  principal: { kind: 'service_account', id: 'sva_1' },
  org: 'org_1',
  org_name: 'Acme',
  user: null,
  instance_admin: instanceAdmin,
  permissions,
})

const ownerPermissions = [
  'api_keys.manage_all',
  'api_keys.manage_own',
  'audit.view',
  'github.manage',
  'members.manage',
  'members.view',
  'memories.manage_all',
  'memories.manage_own',
  'memories.view',
  'pools.manage',
  'pools.view',
  'providers.manage',
  'secrets.manage',
  'service_accounts.manage',
]

const adminPermissions = [
  'api_keys.manage_all',
  'api_keys.manage_own',
  'github.manage',
  'members.manage',
  'members.view',
  'memories.manage_all',
  'memories.manage_own',
  'memories.view',
  'pools.manage',
  'pools.view',
  'providers.manage',
  'secrets.manage',
  'service_accounts.manage',
]

const memberPermissions = [
  'api_keys.manage_own',
  'memories.manage_own',
  'memories.view',
  'pools.view',
  'sessions.create',
  'sessions.view_own',
]

const viewerPermissions = [
  'members.view',
  'memories.view',
  'pools.view',
  'sessions.view_all',
  'sessions.view_own',
]

describe('settings navigation permissions', () => {
  it('shows the three groups in order to an owner', () => {
    const groups = settingsGroups(whoami(ownerPermissions))
    expect(groups.map((group) => group.id)).toEqual([
      'you',
      'organisation',
      'instance',
    ])
    expect(groups.map((group) => group.label)).toEqual([
      'You',
      'Organisation',
      'Instance',
    ])
    expect(groups[0]?.items.map((item) => item.id)).toEqual([
      'appearance',
      'api-keys',
      'memories',
    ])
    expect(groups[1]?.items.map((item) => item.id)).toEqual([
      'people',
      'minions',
      'secrets',
      'organisation-memories',
      'models',
      'integrations',
      'audit',
    ])
    expect(groups[2]?.items.map((item) => item.id)).toEqual(['nodes'])
    expect(canSeeSettingsPage(whoami(ownerPermissions), 'providers')).toBe(
      false,
    )
    expect(canSeeSettingsPage(whoami(ownerPermissions), 'models')).toBe(true)
  })

  it('gives every settings item an icon for an instance admin', () => {
    const groups = settingsGroups(whoami(ownerPermissions, true))
    expect(groups.map((group) => group.id)).toEqual([
      'you',
      'organisation',
      'instance',
    ])
    const items = groups.flatMap((group) => group.items)
    expect(items.map((item) => item.id)).toEqual([
      'appearance',
      'api-keys',
      'memories',
      'people',
      'minions',
      'secrets',
      'organisation-memories',
      'models',
      'integrations',
      'audit',
      'providers',
      'nodes',
      'github',
      'voice',
      'instance-memories',
    ])
    for (const item of items) {
      expect(item.icon).toBeDefined()
    }
  })

  it('omits audit log and GitHub for an organisation admin', () => {
    const groups = settingsGroups(whoami(adminPermissions))
    expect(groups.map((group) => group.id)).toEqual([
      'you',
      'organisation',
      'instance',
    ])
    expect(groups[1]?.items.map((item) => item.id)).toEqual([
      'people',
      'minions',
      'secrets',
      'organisation-memories',
      'models',
      'integrations',
    ])
    expect(groups[2]?.items.map((item) => item.id)).toEqual(['nodes'])
    expect(canSeeSettingsPage(whoami(adminPermissions), 'audit')).toBe(false)
    expect(canSeeSettingsPage(whoami(adminPermissions), 'integrations')).toBe(
      true,
    )
  })

  it('shows organisation and nodes to a member but hides restricted pages', () => {
    const member = whoami(memberPermissions)
    const groups = settingsGroups(member)
    expect(groups.map((group) => group.id)).toEqual([
      'you',
      'organisation',
      'instance',
    ])
    expect(groups[1]?.items.map((item) => item.id)).toEqual([
      'minions',
      'secrets',
      'organisation-memories',
      'integrations',
    ])
    expect(groups[2]?.items.map((item) => item.id)).toEqual(['nodes'])
    expect(canSeeSettingsPage(member, 'people')).toBe(false)
    expect(canSeeSettingsPage(member, 'providers')).toBe(false)
    expect(canSeeSettingsPage(member, 'models')).toBe(false)
    expect(canSeeSettingsPage(member, 'audit')).toBe(false)
    expect(canSeeSettingsPage(member, 'github')).toBe(false)
    expect(canSeeSettingsPage(member, 'integrations')).toBe(true)
    expect(canSeeSettingsPage(member, 'minions')).toBe(true)
    expect(canSeeSettingsPage(member, 'secrets')).toBe(true)
    expect(canSeeSettingsPage(member, 'nodes')).toBe(true)
    expect(canSeeSettingsPage(member, 'voice')).toBe(false)
    expect(canSeeSettingsPage(member, 'memories')).toBe(true)
    expect(canSeeSettingsPage(member, 'organisation-memories')).toBe(true)
    expect(canSeeSettingsPage(member, 'instance-memories')).toBe(false)
  })

  it('shows People and nodes to a viewer', () => {
    const viewer = whoami(viewerPermissions)
    const groups = settingsGroups(viewer)
    expect(groups.map((group) => group.id)).toEqual([
      'you',
      'organisation',
      'instance',
    ])
    expect(groups[1]?.items.map((item) => item.id)).toEqual([
      'people',
      'minions',
      'secrets',
      'organisation-memories',
      'integrations',
    ])
    expect(groups[2]?.items.map((item) => item.id)).toEqual(['nodes'])
    expect(canSeeSettingsPage(viewer, 'people')).toBe(true)
    expect(canSeeSettingsPage(viewer, 'integrations')).toBe(true)
    expect(canSeeSettingsPage(viewer, 'audit')).toBe(false)
    expect(canSeeSettingsPage(viewer, 'github')).toBe(false)
    expect(canSeeSettingsPage(viewer, 'memories')).toBe(true)
    expect(canSeeSettingsPage(viewer, 'organisation-memories')).toBe(true)
  })

  it('shows GitHub and voice under Instance only to instance admins', () => {
    const admin = settingsGroups(whoami(ownerPermissions, true))
    expect(admin[2]?.items.map((item) => item.id)).toEqual([
      'providers',
      'nodes',
      'github',
      'voice',
      'instance-memories',
    ])
    expect(canSeeSettingsPage(whoami(ownerPermissions, true), 'voice')).toBe(
      true,
    )
    expect(
      canSeeSettingsPage(whoami(ownerPermissions, true), 'instance-memories'),
    ).toBe(true)
    expect(admin[1]?.items.map((item) => item.id)).toEqual([
      'people',
      'minions',
      'secrets',
      'organisation-memories',
      'models',
      'integrations',
      'audit',
    ])
    const instanceManager = settingsGroups(
      whoami([...memberPermissions, 'instance.manage'], false, 'Acme'),
    )
    expect(instanceManager[2]?.items.map((item) => item.id)).toEqual([
      'nodes',
      'github',
    ])
    expect(
      canSeeSettingsPage(
        whoami([...memberPermissions, 'instance.manage'], false),
        'voice',
      ),
    ).toBe(false)
    expect(
      canSeeSettingsPage(
        whoami([...memberPermissions, 'instance.manage'], false),
        'instance-memories',
      ),
    ).toBe(false)
    expect(instanceManager[1]?.items.map((item) => item.id)).toEqual([
      'minions',
      'secrets',
      'organisation-memories',
      'integrations',
    ])
  })

  it('hides the Instance group when it has no visible pages', () => {
    const groups = settingsGroups(whoami([]))
    expect(groups.map((group) => group.id)).toEqual(['you', 'organisation'])
    expect(groups[1]?.items.map((item) => item.id)).toEqual([
      'minions',
      'secrets',
      'integrations',
    ])
    expect(settingsGroups(null).map((group) => group.id)).toEqual(['you'])
  })

  it('hides personal memories for a service account and shows organisation memories with the view permission', () => {
    const account = serviceAccountWhoami(ownerPermissions, true)
    expect(canSeeSettingsPage(account, 'memories')).toBe(false)
    expect(canSeeSettingsPage(account, 'organisation-memories')).toBe(true)
    const groups = settingsGroups(account)
    expect(groups[0]?.items.map((item) => item.id)).toEqual([
      'appearance',
      'api-keys',
    ])
    expect(groups[1]?.items.map((item) => item.id)).toContain(
      'organisation-memories',
    )
    expect(groups[2]?.items.map((item) => item.id)).toContain(
      'instance-memories',
    )
    expect(
      settingsGroups(serviceAccountWhoami(['memories.manage_own']))[1]?.items.map(
        (item) => item.id,
      ),
    ).toEqual(['minions', 'secrets', 'integrations'])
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
    expect(settingsPageForPath('web', '/p/web/settings/models')).toBe('models')
    expect(settingsPath('web', 'models')).toBe('/p/web/settings/models')
    expect(settingsPageForPath('web', '/p/web/settings/api-keys')).toBe(
      'api-keys',
    )
    expect(
      settingsPageForPath('web', '/p/web/settings/integrations'),
    ).toBe('integrations')
    expect(settingsPageForPath('web', '/settings/integrations')).toBe(
      'integrations',
    )
    expect(settingsPageForPath('web', '/p/web/settings/github')).toBe(
      'github',
    )
    expect(settingsPageForPath('web', '/p/web/settings/voice')).toBe('voice')
    expect(settingsPath('web', 'voice')).toBe('/p/web/settings/voice')
    expect(settingsPageForPath('web', '/p/web/settings/memories')).toBe(
      'memories',
    )
    expect(
      settingsPageForPath('web', '/p/web/settings/organisation-memories'),
    ).toBe('organisation-memories')
    expect(
      settingsPageForPath('web', '/p/web/settings/instance-memories'),
    ).toBe('instance-memories')
    expect(settingsPath('web', 'memories')).toBe('/p/web/settings/memories')
    expect(settingsPath('web', 'organisation-memories')).toBe(
      '/p/web/settings/organisation-memories',
    )
    expect(settingsPath('web', 'instance-memories')).toBe(
      '/p/web/settings/instance-memories',
    )
    expect(settingsPageForPath('web', '/settings/github')).toBe('github')
    expect(settingsPath('web', 'github')).toBe('/settings/github')
    expect(settingsPath('web', 'integrations')).toBe('/settings/integrations')
    expect(settingsPath('web', 'people')).toBe('/p/web/settings/people')
    expect(settingsPageForPath('web', '/p/web/chats')).toBeNull()
  })

  it('returns to the stored in-app page and falls back to the project', () => {
    expect(settingsBackTarget('web', '/p/web/chats')).toBe('/p/web/chats')
    expect(settingsBackTarget('web', '/p/other/chats')).toBe('/p/web')
    expect(settingsBackTarget('web', '/p/web/settings/people')).toBe('/p/web')
    expect(settingsBackTarget('web', null)).toBe('/p/web')
  })
})
