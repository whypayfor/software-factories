import type {
  Channel,
  PlanEntry,
  Principal,
  Role,
  SessionEvent,
  SessionStatus,
  StopReason,
  TokenUsage,
  ToolKind,
  ToolStatus,
} from '../types'

export interface MessageItem {
  kind: 'message'
  id: string
  role: Role
  channel: Channel
  text: string
  streaming: boolean
}

export interface ToolCallItem {
  kind: 'tool_call'
  id: string
  toolCallId: string
  title: string
  toolKind: ToolKind
  status: ToolStatus
  output: string | null
  outputBlob: string | null
}

export interface PlanItem {
  kind: 'plan'
  id: string
  entries: PlanEntry[]
}

export interface NoticeItem {
  kind: 'notice'
  id: string
  tone: 'info' | 'error' | 'warning'
  text: string
}

export interface UsageItem {
  kind: 'usage'
  id: string
  model: string
  usage: TokenUsage
}

export interface ApprovalItem {
  kind: 'approval'
  id: string
  approvalId: string
  summary: string
  resolved: {
    allowed: boolean
    decidedBy: Principal
  } | null
}

export type TranscriptItem =
  | MessageItem
  | ToolCallItem
  | PlanItem
  | NoticeItem
  | UsageItem
  | ApprovalItem

export interface TranscriptState {
  lastSeq: number
  items: TranscriptItem[]
  totalCostMicros: number
  status: SessionStatus | null
}

export function initialTranscript(): TranscriptState {
  return { lastSeq: 0, items: [], totalCostMicros: 0, status: null }
}

function stopReasonNotice(stopReason: StopReason): NoticeItem['tone'] {
  return stopReason === 'budget_exhausted' ? 'warning' : 'info'
}

function stopReasonText(stopReason: StopReason): string {
  switch (stopReason) {
    case 'budget_exhausted':
      return 'Budget exhausted'
    case 'cancelled':
      return 'Run cancelled'
    case 'max_tokens':
      return 'Run completed (max tokens)'
    case 'max_turn_requests':
      return 'Run completed (max turn requests)'
    case 'refusal':
      return 'Run completed (model refused)'
    case 'end_turn':
      return 'Run completed'
  }
}

function applyDelta(state: TranscriptState, event: SessionEvent): TranscriptState {
  if (event.type !== 'message.delta') return state
  const { role, channel, text } = event.payload
  const index = state.items.findIndex(
    (item) =>
      item.kind === 'message' &&
      item.streaming &&
      item.role === role &&
      item.channel === channel,
  )
  if (index === -1) {
    return {
      ...state,
      items: [
        ...state.items,
        {
          kind: 'message',
          id: `stream-${role}-${channel}`,
          role,
          channel,
          text,
          streaming: true,
        },
      ],
    }
  }
  const items = state.items.slice()
  const existing = items[index]
  if (existing?.kind === 'message') {
    items[index] = { ...existing, text: existing.text + text }
  }
  return { ...state, items }
}

export function applyEvent(
  state: TranscriptState,
  event: SessionEvent,
): TranscriptState {
  if (event.type === 'message.delta') {
    return applyDelta(state, event)
  }
  if (event.seq <= state.lastSeq) {
    return state
  }

  const next: TranscriptState = { ...state, lastSeq: event.seq }

  switch (event.type) {
    case 'message.completed': {
      const { role, channel, text } = event.payload
      const items = next.items.filter(
        (item) =>
          !(
            item.kind === 'message' &&
            item.streaming &&
            item.role === role &&
            item.channel === channel
          ),
      )
      items.push({
        kind: 'message',
        id: `message-${event.seq}`,
        role,
        channel,
        text,
        streaming: false,
      })
      return { ...next, items }
    }
    case 'tool.call': {
      const payload = event.payload
      const index = next.items.findIndex(
        (item) =>
          item.kind === 'tool_call' && item.toolCallId === payload.tool_call_id,
      )
      if (index === -1) {
        return {
          ...next,
          items: [
            ...next.items,
            {
              kind: 'tool_call',
              id: `tool-${payload.tool_call_id}`,
              toolCallId: payload.tool_call_id,
              title: payload.title,
              toolKind: payload.kind,
              status: payload.status,
              output: payload.output,
              outputBlob: payload.output_blob,
            },
          ],
        }
      }
      const items = next.items.slice()
      const existing = items[index]
      if (existing?.kind === 'tool_call') {
        items[index] = {
          ...existing,
          title: payload.title || existing.title,
          toolKind: payload.kind,
          status: payload.status,
          output: payload.output ?? existing.output,
          outputBlob: payload.output_blob ?? existing.outputBlob,
        }
      }
      return { ...next, items }
    }
    case 'plan.updated':
      return {
        ...next,
        items: [
          ...next.items,
          {
            kind: 'plan',
            id: `plan-${event.seq}`,
            entries: event.payload.entries,
          },
        ],
      }
    case 'run.completed': {
      const stopReason = event.payload.stop_reason
      return {
        ...next,
        items: [
          ...next.items,
          {
            kind: 'notice',
            id: `notice-${event.seq}`,
            tone: stopReasonNotice(stopReason),
            text: stopReasonText(stopReason),
          },
        ],
      }
    }
    case 'run.failed':
      return {
        ...next,
        items: [
          ...next.items,
          {
            kind: 'notice',
            id: `notice-${event.seq}`,
            tone: 'error',
            text: `Run failed: ${event.payload.error}`,
          },
        ],
      }
    case 'model.usage': {
      const { model, usage } = event.payload
      return {
        ...next,
        totalCostMicros: next.totalCostMicros + usage.cost_micros,
        items: [
          ...next.items,
          {
            kind: 'usage',
            id: `usage-${event.seq}`,
            model,
            usage,
          },
        ],
      }
    }
    case 'approval.requested':
      return {
        ...next,
        items: [
          ...next.items,
          {
            kind: 'approval',
            id: `approval-${event.payload.approval_id}`,
            approvalId: event.payload.approval_id,
            summary: event.payload.summary,
            resolved: null,
          },
        ],
      }
    case 'approval.resolved': {
      const payload = event.payload
      const index = next.items.findIndex(
        (item) =>
          item.kind === 'approval' &&
          item.approvalId === payload.approval_id,
      )
      if (index === -1) {
        return {
          ...next,
          items: [
            ...next.items,
            {
              kind: 'approval',
              id: `approval-${payload.approval_id}`,
              approvalId: payload.approval_id,
              summary: 'Approval request',
              resolved: { allowed: payload.allowed, decidedBy: payload.decided_by },
            },
          ],
        }
      }
      const items = next.items.slice()
      const existing = items[index]
      if (existing?.kind === 'approval') {
        items[index] = {
          ...existing,
          resolved: { allowed: payload.allowed, decidedBy: payload.decided_by },
        }
      }
      return { ...next, items }
    }
    case 'session.ended':
      return { ...next, status: event.payload.status }
    default:
      return next
  }
}

export function applyEvents(
  state: TranscriptState,
  events: SessionEvent[],
): TranscriptState {
  return events.reduce(applyEvent, state)
}
