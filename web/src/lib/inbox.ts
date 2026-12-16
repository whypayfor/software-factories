import type { QueryClient } from '@tanstack/react-query'
import type { InboxItem, InboxKind, InboxResponse } from '../types'

export interface InboxGroups {
  needsYou: InboxItem[]
  updates: InboxItem[]
}

export interface InboxKeyInput {
  key: string
  typing: boolean
  ctrlKey?: boolean
  metaKey?: boolean
  altKey?: boolean
}

export type InboxKeyAction =
  | { type: 'move'; delta: 1 | -1 }
  | { type: 'open' }
  | { type: 'approve' }
  | { type: 'deny' }
  | { type: 'done' }

export interface InboxKeyTarget {
  tagName?: string | null
  isContentEditable?: boolean | null
}

export function inboxQueryKey(
  apiKey: string | null,
  slug: string,
): readonly unknown[] {
  return ['inbox', apiKey, slug]
}

export function isBlockingKind(kind: InboxKind): boolean {
  return kind === 'approval' || kind === 'failed'
}

export function inboxItemKey(item: InboxItem): string {
  return `${item.kind}:${item.session_id}:${item.seq}`
}

export interface InboxItemText {
  primary: string
  secondary: string | null
  showTitle: boolean
}

const SHORT_DONE_SUMMARY_LENGTH = 12

/** Returns the main and secondary text shown for an inbox item. */
export function inboxItemText(item: InboxItem): InboxItemText {
  const summary = item.summary.trim()
  const title = item.title || 'Untitled chat'
  if (item.kind === 'approval') {
    return {
      primary: `Wants permission: ${summary || 'No details'}`,
      secondary: null,
      showTitle: true,
    }
  }
  if (item.kind === 'done' && summary.length < SHORT_DONE_SUMMARY_LENGTH) {
    return {
      primary: title,
      secondary: summary.length > 0 ? summary : null,
      showTitle: false,
    }
  }
  return {
    primary: summary || (item.kind === 'done' ? 'Run finished' : 'No details'),
    secondary: null,
    showTitle: true,
  }
}

function itemTime(item: InboxItem): number {
  const parsed = Date.parse(item.ts)
  return Number.isNaN(parsed) ? 0 : parsed
}

export function groupInbox(items: readonly InboxItem[]): InboxGroups {
  const needsYou: InboxItem[] = []
  const updates: InboxItem[] = []
  for (const item of items) {
    if (isBlockingKind(item.kind)) {
      needsYou.push(item)
    } else {
      updates.push(item)
    }
  }
  const newestFirst = (a: InboxItem, b: InboxItem) =>
    itemTime(b) - itemTime(a)
  needsYou.sort(newestFirst)
  updates.sort(newestFirst)
  return { needsYou, updates }
}

export function blockingSessionIds(
  items: readonly InboxItem[],
): Set<string> {
  const ids = new Set<string>()
  for (const item of items) {
    if (isBlockingKind(item.kind)) ids.add(item.session_id)
  }
  return ids
}

export function isTypingTarget(
  target: InboxKeyTarget | null | undefined,
): boolean {
  if (!target) return false
  if (target.isContentEditable) return true
  const tag = target.tagName?.toUpperCase()
  return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT'
}

export function inboxKeyAction(
  input: InboxKeyInput,
): InboxKeyAction | null {
  if (input.typing) return null
  if (input.ctrlKey || input.metaKey || input.altKey) return null
  switch (input.key) {
    case 'j':
    case 'ArrowDown':
      return { type: 'move', delta: 1 }
    case 'k':
    case 'ArrowUp':
      return { type: 'move', delta: -1 }
    case 'Enter':
      return { type: 'open' }
    case 'a':
      return { type: 'approve' }
    case 'd':
      return { type: 'deny' }
    case 'e':
      return { type: 'done' }
    default:
      return null
  }
}

export function nextSelectedIndex(
  current: number,
  delta: number,
  count: number,
): number {
  if (count <= 0) return -1
  return Math.max(0, Math.min(count - 1, current + delta))
}

export function optimisticRemoveInboxItem(
  inbox: InboxResponse,
  item: InboxItem,
): InboxResponse {
  const key = inboxItemKey(item)
  const found = inbox.items.some((candidate) => inboxItemKey(candidate) === key)
  if (!found) return inbox
  return {
    blocking: isBlockingKind(item.kind)
      ? Math.max(0, inbox.blocking - 1)
      : inbox.blocking,
    items: inbox.items.filter(
      (candidate) => inboxItemKey(candidate) !== key,
    ),
  }
}

export async function performOptimisticInboxAction(
  queryClient: QueryClient,
  queryKey: readonly unknown[],
  item: InboxItem,
  action: () => Promise<void>,
): Promise<void> {
  await queryClient.cancelQueries({ queryKey })
  const previous = queryClient.getQueryData<InboxResponse>(queryKey)
  if (previous) {
    queryClient.setQueryData(queryKey, optimisticRemoveInboxItem(previous, item))
  }
  try {
    await action()
  } catch (error) {
    if (previous) {
      queryClient.setQueryData(queryKey, previous)
    }
    throw error
  }
}
