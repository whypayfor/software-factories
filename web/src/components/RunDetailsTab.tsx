import { useQuery } from '@tanstack/react-query'
import { getSessionManifest } from '../api'
import { useAuth } from '../auth'
import { formatDateTime } from '../lib/format'

interface RunDetailsTabProps {
  sessionId: string
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function labelFor(key: string): string {
  return key.replace(/_/g, ' ')
}

function ManifestValues({ values }: { values: Record<string, unknown> }) {
  const entries = Object.entries(values)
  return (
    <dl className="grid gap-x-3 gap-y-2 text-[11px] sm:grid-cols-[9rem_1fr]">
      {entries.map(([key, value]) => (
        <div key={key} className="contents">
          <dt className="label-mono pt-0.5 break-words">{labelFor(key)}</dt>
          <dd className="min-w-0 text-fg">
            {value === null || value === undefined ? (
              <span className="font-mono text-mut">—</span>
            ) : typeof value === 'object' ? (
              <pre className="overflow-x-auto rounded-[3px] border border-line bg-panel p-2 font-mono text-[10px] whitespace-pre-wrap break-all">
                {JSON.stringify(value, null, 2)}
              </pre>
            ) : (
              <span className="font-mono break-all">{String(value)}</span>
            )}
          </dd>
        </div>
      ))}
    </dl>
  )
}

export function RunDetailsTab({ sessionId }: RunDetailsTabProps) {
  const { apiKey } = useAuth()
  const manifestQuery = useQuery({
    queryKey: ['session-manifest', apiKey, sessionId],
    queryFn: () => getSessionManifest(apiKey ?? '', sessionId),
    enabled: apiKey !== null && sessionId !== '',
    refetchInterval: 3000,
  })

  if (manifestQuery.isPending) {
    return <p className="text-[12px] text-mut">Loading run details...</p>
  }
  if (manifestQuery.isError) {
    return (
      <p className="text-[12px] text-bad" role="alert">
        {manifestQuery.error instanceof Error
          ? manifestQuery.error.message
          : 'Failed to load run details.'}
      </p>
    )
  }
  const manifest = manifestQuery.data
  if (!manifest) return null
  const requested = isRecord(manifest.requested) ? manifest.requested : {}
  const resolved =
    manifest.resolved && isRecord(manifest.resolved) ? manifest.resolved : null

  return (
    <section aria-label="Run details" className="space-y-4">
      <div className="space-y-1">
        <div className="label-mono">Manifest SHA-256</div>
        <p className="font-mono text-[10px] break-all text-mut">
          {manifest.sha256 ?? 'Pending resolution'}
        </p>
      </div>

      <div className="space-y-2">
        <div className="flex flex-wrap items-baseline justify-between gap-2">
          <h2 className="text-[12px] font-medium">Requested</h2>
          <span className="font-mono text-[9.5px] text-mut">
            {formatDateTime(manifest.requested_at)}
          </span>
        </div>
        <ManifestValues values={requested} />
      </div>

      <div className="space-y-2">
        <div className="flex flex-wrap items-baseline justify-between gap-2">
          <h2 className="text-[12px] font-medium">Resolved</h2>
          {manifest.resolved_at ? (
            <span className="font-mono text-[9.5px] text-mut">
              {formatDateTime(manifest.resolved_at)}
            </span>
          ) : null}
        </div>
        {resolved ? (
          <ManifestValues values={resolved} />
        ) : (
          <p className="text-[11px] text-mut">
            Waiting for the session&apos;s agent to start.
          </p>
        )}
      </div>
    </section>
  )
}
