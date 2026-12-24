import type { ComputerState, SessionStatus, ToolStatus } from '../types'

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

export function formatDuration(ms: number | null): string {
  if (ms === null) return 'Not recorded'
  const totalSeconds = Math.max(0, Math.floor(ms / 1000))
  if (totalSeconds < 60) return `${totalSeconds} s`
  const totalMinutes = Math.floor(totalSeconds / 60)
  if (totalMinutes < 60) return `${totalMinutes} min`
  const totalHours = Math.floor(totalMinutes / 60)
  if (totalHours < 24) {
    const minutes = totalMinutes % 60
    return minutes > 0 ? `${totalHours} h ${minutes} min` : `${totalHours} h`
  }
  const days = Math.floor(totalHours / 24)
  const hours = totalHours % 24
  return hours > 0 ? `${days} d ${hours} h` : `${days} d`
}

export function formatRelativeTime(iso: string, now = Date.now()): string {
  const time = new Date(iso).getTime()
  if (Number.isNaN(time)) return iso
  const diffSeconds = Math.round((time - now) / 1000)
  const abs = Math.abs(diffSeconds)
  if (abs < 45) return 'just now'
  const suffix = diffSeconds < 0 ? 'ago' : 'from now'
  const minutes = Math.round(abs / 60)
  if (minutes < 60) return `${minutes}m ${suffix}`
  const hours = Math.round(abs / 3600)
  if (hours < 24) return `${hours}h ${suffix}`
  const days = Math.round(abs / 86400)
  if (days < 30) return `${days}d ${suffix}`
  const months = Math.round(days / 30)
  if (months < 12) return `${months}mo ${suffix}`
  return `${Math.round(months / 12)}y ${suffix}`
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

export function sessionDisplayStatusLabel(
  status: SessionStatus,
  resumingComputer: boolean,
): string {
  if (resumingComputer) return 'Resuming computer'
  return sessionStatusLabel(status)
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

export function computerStateLabel(state: ComputerState): string {
  if (state === 'crashed') return 'Restarting'
  if (state === 'suspended') return 'Suspended'
  return state
}

export function computerStateVariant(state: string): BadgeVariant {
  switch (state) {
    case 'running':
      return 'success'
    case 'pending':
    case 'creating':
    case 'crashed':
      return 'warning'
    case 'failed':
      return 'destructive'
    case 'destroyed':
      return 'outline'
    default:
      return 'secondary'
  }
}
