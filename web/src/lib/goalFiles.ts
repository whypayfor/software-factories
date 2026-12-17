import type {
  GoalAgent,
  GoalFileEntry,
  GoalFileModifiedBy,
  GoalMember,
  Whoami,
} from '../types'
import {
  MAX_IMAGE_BYTES,
  hasNulByte,
  type FilePreviewKind,
  type FilePreviewPolicy,
} from './files'

export const QUOTA_WARNING_RATIO = 0.8

const BLOCKED_INLINE_EXTENSIONS = new Set(['html', 'htm', 'xhtml', 'svg'])

const SAFE_IMAGE_MIME_TYPES: Record<string, string> = {
  png: 'image/png',
  jpg: 'image/jpeg',
  jpeg: 'image/jpeg',
  gif: 'image/gif',
  webp: 'image/webp',
  bmp: 'image/bmp',
}

function extensionOf(name: string): string | null {
  const dot = name.lastIndexOf('.')
  if (dot === -1 || dot === name.length - 1) return null
  return name.slice(dot + 1).toLowerCase()
}

export function compareGoalFileEntries(
  left: Pick<GoalFileEntry, 'kind' | 'name'>,
  right: Pick<GoalFileEntry, 'kind' | 'name'>,
): number {
  if (left.kind !== right.kind) return left.kind === 'dir' ? -1 : 1
  return left.name.localeCompare(right.name)
}

export function sortGoalFileEntries<
  T extends Pick<GoalFileEntry, 'kind' | 'name'>,
>(entries: readonly T[]): T[] {
  return [...entries].sort(compareGoalFileEntries)
}

export function quotaRatio(used: number, quota: number): number {
  if (quota <= 0) return used > 0 ? 1 : 0
  return Math.max(0, used) / quota
}

export function isQuotaWarning(used: number, quota: number): boolean {
  if (quota <= 0) return used > 0
  return quotaRatio(used, quota) > QUOTA_WARNING_RATIO
}

export function isBlockedInlineMarkupName(name: string): boolean {
  const extension = extensionOf(name)
  return extension !== null && BLOCKED_INLINE_EXTENSIONS.has(extension)
}

export function goalPreviewImageMimeType(name: string): string | null {
  const extension = extensionOf(name)
  if (extension === null) return null
  return SAFE_IMAGE_MIME_TYPES[extension] ?? null
}

export function classifyGoalFile(
  name: string,
  size: number,
  bytes?: Uint8Array,
): FilePreviewKind {
  if (isBlockedInlineMarkupName(name)) return 'binary'
  if (goalPreviewImageMimeType(name) !== null) {
    return size < MAX_IMAGE_BYTES ? 'image' : 'binary'
  }
  if (bytes && hasNulByte(bytes)) return 'binary'
  return 'text'
}

export function mayPreviewGoalFileInline(
  name: string,
  size: number,
  bytes?: Uint8Array,
): boolean {
  return classifyGoalFile(name, size, bytes) !== 'binary'
}

export const GOAL_FILE_PREVIEW_POLICY: FilePreviewPolicy = {
  imageMimeType: goalPreviewImageMimeType,
  classify: classifyGoalFile,
}

export interface GoalFileAuthorView {
  kind: 'user' | 'agent' | 'computer' | 'unknown'
  label: string
  detail: string | null
  taskNumber: number | null
  sessionId: string | null
  title: string
}

function shortId(id: string): string {
  return id.length > 8 ? id.slice(0, 8) : id
}

export function describeGoalFileAuthor(
  modifiedBy: GoalFileModifiedBy | null,
  members: readonly Pick<GoalMember, 'user' | 'display_name' | 'email'>[],
  agents: readonly Pick<GoalAgent, 'id' | 'title' | 'task_number'>[],
): GoalFileAuthorView {
  if (!modifiedBy) {
    return {
      kind: 'unknown',
      label: 'Unknown',
      detail: null,
      taskNumber: null,
      sessionId: null,
      title: 'Unknown author',
    }
  }
  if (modifiedBy.kind === 'agent') {
    const sessionId = modifiedBy.session_id ?? null
    const agent = sessionId
      ? agents.find((entry) => entry.id === sessionId)
      : undefined
    const label = agent?.title.trim() || 'Agent'
    const taskNumber = modifiedBy.task_number ?? agent?.task_number ?? null
    return {
      kind: 'agent',
      label,
      detail: taskNumber !== null ? `T-${taskNumber}` : null,
      taskNumber,
      sessionId,
      title: sessionId ? `Open chat with ${label}` : label,
    }
  }
  if (modifiedBy.kind === 'user') {
    const member = modifiedBy.user_id
      ? members.find((entry) => entry.user === modifiedBy.user_id)
      : undefined
    const label =
      member?.display_name.trim() ||
      member?.email ||
      (modifiedBy.user_id ? `User ${shortId(modifiedBy.user_id)}` : 'Unknown')
    return {
      kind: 'user',
      label,
      detail: null,
      taskNumber: null,
      sessionId: null,
      title: member?.email ?? label,
    }
  }
  return {
    kind: 'computer',
    label: 'Goal computer',
    detail: null,
    taskNumber: null,
    sessionId: null,
    title: modifiedBy.computer_id ?? 'Goal computer',
  }
}

export function canWriteGoalFiles(
  goal: { members: readonly Pick<GoalMember, 'user'>[] },
  whoami: Whoami | null | undefined,
): boolean {
  if (!whoami) return false
  if (whoami.instance_admin) return true
  if (whoami.permissions.includes('goals.manage_all')) return true
  if (whoami.principal.kind !== 'user') return false
  const userId = whoami.principal.id
  return goal.members.some((member) => member.user === userId)
}
