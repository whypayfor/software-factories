import { extractDiffFiles, type EditDiff } from './diff'
import type { ToolCallItem, TranscriptItem } from './transcript'

export type ChangeBadge = 'created' | 'edited' | 'written'

export interface FileChange {
  toolCallId: string
  title: string
  badge: ChangeBadge
  diff: EditDiff | null
  content: string | null
}

export interface ChangedFile {
  path: string
  badge: ChangeBadge
  additions: number
  deletions: number
  changes: FileChange[]
}

interface ChangeRecord extends FileChange {
  order: number
  at: string
}

function isWriteCall(call: ToolCallItem): boolean {
  return /^write(?:\s|$)/i.test(call.title.trim())
}

function stripMoreSuffix(value: string): string {
  return value.replace(/\s+\(\+\d+ more\)\s*$/i, '').trim()
}

function pathFromOutput(output: string | null): string | null {
  if (!output) return null
  const trimmed = output.trim()
  if (!trimmed) return null
  try {
    const parsed: unknown = JSON.parse(trimmed)
    if (typeof parsed === 'object' && parsed !== null && !Array.isArray(parsed)) {
      const record = parsed as Record<string, unknown>
      for (const key of ['path', 'file', 'filename', 'name']) {
        if (typeof record[key] === 'string' && record[key].trim() !== '') {
          return record[key].trim()
        }
      }
    }
  } catch {
    const created = /created file successfully:\s*(.+)$/i.exec(trimmed)
    if (created?.[1]) return created[1].trim()
  }
  const created = /created file successfully:\s*(.+)$/i.exec(trimmed)
  if (created?.[1]) return created[1].trim()
  const wrote =
    /^(?:wrote|written|created|saved|updated)\s+(?:file\s+)?(.+)$/im.exec(trimmed)
  if (wrote?.[1]) return wrote[1].trim()
  return null
}

export function toolCallPath(call: ToolCallItem): string | null {
  if (call.output) {
    const files = extractDiffFiles(call.output)
    if (files.length > 0 && files[0]?.path) return files[0].path
  }
  if (
    call.toolKind === 'edit' ||
    call.toolKind === 'delete' ||
    call.toolKind === 'move'
  ) {
    const title = call.title.trim()
    const match =
      /^(?:write|edit|delete|move|create)(?:\s+file)?\s+(.+)$/i.exec(title)
    if (match?.[1]) {
      const path = stripMoreSuffix(match[1])
      if (path) return path
    }
  }
  if (isWriteCall(call)) {
    const fromOutput = pathFromOutput(call.output)
    if (fromOutput) return fromOutput
  }
  return null
}

export function extractWrittenContent(output: string | null): string | null {
  if (!output) return null
  const trimmed = output.trim()
  if (!trimmed) return null
  try {
    const parsed: unknown = JSON.parse(trimmed)
    if (typeof parsed === 'object' && parsed !== null && !Array.isArray(parsed)) {
      const record = parsed as Record<string, unknown>
      for (const key of ['content', 'contents', 'text', 'newText', 'new_text']) {
        if (typeof record[key] === 'string') {
          const content = record[key]
          return content.length > 0 ? content : null
        }
      }
    }
  } catch {
    return isStatusOnlyOutput(trimmed) ? null : output
  }
  return isStatusOnlyOutput(trimmed) ? null : output
}

function isStatusOnlyOutput(trimmed: string): boolean {
  if (trimmed.includes('\n')) return false
  if (trimmed.length > 240) return false
  return /^(?:created file successfully|created|wrote|written|saved|updated|edited|file written|wrote file)\b/i.test(
    trimmed,
  )
}

function badgeForDiff(
  status: 'created' | 'edited' | 'deleted',
  write: boolean,
): ChangeBadge {
  if (status === 'created') return 'created'
  if (status === 'deleted') return 'edited'
  return write ? 'written' : 'edited'
}

function compareRecords(a: ChangeRecord, b: ChangeRecord): number {
  const aTime = Date.parse(a.at)
  const bTime = Date.parse(b.at)
  if (!Number.isNaN(aTime) && !Number.isNaN(bTime) && aTime !== bTime) {
    return aTime - bTime
  }
  return a.order - b.order
}

function combinedBadge(records: ChangeRecord[]): ChangeBadge {
  if (records.some((record) => record.badge === 'created')) return 'created'
  if (
    records.some((record) => record.badge === 'written') &&
    records.some((record) => record.badge === 'edited')
  ) {
    return 'edited'
  }
  if (records.some((record) => record.badge === 'written')) return 'written'
  return 'edited'
}

export function buildChangeList(items: TranscriptItem[]): ChangedFile[] {
  const byPath = new Map<string, ChangeRecord[]>()

  const addRecord = (path: string, record: ChangeRecord) => {
    const normalized = stripMoreSuffix(path.trim())
    if (!normalized) return
    const records = byPath.get(normalized)
    if (records) {
      records.push({ ...record })
    } else {
      byPath.set(normalized, [{ ...record }])
    }
  }

  items.forEach((item, index) => {
    if (item.kind !== 'tool_call') return
    if (item.toolKind !== 'edit' && !isWriteCall(item)) return
    const files = extractDiffFiles(item.output)
    if (files.length > 0) {
      const write = isWriteCall(item)
      for (const file of files) {
        addRecord(file.path, {
          toolCallId: item.toolCallId,
          title: item.title,
          badge: badgeForDiff(file.status, write),
          diff: file.diff,
          content: null,
          order: index,
          at: item.updatedAt,
        })
      }
      return
    }
    if (isWriteCall(item) && item.status === 'completed') {
      const path = toolCallPath(item)
      if (!path) return
      addRecord(path, {
        toolCallId: item.toolCallId,
        title: item.title,
        badge: 'written',
        diff: null,
        content: extractWrittenContent(item.output),
        order: index,
        at: item.updatedAt,
      })
    }
  })

  const entries = Array.from(byPath.entries()).map(([path, value]) => {
    const records = [...value].sort(compareRecords)
    const last = records[records.length - 1]
    const additions = records.reduce(
      (total, record) => total + (record.diff?.additions ?? 0),
      0,
    )
    const deletions = records.reduce(
      (total, record) => total + (record.diff?.deletions ?? 0),
      0,
    )
    const file: ChangedFile = {
      path,
      badge: combinedBadge(records),
      additions,
      deletions,
      changes: records.map((record) => ({
        toolCallId: record.toolCallId,
        title: record.title,
        badge: record.badge,
        diff: record.diff,
        content: record.content,
      })),
    }
    return {
      file,
      lastTime: last ? (Number.isNaN(Date.parse(last.at)) ? 0 : Date.parse(last.at)) : 0,
      lastOrder: last?.order ?? 0,
    }
  })

  entries.sort((a, b) => {
    if (a.lastTime !== b.lastTime) return b.lastTime - a.lastTime
    return b.lastOrder - a.lastOrder
  })
  return entries.map((entry) => entry.file)
}

export function resolveSelectedPath(
  files: ChangedFile[],
  selected: string | null,
): string | null {
  if (selected !== null && files.some((file) => file.path === selected)) {
    return selected
  }
  return files[0]?.path ?? null
}
