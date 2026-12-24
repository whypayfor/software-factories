import { useQuery } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import {
  useMemo,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
} from 'react'
import { getSession, listMinions } from '../api'
import { useAuth } from '../auth'
import { ChatView } from '../components/ChatView'
import { Dither } from '../components/Dither'
import {
  WorkspacePanel,
  type WorkspaceTab,
} from '../components/WorkspacePanel'
import { Button } from '../components/ui/button'
import { useChatSession } from '../hooks/useChatSession'
import type { ActivityTarget } from '../lib/activity'
import { buildChangeList } from '../lib/changes'
import { formatDuration, sessionDisplayStatusLabel } from '../lib/format'
import { formatCost } from '../lib/money'

const PANEL_STORAGE_KEY = 'sf.chat.panelOpen'
const DEFAULT_PANEL_WIDTH = 420
const MIN_PANEL_WIDTH = 280
const MAX_PANEL_WIDTH = 720
const MIN_CONVERSATION_WIDTH = 320

function defaultPanelOpen(): boolean {
  return typeof window === 'undefined' ? true : window.innerWidth >= 1024
}

function readPanelOpen(): boolean {
  try {
    const value = window.localStorage.getItem(PANEL_STORAGE_KEY)
    if (value === 'true') return true
    if (value === 'false') return false
  } catch {
    return defaultPanelOpen()
  }
  return defaultPanelOpen()
}

export function SessionPage() {
  const params = useParams({ strict: false }) as {
    slug?: string
    sessionId?: string
  }
  const slug = params.slug ?? ''
  const sessionId = params.sessionId ?? ''
  return <SessionView key={sessionId} slug={slug} sessionId={sessionId} />
}

function SessionView({ slug, sessionId }: { slug: string; sessionId: string }) {
  const { apiKey } = useAuth()
  const [panelOpen, setPanelOpen] = useState(readPanelOpen)
  const [panelWidth, setPanelWidth] = useState(DEFAULT_PANEL_WIDTH)
  const [panelTab, setPanelTab] = useState<WorkspaceTab>('changes')
  const [selectedChangePath, setSelectedChangePath] = useState<string | null>(
    null,
  )
  const layoutRef = useRef<HTMLDivElement | null>(null)
  const resizeRef = useRef<{
    pointerId: number
    right: number
    max: number
  } | null>(null)

  const sessionQuery = useQuery({
    queryKey: ['session', apiKey, sessionId],
    queryFn: () => getSession(apiKey ?? '', sessionId),
    enabled: apiKey !== null && sessionId !== '',
    refetchInterval: 2000,
  })

  const minionsQuery = useQuery({
    queryKey: ['minions', apiKey],
    queryFn: () => listMinions(apiKey ?? ''),
    enabled:
      apiKey !== null &&
      sessionQuery.data?.created_by.kind === 'service_account',
  })

  const sessionMinion = useMemo(() => {
    const session = sessionQuery.data
    if (!session || session.created_by.kind !== 'service_account') return null
    return (
      (minionsQuery.data ?? []).find(
        (minion) => minion.service_account_id === session.created_by.id,
      ) ?? null
    )
  }, [sessionQuery.data, minionsQuery.data])

  const chat = useChatSession({
    apiKey,
    sessionId,
    slug,
    fallbackStatus: sessionQuery.data?.status,
  })

  const changes = useMemo(
    () => buildChangeList(chat.transcriptItems),
    [chat.transcriptItems],
  )
  const session = sessionQuery.data
  const sessionActivityTarget: ActivityTarget | null = session
    ? {
        kind: 'session',
        id: session.id,
        createdBy: session.created_by,
        requestedByUserId: session.requested_by_user_id,
      }
    : null
  const status = chat.status
  const active = chat.active

  function setPanelOpenState(open: boolean) {
    setPanelOpen(open)
    try {
      window.localStorage.setItem(PANEL_STORAGE_KEY, open ? 'true' : 'false')
    } catch {
      return
    }
  }

  function openFile(path: string) {
    setSelectedChangePath(path)
    setPanelTab('changes')
    if (!panelOpen) setPanelOpenState(true)
  }

  function showChanges(path: string) {
    setSelectedChangePath(path)
    setPanelTab('changes')
    if (!panelOpen) setPanelOpenState(true)
  }

  function showInChat(toolCallId: string) {
    chat.requestReveal(toolCallId)
    if (window.innerWidth < 1024) setPanelOpenState(false)
  }

  function handleResizePointerDown(event: ReactPointerEvent<HTMLDivElement>) {
    if (window.innerWidth < 1024) return
    const rect = layoutRef.current?.getBoundingClientRect()
    if (!rect) return
    event.preventDefault()
    event.currentTarget.setPointerCapture(event.pointerId)
    const max = Math.max(
      MIN_PANEL_WIDTH,
      Math.min(MAX_PANEL_WIDTH, rect.width - MIN_CONVERSATION_WIDTH),
    )
    resizeRef.current = {
      pointerId: event.pointerId,
      right: rect.right,
      max,
    }
  }

  function handleResizePointerMove(event: ReactPointerEvent<HTMLDivElement>) {
    const resize = resizeRef.current
    if (!resize || resize.pointerId !== event.pointerId) return
    const next = resize.right - event.clientX
    setPanelWidth(Math.max(MIN_PANEL_WIDTH, Math.min(resize.max, next)))
  }

  function handleResizePointerUp(event: ReactPointerEvent<HTMLDivElement>) {
    const resize = resizeRef.current
    if (!resize || resize.pointerId !== event.pointerId) return
    resizeRef.current = null
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId)
    }
  }

  return (
    <div className="flex h-[calc(100dvh-4rem)] min-h-0 w-full flex-col overflow-hidden bg-bg text-fg md:h-dvh">
      <header className="flex flex-none flex-wrap items-center gap-x-3 gap-y-2 border-b border-line px-4 py-2.5 sm:px-5">
        <div className="min-w-0 flex-1 basis-full overflow-hidden sm:basis-0">
          <div className="flex min-w-0 items-center gap-2">
            {session?.goal_id ? (
              <Link
                to="/p/$slug/goals/$goalId"
                params={{ slug, goalId: session.goal_id }}
                className="shrink-0 text-[11px] text-mut underline-offset-2 hover:text-fg hover:underline"
              >
                ← Goal
                {session.goal_task_number != null
                  ? ` · T-${session.goal_task_number}`
                  : ''}
              </Link>
            ) : (
              <Link
                to="/p/$slug/chats"
                params={{ slug }}
                className="shrink-0 text-[11px] text-mut underline-offset-2 hover:text-fg hover:underline"
              >
                Chats
              </Link>
            )}
            <h1
              title={session?.title || 'Chat'}
              className="min-w-0 flex-1 text-[15px] font-medium tracking-[-0.03em] line-clamp-2 break-words sm:line-clamp-1 sm:break-normal"
            >
              {session?.title || 'Chat'}
            </h1>
          </div>
          <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 font-mono text-[10.5px] text-mut">
            {status ? (
              <span className="inline-flex items-center gap-1.5">
                {active ? (
                  <Dither
                    kind="dot"
                    value={0.85}
                    className="size-2.5 shrink-0 animate-pulse rounded-full"
                  />
                ) : null}
                {sessionDisplayStatusLabel(
                  status,
                  session?.resuming_computer === true,
                )}
              </span>
            ) : null}
            {session?.model ? (
              <span className="break-all">{session.model}</span>
            ) : null}
            {sessionMinion ? (
              <span className="break-words">as {sessionMinion.name}</span>
            ) : null}
            <span>{formatCost(session?.cost_micros ?? chat.totalCostMicros)}</span>
            {session ? (
              <span>
                Running time {formatDuration(session.active_compute_ms)}
              </span>
            ) : null}
            {chat.stream.error ? (
              <span className="text-warn">Reconnecting: {chat.stream.error}</span>
            ) : chat.stream.connected ? (
              <span>Live</span>
            ) : null}
          </div>
        </div>
        <div className="flex shrink-0 flex-wrap items-center gap-2">
          <Button
            size="sm"
            variant="outline"
            aria-pressed={chat.showThinking}
            onClick={chat.toggleThinking}
          >
            {chat.showThinking ? 'Hide thinking' : 'Show thinking'}
          </Button>
          <Button
            size="sm"
            variant="outline"
            aria-expanded={panelOpen}
            aria-controls="workspace-panel"
            onClick={() => setPanelOpenState(!panelOpen)}
          >
            {panelOpen ? 'Hide panel' : 'Show panel'}
          </Button>
          {active ? (
            <Button
              size="sm"
              variant="destructive"
              disabled={chat.cancelPending}
              onClick={chat.cancel}
            >
              {chat.cancelPending ? 'Cancelling...' : 'Cancel'}
            </Button>
          ) : null}
        </div>
      </header>

      {sessionQuery.isError ? (
        <p
          className="flex-none border-b border-line px-4 py-2 text-[12px] text-bad"
          role="alert"
        >
          {sessionQuery.error instanceof Error
            ? sessionQuery.error.message
            : 'failed to load chat'}
        </p>
      ) : null}

      <div ref={layoutRef} className="flex min-h-0 flex-1">
        <ChatView chat={chat} onOpenFile={openFile} />

        {panelOpen ? (
          <>
            <div
              role="separator"
              aria-orientation="vertical"
              aria-label="Resize workspace panel"
              onPointerDown={handleResizePointerDown}
              onPointerMove={handleResizePointerMove}
              onPointerUp={handleResizePointerUp}
              onPointerCancel={handleResizePointerUp}
              className="hidden w-1 shrink-0 cursor-col-resize touch-none bg-transparent transition-colors hover:bg-line lg:block"
            />
            <WorkspacePanel
              width={panelWidth}
              computerId={session?.computer_id ?? null}
              sessionTarget={sessionActivityTarget}
              activeTab={panelTab}
              onTabChange={setPanelTab}
              changes={changes}
              runRevision={chat.runRevision}
              selectedPath={selectedChangePath}
              onSelectPath={setSelectedChangePath}
              onShowChanges={showChanges}
              onShowInChat={showInChat}
              onClose={() => setPanelOpenState(false)}
            />
          </>
        ) : null}
      </div>
    </div>
  )
}
