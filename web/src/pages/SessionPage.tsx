import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import {
  useCallback,
  useEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
  type FormEvent,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
} from 'react'
import {
  cancelSession,
  decideApproval,
  getSession,
  listMinions,
  sendPrompt,
} from '../api'
import { useAuth } from '../auth'
import { ChatTranscript } from '../components/ChatTranscript'
import { Dither } from '../components/Dither'
import {
  WorkspacePanel,
  type WorkspaceTab,
} from '../components/WorkspacePanel'
import { Button } from '../components/ui/button'
import { Textarea } from '../components/ui/textarea'
import { useSessionStream } from '../hooks/useSessionStream'
import type { ActivityTarget } from '../lib/activity'
import { buildChangeList } from '../lib/changes'
import { chatReducer, initialChatState } from '../lib/chatTranscript'
import { sessionStatusLabel } from '../lib/format'
import { followReducer, initialFollowState, type FollowEvent } from '../lib/follow'
import { formatCost } from '../lib/money'
import type { SessionEvent, SessionStatus } from '../types'

const THINKING_STORAGE_KEY = 'sf.chat.showThinking'
const PANEL_STORAGE_KEY = 'sf.chat.panelOpen'
const DEFAULT_PANEL_WIDTH = 420
const MIN_PANEL_WIDTH = 280
const MAX_PANEL_WIDTH = 720
const MIN_CONVERSATION_WIDTH = 320

function isActiveStatus(status: SessionStatus | undefined): boolean {
  return (
    status === 'running' || status === 'starting' || status === 'awaiting_approval'
  )
}

function isTerminalStatus(status: SessionStatus | undefined): boolean {
  return status === 'completed' || status === 'cancelled' || status === 'failed'
}

function readStoredBoolean(key: string, fallback: boolean): boolean {
  try {
    const value = window.localStorage.getItem(key)
    if (value === 'true') return true
    if (value === 'false') return false
  } catch {
    return fallback
  }
  return fallback
}

function writeStoredBoolean(key: string, value: boolean): void {
  try {
    window.localStorage.setItem(key, value ? 'true' : 'false')
  } catch {
    return
  }
}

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
  const queryClient = useQueryClient()

  const [chat, dispatch] = useReducer(chatReducer, null, () =>
    initialChatState(readStoredBoolean(THINKING_STORAGE_KEY, false)),
  )
  const [promptText, setPromptText] = useState('')
  const [actionError, setActionError] = useState<string | null>(null)
  const [decidingApproval, setDecidingApproval] = useState<string | null>(null)
  const [decidedApprovals, setDecidedApprovals] = useState<
    Record<string, boolean>
  >({})
  const [panelOpen, setPanelOpen] = useState(readPanelOpen)
  const [panelWidth, setPanelWidth] = useState(DEFAULT_PANEL_WIDTH)
  const [panelTab, setPanelTab] = useState<WorkspaceTab>('changes')
  const [runRevision, setRunRevision] = useState(0)
  const [selectedChangePath, setSelectedChangePath] = useState<string | null>(
    null,
  )
  const [revealRequest, setRevealRequest] = useState<{
    toolCallId: string
    token: number
  } | null>(null)
  const scrollRef = useRef<HTMLDivElement | null>(null)
  const layoutRef = useRef<HTMLDivElement | null>(null)
  const followRef = useRef(initialFollowState())
  const skipNextScrollRef = useRef(false)
  const resizeRef = useRef<{
    pointerId: number
    right: number
    max: number
  } | null>(null)
  const [atBottom, setAtBottom] = useState(true)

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

  const handleEvent = useCallback(
    (event: SessionEvent) => {
      dispatch({ type: 'event', event })
      if (
        event.type === 'session.ended' ||
        event.type === 'run.completed' ||
        event.type === 'run.failed'
      ) {
        void queryClient.invalidateQueries({
          queryKey: ['session', apiKey, sessionId],
        })
        void queryClient.invalidateQueries({
          queryKey: ['sessions', apiKey, slug],
        })
      }
      if (event.type === 'run.completed' || event.type === 'run.failed') {
        setRunRevision((value) => value + 1)
      }
    },
    [apiKey, queryClient, sessionId, slug],
  )

  const stream = useSessionStream({
    apiKey,
    sessionId,
    onEvent: handleEvent,
  })

  const promptMutation = useMutation({
    mutationFn: (text: string) => sendPrompt(apiKey ?? '', sessionId, text),
    onSuccess: () => {
      setPromptText('')
      setActionError(null)
      void queryClient.invalidateQueries({
        queryKey: ['session', apiKey, sessionId],
      })
    },
    onError: (error) => {
      setActionError(error instanceof Error ? error.message : 'prompt failed')
    },
  })

  const cancelMutation = useMutation({
    mutationFn: () => cancelSession(apiKey ?? '', sessionId),
    onSuccess: () => {
      setActionError(null)
      void queryClient.invalidateQueries({
        queryKey: ['session', apiKey, sessionId],
      })
    },
    onError: (error) => {
      setActionError(error instanceof Error ? error.message : 'cancel failed')
    },
  })

  const changes = useMemo(
    () => buildChangeList(chat.transcript.items),
    [chat.transcript.items],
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
  const status = chat.transcript.status ?? session?.status
  const active = isActiveStatus(status)
  const terminal = isTerminalStatus(status)
  const canPrompt = status === 'idle' && !terminal && !active

  useEffect(() => {
    const fromInbox =
      typeof window !== 'undefined' && window.location.hash === '#end'
    if (fromInbox) {
      followRef.current = followReducer(followRef.current, {
        type: 'jump',
      }).state
      const element = scrollRef.current
      if (element) element.scrollTop = element.scrollHeight
      return
    }
    if (skipNextScrollRef.current) {
      skipNextScrollRef.current = false
      return
    }
    const result = followReducer(followRef.current, { type: 'content' })
    followRef.current = result.state
    if (!result.scroll) return
    const element = scrollRef.current
    if (!element) return
    element.scrollTop = element.scrollHeight
  }, [chat.entries])

  useEffect(() => {
    const release = (event: PointerEvent) => {
      const result = followReducer(followRef.current, {
        type: event.type === 'pointercancel' ? 'pointer-cancel' : 'pointer-up',
      })
      followRef.current = result.state
      if (!result.scroll) return
      const element = scrollRef.current
      if (!element) return
      element.scrollTop = element.scrollHeight
      setAtBottom(true)
    }
    window.addEventListener('pointerup', release)
    window.addEventListener('pointercancel', release)
    return () => {
      window.removeEventListener('pointerup', release)
      window.removeEventListener('pointercancel', release)
    }
  }, [])

  function applyFollow(event: FollowEvent) {
    const result = followReducer(followRef.current, event)
    followRef.current = result.state
    if (!result.scroll) return
    const element = scrollRef.current
    if (!element) return
    element.scrollTop = element.scrollHeight
    setAtBottom(true)
  }

  function handleScroll() {
    const element = scrollRef.current
    if (!element) return
    const nearBottom =
      element.scrollHeight - element.scrollTop - element.clientHeight < 32
    followRef.current = followReducer(followRef.current, {
      type: 'scroll',
      nearBottom,
    }).state
    setAtBottom(nearBottom)
  }

  function jumpToLatest() {
    applyFollow({ type: 'jump' })
  }

  function markExpansion() {
    applyFollow({ type: 'expansion' })
  }

  function toggleThinking() {
    const next = !chat.showThinking
    skipNextScrollRef.current = true
    markExpansion()
    dispatch({ type: 'set-thinking', show: next })
    writeStoredBoolean(THINKING_STORAGE_KEY, next)
  }

  function setPanelOpenState(open: boolean) {
    setPanelOpen(open)
    writeStoredBoolean(PANEL_STORAGE_KEY, open)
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
    const group = chat.entries.find(
      (entry) =>
        entry.kind === 'tool_group' &&
        entry.calls.some((call) => call.toolCallId === toolCallId),
    )
    if (group) {
      markExpansion()
      dispatch({ type: 'expand-group', id: group.id })
    }
    setRevealRequest({ toolCallId, token: Date.now() })
    if (window.innerWidth < 1024) setPanelOpenState(false)
  }

  useEffect(() => {
    if (!revealRequest) return
    const frame = window.requestAnimationFrame(() => {
      const container = scrollRef.current
      if (container) {
        const target = Array.from(
          container.querySelectorAll<HTMLElement>('[data-tool-call-id]'),
        ).find((element) => element.dataset.toolCallId === revealRequest.toolCallId)
        if (target) {
          const containerRect = container.getBoundingClientRect()
          const targetRect = target.getBoundingClientRect()
          const offset =
            targetRect.top -
            containerRect.top +
            container.scrollTop -
            container.clientHeight / 2 +
            targetRect.height / 2
          container.scrollTop = Math.max(0, offset)
        }
      }
      setRevealRequest(null)
    })
    return () => window.cancelAnimationFrame(frame)
  }, [revealRequest, chat.expandedGroups])

  function submitPrompt() {
    const text = promptText.trim()
    if (!text || !canPrompt) return
    promptMutation.mutate(text)
  }

  function handlePromptSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    submitPrompt()
  }

  function handlePromptKeyDown(event: ReactKeyboardEvent<HTMLTextAreaElement>) {
    if (
      event.key === 'Enter' &&
      !event.shiftKey &&
      !event.nativeEvent.isComposing
    ) {
      event.preventDefault()
      submitPrompt()
    }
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
    setPanelWidth(
      Math.max(MIN_PANEL_WIDTH, Math.min(resize.max, next)),
    )
  }

  function handleResizePointerUp(event: ReactPointerEvent<HTMLDivElement>) {
    const resize = resizeRef.current
    if (!resize || resize.pointerId !== event.pointerId) return
    resizeRef.current = null
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId)
    }
  }

  async function handleDecide(approvalId: string, allowed: boolean) {
    setDecidingApproval(approvalId)
    setActionError(null)
    try {
      await decideApproval(apiKey ?? '', sessionId, approvalId, allowed)
      setDecidedApprovals((previous) => ({
        ...previous,
        [approvalId]: allowed,
      }))
      void queryClient.invalidateQueries({
        queryKey: ['session', apiKey, sessionId],
      })
    } catch (error) {
      setActionError(error instanceof Error ? error.message : 'decision failed')
    } finally {
      setDecidingApproval(null)
    }
  }

  const promptPlaceholder = active
    ? 'The agent is working...'
    : terminal
      ? 'Chat ended'
      : 'Message the agent...'

  return (
    <div className="flex h-[calc(100dvh-4rem)] min-h-0 w-full flex-col overflow-hidden bg-bg text-fg md:h-dvh">
      <header className="flex flex-none flex-wrap items-center gap-x-3 gap-y-2 border-b border-line px-4 py-2.5 sm:px-5">
        <div className="min-w-0 flex-1 basis-full overflow-hidden sm:basis-0">
          <div className="flex min-w-0 items-center gap-2">
            <Link
              to="/p/$slug/chats"
              params={{ slug }}
              className="shrink-0 text-[11px] text-mut underline-offset-2 hover:text-fg hover:underline"
            >
              Chats
            </Link>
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
                {sessionStatusLabel(status)}
              </span>
            ) : null}
            {session?.model ? (
              <span className="break-all">{session.model}</span>
            ) : null}
            {sessionMinion ? (
              <span className="break-words">as {sessionMinion.name}</span>
            ) : null}
            <span>{formatCost(chat.transcript.totalCostMicros)}</span>
            {stream.error ? (
              <span className="text-warn">Reconnecting: {stream.error}</span>
            ) : stream.connected ? (
              <span>Live</span>
            ) : null}
          </div>
        </div>
        <div className="flex shrink-0 flex-wrap items-center gap-2">
          <Button
            size="sm"
            variant="outline"
            aria-pressed={chat.showThinking}
            onClick={toggleThinking}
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
              disabled={cancelMutation.isPending}
              onClick={() => cancelMutation.mutate()}
            >
              {cancelMutation.isPending ? 'Cancelling...' : 'Cancel'}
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
        <section
          aria-label="Conversation"
          className="flex min-w-0 flex-1 flex-col"
        >
          <div className="relative flex min-h-0 flex-1 flex-col">
            <div
              ref={scrollRef}
              onScroll={handleScroll}
              className="min-h-0 flex-1 overflow-y-auto"
            >
              <div
                className="mx-auto w-full max-w-[720px] px-4 py-5 sm:px-6"
                onPointerDown={() => applyFollow({ type: 'pointer-down' })}
              >
                <ChatTranscript
                  entries={chat.entries}
                  expandedGroups={chat.expandedGroups}
                  expandedCalls={chat.expandedCalls}
                  decidingApproval={decidingApproval}
                  decidedApprovals={decidedApprovals}
                  onToggleGroup={(id) => {
                    markExpansion()
                    dispatch({ type: 'toggle-group', id })
                  }}
                  onToggleCall={(id) => {
                    markExpansion()
                    dispatch({ type: 'toggle-call', id })
                  }}
                  onOpenFile={openFile}
                  onDecide={(approvalId, allowed) => {
                    void handleDecide(approvalId, allowed)
                  }}
                />
              </div>
            </div>
            {!atBottom && chat.entries.length > 0 ? (
              <div className="pointer-events-none absolute inset-x-0 bottom-3 flex justify-center px-4">
                <Button
                  size="sm"
                  variant="outline"
                  className="pointer-events-auto bg-bg"
                  onClick={jumpToLatest}
                >
                  Jump to latest
                </Button>
              </div>
            ) : null}
          </div>

          <form
            onSubmit={handlePromptSubmit}
            className="flex-none border-t border-line bg-bg px-4 py-3 sm:px-6"
          >
            <div className="mx-auto w-full max-w-[720px] space-y-2">
              <Textarea
                value={promptText}
                onChange={(event) => setPromptText(event.target.value)}
                onKeyDown={handlePromptKeyDown}
                disabled={!canPrompt || promptMutation.isPending}
                rows={2}
                placeholder={promptPlaceholder}
                aria-label="Prompt"
                className="min-h-[60px] resize-none bg-panel"
              />
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="min-w-0 text-[11px] text-mut">
                  {actionError ? (
                    <span className="text-bad" role="alert">
                      {actionError}
                    </span>
                  ) : active ? (
                    'The agent is working. Cancel it or wait for it to finish.'
                  ) : terminal ? (
                    'This chat has ended.'
                  ) : (
                    'Enter sends · Shift+Enter adds a new line'
                  )}
                </div>
                {active ? (
                  <Button
                    variant="destructive"
                    size="sm"
                    disabled={cancelMutation.isPending}
                    onClick={() => cancelMutation.mutate()}
                  >
                    {cancelMutation.isPending ? 'Cancelling...' : 'Cancel'}
                  </Button>
                ) : (
                  <Button
                    type="submit"
                    size="sm"
                    disabled={
                      !canPrompt || !promptText.trim() || promptMutation.isPending
                    }
                  >
                    {promptMutation.isPending ? 'Sending...' : 'Send'}
                  </Button>
                )}
              </div>
            </div>
          </form>
        </section>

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
              runRevision={runRevision}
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
