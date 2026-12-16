import { useEffect, useRef, useState } from 'react'
import { SseParser } from '../lib/sse'
import type { SessionEvent } from '../types'

interface SessionStreamOptions {
  apiKey: string | null
  sessionId: string
  onEvent: (event: SessionEvent) => void
}

interface SessionStreamState {
  connected: boolean
  error: string | null
}

function isPersisted(event: SessionEvent): boolean {
  return event.type !== 'message.delta'
}

export function useSessionStream({
  apiKey,
  sessionId,
  onEvent,
}: SessionStreamOptions): SessionStreamState {
  const onEventRef = useRef(onEvent)
  const [state, setState] = useState<SessionStreamState>({
    connected: false,
    error: null,
  })

  useEffect(() => {
    onEventRef.current = onEvent
  }, [onEvent])

  useEffect(() => {
    if (!apiKey) return

    let cancelled = false
    let ended = false
    let lastSeq = 0
    let failures = 0
    let retryTimer: number | undefined
    let controller: AbortController | null = null

    const connect = async () => {
      if (cancelled || ended) return
      controller = new AbortController()
      const url = `/v1/sessions/${encodeURIComponent(sessionId)}/events/stream?after_seq=${lastSeq}`

      try {
        const response = await fetch(url, {
          headers: { Authorization: `Bearer ${apiKey}` },
          signal: controller.signal,
        })

        if (response.status === 401) {
          window.dispatchEvent(new Event('sf:unauthorized'))
          return
        }
        if (!response.ok) {
          let message = `stream request failed with status ${response.status}`
          try {
            const body = (await response.json()) as {
              error?: { message?: string }
            }
            if (body.error?.message) message = body.error.message
          } catch {
            // Keep the status-based message.
          }
          throw new Error(message)
        }
        if (!response.body) {
          throw new Error('event stream has no body')
        }

        if (!cancelled) setState({ connected: true, error: null })
        failures = 0

        const reader = response.body.getReader()
        const decoder = new TextDecoder()
        const parser = new SseParser()

        while (!cancelled) {
          const { value, done } = await reader.read()
          if (done) break
          const text = decoder.decode(value, { stream: true })
          for (const message of parser.feed(text)) {
            if (message.id !== undefined) {
              const id = Number(message.id)
              if (Number.isInteger(id) && id > lastSeq) lastSeq = id
            }
            let event: SessionEvent
            try {
              event = JSON.parse(message.data) as SessionEvent
            } catch {
              continue
            }
            if (message.id === undefined && isPersisted(event)) {
              if (event.seq > lastSeq) lastSeq = event.seq
            }
            onEventRef.current(event)
            if (event.type === 'session.ended') {
              ended = true
              break
            }
          }
          if (ended) {
            await reader.cancel().catch(() => undefined)
            return
          }
        }
      } catch (error) {
        if (cancelled || (error instanceof Error && error.name === 'AbortError')) {
          return
        }
        if (!cancelled) {
          setState({
            connected: false,
            error: error instanceof Error ? error.message : 'event stream failed',
          })
        }
      }

      if (!cancelled && !ended) {
        failures += 1
        const delay = Math.min(1000 * failures, 5000)
        retryTimer = window.setTimeout(() => {
          void connect()
        }, delay)
      }
    }

    void connect()

    return () => {
      cancelled = true
      if (retryTimer !== undefined) window.clearTimeout(retryTimer)
      controller?.abort()
    }
  }, [apiKey, sessionId])

  return state
}
