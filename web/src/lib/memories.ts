import { ApiError } from '../api'
import type { MemoryRecord, MemorySettings } from '../types'

export const MEMORY_MAX_LENGTH = 2000
export const MEMORY_COUNTER_THRESHOLD = 1800
export const MEMORY_PAGE_SIZE = 50

export const MEMORY_EMPTY_PERSONAL =
  'Nothing saved yet. Add one here, or ask an agent to remember something.'
export const MEMORY_DELETE_CONFIRMATION =
  'Agents will stop seeing this. Chats that already used it keep their copy.'

export type MemoryView = 'personal' | 'organisation'

export function memorySettingsQueryKey(apiKey: string | null) {
  return ['memory-settings', apiKey] as const
}

export function memoryListQueryKey(
  apiKey: string | null,
  view: MemoryView,
  query: string,
) {
  return ['memories', apiKey, view, query] as const
}

export function memoryListPrefix(
  apiKey: string | null,
  view: MemoryView,
) {
  return ['memories', apiKey, view] as const
}

export function memoryErrorSentence(code: string, message: string): string {
  switch (code) {
    case 'memory_duplicate':
      return 'That is already saved.'
    case 'memory_limit_reached':
      return 'You have reached the limit. Delete some first.'
    case 'memory_looks_like_secret':
      return 'That looks like a password or token, so it was not saved.'
    case 'memories_disabled':
      return 'Memories are turned off.'
    case 'bad_request':
      if (/characters|length/i.test(message)) {
        return 'Keep it under 2,000 characters.'
      }
      return message || 'Something went wrong.'
    default:
      return message || 'Something went wrong.'
  }
}

export function memoryErrorMessage(
  error: unknown,
  fallback = 'Something went wrong.',
): string {
  if (error instanceof ApiError) {
    return memoryErrorSentence(error.code, error.message) || fallback
  }
  if (error instanceof Error && error.message) return error.message
  return fallback
}

export function memorySourceLabel(
  memory: Pick<MemoryRecord, 'source_session_id' | 'author'>,
  view: MemoryView,
): string {
  if (memory.source_session_id) return 'Saved in a chat'
  if (view === 'personal') return 'Added by you'
  return memory.author ? `Added by ${memory.author.name}` : 'Added by an agent'
}

export function formatMemoryDate(iso: string): string {
  const date = new Date(iso)
  if (Number.isNaN(date.getTime())) return iso
  return date.toLocaleDateString('en-US', {
    month: 'short',
    day: 'numeric',
    year: 'numeric',
  })
}

export function memoryDateText(
  memory: Pick<MemoryRecord, 'created_at' | 'updated_at'>,
): string {
  const created = formatMemoryDate(memory.created_at)
  if (memory.updated_at !== memory.created_at) {
    return `${created} · edited ${formatMemoryDate(memory.updated_at)}`
  }
  return created
}

export function memoryDisabledMessage(settings: MemorySettings): string {
  return settings.instance_enabled
    ? 'Memories are turned off for this organisation.'
    : 'Memories are turned off for this installation.'
}

export function memoryCounterText(length: number): string | null {
  if (length <= MEMORY_COUNTER_THRESHOLD) return null
  return `${length} / 2,000`
}
