import { afterEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '../api'
import {
  DESKTOP_CREDENTIAL,
  initialCredential,
  initialOrgName,
  signInWithApiKeyCredential,
  signInWithLoginCredential,
  signOutWith,
} from '../auth'
import {
  desktopInfo,
  instanceOrigin,
  isDesktop,
  type DesktopInfo,
} from './desktop'

function stubWindow(
  info: DesktopInfo | undefined,
  origin = 'https://app.example.com',
): void {
  vi.stubGlobal('window', {
    __SF_DESKTOP__: info,
    location: { origin },
  })
}

function trackingStorage() {
  const calls: string[] = []
  const values = new Map<string, string>()
  return {
    calls,
    storage: {
      getItem: (key: string) => {
        calls.push(`get:${key}`)
        return values.get(key) ?? null
      },
      setItem: (key: string, value: string) => {
        calls.push(`set:${key}`)
        values.set(key, value)
      },
      removeItem: (key: string) => {
        calls.push(`remove:${key}`)
        values.delete(key)
      },
    },
  }
}

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('desktop info', () => {
  it('is absent in a normal browser and uses the page origin', () => {
    stubWindow(undefined)
    expect(desktopInfo()).toBeNull()
    expect(isDesktop()).toBe(false)
    expect(instanceOrigin()).toBe('https://app.example.com')
  })

  it('exposes the injected state and uses the instance address in desktop mode', () => {
    const info = {
      instanceUrl: 'https://factories.example.com',
      connected: true,
      zoom: 125,
    }
    stubWindow(info)
    expect(desktopInfo()).toEqual(info)
    expect(isDesktop()).toBe(true)
    expect(instanceOrigin()).toBe('https://factories.example.com')
  })

  it('keeps an empty instance address until one is configured', () => {
    stubWindow({ instanceUrl: '', connected: false, zoom: 100 })
    expect(isDesktop()).toBe(true)
    expect(instanceOrigin()).toBe('')
  })
})

describe('desktop auth', () => {
  it('starts signed in with the literal desktop credential when connected', () => {
    const { calls, storage } = trackingStorage()
    expect(initialCredential(true, true, storage)).toEqual({
      kind: 'loginToken',
      value: DESKTOP_CREDENTIAL,
    })
    expect(calls).toEqual([])
  })

  it('starts signed out in desktop mode when not connected', () => {
    const { calls, storage } = trackingStorage()
    expect(initialCredential(true, false, storage)).toBeNull()
    expect(initialOrgName(true, storage)).toBeNull()
    expect(calls).toEqual([])
  })

  it('keeps browser credential storage behavior unchanged', () => {
    const { storage } = trackingStorage()
    storage.setItem('sf.apiKey', 'sf_saved')
    expect(initialCredential(false, false, storage)).toEqual({
      kind: 'apiKey',
      value: 'sf_saved',
    })
  })

  it('uses the literal desktop credential after password sign-in without touching storage', () => {
    const { calls, storage } = trackingStorage()
    const credential = signInWithLoginCredential(
      'desktop',
      'Acme',
      true,
      storage,
    )
    expect(credential).toEqual({
      kind: 'loginToken',
      value: DESKTOP_CREDENTIAL,
    })
    expect(calls).toEqual([])
  })

  it('validates an API key through the proxy and keeps only the desktop credential', async () => {
    const { calls, storage } = trackingStorage()
    const setToken = vi.fn(async () => undefined)
    const credential = await signInWithApiKeyCredential(
      '  sf_live_key  ',
      true,
      storage,
      setToken,
    )
    expect(setToken).toHaveBeenCalledWith('sf_live_key')
    expect(credential).toEqual({ kind: 'apiKey', value: DESKTOP_CREDENTIAL })
    expect(calls).toEqual([])
  })

  it('refuses an API key when the proxy rejects it without touching storage', async () => {
    const { calls, storage } = trackingStorage()
    const setToken = vi.fn(async () => {
      throw new ApiError(400, 'invalid_token', 'invalid_token')
    })
    await expect(
      signInWithApiKeyCredential('sf_bad', true, storage, setToken),
    ).rejects.toMatchObject({ status: 400, code: 'invalid_token' })
    expect(calls).toEqual([])
  })

  it('sign-out always calls logout in desktop mode even after API key sign-in', async () => {
    const { calls, storage } = trackingStorage()
    const logout = vi.fn(async () => {
      throw new ApiError(502, 'instance_unreachable', 'unreachable')
    })
    await signOutWith(
      true,
      { kind: 'apiKey', value: DESKTOP_CREDENTIAL },
      storage,
      logout,
    )
    expect(logout).toHaveBeenCalledWith(DESKTOP_CREDENTIAL)
    expect(calls).toEqual([])
  })
})
