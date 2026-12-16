import { useQueryClient } from '@tanstack/react-query'
import { useNavigate, useParams } from '@tanstack/react-router'
import {
  useCallback,
  useEffect,
  useMemo,
  useState,
  type MouseEvent,
} from 'react'
import { decideApproval, dismissInbox } from '../api'
import { useAuth } from '../auth'
import { Dither } from '../components/Dither'
import { Button } from '../components/ui/button'
import { Kbd } from '../components/ui/kbd'
import { useInboxQuery } from '../hooks/useInboxQuery'
import { formatRelativeTime } from '../lib/format'
import {
  groupInbox,
  inboxItemKey,
  inboxItemText,
  inboxKeyAction,
  inboxQueryKey,
  isTypingTarget,
  nextSelectedIndex,
  performOptimisticInboxAction,
  type InboxKeyTarget,
} from '../lib/inbox'
import { cn } from '../lib/utils'
import type { InboxItem, InboxKind } from '../types'

type InboxAction = 'approve' | 'deny' | 'done'

const KIND_LABELS: Record<InboxKind, string> = {
  approval: 'Approve',
  failed: 'Failed',
  done: 'Done',
}

const KIND_CLASS: Record<InboxKind, string> = {
  approval: 'text-warn',
  failed: 'text-bad',
  done: 'text-ok',
}

function itemTitle(item: InboxItem): string {
  return item.title || 'Untitled chat'
}

interface ItemActionsProps {
  item: InboxItem
  pending: boolean
  onAction: (item: InboxItem, action: InboxAction) => void
  onOpen: (item: InboxItem) => void
}

function ItemActions({ item, pending, onAction, onOpen }: ItemActionsProps) {
  const stop = (event: MouseEvent<HTMLButtonElement>) => {
    event.stopPropagation()
  }
  const buttonClass = 'h-6 px-2 text-[10px]'
  return (
    <div className="flex shrink-0 flex-wrap items-center gap-1.5">
      {item.kind === 'approval' ? (
        <>
          <Button
            size="sm"
            className={buttonClass}
            disabled={pending}
            onClick={(event) => {
              stop(event)
              onAction(item, 'approve')
            }}
          >
            Approve
          </Button>
          <Button
            size="sm"
            variant="outline"
            className={buttonClass}
            disabled={pending}
            onClick={(event) => {
              stop(event)
              onAction(item, 'deny')
            }}
          >
            Deny
          </Button>
        </>
      ) : null}
      {item.kind === 'failed' ? (
        <Button
          size="sm"
          variant="outline"
          className={buttonClass}
          onClick={(event) => {
            stop(event)
            onOpen(item)
          }}
        >
          Open
        </Button>
      ) : null}
      {item.kind === 'done' ? (
        <>
          <Button
            size="sm"
            variant="outline"
            className={buttonClass}
            onClick={(event) => {
              stop(event)
              onOpen(item)
            }}
          >
            Open
          </Button>
          <Button
            size="sm"
            variant="secondary"
            className={buttonClass}
            disabled={pending}
            onClick={(event) => {
              stop(event)
              onAction(item, 'done')
            }}
          >
            Done
          </Button>
        </>
      ) : null}
    </div>
  )
}

interface DesktopSectionProps {
  title: string
  items: InboxItem[]
  selectedKey: string | null
  pending: boolean
  onAction: (item: InboxItem, action: InboxAction) => void
  onOpen: (item: InboxItem) => void
  onSelect: (item: InboxItem) => void
  emptyText: string
}

function DesktopSection({
  title,
  items,
  selectedKey,
  pending,
  onAction,
  onOpen,
  onSelect,
  emptyText,
}: DesktopSectionProps) {
  return (
    <section>
      <h2 className="label-mono px-3 pt-2.5 pb-1.5">{title}</h2>
      {items.length === 0 ? (
        <p className="border-t border-line px-3 py-3 text-[12px] text-mut">
          {emptyText}
        </p>
      ) : (
        <ul className="divide-y divide-line border-t border-line">
          {items.map((item) => {
            const key = inboxItemKey(item)
            const selected = key === selectedKey
            const text = inboxItemText(item)
            return (
              <li key={key} data-selected={selected ? 'true' : 'false'}>
                <div
                  role="presentation"
                  onClick={() => {
                    onSelect(item)
                    onOpen(item)
                  }}
                  className={cn(
                    'flex cursor-pointer items-center gap-2.5 px-3 py-2.5 transition-colors',
                    selected ? 'bg-panel2' : 'hover:bg-panel2/60',
                  )}
                >
                  <span
                    className={cn(
                      'w-[58px] shrink-0 font-mono text-[9px] font-medium tracking-[0.06em] uppercase',
                      KIND_CLASS[item.kind],
                    )}
                  >
                    {KIND_LABELS[item.kind]}
                  </span>
                  <span className="flex min-w-0 flex-1 items-baseline gap-1.5 text-[12px]">
                    <span className="min-w-0 truncate">{text.primary}</span>
                    {text.secondary ? (
                      <span className="shrink-0 text-mut">
                        {text.secondary}
                      </span>
                    ) : null}
                  </span>
                  {text.showTitle ? (
                    <span className="hidden max-w-[200px] shrink-0 truncate font-mono text-[10px] text-mut lg:block">
                      {itemTitle(item)}
                    </span>
                  ) : null}
                  <span className="shrink-0 font-mono text-[10px] text-mut">
                    {formatRelativeTime(item.ts)}
                  </span>
                  <ItemActions
                    item={item}
                    pending={pending}
                    onAction={onAction}
                    onOpen={onOpen}
                  />
                </div>
              </li>
            )
          })}
        </ul>
      )}
    </section>
  )
}

interface MobileSectionProps {
  title: string
  items: InboxItem[]
  count: number
  selectedKey: string | null
  pending: boolean
  onAction: (item: InboxItem, action: InboxAction) => void
  onOpen: (item: InboxItem) => void
  onSelect: (item: InboxItem) => void
  emptyText: string
}

function MobileSection({
  title,
  items,
  count,
  selectedKey,
  pending,
  onAction,
  onOpen,
  onSelect,
  emptyText,
}: MobileSectionProps) {
  return (
    <section className="space-y-2">
      <h2 className="label-mono flex items-center gap-1.5">
        {title}
        <span className="rounded-[2px] bg-panel2 px-1 py-0.5 text-[9px] text-mut">
          {count}
        </span>
      </h2>
      {items.length === 0 ? (
        <p className="text-[12px] text-mut">{emptyText}</p>
      ) : (
        <div className="space-y-2">
          {items.map((item) => {
            const key = inboxItemKey(item)
            const selected = key === selectedKey
            const text = inboxItemText(item)
            return (
              <div
                key={key}
                data-selected={selected ? 'true' : 'false'}
                onClick={() => {
                  onSelect(item)
                  onOpen(item)
                }}
                className={cn(
                  'flex cursor-pointer flex-col gap-1.5 rounded-[5px] border border-line bg-panel p-2.5 transition-colors',
                  selected && 'bg-panel2',
                )}
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="min-w-0 truncate font-mono text-[9px] tracking-[0.09em] text-mut uppercase">
                    {text.showTitle ? `${itemTitle(item)} · ` : null}
                    <span className={KIND_CLASS[item.kind]}>
                      {KIND_LABELS[item.kind]}
                    </span>
                  </span>
                  <span className="shrink-0 font-mono text-[9px] text-mut">
                    {formatRelativeTime(item.ts)}
                  </span>
                </div>
                <div className="flex flex-wrap items-baseline gap-x-1.5 text-[12px]">
                  <span>{text.primary}</span>
                  {text.secondary ? (
                    <span className="text-mut">{text.secondary}</span>
                  ) : null}
                </div>
                <ItemActions
                  item={item}
                  pending={pending}
                  onAction={onAction}
                  onOpen={onOpen}
                />
              </div>
            )
          })}
        </div>
      )}
    </section>
  )
}

function EmptyInbox() {
  return (
    <div className="flex flex-col items-center justify-center gap-3 rounded-[6px] border border-line bg-panel px-4 py-10 text-center">
      <div className="relative h-20 w-44 overflow-hidden rounded-[4px] border border-line bg-bg">
        <Dither kind="hero" className="absolute inset-0 h-full w-full" />
      </div>
      <p className="text-[14px] font-medium tracking-[-0.02em]">
        Nothing needs you.
      </p>
    </div>
  )
}

export function InboxPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()
  const navigate = useNavigate()
  const queryClient = useQueryClient()

  const [selectedKey, setSelectedKey] = useState<string | null>(null)
  const [actionPending, setActionPending] = useState(false)
  const [actionError, setActionError] = useState<string | null>(null)

  const inboxQuery = useInboxQuery(apiKey, slug)
  const inbox = inboxQuery.data
  const { needsYou, updates } = useMemo(
    () => groupInbox(inbox?.items ?? []),
    [inbox?.items],
  )
  const items = useMemo(
    () => [...needsYou, ...updates],
    [needsYou, updates],
  )

  const selectedIndex = useMemo(() => {
    if (items.length === 0) return -1
    if (selectedKey === null) return 0
    const index = items.findIndex(
      (item) => inboxItemKey(item) === selectedKey,
    )
    return index === -1 ? 0 : index
  }, [items, selectedKey])

  const selectedItem = selectedIndex >= 0 ? items[selectedIndex] ?? null : null

  const openItem = useCallback(
    (item: InboxItem) => {
      void navigate({
        to: '/p/$slug/sessions/$sessionId',
        params: { slug, sessionId: item.session_id },
        hash: 'end',
      })
    },
    [navigate, slug],
  )

  const handleAction = useCallback(
    async (item: InboxItem, action: InboxAction) => {
      const approvalId = item.approval_id
      if (
        (action === 'approve' || action === 'deny') &&
        (item.kind !== 'approval' || !approvalId)
      ) {
        return
      }
      if (action === 'done' && item.kind === 'approval') return
      setActionError(null)
      setActionPending(true)
      try {
        await performOptimisticInboxAction(
          queryClient,
          inboxQueryKey(apiKey, slug),
          item,
          async () => {
            if (action === 'approve' && approvalId) {
              await decideApproval(
                apiKey ?? '',
                item.session_id,
                approvalId,
                true,
              )
            } else if (action === 'deny' && approvalId) {
              await decideApproval(
                apiKey ?? '',
                item.session_id,
                approvalId,
                false,
              )
            } else {
              await dismissInbox(apiKey ?? '', item.session_id, item.seq)
            }
          },
        )
        await queryClient.invalidateQueries({
          queryKey: inboxQueryKey(apiKey, slug),
        })
        void queryClient.invalidateQueries({
          queryKey: ['sessions', apiKey, slug],
        })
      } catch (error) {
        setActionError(
          error instanceof Error ? error.message : 'inbox action failed',
        )
      } finally {
        setActionPending(false)
      }
    },
    [apiKey, queryClient, slug],
  )

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      const target = event.target as InboxKeyTarget | null
      const action = inboxKeyAction({
        key: event.key,
        typing: isTypingTarget(target),
        ctrlKey: event.ctrlKey,
        metaKey: event.metaKey,
        altKey: event.altKey,
      })
      if (!action) return
      if (action.type === 'move') {
        if (items.length === 0) return
        event.preventDefault()
        const nextIndex = nextSelectedIndex(
          selectedIndex,
          action.delta,
          items.length,
        )
        const nextItem = items[nextIndex]
        if (nextItem) setSelectedKey(inboxItemKey(nextItem))
        return
      }
      const current =
        selectedIndex >= 0 ? items[selectedIndex] : undefined
      if (!current) return
      if (action.type === 'open') {
        const tag = target?.tagName?.toUpperCase()
        if (tag === 'BUTTON' || tag === 'A') return
        event.preventDefault()
        openItem(current)
        return
      }
      if (actionPending) return
      if (action.type === 'approve') {
        if (current.kind !== 'approval') return
        event.preventDefault()
        void handleAction(current, 'approve')
        return
      }
      if (action.type === 'deny') {
        if (current.kind !== 'approval') return
        event.preventDefault()
        void handleAction(current, 'deny')
        return
      }
      if (action.type === 'done') {
        if (current.kind === 'approval') return
        event.preventDefault()
        void handleAction(current, 'done')
      }
    }
    window.addEventListener('keydown', handleKeyDown)
    return () => window.removeEventListener('keydown', handleKeyDown)
  }, [
    actionPending,
    handleAction,
    items,
    openItem,
    selectedIndex,
  ])

  const selectItem = useCallback((item: InboxItem) => {
    setSelectedKey(inboxItemKey(item))
  }, [])

  const blockingCount = inbox?.blocking ?? needsYou.length
  const updatesCount = updates.length
  const hasItems = items.length > 0

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
        <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
          <h1 className="text-2xl font-medium tracking-[-0.04em]">Inbox</h1>
          {inbox ? (
            <span className="font-mono text-[10px] text-mut">
              {blockingCount} need you · {updatesCount} updates
            </span>
          ) : null}
        </div>
        <div className="hidden items-center gap-1.5 text-[10px] text-mut md:flex">
          <Kbd>j</Kbd>
          <Kbd>k</Kbd>
          <span>move</span>
          <span>·</span>
          <Kbd>a</Kbd>
          <span>approve</span>
          <span>·</span>
          <Kbd>d</Kbd>
          <span>deny</span>
          <span>·</span>
          <Kbd>e</Kbd>
          <span>done</span>
        </div>
      </div>

      {actionError ? (
        <p
          role="alert"
          className="rounded-[4px] border border-bad/30 bg-bad/10 px-3 py-2 text-[12px] text-bad"
        >
          {actionError}
        </p>
      ) : null}

      {inboxQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading inbox...</p>
      ) : null}
      {inboxQuery.isError ? (
        <p role="alert" className="text-[12px] text-bad">
          {inboxQuery.error instanceof Error
            ? inboxQuery.error.message
            : 'failed to load inbox'}
        </p>
      ) : null}

      {inboxQuery.isSuccess && !hasItems ? <EmptyInbox /> : null}

      {inboxQuery.isSuccess && hasItems ? (
        <>
          <div className="hidden overflow-hidden rounded-[6px] border border-line bg-panel md:block">
            <DesktopSection
              title="Needs you"
              items={needsYou}
              selectedKey={
                selectedItem ? inboxItemKey(selectedItem) : null
              }
              pending={actionPending}
              onAction={(item, action) => {
                void handleAction(item, action)
              }}
              onOpen={openItem}
              onSelect={selectItem}
              emptyText="Nothing needs you."
            />
            <div className="border-t border-line" />
            <DesktopSection
              title="Updates"
              items={updates}
              selectedKey={
                selectedItem ? inboxItemKey(selectedItem) : null
              }
              pending={actionPending}
              onAction={(item, action) => {
                void handleAction(item, action)
              }}
              onOpen={openItem}
              onSelect={selectItem}
              emptyText="No updates."
            />
          </div>

          <div className="space-y-4 md:hidden">
            <MobileSection
              title="Needs you"
              items={needsYou}
              count={blockingCount}
              selectedKey={
                selectedItem ? inboxItemKey(selectedItem) : null
              }
              pending={actionPending}
              onAction={(item, action) => {
                void handleAction(item, action)
              }}
              onOpen={openItem}
              onSelect={selectItem}
              emptyText="Nothing needs you."
            />
            <MobileSection
              title="Updates"
              items={updates}
              count={updatesCount}
              selectedKey={
                selectedItem ? inboxItemKey(selectedItem) : null
              }
              pending={actionPending}
              onAction={(item, action) => {
                void handleAction(item, action)
              }}
              onOpen={openItem}
              onSelect={selectItem}
              emptyText="No updates."
            />
          </div>
        </>
      ) : null}
    </div>
  )
}
