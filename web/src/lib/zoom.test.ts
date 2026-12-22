import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ZOOM_LEVELS, nextZoom, zoomKeyAction } from './zoom'

function stubDesktop(zoom: number): void {
  vi.stubGlobal('window', {
    __SF_DESKTOP__: {
      instanceUrl: '',
      connected: true,
      zoom,
    },
    location: { origin: 'http://127.0.0.1:27653' },
  })
}

function key(
  value: string,
  modifiers: Partial<{
    ctrlKey: boolean
    altKey: boolean
    metaKey: boolean
  }> = {},
): {
  key: string
  ctrlKey: boolean
  altKey: boolean
  metaKey: boolean
} {
  return {
    key: value,
    ctrlKey: modifiers.ctrlKey ?? true,
    altKey: modifiers.altKey ?? false,
    metaKey: modifiers.metaKey ?? false,
  }
}

beforeEach(() => {
  vi.resetModules()
  vi.unstubAllGlobals()
})

afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

describe('zoom levels', () => {
  it('lists the eight supported sizes in order', () => {
    expect([...ZOOM_LEVELS]).toEqual([80, 90, 100, 110, 125, 150, 175, 200])
  })

  it('steps between sizes and stops at both ends', () => {
    expect(nextZoom(80, 'out')).toBe(80)
    expect(nextZoom(200, 'in')).toBe(200)
    expect(nextZoom(100, 'in')).toBe(110)
    expect(nextZoom(100, 'out')).toBe(90)
    expect(nextZoom(125, 'in')).toBe(150)
    expect(nextZoom(150, 'out')).toBe(125)
    expect(nextZoom(175, 'reset')).toBe(100)
    expect(nextZoom(80, 'reset')).toBe(100)
  })
})

describe('zoom keyboard shortcuts', () => {
  it('maps plus and equals to zoom in', () => {
    expect(zoomKeyAction(key('+'))).toBe('in')
    expect(zoomKeyAction(key('='))).toBe('in')
  })

  it('maps minus and underscore to zoom out', () => {
    expect(zoomKeyAction(key('-'))).toBe('out')
    expect(zoomKeyAction(key('_'))).toBe('out')
  })

  it('maps zero to reset', () => {
    expect(zoomKeyAction(key('0'))).toBe('reset')
  })

  it('ignores other keys', () => {
    expect(zoomKeyAction(key('1'))).toBeNull()
    expect(zoomKeyAction(key('a'))).toBeNull()
  })

  it('ignores Ctrl+Alt, Ctrl+Meta and shortcuts without Ctrl', () => {
    expect(zoomKeyAction(key('+', { altKey: true }))).toBeNull()
    expect(zoomKeyAction(key('-', { metaKey: true }))).toBeNull()
    expect(zoomKeyAction(key('0', { ctrlKey: false }))).toBeNull()
    expect(zoomKeyAction(key('=', { ctrlKey: false }))).toBeNull()
  })
})

describe('zoom store', () => {
  it('starts from the injected zoom', async () => {
    stubDesktop(125)
    const store = await import('./zoom')
    expect(store.getZoom()).toBe(125)
  })

  it('updates at once and reverts to the saved size after a failed post', async () => {
    stubDesktop(100)
    const fetchMock = vi.fn(async () => new Response(null, { status: 500 }))
    vi.stubGlobal('fetch', fetchMock)
    const store = await import('./zoom')

    const pending = store.setZoom(125)
    expect(store.getZoom()).toBe(125)
    await pending
    expect(store.getZoom()).toBe(100)
    expect(fetchMock).toHaveBeenCalledWith('/desktop/zoom', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ percent: 125 }),
    })
  })

  it('reverts to the last saved size when a later post fails', async () => {
    stubDesktop(100)
    let succeed = true
    const fetchMock = vi.fn(async () =>
      new Response(null, { status: succeed ? 204 : 500 }),
    )
    vi.stubGlobal('fetch', fetchMock)
    const store = await import('./zoom')

    await store.setZoom(125)
    expect(store.getZoom()).toBe(125)
    succeed = false
    const pending = store.setZoom(150)
    expect(store.getZoom()).toBe(150)
    await pending
    expect(store.getZoom()).toBe(125)
  })

  it('sends posts one after another so the last choice wins', async () => {
    stubDesktop(100)
    const posted: number[] = []
    let releaseFirst: () => void = () => {}
    const firstGate = new Promise<void>((resolve) => {
      releaseFirst = resolve
    })
    const fetchMock = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      const body = JSON.parse(String(init?.body)) as { percent: number }
      posted.push(body.percent)
      if (body.percent === 125) await firstGate
      return new Response(null, { status: 204 })
    })
    vi.stubGlobal('fetch', fetchMock)
    const store = await import('./zoom')

    const first = store.setZoom(125)
    const second = store.setZoom(150)
    expect(store.getZoom()).toBe(150)
    await Promise.resolve()
    expect(posted).toEqual([125])
    releaseFirst()
    await Promise.all([first, second])
    expect(posted).toEqual([125, 150])
    expect(store.getZoom()).toBe(150)
  })
})
