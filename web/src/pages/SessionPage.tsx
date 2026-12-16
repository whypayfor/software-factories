import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import { useCallback, useState, type FormEvent } from 'react'
import ReactMarkdown from 'react-markdown'
import {
  cancelSession,
  decideApproval,
  getSession,
  sendPrompt,
} from '../api'
import { useAuth } from '../auth'
import { Badge } from '../components/ui/badge'
import { Button, buttonVariants } from '../components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '../components/ui/card'
import { Textarea } from '../components/ui/textarea'
import { useSessionStream } from '../hooks/useSessionStream'
import {
  formatDateTime,
  sessionStatusLabel,
  sessionStatusVariant,
  toolStatusVariant,
} from '../lib/format'
import { formatCost } from '../lib/money'
import {
  applyEvent,
  initialTranscript,
  type TranscriptItem,
  type TranscriptState,
} from '../lib/transcript'
import { cn } from '../lib/utils'
import type { SessionEvent, SessionStatus } from '../types'

function isActiveStatus(status: SessionStatus | undefined): boolean {
  return (
    status === 'running' || status === 'starting' || status === 'awaiting_approval'
  )
}

function isTerminalStatus(status: SessionStatus | undefined): boolean {
  return status === 'completed' || status === 'cancelled' || status === 'failed'
}

interface TranscriptItemProps {
  item: TranscriptItem
  decidingApproval: string | null
  decidedApprovals: Record<string, boolean>
  onDecide: (approvalId: string, allowed: boolean) => void
}

function TranscriptItemView({
  item,
  decidingApproval,
  decidedApprovals,
  onDecide,
}: TranscriptItemProps) {
  switch (item.kind) {
    case 'message': {
      if (item.channel === 'thought') {
        return (
          <details
            key={item.id}
            className="rounded-md border bg-muted/30 px-3 py-2 text-sm"
          >
            <summary className="cursor-pointer text-xs font-medium text-muted-foreground">
              Thought{item.streaming ? ' (streaming)' : ''}
            </summary>
            <div className="markdown mt-2 text-muted-foreground">
              <ReactMarkdown>{item.text}</ReactMarkdown>
            </div>
          </details>
        )
      }
      if (item.role === 'user') {
        return (
          <div
            key={item.id}
            className="rounded-lg border bg-muted/50 p-3 text-sm"
          >
            <div className="mb-1 text-xs font-medium text-muted-foreground">
              You
            </div>
            <div className="whitespace-pre-wrap break-words">{item.text}</div>
          </div>
        )
      }
      return (
        <div key={item.id} className="rounded-lg border bg-card p-3 text-sm">
          <div className="mb-1 text-xs font-medium text-muted-foreground">
            Assistant{item.streaming ? ' · streaming' : ''}
          </div>
          <div className="markdown">
            <ReactMarkdown>{item.text}</ReactMarkdown>
          </div>
        </div>
      )
    }
    case 'tool_call':
      return (
        <Card key={item.id}>
          <CardHeader className="p-3 pb-2">
            <div className="flex flex-wrap items-center gap-2">
              <Badge variant="outline">{item.toolKind}</Badge>
              <span
                className="min-w-0 flex-1 truncate text-sm font-medium"
                title={item.title}
              >
                {item.title}
              </span>
              <Badge variant={toolStatusVariant(item.status)}>
                {item.status.replace(/_/g, ' ')}
              </Badge>
            </div>
          </CardHeader>
          {item.output || item.outputBlob ? (
            <CardContent className="p-3 pt-0">
              {item.output ? (
                <pre className="max-h-64 overflow-auto rounded bg-muted p-2 text-xs whitespace-pre-wrap break-words">
                  {item.output}
                </pre>
              ) : null}
              {item.outputBlob ? (
                <p className="mt-1 text-xs text-muted-foreground">
                  Full output: {item.outputBlob}
                </p>
              ) : null}
            </CardContent>
          ) : null}
        </Card>
      )
    case 'plan':
      return (
        <Card key={item.id}>
          <CardHeader className="p-3 pb-2">
            <CardTitle className="text-sm">Plan</CardTitle>
          </CardHeader>
          <CardContent className="p-3 pt-0">
            <ul className="space-y-1 text-sm">
              {item.entries.map((entry, index) => (
                <li key={`${item.id}-${index}`} className="flex items-start gap-2">
                  <Badge
                    variant={
                      entry.status === 'completed'
                        ? 'success'
                        : entry.status === 'in_progress'
                          ? 'warning'
                          : 'outline'
                    }
                  >
                    {entry.status.replace(/_/g, ' ')}
                  </Badge>
                  <span
                    className={cn(
                      entry.status === 'completed' &&
                        'text-muted-foreground line-through',
                    )}
                  >
                    {entry.content}
                  </span>
                </li>
              ))}
            </ul>
          </CardContent>
        </Card>
      )
    case 'notice':
      return (
        <div
          key={item.id}
          className={cn(
            'rounded-md border px-3 py-2 text-sm',
            item.tone === 'error' &&
              'border-destructive/30 bg-destructive/10 text-destructive',
            item.tone === 'warning' &&
              'border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-400',
            item.tone === 'info' && 'bg-muted/50 text-muted-foreground',
          )}
        >
          {item.text}
        </div>
      )
    case 'usage':
      return (
        <p key={item.id} className="text-xs text-muted-foreground">
          Model <span className="font-medium text-foreground">{item.model}</span>{' '}
          · {item.usage.input_tokens} in ({item.usage.cached_input_tokens}{' '}
          cached) / {item.usage.output_tokens} out ·{' '}
          {formatCost(item.usage.cost_micros)}
        </p>
      )
    case 'approval': {
      const decided = decidedApprovals[item.approvalId]
      return (
        <Card
          key={item.id}
          className={cn(
            item.resolved === null && 'border-amber-500/40',
          )}
        >
          <CardContent className="space-y-2 p-3">
            <p className="text-sm font-medium">{item.summary}</p>
            <p className="text-xs text-muted-foreground">
              Approval {item.approvalId}
            </p>
            {item.resolved ? (
              <p className="text-xs text-muted-foreground">
                {item.resolved.allowed ? 'Allowed' : 'Denied'} by{' '}
                {item.resolved.decidedBy.id}
              </p>
            ) : decided !== undefined ? (
              <p className="text-xs text-muted-foreground">
                {decided ? 'Approved' : 'Denied'} (waiting for the agent)
              </p>
            ) : (
              <div className="flex flex-wrap gap-2">
                <Button
                  size="sm"
                  disabled={decidingApproval === item.approvalId}
                  onClick={() => onDecide(item.approvalId, true)}
                >
                  Approve
                </Button>
                <Button
                  size="sm"
                  variant="destructive"
                  disabled={decidingApproval === item.approvalId}
                  onClick={() => onDecide(item.approvalId, false)}
                >
                  Deny
                </Button>
              </div>
            )}
          </CardContent>
        </Card>
      )
    }
  }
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

  const [transcript, setTranscript] = useState<TranscriptState>(initialTranscript)
  const [promptText, setPromptText] = useState('')
  const [actionError, setActionError] = useState<string | null>(null)
  const [decidingApproval, setDecidingApproval] = useState<string | null>(null)
  const [decidedApprovals, setDecidedApprovals] = useState<
    Record<string, boolean>
  >({})

  const sessionQuery = useQuery({
    queryKey: ['session', apiKey, sessionId],
    queryFn: () => getSession(apiKey ?? '', sessionId),
    enabled: apiKey !== null && sessionId !== '',
    refetchInterval: 2000,
  })

  const handleEvent = useCallback(
    (event: SessionEvent) => {
      setTranscript((state) => applyEvent(state, event))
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

  const session = sessionQuery.data
  const status = transcript.status ?? session?.status
  const active = isActiveStatus(status)
  const terminal = isTerminalStatus(status)
  const canPrompt = status === 'idle' && !terminal && !active

  function handlePromptSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const text = promptText.trim()
    if (!text) return
    promptMutation.mutate(text)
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

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-start gap-2">
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-2">
            <Link
              to="/p/$slug/sessions"
              params={{ slug }}
              className="text-xs text-muted-foreground underline-offset-2 hover:underline"
            >
              Sessions
            </Link>
          </div>
          <h1 className="mt-1 break-words text-lg font-semibold">
            {session?.title || 'Session'}
          </h1>
          <p className="mt-1 break-all font-mono text-xs text-muted-foreground">
            {sessionId}
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {session?.computer_id ? (
            <Link
              to="/p/$slug/computers/$computerId/terminal"
              params={{ slug, computerId: session.computer_id }}
              className={cn(buttonVariants({ variant: 'outline', size: 'sm' }))}
            >
              Terminal
            </Link>
          ) : null}
          {status ? (
            <Badge variant={sessionStatusVariant(status)}>
              {sessionStatusLabel(status)}
            </Badge>
          ) : null}
          <Badge variant="outline">{formatCost(transcript.totalCostMicros)}</Badge>
        </div>
      </div>

      {session ? (
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
          <span className="break-all">{session.model}</span>
          <span>{session.agent}</span>
          <span>Created {formatDateTime(session.created_at)}</span>
          {stream.error ? (
            <span className="text-amber-600 dark:text-amber-400">
              Reconnecting: {stream.error}
            </span>
          ) : stream.connected ? (
            <span>Live</span>
          ) : null}
        </div>
      ) : null}

      {sessionQuery.isError ? (
        <p className="text-sm text-destructive" role="alert">
          {sessionQuery.error instanceof Error
            ? sessionQuery.error.message
            : 'failed to load session'}
        </p>
      ) : null}

      <section className="space-y-3">
        {transcript.items.length === 0 ? (
          <p className="text-sm text-muted-foreground">No events yet.</p>
        ) : (
          transcript.items.map((item) => (
            <TranscriptItemView
              key={item.id}
              item={item}
              decidingApproval={decidingApproval}
              decidedApprovals={decidedApprovals}
              onDecide={(approvalId, allowed) => {
                void handleDecide(approvalId, allowed)
              }}
            />
          ))
        )}
      </section>

      <form
        onSubmit={handlePromptSubmit}
        className="sticky bottom-0 space-y-2 rounded-lg border bg-background/95 p-3 shadow-sm backdrop-blur"
      >
        <Textarea
          value={promptText}
          onChange={(event) => setPromptText(event.target.value)}
          disabled={!canPrompt || promptMutation.isPending}
          rows={2}
          placeholder={
            active
              ? 'The agent is working...'
              : terminal
                ? 'Session ended'
                : 'Send a prompt...'
          }
          aria-label="Prompt"
        />
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="min-w-0 text-xs text-muted-foreground">
            {actionError ? (
              <span className="text-destructive" role="alert">
                {actionError}
              </span>
            ) : active ? (
              'A run is active.'
            ) : terminal ? (
              'This session has ended.'
            ) : (
              'Send a prompt to start a run.'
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
              disabled={!canPrompt || !promptText.trim() || promptMutation.isPending}
            >
              {promptMutation.isPending ? 'Sending...' : 'Send'}
            </Button>
          )}
        </div>
      </form>
    </div>
  )
}
