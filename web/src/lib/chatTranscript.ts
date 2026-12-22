import type {
  Channel,
  PlanEntry,
  Principal,
  Role,
  SessionEvent,
  TokenUsage,
  ToolKind,
  ToolStatus,
} from '../types'
import { extractEditDiff, type EditDiff } from './diff'
import { parseScheduledMessage } from './schedules'
import {
  applyEvent,
  initialTranscript,
  type ApprovalItem,
  type NoticeItem,
  type ToolCallItem,
  type TranscriptState,
} from './transcript'

export interface ChatMessageEntry {
  kind: 'message'
  id: string
  role: Role
  channel: Channel
  text: string
  streaming: boolean
  author?: string | null
}

export interface ChatThinkingEntry {
  kind: 'thinking'
  id: string
  text: string
  streaming: boolean
}

export interface ChatToolGroupEntry {
  kind: 'tool_group'
  id: string
  calls: ToolCallItem[]
  summary: string
  label: string
  running: ToolCallItem | null
  durationMs: number | null
}

export interface ChatEditEntry {
  kind: 'edit'
  id: string
  toolCallId: string
  title: string
  status: ToolStatus
  path: string | null
  diff: EditDiff
  startedAt: string
  updatedAt: string
}

export interface ChatPlanEntry {
  kind: 'plan'
  id: string
  entries: PlanEntry[]
}

export interface ChatApprovalEntry {
  kind: 'approval'
  id: string
  approvalId: string
  summary: string
  resolved: {
    allowed: boolean
    decidedBy: Principal
  } | null
}

export interface ChatNoticeEntry {
  kind: 'notice'
  id: string
  tone: NoticeItem['tone']
  text: string
}

export interface ChatScheduleEntry {
  kind: 'schedule'
  id: string
  title: string
  runNumber: number | null
  text: string
}

export interface ChatUsageEntry {
  kind: 'usage'
  id: string
  runId: string | null
  model: string
  usage: TokenUsage
}

export type ChatEntry =
  | ChatMessageEntry
  | ChatThinkingEntry
  | ChatToolGroupEntry
  | ChatEditEntry
  | ChatPlanEntry
  | ChatApprovalEntry
  | ChatNoticeEntry
  | ChatScheduleEntry
  | ChatUsageEntry

export type ChatStepEntry = ChatToolGroupEntry | ChatEditEntry

export interface ChatStepGroupEntry {
  kind: 'step_group'
  id: string
  steps: ChatStepEntry[]
  members: (ChatStepEntry | ChatThinkingEntry)[]
  label: string
  durationMs: number
  running: boolean
  failed: boolean
  needsApproval: boolean
}

export type ChatTranscriptRow = ChatEntry | ChatStepGroupEntry

function plural(count: number, word: string): string {
  return count === 1 ? word : `${word}s`
}

function kindPhrase(kind: ToolKind, count: number): string {
  switch (kind) {
    case 'read':
      return `read ${count} ${plural(count, 'file')}`
    case 'edit':
      return `edited ${count} ${plural(count, 'file')}`
    case 'delete':
      return `deleted ${count} ${plural(count, 'file')}`
    case 'move':
      return `moved ${count} ${plural(count, 'file')}`
    case 'search':
      return `ran ${count} ${count === 1 ? 'search' : 'searches'}`
    case 'execute':
      return `ran ${count} ${plural(count, 'command')}`
    case 'think':
      return `thought ${count} ${plural(count, 'time')}`
    case 'fetch':
      return `fetched ${count} ${count === 1 ? 'URL' : 'URLs'}`
    case 'other':
      return `made ${count} ${plural(count, 'tool call')}`
  }
}

function summarizeCalls(calls: ToolCallItem[]): string {
  const counts = new Map<ToolKind, number>()
  for (const call of calls) {
    counts.set(call.toolKind, (counts.get(call.toolKind) ?? 0) + 1)
  }
  const phrases = Array.from(counts.entries()).map(([kind, count]) =>
    kindPhrase(kind, count),
  )
  const joined = phrases.join(', ')
  return joined.charAt(0).toUpperCase() + joined.slice(1)
}

function formatDuration(durationMs: number): string {
  if (durationMs < 1000) return '<1s'
  return `${Math.round(durationMs / 1000)}s`
}

function groupDuration(calls: ToolCallItem[]): number | null {
  const first = calls[0]
  const last = calls[calls.length - 1]
  if (!first || !last) return null
  const start = Date.parse(first.startedAt)
  const end = Date.parse(last.updatedAt)
  if (Number.isNaN(start) || Number.isNaN(end)) return null
  return Math.max(0, end - start)
}

function stepBounds(
  step: ChatStepEntry,
): { start: number; end: number } | null {
  if (step.kind === 'tool_group') {
    const first = step.calls[0]
    const last = step.calls[step.calls.length - 1]
    if (!first || !last) return null
    const start = Date.parse(first.startedAt)
    const end = Date.parse(last.updatedAt)
    if (Number.isNaN(start) || Number.isNaN(end)) return null
    return { start, end }
  }
  const start = Date.parse(step.startedAt)
  const end = Date.parse(step.updatedAt)
  if (Number.isNaN(start) || Number.isNaN(end)) return null
  return { start, end }
}

function stepsDurationMs(steps: ChatStepEntry[]): number {
  let earliest = Number.POSITIVE_INFINITY
  let latest = Number.NEGATIVE_INFINITY
  for (const step of steps) {
    const bounds = stepBounds(step)
    if (!bounds) continue
    earliest = Math.min(earliest, bounds.start)
    latest = Math.max(latest, bounds.end)
  }
  if (!Number.isFinite(earliest) || !Number.isFinite(latest)) return 0
  return Math.max(0, latest - earliest)
}

function stepFailed(step: ChatStepEntry): boolean {
  if (step.kind === 'tool_group') {
    return step.calls.some((call) => call.status === 'failed')
  }
  return step.status === 'failed'
}

function stepNeedsApproval(step: ChatStepEntry): boolean {
  if (step.kind === 'tool_group') {
    return step.calls.some((call) => call.status === 'pending')
  }
  return step.status === 'pending'
}

function buildStepGroup(steps: ChatStepEntry[]): ChatStepGroupEntry {
  const first = steps[0]
  const last = steps[steps.length - 1]
  const durationMs = stepsDurationMs(steps)
  const count = steps.length
  const countLabel = `${count} ${plural(count, 'step')}`
  const running =
    last !== undefined && last.kind === 'tool_group' && last.running !== null
  const latestLabel =
    last === undefined
      ? ''
      : last.kind === 'tool_group'
        ? last.summary
        : last.title
  const label = running
    ? `Running · ${countLabel} · ${latestLabel}`
    : `Worked for ${formatDuration(durationMs)} · ${countLabel}`
  return {
    kind: 'step_group',
    id: `steps-${first?.id ?? 'empty'}`,
    steps,
    members: steps,
    label,
    durationMs,
    running,
    failed: steps.some(stepFailed),
    needsApproval: steps.some(stepNeedsApproval),
  }
}

export function groupTranscriptSteps(
  entries: readonly ChatEntry[],
): ChatTranscriptRow[] {
  const rows: ChatTranscriptRow[] = []
  let members: (ChatStepEntry | ChatThinkingEntry)[] = []
  const flushSteps = () => {
    const steps = members.filter(
      (member): member is ChatStepEntry => member.kind !== 'thinking',
    )
    if (steps.length > 1) {
      rows.push({ ...buildStepGroup(steps), members })
    } else {
      rows.push(...members)
    }
    members = []
  }
  for (const entry of entries) {
    if (
      entry.kind === 'tool_group' ||
      entry.kind === 'edit' ||
      entry.kind === 'thinking'
    ) {
      members.push(entry)
    } else {
      flushSteps()
      rows.push(entry)
    }
  }
  flushSteps()
  return rows
}

function buildToolGroup(calls: ToolCallItem[]): ChatToolGroupEntry {
  const first = calls[0]
  const running =
    [...calls].reverse().find(
      (call) => call.status === 'pending' || call.status === 'in_progress',
    ) ?? null
  const summary = summarizeCalls(calls)
  const durationMs = groupDuration(calls)
  const label = running
    ? `${summary} · running ${running.title || 'tool call'}`
    : durationMs !== null
      ? `${summary} · ${formatDuration(durationMs)}`
      : summary
  return {
    kind: 'tool_group',
    id: `group-${first?.toolCallId ?? 'empty'}`,
    calls,
    summary,
    label,
    running,
    durationMs,
  }
}

interface UsageAccumulator {
  runId: string | null
  models: string[]
  usage: TokenUsage
}

function addUsage(
  accumulator: UsageAccumulator,
  model: string,
  usage: TokenUsage,
): void {
  if (!accumulator.models.includes(model)) accumulator.models.push(model)
  accumulator.usage = {
    input_tokens: accumulator.usage.input_tokens + usage.input_tokens,
    cached_input_tokens:
      accumulator.usage.cached_input_tokens + usage.cached_input_tokens,
    output_tokens: accumulator.usage.output_tokens + usage.output_tokens,
    cost_micros: accumulator.usage.cost_micros + usage.cost_micros,
  }
}

export function buildChatEntries(
  transcript: TranscriptState,
  showThinking: boolean,
): ChatEntry[] {
  const entries: ChatEntry[] = []
  let groupCalls: ToolCallItem[] | null = null
  let currentRunKey: string | undefined = undefined
  let usage: UsageAccumulator | null = null

  const flushGroup = () => {
    if (groupCalls && groupCalls.length > 0) {
      entries.push(buildToolGroup(groupCalls))
    }
    groupCalls = null
  }

  const flushUsage = () => {
    if (!usage) return
    const model = usage.models.join(', ')
    entries.push({
      kind: 'usage',
      id: `usage-${usage.runId ?? 'session'}`,
      runId: usage.runId,
      model,
      usage: usage.usage,
    })
    usage = null
  }

  for (const item of transcript.items) {
    const runKey = item.runId ?? ''
    if (currentRunKey !== undefined && runKey !== currentRunKey) {
      flushGroup()
      flushUsage()
    }
    currentRunKey = runKey

    switch (item.kind) {
      case 'message': {
        flushGroup()
        if (item.channel === 'thought') {
          if (showThinking) {
            entries.push({
              kind: 'thinking',
              id: item.id,
              text: item.text,
              streaming: item.streaming,
            })
          }
        } else {
          entries.push({
            kind: 'message',
            id: item.id,
            role: item.role,
            channel: item.channel,
            text: item.text,
            streaming: item.streaming,
            ...(item.author ? { author: item.author } : {}),
          })
        }
        break
      }
      case 'tool_call': {
        const diff =
          item.toolKind === 'edit' ? extractEditDiff(item.output) : null
        if (diff) {
          flushGroup()
          entries.push({
            kind: 'edit',
            id: `edit-${item.toolCallId}`,
            toolCallId: item.toolCallId,
            title: item.title,
            status: item.status,
            path: diff.path,
            diff,
            startedAt: item.startedAt,
            updatedAt: item.updatedAt,
          })
        } else {
          groupCalls = groupCalls ? [...groupCalls, item] : [item]
        }
        break
      }
      case 'plan':
        flushGroup()
        entries.push({
          kind: 'plan',
          id: item.id,
          entries: item.entries,
        })
        break
      case 'approval':
        flushGroup()
        entries.push({
          kind: 'approval',
          id: item.id,
          approvalId: item.approvalId,
          summary: item.summary,
          resolved: (item as ApprovalItem).resolved,
        })
        break
      case 'notice': {
        flushGroup()
        if (usage && (usage.runId ?? '') === runKey) flushUsage()
        const scheduled = parseScheduledMessage(item.text)
        if (scheduled) {
          entries.push({
            kind: 'schedule',
            id: item.id,
            title: scheduled.title,
            runNumber: scheduled.runNumber,
            text: scheduled.prompt,
          })
        } else {
          entries.push({
            kind: 'notice',
            id: item.id,
            tone: item.tone,
            text: item.text,
          })
        }
        break
      }
      case 'usage': {
        if (!usage) {
          usage = {
            runId: item.runId,
            models: [],
            usage: {
              input_tokens: 0,
              cached_input_tokens: 0,
              output_tokens: 0,
              cost_micros: 0,
            },
          }
        }
        addUsage(usage, item.model, item.usage)
        break
      }
    }
  }

  flushGroup()
  flushUsage()
  return entries
}

export interface ChatViewState {
  transcript: TranscriptState
  entries: ChatEntry[]
  expandedGroups: Record<string, boolean>
  expandedCalls: Record<string, boolean>
  showThinking: boolean
}

export type ChatAction =
  | { type: 'event'; event: SessionEvent }
  | { type: 'toggle-group'; id: string }
  | { type: 'expand-group'; id: string }
  | { type: 'toggle-call'; id: string }
  | { type: 'set-thinking'; show: boolean }

export function initialChatState(showThinking = false): ChatViewState {
  return {
    transcript: initialTranscript(),
    entries: [],
    expandedGroups: {},
    expandedCalls: {},
    showThinking,
  }
}

export function chatReducer(
  state: ChatViewState,
  action: ChatAction,
): ChatViewState {
  switch (action.type) {
    case 'event': {
      const transcript = applyEvent(state.transcript, action.event)
      if (transcript === state.transcript) return state
      return {
        ...state,
        transcript,
        entries: buildChatEntries(transcript, state.showThinking),
      }
    }
    case 'toggle-group': {
      const expanded = state.expandedGroups[action.id] !== true
      return {
        ...state,
        expandedGroups: { ...state.expandedGroups, [action.id]: expanded },
      }
    }
    case 'expand-group': {
      if (state.expandedGroups[action.id] === true) return state
      return {
        ...state,
        expandedGroups: { ...state.expandedGroups, [action.id]: true },
      }
    }
    case 'toggle-call': {
      const expanded = state.expandedCalls[action.id] !== true
      return {
        ...state,
        expandedCalls: { ...state.expandedCalls, [action.id]: expanded },
      }
    }
    case 'set-thinking': {
      if (state.showThinking === action.show) return state
      return {
        ...state,
        showThinking: action.show,
        entries: buildChatEntries(state.transcript, action.show),
      }
    }
  }
}
