import { useInfiniteQuery } from '@tanstack/react-query'
import { useState } from 'react'
import { listActivity } from '../api'
import { useAuth } from '../auth'
import {
  activityEntity,
  canReadActivity,
  type ActivityTarget,
} from '../lib/activity'
import { formatDateTime } from '../lib/format'
import type { Whoami } from '../types'
import { AuditDetail, eventSummary } from './AuditEventDetails'
import { Badge } from './ui/badge'
import { Button } from './ui/button'

interface ActivitySectionProps {
  target: ActivityTarget
  whoami: Whoami | null | undefined
  title?: string
}

export function ActivitySection({
  target,
  whoami,
  title = 'Activity',
}: ActivitySectionProps) {
  const { apiKey } = useAuth()
  const canRead = canReadActivity(whoami, target)
  const entity = activityEntity(target)
  const [includeAgents, setIncludeAgents] = useState(false)
  const [expandedId, setExpandedId] = useState<number | null>(null)

  const activityQuery = useInfiniteQuery({
    queryKey: ['activity', apiKey, entity, includeAgents],
    queryFn: ({ pageParam }) =>
      listActivity(apiKey ?? '', {
        entity,
        include_agents: includeAgents || undefined,
        limit: 25,
        cursor: pageParam,
      }),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (lastPage) => lastPage.next_cursor ?? undefined,
    enabled: apiKey !== null && canRead,
  })

  if (!canRead) return null

  const events = activityQuery.data?.pages.flatMap((page) => page.events) ?? []

  return (
    <section aria-label={`${title} for ${entity}`} className="space-y-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="label-mono">{title}</div>
        <label className="flex items-center gap-1.5 text-[11px] text-mut">
          <input
            type="checkbox"
            checked={includeAgents}
            onChange={(event) => {
              setIncludeAgents(event.target.checked)
              setExpandedId(null)
            }}
          />
          Show agent activity
        </label>
      </div>

      {activityQuery.isPending ? (
        <p className="text-[11px] text-mut">Loading activity...</p>
      ) : null}
      {activityQuery.isError ? (
        <p className="text-[11px] text-bad" role="alert">
          {activityQuery.error instanceof Error
            ? activityQuery.error.message
            : 'Failed to load activity.'}
        </p>
      ) : null}
      {activityQuery.isSuccess && events.length === 0 ? (
        <p className="text-[11px] text-mut">No activity yet.</p>
      ) : null}

      {events.length > 0 ? (
        <ul className="divide-y divide-line overflow-hidden rounded-[4px] border border-line bg-panel">
          {events.map((event) => {
            const expanded = expandedId === event.id
            return (
              <li key={event.id}>
                <button
                  type="button"
                  aria-expanded={expanded}
                  onClick={() => setExpandedId(expanded ? null : event.id)}
                  className="block w-full px-3 py-2 text-left outline-none transition-colors hover:bg-panel2/60 focus-visible:ring-1 focus-visible:ring-acc"
                >
                  <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                    <span className="font-mono text-[10px] text-mut">
                      {formatDateTime(event.ts)}
                    </span>
                    <span className="text-[11.5px]">{event.actor.display}</span>
                    <span className="font-mono text-[9.5px] text-mut">
                      {event.actor.kind}
                    </span>
                    <Badge variant="outline">{event.action}</Badge>
                  </div>
                  <div className="mt-1 truncate text-[11px] text-mut">
                    {eventSummary(event)}
                  </div>
                </button>
                {expanded ? (
                  <div className="border-t border-line bg-bg px-3 py-3">
                    <AuditDetail event={event} />
                  </div>
                ) : null}
              </li>
            )
          })}
        </ul>
      ) : null}

      {activityQuery.hasNextPage ? (
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={activityQuery.isFetchingNextPage}
          onClick={() => void activityQuery.fetchNextPage()}
        >
          {activityQuery.isFetchingNextPage ? 'Loading...' : 'Load more'}
        </Button>
      ) : null}
    </section>
  )
}
