import { QueryClient } from '@tanstack/react-query'
import { describe, expect, it } from 'vitest'
import type { InboxItem, InboxResponse } from '../types'
import { formatRelativeTime } from './format'
import {
  blockingSessionIds,
  groupInbox,
  inboxItemKey,
  inboxItemText,
  inboxKeyAction,
  isTypingTarget,
  nextSelectedIndex,
  optimisticRemoveInboxItem,
  performOptimisticInboxAction,
} from './inbox'

function item(
  overrides: Partial<InboxItem> & Pick<InboxItem, 'kind' | 'seq' | 'ts'>,
): InboxItem {
  return {
    session_id: 'ses_default',
    title: 'Chat',
    summary: 'summary',
    ...overrides,
  }
}

describe('inbox grouping and ordering', () => {
  it('puts blocking items in needs you and finished items in updates, newest first', () => {
    const approval = item({
      kind: 'approval',
      session_id: 'ses_approval',
      seq: 2,
      ts: '2026-12-16T10:00:00Z',
      approval_id: 'apr_1',
    })
    const failed = item({
      kind: 'failed',
      session_id: 'ses_failed',
      seq: 4,
      ts: '2026-12-16T09:00:00Z',
    })
    const doneNew = item({
      kind: 'done',
      session_id: 'ses_done_new',
      seq: 1,
      ts: '2026-12-16T11:00:00Z',
    })
    const doneOld = item({
      kind: 'done',
      session_id: 'ses_done_old',
      seq: 1,
      ts: '2026-12-16T08:00:00Z',
    })

    const groups = groupInbox([doneOld, failed, doneNew, approval])

    expect(groups.needsYou.map(inboxItemKey)).toEqual([
      inboxItemKey(approval),
      inboxItemKey(failed),
    ])
    expect(groups.updates.map(inboxItemKey)).toEqual([
      inboxItemKey(doneNew),
      inboxItemKey(doneOld),
    ])
  })

  it('collects unique session ids with blocking items', () => {
    const ids = blockingSessionIds([
      item({
        kind: 'approval',
        session_id: 'ses_a',
        seq: 1,
        ts: '2026-12-16T10:00:00Z',
        approval_id: 'apr_1',
      }),
      item({
        kind: 'failed',
        session_id: 'ses_a',
        seq: 2,
        ts: '2026-12-16T10:01:00Z',
      }),
      item({
        kind: 'done',
        session_id: 'ses_b',
        seq: 1,
        ts: '2026-12-16T10:02:00Z',
      }),
    ])
    expect([...ids]).toEqual(['ses_a'])
  })
})

describe('inbox row text', () => {
  it('prefixes approval summaries with wants permission', () => {
    expect(
      inboxItemText(
        item({
          kind: 'approval',
          seq: 1,
          ts: '2026-12-16T10:00:00Z',
          summary: '.env',
        }),
      ),
    ).toEqual({
      primary: 'Wants permission: .env',
      secondary: null,
      showTitle: true,
    })
  })

  it('shows the chat title for done rows with an empty or short summary', () => {
    expect(
      inboxItemText(
        item({
          kind: 'done',
          seq: 1,
          ts: '2026-12-16T10:00:00Z',
          title: 'Fix the build',
          summary: 'ok',
        }),
      ),
    ).toEqual({
      primary: 'Fix the build',
      secondary: 'ok',
      showTitle: false,
    })
    expect(
      inboxItemText(
        item({
          kind: 'done',
          seq: 2,
          ts: '2026-12-16T10:00:00Z',
          title: 'Fix the build',
          summary: '',
        }),
      ),
    ).toEqual({
      primary: 'Fix the build',
      secondary: null,
      showTitle: false,
    })
  })

  it('keeps a done summary of twelve or more characters as the main text', () => {
    expect(
      inboxItemText(
        item({
          kind: 'done',
          seq: 1,
          ts: '2026-12-16T10:00:00Z',
          title: 'Fix the build',
          summary: 'twelve chars',
        }),
      ),
    ).toEqual({
      primary: 'twelve chars',
      secondary: null,
      showTitle: true,
    })
  })

  it('leaves failed summaries as the main text', () => {
    expect(
      inboxItemText(
        item({
          kind: 'failed',
          seq: 1,
          ts: '2026-12-16T10:00:00Z',
          title: 'Fix the build',
          summary: 'budget exhausted',
        }),
      ),
    ).toEqual({
      primary: 'budget exhausted',
      secondary: null,
      showTitle: true,
    })
  })
})

describe('inbox keyboard handling', () => {
  it('maps movement, open, approve, deny and done keys', () => {
    expect(inboxKeyAction({ key: 'j', typing: false })).toEqual({
      type: 'move',
      delta: 1,
    })
    expect(inboxKeyAction({ key: 'ArrowDown', typing: false })).toEqual({
      type: 'move',
      delta: 1,
    })
    expect(inboxKeyAction({ key: 'k', typing: false })).toEqual({
      type: 'move',
      delta: -1,
    })
    expect(inboxKeyAction({ key: 'ArrowUp', typing: false })).toEqual({
      type: 'move',
      delta: -1,
    })
    expect(inboxKeyAction({ key: 'Enter', typing: false })).toEqual({
      type: 'open',
    })
    expect(inboxKeyAction({ key: 'a', typing: false })).toEqual({
      type: 'approve',
    })
    expect(inboxKeyAction({ key: 'd', typing: false })).toEqual({
      type: 'deny',
    })
    expect(inboxKeyAction({ key: 'e', typing: false })).toEqual({
      type: 'done',
    })
  })

  it('ignores shortcuts while typing and when modifiers are held', () => {
    expect(inboxKeyAction({ key: 'a', typing: true })).toBeNull()
    expect(
      inboxKeyAction({ key: 'a', typing: false, ctrlKey: true }),
    ).toBeNull()
    expect(
      inboxKeyAction({ key: 'd', typing: false, metaKey: true }),
    ).toBeNull()
    expect(
      inboxKeyAction({ key: 'e', typing: false, altKey: true }),
    ).toBeNull()
    expect(inboxKeyAction({ key: 'x', typing: false })).toBeNull()
  })

  it('recognises typing targets and clamps selection movement', () => {
    expect(isTypingTarget({ tagName: 'INPUT' })).toBe(true)
    expect(isTypingTarget({ tagName: 'textarea' })).toBe(true)
    expect(isTypingTarget({ tagName: 'SELECT' })).toBe(true)
    expect(isTypingTarget({ tagName: 'DIV', isContentEditable: true })).toBe(
      true,
    )
    expect(isTypingTarget({ tagName: 'DIV' })).toBe(false)
    expect(isTypingTarget(null)).toBe(false)

    expect(nextSelectedIndex(0, 1, 3)).toBe(1)
    expect(nextSelectedIndex(2, 1, 3)).toBe(2)
    expect(nextSelectedIndex(0, -1, 3)).toBe(0)
    expect(nextSelectedIndex(-1, 1, 3)).toBe(0)
    expect(nextSelectedIndex(0, 1, 0)).toBe(-1)
  })
})

describe('inbox optimistic updates', () => {
  const approval = item({
    kind: 'approval',
    session_id: 'ses_approval',
    seq: 3,
    ts: '2026-12-16T10:00:00Z',
    approval_id: 'apr_1',
  })
  const done = item({
    kind: 'done',
    session_id: 'ses_done',
    seq: 1,
    ts: '2026-12-16T09:00:00Z',
  })
  const initial: InboxResponse = {
    blocking: 1,
    items: [approval, done],
  }

  it('removes the item and lowers blocking only for blocking items', () => {
    const afterApproval = optimisticRemoveInboxItem(initial, approval)
    expect(afterApproval).toEqual({ blocking: 0, items: [done] })

    const afterDone = optimisticRemoveInboxItem(initial, done)
    expect(afterDone).toEqual({ blocking: 1, items: [approval] })
  })

  it('shows the optimistic update while the request runs and rolls back on failure', async () => {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const queryKey = ['inbox', 'key', 'default']
    queryClient.setQueryData(queryKey, initial)

    let seenDuringRequest: InboxResponse | undefined
    await expect(
      performOptimisticInboxAction(
        queryClient,
        queryKey,
        approval,
        async () => {
          seenDuringRequest =
            queryClient.getQueryData<InboxResponse>(queryKey)
          throw new Error('network down')
        },
      ),
    ).rejects.toThrow('network down')

    expect(seenDuringRequest).toEqual({ blocking: 0, items: [done] })
    expect(queryClient.getQueryData<InboxResponse>(queryKey)).toEqual(initial)
  })

  it('keeps the optimistic removal after a successful request', async () => {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const queryKey = ['inbox', 'key', 'default']
    queryClient.setQueryData(queryKey, initial)

    await performOptimisticInboxAction(
      queryClient,
      queryKey,
      done,
      async () => undefined,
    )

    expect(queryClient.getQueryData<InboxResponse>(queryKey)).toEqual({
      blocking: 1,
      items: [approval],
    })
  })
})

describe('relative time', () => {
  it('formats recent and older timestamps relative to now', () => {
    const now = Date.parse('2026-12-16T12:00:00Z')
    expect(formatRelativeTime('2026-12-16T11:59:50Z', now)).toBe('just now')
    expect(formatRelativeTime('2026-12-16T11:55:00Z', now)).toBe('5m ago')
    expect(formatRelativeTime('2026-12-16T09:00:00Z', now)).toBe('3h ago')
    expect(formatRelativeTime('2026-12-14T12:00:00Z', now)).toBe('2d ago')
  })
})
