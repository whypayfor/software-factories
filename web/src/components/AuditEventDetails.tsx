import type { AuditEvent } from '../types'

export function eventSummary(event: AuditEvent): string {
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

export function AuditDetail({ event }: { event: AuditEvent }) {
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
