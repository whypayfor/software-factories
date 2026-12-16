import { Link, useParams } from '@tanstack/react-router'
import { TerminalView } from '../components/TerminalView'

export function TerminalPage() {
  const params = useParams({ strict: false }) as {
    slug?: string
    computerId?: string
  }
  const slug = params.slug ?? ''
  const computerId = params.computerId ?? ''

  return (
    <div className="flex h-[calc(100vh-8.5rem)] min-h-80 flex-col gap-3">
      <div className="flex flex-wrap items-center gap-2">
        <div className="min-w-0 flex-1">
          <Link
            to="/p/$slug/computers"
            params={{ slug }}
            className="text-xs text-muted-foreground underline-offset-2 hover:underline"
          >
            Computers
          </Link>
          <h1 className="mt-1 break-all font-mono text-sm font-semibold">
            {computerId}
          </h1>
        </div>
      </div>
      <div className="min-h-0 flex-1 overflow-hidden rounded-md border bg-card p-2">
        <TerminalView computerId={computerId} />
      </div>
    </div>
  )
}
