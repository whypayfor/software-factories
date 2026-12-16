import { useQuery } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import { useMemo } from 'react'
import { listSessions } from '../api'
import { useAuth } from '../auth'
import { Dither } from '../components/Dither'
import { Badge } from '../components/ui/badge'
import { formatDateTime } from '../lib/format'

export function InboxPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()

  const sessionsQuery = useQuery({
    queryKey: ['sessions', apiKey, slug],
    queryFn: () => listSessions(apiKey ?? '', slug),
    enabled: apiKey !== null && slug !== '',
    refetchInterval: 3000,
  })

  const pending = useMemo(() => {
    const list = sessionsQuery.data ?? []
    return [...list]
      .filter((session) => session.status === 'awaiting_approval')
      .sort(
        (a, b) =>
          new Date(b.created_at).getTime() - new Date(a.created_at).getTime(),
      )
  }, [sessionsQuery.data])

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Waiting on you</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">Inbox</h1>
        <p className="mt-1 text-[12px] text-mut">
          Chats with a pending approval.
        </p>
      </div>

      {sessionsQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading inbox...</p>
      ) : null}
      {sessionsQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {sessionsQuery.error instanceof Error
            ? sessionsQuery.error.message
            : 'failed to load inbox'}
        </p>
      ) : null}
      {sessionsQuery.isSuccess && pending.length === 0 ? (
        <p className="text-[12px] text-mut">
          Nothing needs your approval right now.
        </p>
      ) : null}

      <div className="space-y-2">
        {pending.map((session) => (
          <Link
            key={session.id}
            to="/p/$slug/sessions/$sessionId"
            params={{ slug, sessionId: session.id }}
            className="flex items-center gap-3 rounded-[6px] border border-line bg-panel px-3 py-2.5 transition-colors hover:bg-panel2"
          >
            <Dither kind="dot" value={1} className="size-3 shrink-0" />
            <div className="min-w-0 flex-1">
              <div className="truncate text-[13px] font-medium">
                {session.title || 'Untitled chat'}
              </div>
              <div className="mt-0.5 flex flex-wrap gap-x-3 gap-y-1 text-[11px] text-mut">
                <span className="break-all">{session.model}</span>
                <span>{formatDateTime(session.created_at)}</span>
              </div>
            </div>
            <Badge variant="warning">awaiting approval</Badge>
          </Link>
        ))}
      </div>
    </div>
  )
}
