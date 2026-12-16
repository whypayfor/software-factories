import type { SessionEvent, SessionResponse, SessionStatus } from '../types'

export const CHAT_STATUSES: readonly SessionStatus[] = [
  'starting',
  'running',
  'idle',
  'awaiting_approval',
  'completed',
  'cancelled',
  'failed',
]

export interface ChatSummary {
  costMicros: number
  lastActivity: string
}

/** Summarises cost and last activity from a session's event log. */
export function summarizeChatEvents(
  events: SessionEvent[],
  createdAt: string,
): ChatSummary {
  let costMicros = 0
  let lastActivity = createdAt
  let lastMs = Date.parse(createdAt)
  if (Number.isNaN(lastMs)) lastMs = Number.NEGATIVE_INFINITY
  for (const event of events) {
    if (event.type === 'model.usage') {
      costMicros += event.payload.usage.cost_micros
    }
    const eventMs = Date.parse(event.ts)
    if (!Number.isNaN(eventMs) && eventMs > lastMs) {
      lastMs = eventMs
      lastActivity = event.ts
    }
  }
  return { costMicros, lastActivity }
}

export interface ChatFilter {
  status: SessionStatus | 'all'
  query: string
}

/** Filters chats by status and title on the client. */
export function filterChats<
  T extends Pick<SessionResponse, 'title' | 'status'>,
>(chats: T[], filter: ChatFilter): T[] {
  const query = filter.query.trim().toLowerCase()
  return chats.filter((chat) => {
    if (filter.status !== 'all' && chat.status !== filter.status) return false
    if (query === '') return true
    const title = (chat.title || 'Untitled chat').toLowerCase()
    return title.includes(query)
  })
}
