import { useMutation, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import {
  useCallback,
  useEffect,
  useReducer,
  useRef,
  useState,
  type FormEvent,
  type KeyboardEvent as ReactKeyboardEvent,
  type ReactNode,
} from 'react'
import { postGoalMessage } from '../../api'
import { useSessionStream } from '../../hooks/useSessionStream'
import {
  chatReducer,
  initialChatState,
} from '../../lib/chatTranscript'
import {
  GOAL_THREAD_EXAMPLES,
  describeBoardToolCall,
} from '../../lib/goalThread'
import { parseScheduledMessage } from '../../lib/schedules'
import type {
  Goal,
  GoalMessage,
  GoalThread,
  GoalThreadSession,
  SessionEvent,
} from '../../types'
import { ChatTranscript } from '../ChatTranscript'
import { DictationButton } from '../DictationButton'
import { MarkdownContent } from '../MarkdownContent'
import { Button } from '../ui/button'
import { Textarea } from '../ui/textarea'

interface GoalThreadChatProps {
  apiKey: string | null
  slug: string
  goal: Goal
  onOpenRun: () => void
  thread: GoalThread | undefined
  pending: boolean
  error: unknown
}

function ThreadOrchestratorSession({
  apiKey,
  session,
  onEvent,
  renderScheduleRunLink,
}: {
  apiKey: string | null
  session: GoalThreadSession
  onEvent?: (event: SessionEvent) => void
  renderScheduleRunLink?: (runNumber: number) => ReactNode
}) {
  const [state, dispatch] = useReducer(chatReducer, null, () =>
    initialChatState(false),
  )
  const handleEvent = useCallback(
    (event: SessionEvent) => {
      dispatch({ type: 'event', event })
      onEvent?.(event)
    },
    [dispatch, onEvent],
  )
  useSessionStream({
    apiKey,
    sessionId: session.id,
    onEvent: handleEvent,
  })
  return (
    <ChatTranscript
      entries={state.entries}
      expandedGroups={state.expandedGroups}
      expandedCalls={state.expandedCalls}
      decidingApproval={null}
      decidedApprovals={{}}
      onToggleGroup={(id) => dispatch({ type: 'toggle-group', id })}
      onToggleCall={(id) => dispatch({ type: 'toggle-call', id })}
      onOpenFile={() => undefined}
      onDecide={() => undefined}
      compactToolLabel={describeBoardToolCall}
      renderScheduleRunLink={renderScheduleRunLink}
    />
  )
}

function PendingMessage({
  message,
  renderScheduleRunLink,
}: {
  message: GoalMessage
  renderScheduleRunLink: (runNumber: number) => ReactNode
}) {
  if (message.kind === 'schedule') {
    const parsed = parseScheduledMessage(message.text)
    const title = message.schedule_title ?? parsed?.title ?? 'Schedule'
    const prompt = parsed?.prompt ?? message.text
    return (
      <div role="status" className="space-y-1">
        <div className="flex flex-wrap items-center gap-2 font-mono text-[10px] text-mut">
          <span>{`Scheduled · ${title}`}</span>
          {parsed?.runNumber != null ? (
            <>
              <span aria-hidden="true">·</span>
              {renderScheduleRunLink(parsed.runNumber)}
            </>
          ) : null}
          <span aria-hidden="true">·</span>
          <span className="text-warn">waiting</span>
        </div>
        <div className="rounded-[4px] border border-line bg-panel2/40 px-3 py-2 text-[12px] break-words text-mut">
          <MarkdownContent text={prompt} />
        </div>
      </div>
    )
  }
  return (
    <div className="flex flex-col items-end gap-1">
      <div className="flex items-center gap-2 font-mono text-[10px] text-mut">
        <span>{message.author_name}</span>
        <span aria-hidden="true">·</span>
        <span className="text-warn">waiting</span>
      </div>
      <div className="max-w-[85%] rounded-[6px] border border-dashed border-line bg-panel2 px-3 py-2 text-[13px] break-words text-mut">
        <MarkdownContent text={message.text} />
      </div>
    </div>
  )
}

export function GoalThreadChat({
  apiKey,
  slug,
  goal,
  onOpenRun,
  thread,
  pending,
  error,
}: GoalThreadChatProps) {
  const queryClient = useQueryClient()
  const scrollRef = useRef<HTMLDivElement | null>(null)
  const composerRef = useRef<HTMLTextAreaElement | null>(null)
  const [text, setText] = useState('')
  const [postError, setPostError] = useState<string | null>(null)
  const [dictationError, setDictationError] = useState<string | null>(null)
  const sessions = thread?.sessions ?? []
  const pendingMessages = thread?.pending_messages ?? []
  const closed = goal.status === 'done' || goal.status === 'archived'

  const postMutation = useMutation({
    mutationFn: (message: string) =>
      postGoalMessage(apiKey ?? '', goal.id, message),
    onSuccess: () => {
      setText('')
      setPostError(null)
      void queryClient.invalidateQueries({
        queryKey: ['goal-thread', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-agents', apiKey, goal.id],
      })
    },
    onError: (cause) => {
      setPostError(
        cause instanceof Error && cause.message.trim() !== ''
          ? cause.message
          : 'Could not send the message.',
      )
    },
  })

  useEffect(() => {
    const element = scrollRef.current
    if (!element) return
    element.scrollTop = element.scrollHeight
  }, [sessions.length, pendingMessages.length, postMutation.isPending])

  function submit() {
    const trimmed = text.trim()
    if (!trimmed || postMutation.isPending || closed) return
    setPostError(null)
    postMutation.mutate(trimmed)
  }

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    submit()
  }

  function handleKeyDown(event: ReactKeyboardEvent<HTMLTextAreaElement>) {
    if (
      event.key === 'Enter' &&
      !event.shiftKey &&
      !event.nativeEvent.isComposing
    ) {
      event.preventDefault()
      submit()
    }
  }

  const handleThreadEvent = useCallback(
    (event: SessionEvent) => {
      if (event.type === 'message.user' || event.type === 'session.started') {
        void queryClient.invalidateQueries({
          queryKey: ['goal-thread', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-agents', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-schedules', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-runs', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-run', apiKey, goal.id],
        })
      }
      if (
        event.type === 'tool.call' &&
        (event.payload.status === 'completed' ||
          event.payload.status === 'failed')
      ) {
        void queryClient.invalidateQueries({
          queryKey: ['goal', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-tasks', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-agents', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-schedules', apiKey, goal.id],
        })
      }
      if (
        event.type === 'run.completed' ||
        event.type === 'run.failed' ||
        event.type === 'session.ended'
      ) {
        void queryClient.invalidateQueries({
          queryKey: ['goal-thread', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-runs', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-run', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-tasks', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-agents', apiKey, goal.id],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-schedules', apiKey, goal.id],
        })
      }
    },
    [apiKey, goal.id, queryClient],
  )

  const empty = sessions.length === 0 && pendingMessages.length === 0

  function renderScheduleRunLink(runNumber: number): ReactNode {
    return (
      <Link
        to="/p/$slug/goals/$goalId"
        params={{ slug, goalId: goal.id }}
        search={(prev) => ({ ...prev, run: runNumber })}
        onClick={onOpenRun}
        className="text-acc underline-offset-2 outline-none hover:underline focus-visible:ring-1 focus-visible:ring-acc"
      >
        {`#${runNumber}`}
      </Link>
    )
  }

  return (
    <div className="flex min-h-0 min-w-0 flex-1 flex-col">
      <div ref={scrollRef} className="min-h-0 flex-1 overflow-y-auto">
        <div className="mx-auto w-full max-w-[720px] px-4 py-5 sm:px-6">
          {pending ? (
            <p className="text-[12px] text-mut">Loading thread...</p>
          ) : null}
          {error ? (
            <p className="text-[12px] text-bad" role="alert">
              {error instanceof Error
                ? error.message
                : 'Failed to load the goal thread.'}
            </p>
          ) : null}
          {!pending && empty ? (
            <div className="mx-auto flex max-w-lg flex-col gap-3 py-6">
              <div className="label-mono">Goal thread</div>
              <h2 className="text-[16px] font-medium tracking-[-0.03em]">
                What should this goal reach?
              </h2>
              <p className="text-[12px] text-mut">
                Send the first message to start the orchestrator. It plans on
                the board, starts agents and reports back here.
              </p>
              <div className="flex flex-col gap-1.5 pt-1">
                {GOAL_THREAD_EXAMPLES.map((example) => (
                  <button
                    key={example}
                    type="button"
                    onClick={() => {
                      setText(example)
                      setPostError(null)
                    }}
                    className="rounded-[4px] border border-line bg-panel px-3 py-2 text-left text-[12px] text-mut transition-colors outline-none hover:bg-panel2 hover:text-fg focus-visible:ring-1 focus-visible:ring-acc"
                  >
                    {example}
                  </button>
                ))}
              </div>
            </div>
          ) : null}
          <div className="space-y-4">
            {sessions.map((session, index) => (
              <div key={session.id} className="space-y-4">
                {index > 0 ? (
                  <div className="flex items-center gap-3 py-1">
                    <div className="h-px flex-1 bg-line" />
                    <span className="label-mono">New orchestrator session</span>
                    <div className="h-px flex-1 bg-line" />
                  </div>
                ) : null}
                <ThreadOrchestratorSession
                  apiKey={apiKey}
                  session={session}
                  onEvent={handleThreadEvent}
                  renderScheduleRunLink={renderScheduleRunLink}
                />
              </div>
            ))}
            {pendingMessages.map((message) => (
              <PendingMessage
                key={message.id}
                message={message}
                renderScheduleRunLink={renderScheduleRunLink}
              />
            ))}
          </div>
        </div>
      </div>

      <form
        onSubmit={handleSubmit}
        className="flex-none border-t border-line bg-bg px-4 py-3 sm:px-6"
      >
        <div className="mx-auto w-full max-w-[720px] space-y-2">
          <Textarea
            ref={composerRef}
            value={text}
            onChange={(event) => {
              setText(event.target.value)
              setPostError(null)
            }}
            onKeyDown={handleKeyDown}
            disabled={closed || postMutation.isPending}
            rows={2}
            maxLength={32 * 1024}
            placeholder={
              closed ? 'This goal is closed' : 'Message the orchestrator...'
            }
            aria-label="Message the orchestrator"
            className="min-h-[60px] resize-none bg-panel"
          />
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="min-w-0 text-[11px] text-mut">
              {postError ?? dictationError ? (
                <span className="text-bad" role="alert">
                  {postError ?? dictationError}
                </span>
              ) : (
                'Enter sends · Shift+Enter adds a new line'
              )}
            </div>
            <div className="flex items-center gap-2">
              <DictationButton
                value={text}
                onChange={(next) => {
                  setText(next)
                  setPostError(null)
                }}
                textareaRef={composerRef}
                disabled={closed || postMutation.isPending}
                onError={setDictationError}
              />
              <Button
                type="submit"
                size="sm"
                disabled={closed || !text.trim() || postMutation.isPending}
              >
                {postMutation.isPending ? 'Sending...' : 'Send'}
              </Button>
            </div>
          </div>
        </div>
      </form>
    </div>
  )
}
