import { FitAddon } from '@xterm/addon-fit'
import { Terminal } from '@xterm/xterm'
import '@xterm/xterm/css/xterm.css'
import { Link, useParams } from '@tanstack/react-router'
import { useEffect, useRef, useState } from 'react'
import { useAuth } from '../auth'
import { Button } from '../components/ui/button'
import {
  closeCodeMessage,
  encodeAuthMessage,
  encodeResizeMessage,
  encodeStartMessage,
  parseServerMessage,
  shouldReturnToSignIn,
  terminalSocketUrl,
  terminalTheme,
} from '../lib/terminal'

export function TerminalPage() {
  const params = useParams({ strict: false }) as {
    slug?: string
    computerId?: string
  }
  const slug = params.slug ?? ''
  const computerId = params.computerId ?? ''
  const { apiKey, signOut } = useAuth()
  const containerRef = useRef<HTMLDivElement | null>(null)
  const reconnectRef = useRef<(() => void) | null>(null)
  const [ended, setEnded] = useState(false)

  useEffect(() => {
    const container = containerRef.current
    if (!container || !apiKey || !computerId) return

    const mediaQuery = window.matchMedia('(prefers-color-scheme: dark)')
    const terminal = new Terminal({
      cursorBlink: true,
      fontFamily: 'ui-monospace, SFMono-Regular, Menlo, monospace',
      theme: terminalTheme(mediaQuery.matches),
    })
    const fitAddon = new FitAddon()
    terminal.loadAddon(fitAddon)
    terminal.open(container)
    fitAddon.fit()

    let disposed = false
    let finished = false
    let socket: WebSocket | null = null
    const encoder = new TextEncoder()

    const writeDimLine = (text: string) => {
      terminal.write(`\r\n\x1b[2m${text}\x1b[0m\r\n`)
    }

    const disconnectSocket = () => {
      if (!socket) return
      const previous = socket
      socket = null
      previous.onopen = null
      previous.onmessage = null
      previous.onclose = null
      previous.onerror = null
      if (
        previous.readyState === WebSocket.OPEN ||
        previous.readyState === WebSocket.CONNECTING
      ) {
        previous.close()
      }
    }

    const connect = () => {
      if (disposed) return
      disconnectSocket()
      finished = false
      setEnded(false)
      const current = new WebSocket(terminalSocketUrl(window.location, computerId))
      socket = current
      current.binaryType = 'arraybuffer'

      current.onopen = () => {
        if (disposed || socket !== current) return
        current.send(encodeAuthMessage(apiKey))
        current.send(
          encodeStartMessage(['bash', '-l'], {
            cols: Math.max(terminal.cols, 1),
            rows: Math.max(terminal.rows, 1),
          }),
        )
      }

      current.onmessage = (event: MessageEvent) => {
        if (disposed || socket !== current) return
        if (event.data instanceof ArrayBuffer) {
          terminal.write(new Uint8Array(event.data))
          return
        }
        if (typeof event.data === 'string') {
          const message = parseServerMessage(event.data)
          if (!message) return
          if (message.type === 'exit') {
            finished = true
            writeDimLine(
              `[process exited with code ${message.code ?? 'unknown'}]`,
            )
            setEnded(true)
          } else {
            finished = true
            writeDimLine(`[connection lost: ${message.message}]`)
            setEnded(true)
          }
        }
      }

      current.onclose = (event: CloseEvent) => {
        if (disposed || socket !== current) return
        socket = null
        if (shouldReturnToSignIn(event.code)) {
          const message = closeCodeMessage(event.code)
          if (message) writeDimLine(message)
          void signOut()
          return
        }
        if (!finished) {
          const message = closeCodeMessage(event.code)
          if (message) {
            writeDimLine(message)
          } else if (event.code !== 1000) {
            writeDimLine(
              `[connection lost: ${event.reason || `connection closed (${event.code})`}]`,
            )
          } else {
            writeDimLine('[connection lost: connection closed]')
          }
        }
        setEnded(true)
      }
    }

    const dataDisposable = terminal.onData((data) => {
      if (socket && socket.readyState === WebSocket.OPEN) {
        socket.send(encoder.encode(data))
      }
    })

    const resizeDisposable = terminal.onResize(({ cols, rows }) => {
      if (socket && socket.readyState === WebSocket.OPEN) {
        socket.send(encodeResizeMessage(cols, rows))
      }
    })

    const resizeObserver = new ResizeObserver(() => {
      fitAddon.fit()
    })
    resizeObserver.observe(container)

    const applyTheme = () => {
      terminal.options.theme = terminalTheme(mediaQuery.matches)
    }
    mediaQuery.addEventListener('change', applyTheme)

    reconnectRef.current = () => {
      if (disposed) return
      terminal.write('\r\n')
      connect()
      terminal.focus()
    }

    connect()

    return () => {
      disposed = true
      reconnectRef.current = null
      mediaQuery.removeEventListener('change', applyTheme)
      resizeObserver.disconnect()
      dataDisposable.dispose()
      resizeDisposable.dispose()
      disconnectSocket()
      terminal.dispose()
    }
  }, [apiKey, computerId, signOut])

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
        {ended ? (
          <Button
            size="sm"
            variant="outline"
            onClick={() => reconnectRef.current?.()}
          >
            Reconnect
          </Button>
        ) : null}
      </div>
      <div
        ref={containerRef}
        className="min-h-0 flex-1 overflow-hidden rounded-md border bg-card p-2"
      />
    </div>
  )
}
