import { ApiError } from '../api'
import type { MemoryRecord, MemorySettings, ToolStatus } from '../types'

export const MEMORY_MAX_LENGTH = 2000
export const MEMORY_COUNTER_THRESHOLD = 1800
export const MEMORY_PAGE_SIZE = 50

export const MEMORY_EMPTY_PERSONAL =
  'Nothing saved yet. Add one here, or ask an agent to remember something.'
export const MEMORY_DELETE_CONFIRMATION =
  'Agents will stop seeing this. Chats that already used it keep their copy.'
export const MEMORY_DELETE_ALL_CONFIRMATION =
  'Agents will stop seeing them. Chats that already used them keep their copy.'
export const MEMORY_DELETE_ALL_CONFIRM_TEXT = 'delete all'

export type MemoryView = 'personal' | 'organisation'

export const MEMORY_EXPORT_FILENAMES: Record<MemoryView, string> = {
  personal: 'memories.json',
  organisation: 'organisation-memories.json',
}

export function canConfirmMemoryDeleteAll(input: string): boolean {
  return input === MEMORY_DELETE_ALL_CONFIRM_TEXT
}

export function memoryDeleteAllCountSentence(count: number | null): string {
  if (count === null) return 'This deletes all memories.'
  return `This deletes all ${count} ${count === 1 ? 'memory' : 'memories'}.`
}

export function memoryDeletedAllSentence(count: number): string {
  return `Deleted ${count} memories.`
}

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

/** Which memory tool a raw tool name refers to. */
export type MemoryToolAction = 'save' | 'search'

/** Tool call fields needed to build a memory display model. */
export interface MemoryToolCallSource {
  name?: string | null
  title?: string | null
  status?: ToolStatus
  input?: unknown
  output?: string | null
}

/** One memory returned by a search. */
export interface MemorySearchEntry {
  scope: 'user' | 'org'
  label: 'Yours' | 'Organisation'
  text: string
}

/** Display model for a memory save tool call. */
export interface MemorySaveDisplay {
  kind: 'memory_save'
  status: ToolStatus
  title: string
  preview: string | null
  error: string | null
}

/** Display model for a memory search tool call. */
export interface MemorySearchDisplay {
  kind: 'memory_search'
  status: ToolStatus
  title: string
  query: string
  count: number
  summary: string | null
  entries: MemorySearchEntry[]
  error: string | null
}

/** Display model for a memory tool call. */
export type MemoryToolDisplay = MemorySaveDisplay | MemorySearchDisplay

const MEMORY_TOOL_ACTIONS: Record<string, MemoryToolAction> = {
  memory_save: 'save',
  memory_memory_save: 'save',
  memory_search: 'search',
  memory_memory_search: 'search',
}

/** Recognises a memory tool name, with or without the MCP server prefix. */
export function memoryToolAction(
  name: string | null | undefined,
): MemoryToolAction | null {
  if (!name) return null
  return MEMORY_TOOL_ACTIONS[name.trim().toLowerCase()] ?? null
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function parseArguments(input: unknown): Record<string, unknown> | null {
  if (typeof input === 'string') {
    const trimmed = input.trim()
    if (!trimmed) return null
    try {
      const parsed: unknown = JSON.parse(trimmed)
      return isRecord(parsed) ? parsed : null
    } catch {
      return null
    }
  }
  return isRecord(input) ? input : null
}

function stringField(
  record: Record<string, unknown> | null,
  key: string,
): string {
  const value = record?.[key]
  return typeof value === 'string' ? value : ''
}

function maybeJsonOutput(output: string | null): unknown | null {
  if (!output) return null
  const trimmed = output.trim()
  if (!trimmed.startsWith('{') && !trimmed.startsWith('[')) return null
  try {
    return JSON.parse(trimmed) as unknown
  } catch {
    return null
  }
}

function textFromStructured(value: unknown): string | null {
  if (typeof value === 'string') return value
  if (Array.isArray(value)) {
    const parts = value
      .map((item) => textFromStructured(item))
      .filter((part): part is string => part !== null)
    return parts.length > 0 ? parts.join('\n') : null
  }
  if (!isRecord(value)) return null
  if (Array.isArray(value.content)) {
    return textFromStructured(value.content)
  }
  if (typeof value.content === 'string') return value.content
  if (typeof value.text === 'string') return value.text
  if (typeof value.message === 'string') return value.message
  if (typeof value.error === 'string') return value.error
  if (isRecord(value.error) && typeof value.error.message === 'string') {
    return value.error.message
  }
  if (value.result !== undefined) return textFromStructured(value.result)
  return null
}

function structuredMemories(value: unknown): unknown[] | null {
  if (Array.isArray(value)) return value
  if (!isRecord(value)) return null
  if (Array.isArray(value.memories)) return value.memories
  for (const container of [
    'structuredContent',
    'structured',
    'result',
    'output',
  ]) {
    if (!(container in value)) continue
    const nested = structuredMemories(value[container])
    if (nested !== null) return nested
  }
  return null
}

function normalizeScope(value: unknown): 'user' | 'org' | null {
  if (typeof value !== 'string') return null
  const scope = value.trim().toLowerCase()
  if (scope === 'user' || scope === 'yours' || scope === 'personal') {
    return 'user'
  }
  if (
    scope === 'org' ||
    scope === 'organisation' ||
    scope === 'organization' ||
    scope === 'shared'
  ) {
    return 'org'
  }
  return null
}

function entryForScope(
  scope: 'user' | 'org',
  text: string,
): MemorySearchEntry {
  return {
    scope,
    label: scope === 'org' ? 'Organisation' : 'Yours',
    text,
  }
}

function entriesFromStructured(items: unknown[]): MemorySearchEntry[] {
  const entries: MemorySearchEntry[] = []
  for (const item of items) {
    if (!isRecord(item) || typeof item.text !== 'string') continue
    entries.push(entryForScope(normalizeScope(item.scope) ?? 'user', item.text))
  }
  return entries
}

function entriesFromText(text: string): MemorySearchEntry[] {
  const entries: MemorySearchEntry[] = []
  for (const line of text.split(/\r?\n/)) {
    const match = /^\[(\d+)\]\s+\(([^,]+),\s*([^)]+)\)\s?(.*)$/.exec(line)
    if (match) {
      const scope = normalizeScope(match[2]) ?? 'user'
      entries.push(entryForScope(scope, match[4] ?? ''))
      continue
    }
    const previous = entries[entries.length - 1]
    if (
      previous &&
      line.trim() !== '' &&
      !line.startsWith('Saved memories')
    ) {
      previous.text = previous.text ? `${previous.text}\n${line}` : line
    }
  }
  return entries
}

function parseSearchOutput(output: string | null): MemorySearchEntry[] {
  const parsed = maybeJsonOutput(output)
  if (parsed !== null) {
    const structured = structuredMemories(parsed)
    if (structured !== null) return entriesFromStructured(structured)
    const text = textFromStructured(parsed)
    return text === null ? [] : entriesFromText(text)
  }
  return output === null ? [] : entriesFromText(output)
}

function errorSentence(output: string | null): string | null {
  if (output === null) return null
  const parsed = maybeJsonOutput(output)
  if (parsed !== null) {
    const text = textFromStructured(parsed)
    if (text?.trim()) return text.trim()
  }
  const trimmed = output.trim()
  return trimmed || null
}

const MEMORY_PREVIEW_LINES = 3

function savePreview(text: string): string | null {
  if (!text.trim()) return null
  const normalized = text.replace(/\r\n?/g, '\n')
  const lines = normalized.split('\n')
  if (lines.length <= MEMORY_PREVIEW_LINES) return normalized
  const shown = lines.slice(0, MEMORY_PREVIEW_LINES)
  const last = shown[MEMORY_PREVIEW_LINES - 1] ?? ''
  shown[MEMORY_PREVIEW_LINES - 1] = `${last}…`
  return shown.join('\n')
}

function saveTitle(status: ToolStatus): string {
  if (status === 'pending' || status === 'in_progress') {
    return 'Saving a memory…'
  }
  if (status === 'failed') return 'Could not save a memory'
  return 'Saved a memory'
}

/** Builds the readable display model for a memory tool call. */
export function describeMemoryToolCall(
  call: MemoryToolCallSource,
): MemoryToolDisplay | null {
  const action = memoryToolAction(call.name ?? call.title)
  if (!action) return null
  const status = call.status ?? 'completed'
  const args = parseArguments(call.input)
  if (action === 'save') {
    return {
      kind: 'memory_save',
      status,
      title: saveTitle(status),
      preview: savePreview(stringField(args, 'text')),
      error: status === 'failed' ? errorSentence(call.output ?? null) : null,
    }
  }
  const query = stringField(args, 'query').trim()
  const pending = status === 'pending' || status === 'in_progress'
  const base = pending ? 'Searching memories…' : 'Searched memories'
  const title = query ? `${base} "${query}"` : base
  const entries = status === 'completed' ? parseSearchOutput(call.output ?? null) : []
  const summary =
    status === 'completed'
      ? entries.length === 0
        ? 'Nothing found'
        : `${entries.length} found`
      : null
  return {
    kind: 'memory_search',
    status,
    title,
    query,
    count: entries.length,
    summary,
    entries,
    error: status === 'failed' ? errorSentence(call.output ?? null) : null,
  }
}
