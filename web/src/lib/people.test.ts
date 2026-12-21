import { describe, expect, it } from 'vitest'
import { ApiError } from '../api'
import type { Member, ProjectAccess, Whoami } from '../types'
import {
  canEditMemberRole,
  canRemoveMember,
  callerOrgRole,
  describeProjectAccess,
  grantableOrgRoles,
  inviteAcceptErrorMessage,
  inviteErrorMessage,
  memberRoleErrorMessage,
  removeMemberErrorMessage,
  roleSelectOptions,
  validateAcceptInviteForm,
  validateInviteForm,
} from './people'

describe('grantable roles per caller role', () => {
  it('lets an Owner grant every role', () => {
    expect(grantableOrgRoles('owner')).toEqual([
      'viewer',
      'member',
      'admin',
      'owner',
    ])
  })

  it('prevents an Admin from granting Owner', () => {
    expect(grantableOrgRoles('admin')).toEqual(['viewer', 'member', 'admin'])
    expect(grantableOrgRoles('admin')).not.toContain('owner')
  })

  it('limits members and viewers to roles at or below their own', () => {
    expect(grantableOrgRoles('member')).toEqual(['viewer', 'member'])
    expect(grantableOrgRoles('viewer')).toEqual(['viewer'])
    expect(grantableOrgRoles(null)).toEqual([])
  })

  it('keeps the current role visible when the caller cannot grant it', () => {
    expect(roleSelectOptions('admin', 'owner')).toEqual([
      'viewer',
      'member',
      'admin',
      'owner',
    ])
    expect(roleSelectOptions('admin', 'member')).toEqual([
      'viewer',
      'member',
      'admin',
    ])
    expect(canEditMemberRole('admin', 'owner')).toBe(false)
    expect(canEditMemberRole('admin', 'member')).toBe(true)
    expect(canEditMemberRole('owner', 'owner')).toBe(true)
    expect(canRemoveMember('admin', 'owner')).toBe(false)
  })

  it('finds the caller org role from the member list', () => {
    const whoami: Whoami = {
      principal: { kind: 'user', id: 'usr_1' },
      org: 'org_1',
      org_name: null,
      user: null,
      instance_admin: false,
      permissions: [],
    }
    const members: Member[] = [
      {
        user: 'usr_1',
        email: 'owner@example.com',
        display_name: 'Owner',
        org_role: 'owner',
        teams: [],
        last_active: null,
        status: 'active',
      },
    ]
    expect(callerOrgRole(members, whoami)).toBe('owner')
    expect(callerOrgRole([], whoami)).toBeNull()
  })
})

describe('effective project access rendering', () => {
  it('shows inherited org roles as inherits', () => {
    const access: ProjectAccess = {
      project_id: 'prj_1',
      slug: 'api',
      name: 'API',
      role: 'member',
      source: { kind: 'org_role' },
    }
    expect(describeProjectAccess(access)).toEqual({
      role: 'Member',
      source: 'inherits Member',
    })
  })

  it('shows direct project overrides and team grants', () => {
    const direct: ProjectAccess = {
      project_id: 'prj_1',
      slug: 'api',
      name: 'API',
      role: 'admin',
      source: { kind: 'project_binding' },
    }
    expect(describeProjectAccess(direct)).toEqual({
      role: 'Admin',
      source: 'set directly',
    })
    const team: ProjectAccess = {
      project_id: 'prj_2',
      slug: 'web',
      name: 'Web',
      role: 'viewer',
      source: { kind: 'team', team_id: 'team_1', team_name: 'platform' },
    }
    expect(describeProjectAccess(team)).toEqual({
      role: 'Viewer',
      source: 'via team platform',
    })
  })

  it('shows no access when there is no role', () => {
    const access: ProjectAccess = {
      project_id: 'prj_1',
      slug: 'api',
      name: 'API',
      role: null,
      source: null,
    }
    expect(describeProjectAccess(access)).toEqual({
      role: 'No access',
      source: 'No role assigned',
    })
  })
})

describe('invite form validation', () => {
  it('accepts a valid invite and deduplicates teams', () => {
    expect(
      validateInviteForm({
        email: '  new@example.com ',
        role: 'member',
        teams: ['team_1', 'team_1', 'team_2'],
      }),
    ).toEqual({
      ok: true,
      request: {
        email: 'new@example.com',
        role: 'member',
        teams: ['team_1', 'team_2'],
      },
    })
  })

  it('rejects empty and malformed emails', () => {
    for (const email of ['', '   ', 'not-an-email', 'a@b', 'a b@c.dev']) {
      const result = validateInviteForm({ email, role: 'member', teams: [] })
      expect(result.ok, email).toBe(false)
      if (!result.ok) {
        expect(result.errors.email).toBeTruthy()
      }
    }
  })

  it('rejects a missing role and overly long email', () => {
    const missingRole = validateInviteForm({
      email: 'new@example.com',
      role: 'superuser' as never,
      teams: [],
    })
    expect(missingRole.ok).toBe(false)
    if (!missingRole.ok) {
      expect(missingRole.errors.role).toBe('Choose a role.')
    }
    const long = validateInviteForm({
      email: `${'a'.repeat(310)}@example.com`,
      role: 'viewer',
      teams: [],
    })
    expect(long.ok).toBe(false)
    if (!long.ok) {
      expect(long.errors.email).toBe('Email is too long.')
    }
  })

  it('validates the accept invite form', () => {
    expect(
      validateAcceptInviteForm({
        token: 'sfi_abc',
        displayName: 'Sam',
        password: 'long-enough-password',
      }),
    ).toEqual({
      ok: true,
      token: 'sfi_abc',
      displayName: 'Sam',
      password: 'long-enough-password',
    })
    const empty = validateAcceptInviteForm({
      token: '',
      displayName: ' ',
      password: 'short',
    })
    expect(empty.ok).toBe(false)
    if (!empty.ok) {
      expect(empty.errors.token).toBe('This invite link is missing its token.')
      expect(empty.errors.displayName).toBe('Enter your name.')
      expect(empty.errors.password).toBe(
        'Password must be at least 10 characters.',
      )
    }
  })
})

describe('guard rail messages', () => {
  it('explains the last Owner conflict in plain words', () => {
    const conflict = new ApiError(
      409,
      'conflict',
      'organisation must keep at least one owner',
    )
    expect(
      memberRoleErrorMessage(conflict, {
        callerRole: 'owner',
        targetRole: 'owner',
        nextRole: 'admin',
        self: false,
      }),
    ).toBe('An organisation needs at least one Owner.')
    expect(removeMemberErrorMessage(conflict, 'owner')).toBe(
      'An organisation needs at least one Owner.',
    )
  })

  it('explains Owner grants and self promotion refusals', () => {
    const forbidden = new ApiError(403, 'forbidden', 'forbidden')
    expect(
      memberRoleErrorMessage(forbidden, {
        callerRole: 'admin',
        targetRole: 'member',
        nextRole: 'owner',
        self: false,
      }),
    ).toBe('Only an Owner can grant or change the Owner role.')
    expect(
      memberRoleErrorMessage(forbidden, {
        callerRole: 'admin',
        targetRole: 'admin',
        nextRole: 'owner',
        self: true,
      }),
    ).toBe('You cannot raise your own role.')
    expect(inviteErrorMessage(forbidden, 'owner')).toBe(
      'Only an Owner can invite someone as Owner.',
    )
  })

  it('maps invite acceptance refusals', () => {
    expect(
      inviteAcceptErrorMessage(
        new ApiError(400, 'bad_request', 'invalid invite token'),
      ),
    ).toBe('This invite link is invalid or has already been used.')
    expect(
      inviteAcceptErrorMessage(
        new ApiError(400, 'bad_request', 'invite has expired'),
      ),
    ).toBe('This invite has expired.')
    expect(
      inviteAcceptErrorMessage(new ApiError(403, 'forbidden', 'forbidden')),
    ).toBe('That password does not match the existing account.')
  })
})
