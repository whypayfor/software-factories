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
  runId: string | null
  ts: string
  author?: string | null
}

export interface ToolCallItem {
  kind: 'tool_call'
  id: string
  toolCallId: string
  title: string
  name?: string | null
  toolKind: ToolKind
  status: ToolStatus
  input?: unknown
  output: string | null
  outputBlob: string | null
  runId: string | null
  startedAt: string
  updatedAt: string
}

interface ToolCallPayloadFields {
  title: string
  kind: ToolKind
  status: ToolStatus
  output: string | null
  output_blob: string | null
  name?: unknown
  input?: unknown
}

export interface PlanItem {
  kind: 'plan'
  id: string
  entries: PlanEntry[]
  runId: string | null
}

export interface NoticeItem {
  kind: 'notice'
  id: string
  tone: 'info' | 'error' | 'warning'
  text: string
  runId: string | null
}

export interface UsageItem {
  kind: 'usage'
  id: string
  model: string
  usage: TokenUsage
  runId: string | null
  ts: string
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
  runId: string | null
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
  activeRunId: string | null
}

export function initialTranscript(): TranscriptState {
  return {
    lastSeq: 0,
    items: [],
    totalCostMicros: 0,
    status: null,
    activeRunId: null,
  }
}

function runCompletedNotice(
  stopReason: StopReason,
): Pick<NoticeItem, 'tone' | 'text'> | null {
  switch (stopReason) {
    case 'end_turn':
      return null
    case 'budget_exhausted':
      return { tone: 'warning', text: 'Budget exhausted' }
    case 'cancelled':
      return { tone: 'info', text: 'Run cancelled' }
    case 'max_tokens':
      return { tone: 'info', text: 'Run stopped: max tokens reached' }
    case 'max_turn_requests':
      return { tone: 'info', text: 'Run stopped: max turn requests reached' }
    case 'refusal':
      return { tone: 'info', text: 'Run stopped: model refused' }
  }
}

function sessionEndedText(status: SessionStatus, reason: string | null): string {
  const base =
    status === 'completed'
      ? 'Chat ended'
      : `Chat ended (${status.replace(/_/g, ' ')})`
  return reason ? `${base}: ${reason}` : base
}

function applyDelta(state: TranscriptState, event: SessionEvent): TranscriptState {
  if (event.type !== 'message.delta') return state
  const { role, channel, text } = event.payload
  const runId = event.run_id ?? state.activeRunId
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
          runId,
          ts: event.ts,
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

  const runId = event.run_id ?? state.activeRunId
  const next: TranscriptState = {
    ...state,
    lastSeq: event.seq,
    activeRunId:
      event.type === 'session.ended'
        ? null
        : (event.run_id ?? state.activeRunId),
  }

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
        runId,
        ts: event.ts,
      })
      return { ...next, items }
    }
    case 'message.user': {
      const parts = event.payload.parts
      if (parts.length === 0) {
        const items = next.items.filter(
          (item) =>
            !(
              item.kind === 'message' &&
              item.streaming &&
              item.role === 'user' &&
              item.channel === 'text'
            ),
        )
        items.push({
          kind: 'message',
          id: `message-${event.seq}`,
          role: 'user',
          channel: 'text',
          text: event.payload.text,
          streaming: false,
          runId,
          ts: event.ts,
          author: null,
        })
        return { ...next, items }
      }
      const items = next.items.filter(
        (item) =>
          !(
            item.kind === 'message' &&
            item.streaming &&
            item.role === 'user' &&
            item.channel === 'text'
          ),
      )
      parts.forEach((part, index) => {
        if (part.author) {
          items.push({
            kind: 'message',
            id: `message-${event.seq}-${index}`,
            role: 'user',
            channel: 'text',
            text: part.text,
            streaming: false,
            runId,
            ts: event.ts,
            author: part.author,
          })
        } else {
          items.push({
            kind: 'notice',
            id: `notice-${event.seq}-${index}`,
            tone: 'info',
            text: part.text,
            runId,
          })
        }
      })
      return { ...next, items }
    }
    case 'tool.call': {
      const payload = event.payload as typeof event.payload &
        ToolCallPayloadFields
      const name = typeof payload.name === 'string' ? payload.name : undefined
      const hasInput = payload.input !== undefined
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
              ...(name !== undefined ? { name } : {}),
              toolKind: payload.kind,
              status: payload.status,
              ...(hasInput ? { input: payload.input } : {}),
              output: payload.output,
              outputBlob: payload.output_blob,
              runId,
              startedAt: event.ts,
              updatedAt: event.ts,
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
          ...(name !== undefined ? { name } : {}),
          toolKind: payload.kind,
          status: payload.status,
          ...(hasInput ? { input: payload.input } : {}),
          output: payload.output ?? existing.output,
          outputBlob: payload.output_blob ?? existing.outputBlob,
          runId: existing.runId ?? runId,
          updatedAt: event.ts,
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
            runId,
          },
        ],
      }
    case 'run.completed': {
      const notice = runCompletedNotice(event.payload.stop_reason)
      if (!notice) return next
      return {
        ...next,
        items: [
          ...next.items,
          {
            kind: 'notice',
            id: `notice-${event.seq}`,
            tone: notice.tone,
            text: notice.text,
            runId,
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
            runId,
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
            runId,
            ts: event.ts,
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
            runId,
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
              runId,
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
      return {
        ...next,
        status: event.payload.status,
        items: [
          ...next.items,
          {
            kind: 'notice',
            id: `notice-${event.seq}`,
            tone: 'info',
            text: sessionEndedText(
              event.payload.status,
              event.payload.reason,
            ),
            runId: null,
          },
        ],
      }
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
