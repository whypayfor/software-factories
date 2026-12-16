import { ApiError } from '../api'
import type {
  CreateInviteRequest,
  Member,
  OrgRole,
  ProjectAccess,
  Whoami,
} from '../types'
import { SETTINGS_PERMISSIONS, hasPermission } from './settings'

export const ORG_ROLES: readonly OrgRole[] = [
  'viewer',
  'member',
  'admin',
  'owner',
]

const ROLE_RANK: Record<OrgRole, number> = {
  viewer: 1,
  member: 2,
  admin: 3,
  owner: 4,
}

const ROLE_LABEL: Record<OrgRole, string> = {
  viewer: 'Viewer',
  member: 'Member',
  admin: 'Admin',
  owner: 'Owner',
}

export function roleLabel(role: OrgRole | null | undefined): string {
  return role ? ROLE_LABEL[role] : 'No org role'
}

export function roleRank(role: OrgRole | null | undefined): number {
  return role ? ROLE_RANK[role] : 0
}

export function grantableOrgRoles(
  callerRole: OrgRole | null | undefined,
): OrgRole[] {
  if (!callerRole) return []
  const ceiling = roleRank(callerRole)
  return ORG_ROLES.filter((role) => roleRank(role) <= ceiling)
}

export function canManageMembers(whoami: Whoami | null | undefined): boolean {
  return hasPermission(whoami, SETTINGS_PERMISSIONS.membersManage)
}

export function canManageServiceAccounts(
  whoami: Whoami | null | undefined,
): boolean {
  return hasPermission(whoami, SETTINGS_PERMISSIONS.serviceAccountsManage)
}

export function canManageApiKeysAll(
  whoami: Whoami | null | undefined,
): boolean {
  return hasPermission(whoami, SETTINGS_PERMISSIONS.apiKeysManageAll)
}

export function callerOrgRole(
  members: readonly Member[],
  whoami: Whoami | null | undefined,
): OrgRole | null {
  if (!whoami) return null
  if (whoami.principal.kind === 'user') {
    const self = members.find(
      (member) => member.user === whoami.principal.id,
    )
    if (self?.org_role) return self.org_role
  }
  if (
    hasPermission(whoami, 'org.settings.manage') ||
    hasPermission(whoami, 'budgets.manage')
  ) {
    return 'owner'
  }
  if (hasPermission(whoami, SETTINGS_PERMISSIONS.membersManage)) {
    return 'admin'
  }
  return null
}

export function isSelf(
  whoami: Whoami | null | undefined,
  userId: string,
): boolean {
  return (
    whoami?.principal.kind === 'user' && whoami.principal.id === userId
  )
}

export function canEditMemberRole(
  callerRole: OrgRole | null | undefined,
  targetRole: OrgRole | null | undefined,
): boolean {
  if (!callerRole) return false
  return callerRole === 'owner' || targetRole !== 'owner'
}

export function canRemoveMember(
  callerRole: OrgRole | null | undefined,
  targetRole: OrgRole | null | undefined,
): boolean {
  return canEditMemberRole(callerRole, targetRole)
}

export function roleSelectOptions(
  callerRole: OrgRole | null | undefined,
  currentRole: OrgRole | null | undefined,
): OrgRole[] {
  const grantable = grantableOrgRoles(callerRole)
  if (currentRole && !grantable.includes(currentRole)) {
    return [...grantable, currentRole]
  }
  return grantable
}

export interface ProjectAccessDisplay {
  role: string
  source: string
}

export function describeProjectAccess(
  project: ProjectAccess,
): ProjectAccessDisplay {
  if (!project.role || !project.source) {
    return { role: 'No access', source: 'No role assigned' }
  }
  const role = roleLabel(project.role)
  switch (project.source.kind) {
    case 'org_role':
      return { role, source: `inherits ${role}` }
    case 'project_binding':
      return { role, source: 'set directly' }
    case 'team':
      return { role, source: `via team ${project.source.team_name}` }
  }
}

export interface InviteFormValues {
  email: string
  role: OrgRole
  teams: readonly string[]
}

export type InviteFormErrors = Partial<Record<'email' | 'role' | 'teams', string>>

export type InviteFormResult =
  | { ok: true; request: CreateInviteRequest }
  | { ok: false; errors: InviteFormErrors }

const EMAIL_PATTERN = /^[^\s@]+@[^\s@]+\.[^\s@]+$/

export function validateInviteForm(
  values: InviteFormValues,
): InviteFormResult {
  const errors: InviteFormErrors = {}
  const email = values.email.trim()
  if (email === '') {
    errors.email = 'Enter an email address.'
  } else if (email.length > 320) {
    errors.email = 'Email is too long.'
  } else if (!EMAIL_PATTERN.test(email)) {
    errors.email = 'Enter a valid email address.'
  }
  if (!ORG_ROLES.includes(values.role)) {
    errors.role = 'Choose a role.'
  }
  if (Object.keys(errors).length > 0) {
    return { ok: false, errors }
  }
  return {
    ok: true,
    request: {
      email,
      role: values.role,
      teams: [...new Set(values.teams)],
    },
  }
}

export interface AcceptInviteFormValues {
  token: string
  displayName: string
  password: string
}

export type AcceptInviteFormErrors = Partial<
  Record<'token' | 'displayName' | 'password', string>
>

export type AcceptInviteFormResult =
  | { ok: true; token: string; displayName: string; password: string }
  | { ok: false; errors: AcceptInviteFormErrors }

export function validateAcceptInviteForm(
  values: AcceptInviteFormValues,
): AcceptInviteFormResult {
  const errors: AcceptInviteFormErrors = {}
  const token = values.token.trim()
  const displayName = values.displayName.trim()
  const password = values.password
  if (token === '') {
    errors.token = 'This invite link is missing its token.'
  }
  if (displayName === '') {
    errors.displayName = 'Enter your name.'
  } else if (displayName.length > 200) {
    errors.displayName = 'Name is too long.'
  }
  if (password.length < 10) {
    errors.password = 'Password must be at least 10 characters.'
  }
  if (Object.keys(errors).length > 0) {
    return { ok: false, errors }
  }
  return { ok: true, token, displayName, password }
}

function errorMessage(error: unknown, fallback: string): string {
  return error instanceof Error && error.message
    ? error.message
    : fallback
}

export interface RoleChangeErrorContext {
  callerRole: OrgRole | null
  targetRole: OrgRole | null
  nextRole: OrgRole
  self: boolean
}

export function memberRoleErrorMessage(
  error: unknown,
  context: RoleChangeErrorContext,
): string {
  const message = errorMessage(error, 'Could not change the role.')
  if (
    (error instanceof ApiError && error.status === 409) ||
    message.toLowerCase().includes('at least one owner')
  ) {
    return 'An organisation needs at least one Owner.'
  }
  if (error instanceof ApiError && error.status === 403) {
    if (
      context.self &&
      roleRank(context.nextRole) > roleRank(context.targetRole)
    ) {
      return 'You cannot raise your own role.'
    }
    if (
      context.callerRole !== 'owner' &&
      (context.nextRole === 'owner' || context.targetRole === 'owner')
    ) {
      return 'Only an Owner can grant or change the Owner role.'
    }
    return "You cannot change this person's role."
  }
  return message
}

export function removeMemberErrorMessage(
  error: unknown,
  targetRole: OrgRole | null,
): string {
  const message = errorMessage(error, 'Could not remove this person.')
  if (
    (error instanceof ApiError && error.status === 409) ||
    message.toLowerCase().includes('at least one owner')
  ) {
    return 'An organisation needs at least one Owner.'
  }
  if (error instanceof ApiError && error.status === 403) {
    return targetRole === 'owner'
      ? 'Only an Owner can remove an Owner.'
      : 'You cannot remove this person.'
  }
  return message
}

export function inviteErrorMessage(error: unknown, role: OrgRole): string {
  const message = errorMessage(error, 'Could not create the invite.')
  if (error instanceof ApiError && error.status === 403) {
    return role === 'owner'
      ? 'Only an Owner can invite someone as Owner.'
      : 'You cannot invite people.'
  }
  if (
    error instanceof ApiError &&
    error.status === 400 &&
    message.toLowerCase().includes('email')
  ) {
    return 'Enter a valid email address.'
  }
  return message
}

export function inviteAcceptErrorMessage(error: unknown): string {
  const message = errorMessage(error, 'Could not accept the invite.')
  if (error instanceof ApiError) {
    const lower = message.toLowerCase()
    if (lower.includes('expired')) {
      return 'This invite has expired.'
    }
    if (lower.includes('invalid invite token')) {
      return 'This invite link is invalid or has already been used.'
    }
    if (lower.includes('existing account')) {
      return 'An account with this email already exists. Enter its password to accept the invite.'
    }
    if (lower.includes('at least 10')) {
      return 'Password must be at least 10 characters.'
    }
    if (lower.includes('display_name is required')) {
      return 'Enter your name.'
    }
    if (error.status === 403) {
      return 'That password does not match the existing account.'
    }
  }
  return message
}

export function guardRailErrorMessage(
  error: unknown,
  fallback: string,
): string {
  const message = errorMessage(error, fallback)
  if (
    (error instanceof ApiError && error.status === 409) ||
    message.toLowerCase().includes('at least one owner')
  ) {
    return 'An organisation needs at least one Owner.'
  }
  if (error instanceof ApiError && error.status === 403) {
    return fallback
  }
  return message
}
