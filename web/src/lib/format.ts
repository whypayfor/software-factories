import type { SessionStatus, ToolStatus } from '../types'

export type BadgeVariant =
  | 'default'
  | 'secondary'
  | 'destructive'
  | 'outline'
  | 'warning'
  | 'success'

export function formatDateTime(iso: string): string {
  const date = new Date(iso)
  if (Number.isNaN(date.getTime())) return iso
  return date.toLocaleString()
}

export function sessionStatusVariant(status: SessionStatus): BadgeVariant {
  switch (status) {
    case 'running':
      return 'default'
    case 'starting':
    case 'awaiting_approval':
      return 'warning'
    case 'idle':
      return 'secondary'
    case 'completed':
      return 'success'
    case 'cancelled':
      return 'outline'
    case 'failed':
      return 'destructive'
  }
}

export function sessionStatusLabel(status: SessionStatus): string {
  return status.replace(/_/g, ' ')
}

export function toolStatusVariant(status: ToolStatus): BadgeVariant {
  switch (status) {
    case 'pending':
      return 'outline'
    case 'in_progress':
      return 'warning'
    case 'completed':
      return 'success'
    case 'failed':
      return 'destructive'
  }
}

export function computerStateVariant(state: string): BadgeVariant {
  switch (state) {
    case 'running':
      return 'success'
    case 'pending':
    case 'creating':
      return 'warning'
    case 'failed':
      return 'destructive'
    case 'destroyed':
      return 'outline'
    default:
      return 'secondary'
  }
}
