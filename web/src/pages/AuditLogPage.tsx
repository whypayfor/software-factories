import { useQuery } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import { listAuditEvents } from '../api'
import { useAuth } from '../auth'
import { Badge } from '../components/ui/badge'
import { Button } from '../components/ui/button'
import { Card, CardContent } from '../components/ui/card'
import { Input } from '../components/ui/input'
import { Label } from '../components/ui/label'
import { useMediaQuery } from '../hooks/useMediaQuery'
import { formatDateTime } from '../lib/format'
import type { AuditEvent } from '../types'

interface AppliedFilters {
  action: string
  target: string
  includeAgents: boolean
}

function eventSummary(event: AuditEvent): string {
  const detail = event.detail
  if (detail && typeof detail === 'object' && !Array.isArray(detail)) {
    const entries = Object.entries(detail as Record<string, unknown>)
    if (entries.length === 0) return '—'
    return entries
      .slice(0, 3)
      .map(([key, value]) => {
        const text =
          typeof value === 'string' ? value : JSON.stringify(value)
        return `${key} ${text}`
      })
      .join(' · ')
  }
  if (detail === null || detail === undefined) return '—'
  return typeof detail === 'string' ? detail : JSON.stringify(detail)
}

export function AuditLogPage() {
  const { apiKey } = useAuth()
  const isMobile = useMediaQuery('(max-width: 767px)')
  const [draft, setDraft] = useState<AppliedFilters>({
    action: '',
    target: '',
    includeAgents: false,
  })
  const [applied, setApplied] = useState<AppliedFilters>(draft)
  const [expandedId, setExpandedId] = useState<number | null>(null)

  const auditQuery = useQuery({
    queryKey: ['audit', apiKey, applied],
    queryFn: () =>
      listAuditEvents(apiKey ?? '', {
        action: applied.action || undefined,
        target: applied.target || undefined,
        include_agents: applied.includeAgents ? true : undefined,
        limit: 100,
      }),
    enabled: apiKey !== null,
  })

  function handleApply(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    setExpandedId(null)
    setApplied({
      action: draft.action.trim(),
      target: draft.target.trim(),
      includeAgents: draft.includeAgents,
    })
  }

  const events = auditQuery.data?.events ?? []

  return (
    <div className="space-y-4">
      <div>
        <div className="label-mono">Organisation</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Audit log
        </h1>
        <p className="mt-1 text-[12px] text-mut">
          Recorded security-relevant actions in this organisation, newest
          first. Agent activity is hidden unless ticked.
        </p>
      </div>

      <Card>
        <CardContent className="p-3">
          <form
            onSubmit={handleApply}
            className="flex flex-wrap items-end gap-3"
          >
            <div className="space-y-1">
              <Label htmlFor="audit-action">Action</Label>
              <Input
                id="audit-action"
                value={draft.action}
                onChange={(event) =>
                  setDraft((current) => ({
                    ...current,
                    action: event.target.value,
                  }))
                }
                placeholder="member.*"
                className="w-44 font-mono text-[11px]"
              />
            </div>
            <div className="space-y-1">
              <Label htmlFor="audit-target">Target</Label>
              <Input
                id="audit-target"
                value={draft.target}
                onChange={(event) =>
                  setDraft((current) => ({
                    ...current,
                    target: event.target.value,
                  }))
                }
                placeholder="usr_..., inv_..."
                className="w-44 font-mono text-[11px]"
              />
            </div>
            <label className="flex items-center gap-2 py-1.5 text-[12px] text-mut">
              <input
                type="checkbox"
                checked={draft.includeAgents}
                onChange={(event) =>
                  setDraft((current) => ({
                    ...current,
                    includeAgents: event.target.checked,
                  }))
                }
              />
              Agent activity
            </label>
            <Button type="submit" size="sm" variant="outline">
              Apply filters
            </Button>
          </form>
        </CardContent>
      </Card>

      {auditQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading events...</p>
      ) : null}
      {auditQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {auditQuery.error instanceof Error
            ? auditQuery.error.message
            : 'Failed to load audit events.'}
        </p>
      ) : null}
      {auditQuery.isSuccess && events.length === 0 ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            No matching events.
          </CardContent>
        </Card>
      ) : null}

      {!isMobile && events.length > 0 ? (
        <div className="overflow-x-auto rounded-[6px] border border-line bg-panel">
          <table className="w-full min-w-[720px] border-collapse text-left">
            <thead>
              <tr className="border-b border-line">
                {['Time', 'Who', 'Action', 'Detail', 'Target'].map((label) => (
                  <th
                    key={label}
                    className="px-3 py-2 font-mono text-[9.5px] font-medium tracking-[0.08em] text-mut uppercase"
                  >
                    {label}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {events.map((event) => {
                const expanded = expandedId === event.id
                return (
                  <FragmentRow
                    key={event.id}
                    event={event}
                    expanded={expanded}
                    onToggle={() =>
                      setExpandedId(expanded ? null : event.id)
                    }
                  />
                )
              })}
            </tbody>
          </table>
        </div>
      ) : null}

      {isMobile && events.length > 0 ? (
        <div className="space-y-2">
          {events.map((event) => {
            const expanded = expandedId === event.id
            return (
              <Card key={event.id}>
                <CardContent className="space-y-2 p-3">
                  <button
                    type="button"
                    onClick={() =>
                      setExpandedId(expanded ? null : event.id)
                    }
                    className="block w-full space-y-2 text-left outline-none focus-visible:ring-1 focus-visible:ring-acc"
                  >
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <Badge variant="outline">{event.action}</Badge>
                      <span className="font-mono text-[10px] text-mut">
                        {formatDateTime(event.ts)}
                      </span>
                    </div>
                    <div className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5">
                      <span className="text-[11.5px]">
                        {event.actor.display}
                      </span>
                      <span className="font-mono text-[9.5px] text-mut">
                        {event.actor.kind}
                      </span>
                    </div>
                    <div className="text-[11px] break-words text-mut">
                      {eventSummary(event)}
                    </div>
                    <div className="font-mono text-[10px] break-all text-mut">
                      {event.target || '—'}
                    </div>
                  </button>
                  {expanded ? <AuditDetail event={event} /> : null}
                </CardContent>
              </Card>
            )
          })}
        </div>
      ) : null}

      {auditQuery.data?.next_cursor ? (
        <p className="text-[11px] text-mut">
          More events are available. Narrow the filters to see them.
        </p>
      ) : null}
    </div>
  )
}

interface FragmentRowProps {
  event: AuditEvent
  expanded: boolean
  onToggle: () => void
}

function AuditDetail({ event }: { event: AuditEvent }) {
  return (
    <div className="grid gap-2 text-[11px] sm:grid-cols-[8rem_1fr]">
      <span className="label-mono">Event id</span>
      <span className="font-mono">{event.id}</span>
      <span className="label-mono">Actor</span>
      <span className="font-mono break-all">
        {event.actor.kind}
        {event.actor.id ? ` · ${event.actor.id}` : ''}
        {event.actor.display ? ` · ${event.actor.display}` : ''}
      </span>
      <span className="label-mono">On behalf of</span>
      <span className="font-mono break-all">
        {event.on_behalf_of
          ? `${event.on_behalf_of.kind} · ${event.on_behalf_of.id}`
          : '—'}
      </span>
      <span className="label-mono">Credential</span>
      <span className="font-mono break-all">
        {event.credential
          ? `${event.credential.kind}${event.credential.id ? ` · ${event.credential.id}` : ''}`
          : '—'}
      </span>
      <span className="label-mono">IP</span>
      <span className="font-mono">{event.ip ?? '—'}</span>
      <span className="label-mono">User agent</span>
      <span className="font-mono break-all">{event.user_agent ?? '—'}</span>
      <span className="label-mono">Detail</span>
      <pre className="overflow-x-auto rounded-[3px] border border-line bg-panel p-2 font-mono text-[10px] whitespace-pre-wrap">
        {JSON.stringify(event.detail, null, 2)}
      </pre>
    </div>
  )
}

function FragmentRow({ event, expanded, onToggle }: FragmentRowProps) {
  return (
    <>
      <tr
        onClick={onToggle}
        className="cursor-pointer border-b border-line hover:bg-panel2/60"
      >
        <td className="px-3 py-2 align-top font-mono text-[10px] whitespace-nowrap text-mut">
          {formatDateTime(event.ts)}
        </td>
        <td className="px-3 py-2 align-top">
          <div className="text-[11.5px]">{event.actor.display}</div>
          <div className="font-mono text-[9.5px] text-mut">
            {event.actor.kind}
          </div>
        </td>
        <td className="px-3 py-2 align-top">
          <Badge variant="outline">{event.action}</Badge>
        </td>
        <td className="max-w-[19rem] px-3 py-2 align-top text-[11px] text-mut">
          <div className="truncate">{eventSummary(event)}</div>
        </td>
        <td className="max-w-[12rem] truncate px-3 py-2 align-top font-mono text-[10px] text-mut">
          {event.target || '—'}
        </td>
      </tr>
      {expanded ? (
        <tr className="border-b border-line bg-bg">
          <td colSpan={5} className="px-3 py-3">
            <AuditDetail event={event} />
          </td>
        </tr>
      ) : null}
    </>
  )
}
