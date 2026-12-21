import { describe, expect, it } from 'vitest'
import type { Whoami } from '../types'
import {
  activityEntity,
  canReadActivity,
  type ActivityTarget,
} from './activity'

function whoami(
  id: string,
  permissions: string[],
  kind: 'user' | 'service_account' = 'user',
): Whoami {
  return {
    principal: { kind, id },
    org: 'org_1',
    org_name: null,
    user: null,
    instance_admin: false,
    permissions,
  }
}

const owner = whoami('usr_owner', [
  'audit.view',
  'members.manage',
  'computers.manage',
  'sessions.view_all',
  'sessions.view_own',
])
const admin = whoami('usr_admin', [
  'members.manage',
  'computers.manage',
  'sessions.view_all',
  'sessions.view_own',
])
const member = whoami('usr_member', [
  'computers.manage',
  'sessions.create',
  'sessions.view_own',
])
const viewer = whoami('usr_viewer', [
  'sessions.view_all',
  'sessions.view_own',
])

describe('activity entity identifiers', () => {
  it('formats each entity kind as kind:id', () => {
    expect(activityEntity({ kind: 'user', id: 'usr_1' })).toBe('user:usr_1')
    expect(
      activityEntity({ kind: 'minion', id: 'mnn_1', canEdit: false }),
    ).toBe('minion:mnn_1')
    expect(activityEntity({ kind: 'computer', id: 'cmp_1' })).toBe(
      'computer:cmp_1',
    )
    expect(
      activityEntity({ kind: 'goal', id: 'gol_1', isMember: false }),
    ).toBe('goal:gol_1')
    expect(
      activityEntity({
        kind: 'session',
        id: 'ses_1',
        createdBy: { kind: 'user', id: 'usr_1' },
      }),
    ).toBe('session:ses_1')
  })
})

describe('activity visibility gating', () => {
  const userTarget = (id: string): ActivityTarget => ({ kind: 'user', id })
  const sessionTarget = (
    createdBy: Extract<ActivityTarget, { kind: 'session' }>['createdBy'],
    requestedByUserId: string | null = null,
  ): ActivityTarget => ({
    kind: 'session',
    id: 'ses_1',
    createdBy,
    requestedByUserId,
  })

  it('lets managers and the user themselves read user activity', () => {
    expect(canReadActivity(owner, userTarget('usr_member'))).toBe(true)
    expect(canReadActivity(admin, userTarget('usr_member'))).toBe(true)
    expect(canReadActivity(member, userTarget('usr_member'))).toBe(true)
    expect(canReadActivity(viewer, userTarget('usr_member'))).toBe(false)
    expect(canReadActivity(viewer, userTarget('usr_viewer'))).toBe(true)
    expect(canReadActivity(null, userTarget('usr_member'))).toBe(false)
  })

  it('shows minion activity only when the minion can be edited', () => {
    expect(
      canReadActivity(admin, { kind: 'minion', id: 'mnn_1', canEdit: true }),
    ).toBe(true)
    expect(
      canReadActivity(member, { kind: 'minion', id: 'mnn_1', canEdit: false }),
    ).toBe(false)
  })

  it('shows computer activity to computer managers only', () => {
    const target: ActivityTarget = { kind: 'computer', id: 'cmp_1' }
    expect(canReadActivity(member, target)).toBe(true)
    expect(canReadActivity(admin, target)).toBe(true)
    expect(canReadActivity(viewer, target)).toBe(false)
  })

  it('shows goal activity to goal managers and goal members', () => {
    const managed = whoami('usr_admin', ['goals.manage_all'])
    expect(
      canReadActivity(managed, { kind: 'goal', id: 'gol_1', isMember: false }),
    ).toBe(true)
    expect(
      canReadActivity(member, { kind: 'goal', id: 'gol_1', isMember: true }),
    ).toBe(true)
    expect(
      canReadActivity(viewer, { kind: 'goal', id: 'gol_1', isMember: false }),
    ).toBe(false)
    expect(
      canReadActivity(null, { kind: 'goal', id: 'gol_1', isMember: true }),
    ).toBe(false)
  })

  it('shows chat activity to viewers of all chats and owners of the chat', () => {
    const ownedByMember = sessionTarget({ kind: 'user', id: 'usr_member' })
    expect(canReadActivity(member, ownedByMember)).toBe(true)
    expect(canReadActivity(admin, ownedByMember)).toBe(true)
    expect(canReadActivity(viewer, ownedByMember)).toBe(true)

    const ownedByOwner = sessionTarget({ kind: 'user', id: 'usr_owner' })
    expect(canReadActivity(member, ownedByOwner)).toBe(false)
    expect(canReadActivity(owner, ownedByOwner)).toBe(true)
    expect(
      canReadActivity(
        member,
        sessionTarget(
          { kind: 'service_account', id: 'sa_minion' },
          'usr_member',
        ),
      ),
    ).toBe(true)
    expect(
      canReadActivity(
        member,
        sessionTarget(
          { kind: 'service_account', id: 'sa_minion' },
          'usr_other',
        ),
      ),
    ).toBe(false)
  })
})
