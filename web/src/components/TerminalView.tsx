import { FitAddon } from '@xterm/addon-fit'
import { Terminal } from '@xterm/xterm'
import '@xterm/xterm/css/xterm.css'
import { useEffect, useRef, useState } from 'react'
import { useAppearance } from '../appearance'
import { useAuth } from '../auth'
import { toneById, type Appearance } from '../lib/appearance'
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
import { cn } from '../lib/utils'
import { Button } from './ui/button'

interface TerminalViewProps {
  computerId: string
  className?: string
  onUnavailable?: (message: string) => void
  onReconnectChange?: (reconnect: (() => void) | null) => void
}

function resolveTerminalTheme(appearance: Appearance) {
  const prefersDark =
    typeof window !== 'undefined' &&
    window.matchMedia('(prefers-color-scheme: dark)').matches
  const dark =
    appearance.mode === 'dark' ||
    (appearance.mode === 'system' && prefersDark)
  const tone = toneById(appearance.tone)
  return terminalTheme(dark, tone.accent, tone.foreground)
}

export function TerminalView({
  computerId,
  className,
  onUnavailable,
  onReconnectChange,
}: TerminalViewProps) {
  const { apiKey, signOut } = useAuth()
  const { appearance } = useAppearance()
  const containerRef = useRef<HTMLDivElement | null>(null)
  const terminalRef = useRef<Terminal | null>(null)
  const reconnectRef = useRef<(() => void) | null>(null)
  const onUnavailableRef = useRef(onUnavailable)
  const onReconnectChangeRef = useRef(onReconnectChange)
  const appearanceRef = useRef(appearance)
  const [ended, setEnded] = useState(false)

  useEffect(() => {
    onUnavailableRef.current = onUnavailable
    onReconnectChangeRef.current = onReconnectChange
  }, [onUnavailable, onReconnectChange])

  useEffect(() => {
    appearanceRef.current = appearance
    const apply = () => {
      if (terminalRef.current) {
        terminalRef.current.options.theme = resolveTerminalTheme(appearance)
      }
    }
    apply()
    if (appearance.mode !== 'system') return
    const media = window.matchMedia('(prefers-color-scheme: dark)')
    media.addEventListener('change', apply)
    return () => media.removeEventListener('change', apply)
  }, [appearance])

  useEffect(() => {
    const container = containerRef.current
    if (!container || !apiKey || !computerId) return

    const terminal = new Terminal({
      cursorBlink: true,
      fontFamily:
        '"Geist Mono Variable", "Geist Mono", ui-monospace, SFMono-Regular, Menlo, monospace',
      theme: resolveTerminalTheme(appearanceRef.current),
    })
    terminalRef.current = terminal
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
        if (event.code === 4409 && onUnavailableRef.current) {
          finished = true
          onUnavailableRef.current(
            closeCodeMessage(event.code) ?? 'The computer is not running.',
          )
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

    reconnectRef.current = () => {
      if (disposed) return
      terminal.write('\r\n')
      connect()
      terminal.focus()
    }
    onReconnectChangeRef.current?.(reconnectRef.current)

    connect()

    return () => {
      disposed = true
      reconnectRef.current = null
      onReconnectChangeRef.current?.(null)
      terminalRef.current = null
      resizeObserver.disconnect()
      dataDisposable.dispose()
      resizeDisposable.dispose()
      disconnectSocket()
      terminal.dispose()
    }
  }, [apiKey, computerId, signOut])

  return (
    <div className={cn('relative h-full w-full min-h-0', className)}>
      <div ref={containerRef} className="h-full w-full overflow-hidden" />
      {ended && !onReconnectChange ? (
        <Button
          size="sm"
          variant="outline"
          className="absolute top-2 right-2"
          onClick={() => reconnectRef.current?.()}
        >
          Reconnect
        </Button>
      ) : null}
    </div>
  )
}
