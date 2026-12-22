import { useSyncExternalStore } from 'react'
import { desktopInfo } from './desktop'

export const ZOOM_LEVELS = [80, 90, 100, 110, 125, 150, 175, 200] as const

export type ZoomLevel = (typeof ZOOM_LEVELS)[number]

export type ZoomAction = 'in' | 'out' | 'reset'

export interface ZoomKeyEvent {
  key: string
  ctrlKey: boolean
  altKey: boolean
  metaKey: boolean
}

export function isZoomLevel(value: unknown): value is ZoomLevel {
  return (
    typeof value === 'number' &&
    (ZOOM_LEVELS as readonly number[]).includes(value)
  )
}

export function nextZoom(current: number, action: ZoomAction): ZoomLevel {
  if (action === 'reset') return 100
  if (action === 'in') {
    for (const level of ZOOM_LEVELS) {
      if (level > current) return level
    }
    return 200
  }
  for (let index = ZOOM_LEVELS.length - 1; index >= 0; index -= 1) {
    const level = ZOOM_LEVELS[index]
    if (level !== undefined && level < current) return level
  }
  return 80
}

export function zoomKeyAction(event: ZoomKeyEvent): ZoomAction | null {
  if (!event.ctrlKey || event.altKey || event.metaKey) return null
  switch (event.key) {
    case '+':
    case '=':
      return 'in'
    case '-':
    case '_':
      return 'out'
    case '0':
      return 'reset'
    default:
      return null
  }
}

function initialZoom(): ZoomLevel {
  const zoom = desktopInfo()?.zoom
  return isZoomLevel(zoom) ? zoom : 100
}

let currentZoom: ZoomLevel = initialZoom()
let savedZoom: ZoomLevel = currentZoom
let latestRequest = 0
let postQueue: Promise<void> = Promise.resolve()
const listeners = new Set<() => void>()

function notifyZoom(): void {
  for (const listener of listeners) listener()
}

function subscribeZoom(listener: () => void): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

export function getZoom(): ZoomLevel {
  return currentZoom
}

export function useZoom(): ZoomLevel {
  return useSyncExternalStore(subscribeZoom, getZoom, getZoom)
}

async function postZoom(percent: ZoomLevel): Promise<void> {
  const response = await fetch('/desktop/zoom', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ percent }),
  })
  if (!response.ok) {
    throw new Error(`failed to save text size: ${response.status}`)
  }
}

export function setZoom(percent: ZoomLevel): Promise<void> {
  latestRequest += 1
  const requestId = latestRequest
  currentZoom = percent
  notifyZoom()
  const run = async (): Promise<void> => {
    try {
      await postZoom(percent)
      savedZoom = percent
    } catch {
      if (requestId === latestRequest) {
        currentZoom = savedZoom
        notifyZoom()
      }
    }
  }
  postQueue = postQueue.then(run)
  return postQueue
}

export function stepZoom(action: ZoomAction): Promise<void> {
  return setZoom(nextZoom(currentZoom, action))
}
