import type { Principal, Whoami } from '../types'
import { SETTINGS_PERMISSIONS, hasPermission } from './settings'

export type ActivityTarget =
  | { kind: 'user'; id: string }
  | { kind: 'minion'; id: string; canEdit: boolean }
  | { kind: 'computer'; id: string }
  | { kind: 'goal'; id: string; isMember: boolean }
  | {
      kind: 'session'
      id: string
      createdBy: Principal
      requestedByUserId?: string | null
    }

export function activityEntity(target: ActivityTarget): string {
  return `${target.kind}:${target.id}`
}

export function canReadActivity(
  whoami: Whoami | null | undefined,
  target: ActivityTarget,
): boolean {
  if (!whoami) return false
  switch (target.kind) {
    case 'user':
      return (
        hasPermission(whoami, SETTINGS_PERMISSIONS.membersManage) ||
        (whoami.principal.kind === 'user' &&
          whoami.principal.id === target.id)
      )
    case 'minion':
      return target.canEdit
    case 'computer':
      return whoami.permissions.includes('computers.manage')
    case 'goal':
      return (
        whoami.permissions.includes('goals.manage_all') || target.isMember
      )
    case 'session': {
      if (whoami.permissions.includes('sessions.view_all')) return true
      if (!whoami.permissions.includes('sessions.view_own')) return false
      if (
        whoami.principal.kind === target.createdBy.kind &&
        whoami.principal.id === target.createdBy.id
      ) {
        return true
      }
      return (
        whoami.principal.kind === 'user' &&
        target.requestedByUserId === whoami.principal.id
      )
    }
  }
}
