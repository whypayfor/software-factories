import { useQuery } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import { useEffect, useRef, useState } from 'react'
import { getComputer } from '../api'
import { useAuth } from '../auth'
import { Dither } from '../components/Dither'
import { TerminalView } from '../components/TerminalView'
import { Button } from '../components/ui/button'
import { computerStateDot } from '../lib/computers'
import { computerStateLabel } from '../lib/format'

export function TerminalPage() {
  const params = useParams({ strict: false }) as {
    slug?: string
    computerId?: string
  }
  const slug = params.slug ?? ''
  const computerId = params.computerId ?? ''
  const { apiKey } = useAuth()
  const rootRef = useRef<HTMLDivElement | null>(null)
  const [reconnect, setReconnect] = useState<(() => void) | null>(() => null)
  const [shellHeight, setShellHeight] = useState<number | null>(null)

  const computerQuery = useQuery({
    queryKey: ['computer', apiKey, computerId],
    queryFn: () => getComputer(apiKey ?? '', computerId),
    enabled: apiKey !== null && computerId !== '',
    refetchInterval: 5000,
  })

  useEffect(() => {
    const update = () => {
      const root = rootRef.current
      if (!root) return
      const viewport = window.visualViewport
      const viewportHeight = viewport?.height ?? window.innerHeight
      const offsetTop = viewport?.offsetTop ?? 0
      const rect = root.getBoundingClientRect()
      const mobile = window.matchMedia('(max-width: 767px)').matches
      const keyboardOpen = viewport
        ? window.innerHeight - viewport.height > 100
        : false
      const reserve = mobile && !keyboardOpen ? 56 : 12
      setShellHeight(
        Math.max(
          220,
          Math.floor(viewportHeight - (rect.top - offsetTop) - reserve),
        ),
      )
    }
    update()
    window.addEventListener('resize', update)
    window.addEventListener('scroll', update, { passive: true })
    const viewport = window.visualViewport
    viewport?.addEventListener('resize', update)
    viewport?.addEventListener('scroll', update)
    return () => {
      window.removeEventListener('resize', update)
      window.removeEventListener('scroll', update)
      viewport?.removeEventListener('resize', update)
      viewport?.removeEventListener('scroll', update)
    }
  }, [])

  const computer = computerQuery.data
  const name = computer?.name || computerId
  const state = computer?.state ?? null

  return (
    <div
      ref={rootRef}
      className="flex min-h-0 flex-col gap-2"
      style={{
        height:
          shellHeight !== null ? `${shellHeight}px` : 'calc(100vh - 8.5rem)',
      }}
    >
      <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
        <Link
          to="/p/$slug/computers"
          params={{ slug }}
          className="font-mono text-[10.5px] text-mut underline-offset-2 hover:text-fg hover:underline"
        >
          Computers
        </Link>
        <div className="flex min-w-0 flex-1 items-center gap-2">
          <Dither
            kind="dot"
            value={computerStateDot(state ?? 'loading')}
            className="size-2.5 shrink-0"
          />
          <h1 className="min-w-0 truncate text-[13px] font-medium">{name}</h1>
          <span className="font-mono text-[10.5px] text-mut">
            {state ? computerStateLabel(state) : 'loading'}
          </span>
        </div>
        <Button
          size="sm"
          variant="outline"
          disabled={!apiKey || !computerId}
          onClick={() => reconnect?.()}
        >
          Reconnect
        </Button>
      </div>
      <div className="min-h-0 flex-1 overflow-hidden rounded-[4px] border border-line bg-bg p-1.5">
        <TerminalView
          computerId={computerId}
          onReconnectChange={setReconnect}
        />
      </div>
    </div>
  )
}
