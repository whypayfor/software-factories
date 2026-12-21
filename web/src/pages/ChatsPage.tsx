import { useQueries, useQuery } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import { useMemo, useState } from 'react'
import { listSessionEvents, listSessions } from '../api'
import { useAuth } from '../auth'
import { Badge } from '../components/ui/badge'
import { buttonVariants } from '../components/ui/button'
import { Input } from '../components/ui/input'
import { Label } from '../components/ui/label'
import { useProjects } from '../hooks/useProjects'
import {
  CHAT_STATUSES,
  filterChats,
  summarizeChatEvents,
} from '../lib/chats'
import {
  formatDateTime,
  sessionStatusLabel,
  sessionStatusVariant,
} from '../lib/format'
import { formatCost } from '../lib/money'
import { currentProjectName, hasProjectChoice } from '../lib/projects'
import { cn } from '../lib/utils'
import type { SessionStatus } from '../types'

function isActive(status: SessionStatus): boolean {
  return (
    status === 'starting' ||
    status === 'running' ||
    status === 'awaiting_approval'
  )
}

export function ChatsPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()
  const projectsQuery = useProjects()
  const projects = projectsQuery.data ?? []
  const projectChoice = hasProjectChoice(projects, slug)
  const [status, setStatus] = useState<SessionStatus | 'all'>('all')
  const [query, setQuery] = useState('')

  const sessionsQuery = useQuery({
    queryKey: ['sessions', apiKey, slug],
    queryFn: () => listSessions(apiKey ?? '', slug),
    enabled: apiKey !== null && slug !== '',
    refetchInterval: 5000,
  })

  const sessions = useMemo(
    () =>
      [...(sessionsQuery.data ?? [])].sort(
        (a, b) =>
          new Date(b.created_at).getTime() - new Date(a.created_at).getTime(),
      ),
    [sessionsQuery.data],
  )

  const eventQueries = useQueries({
    queries: sessions.map((session) => ({
      queryKey: ['session-events-summary', apiKey, session.id],
      queryFn: () => listSessionEvents(apiKey ?? '', session.id),
      enabled: apiKey !== null,
      staleTime: isActive(session.status) ? 2000 : 60_000,
      refetchInterval: isActive(session.status) ? 3000 : false,
    })),
  })

  const rows = useMemo(
    () =>
      sessions
        .map((session, index) => {
          const events = eventQueries[index]?.data?.events ?? []
          const summary = summarizeChatEvents(events, session.created_at)
          return {
            session,
            costMicros: summary.costMicros,
            lastActivity: summary.lastActivity,
          }
        })
        .sort(
          (a, b) =>
            new Date(b.lastActivity).getTime() -
            new Date(a.lastActivity).getTime(),
        ),
    [eventQueries, sessions],
  )

  const filtered = useMemo(
    () =>
      filterChats(
        rows.map((row) => ({
          ...row.session,
          costMicros: row.costMicros,
          lastActivity: row.lastActivity,
        })),
        { status, query },
      ),
    [query, rows, status],
  )

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          {projectChoice ? (
            <div className="label-mono">
              {currentProjectName(projects, slug)}
            </div>
          ) : null}
          <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
            Chats
          </h1>
          <p className="mt-1 text-[12px] text-mut">
            Every chat{projectChoice ? ' in this project' : ''}, with status,
            model, cost and last activity.
          </p>
        </div>
        <Link
          to="/p/$slug"
          params={{ slug }}
          className={cn(buttonVariants({ size: 'sm' }))}
        >
          New chat
        </Link>
      </div>

      <div className="grid gap-3 sm:grid-cols-[1fr_180px]">
        <div className="space-y-1.5">
          <Label htmlFor="chats-search">Search by title</Label>
          <Input
            id="chats-search"
            type="search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="Search chats"
          />
        </div>
        <div className="space-y-1.5">
          <Label htmlFor="chats-status">Status</Label>
          <select
            id="chats-status"
            value={status}
            onChange={(event) =>
              setStatus(event.target.value as SessionStatus | 'all')
            }
            className="flex h-8 w-full min-w-0 rounded-[4px] border border-line bg-panel px-2.5 py-1 font-mono text-[11px] text-fg transition-colors outline-none focus-visible:border-acc focus-visible:ring-1 focus-visible:ring-acc"
          >
            <option value="all">All statuses</option>
            {CHAT_STATUSES.map((item) => (
              <option key={item} value={item}>
                {sessionStatusLabel(item)}
              </option>
            ))}
          </select>
        </div>
      </div>

      {sessionsQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading chats...</p>
      ) : null}
      {sessionsQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {sessionsQuery.error instanceof Error
            ? sessionsQuery.error.message
            : 'failed to load chats'}
        </p>
      ) : null}
      {sessionsQuery.isSuccess && rows.length === 0 ? (
        <p className="text-[12px] text-mut">No chats yet.</p>
      ) : null}
      {sessionsQuery.isSuccess && rows.length > 0 && filtered.length === 0 ? (
        <p className="text-[12px] text-mut">No chats match these filters.</p>
      ) : null}

      <div className="space-y-2">
        {filtered.map((session) => (
          <Link
            key={session.id}
            to="/p/$slug/sessions/$sessionId"
            params={{ slug, sessionId: session.id }}
            className="block rounded-[6px] border border-line bg-panel px-3 py-2.5 transition-colors hover:bg-panel2"
          >
            <div className="flex flex-wrap items-center gap-2">
              <span className="min-w-0 flex-1 truncate text-[13px] font-medium">
                {session.title || 'Untitled chat'}
              </span>
              <Badge variant={sessionStatusVariant(session.status)}>
                {sessionStatusLabel(session.status)}
              </Badge>
            </div>
            <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-mut">
              <span className="break-all">{session.model}</span>
              <span className="font-mono">{formatCost(session.costMicros)}</span>
              <span>Last activity {formatDateTime(session.lastActivity)}</span>
            </div>
          </Link>
        ))}
      </div>
    </div>
  )
}
