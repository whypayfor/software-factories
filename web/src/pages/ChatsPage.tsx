import { useQuery } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import { useMemo } from 'react'
import { listSessions } from '../api'
import { useAuth } from '../auth'
import { Badge } from '../components/ui/badge'
import { buttonVariants } from '../components/ui/button'
import {
  formatDateTime,
  sessionStatusLabel,
  sessionStatusVariant,
} from '../lib/format'
import { cn } from '../lib/utils'

export function ChatsPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()

  const sessionsQuery = useQuery({
    queryKey: ['sessions', apiKey, slug],
    queryFn: () => listSessions(apiKey ?? '', slug),
    enabled: apiKey !== null && slug !== '',
    refetchInterval: 3000,
  })

  const sessions = useMemo(() => {
    const list = sessionsQuery.data ?? []
    return [...list].sort(
      (a, b) =>
        new Date(b.created_at).getTime() - new Date(a.created_at).getTime(),
    )
  }, [sessionsQuery.data])

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          <div className="label-mono">Chats</div>
          <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
            Chats
          </h1>
        </div>
        <Link
          to="/p/$slug"
          params={{ slug }}
          className={cn(buttonVariants({ size: 'sm' }))}
        >
          New chat
        </Link>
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
      {sessionsQuery.isSuccess && sessions.length === 0 ? (
        <p className="text-[12px] text-mut">No chats yet.</p>
      ) : null}

      <div className="space-y-2">
        {sessions.map((session) => (
          <Link
            key={session.id}
            to="/p/$slug/sessions/$sessionId"
            params={{ slug, sessionId: session.id }}
            className="block rounded-[4px] border border-line bg-panel p-3 transition-colors hover:bg-panel2"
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
              <span>{formatDateTime(session.created_at)}</span>
            </div>
          </Link>
        ))}
      </div>
    </div>
  )
}
