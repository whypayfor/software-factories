import { useQueryClient } from '@tanstack/react-query'
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from 'react'
import { logout, setDesktopToken } from './api'
import { desktopInfo, isDesktop } from './lib/desktop'
import {
  clearCredentials,
  isLoginToken,
  readCredential,
  readOrgName,
  storeApiKey,
  storeLoginToken,
  type CredentialStorage,
  type StoredCredential,
} from './lib/credentials'

export const DESKTOP_CREDENTIAL = 'desktop'

interface AuthContextValue {
  apiKey: string | null
  orgName: string | null
  desktopConnect: boolean
  signIn: (apiKey: string) => Promise<void>
  signInWithLoginToken: (token: string, orgName: string) => void
  signOut: () => Promise<void>
  showDesktopConnect: () => void
  changeDesktopInstance: () => Promise<void>
}

const AuthContext = createContext<AuthContextValue | null>(null)

function browserStorage(): CredentialStorage | null {
  try {
    return window.localStorage
  } catch {
    return null
  }
}

function tryStoreApiKey(storage: CredentialStorage, key: string): void {
  try {
    storeApiKey(storage, key)
  } catch {
    return
  }
}

function tryStoreLoginToken(
  storage: CredentialStorage,
  token: string,
  name: string,
): void {
  try {
    storeLoginToken(storage, token, name)
  } catch {
    return
  }
}

function tryClearCredentials(storage: CredentialStorage): void {
  try {
    clearCredentials(storage)
  } catch {
    return
  }
}

/** Returns the credential a fresh page starts with. */
export function initialCredential(
  desktop: boolean,
  connected: boolean,
  storage: CredentialStorage | null,
): StoredCredential | null {
  if (desktop) {
    return connected ? { kind: 'loginToken', value: DESKTOP_CREDENTIAL } : null
  }
  return storage ? readCredential(storage) : null
}

/** Returns the org name a fresh page starts with. */
export function initialOrgName(
  desktop: boolean,
  storage: CredentialStorage | null,
): string | null {
  if (desktop) return null
  return storage ? readOrgName(storage) : null
}

/** Signs in with an API key, validating it through the desktop proxy when present. */
export async function signInWithApiKeyCredential(
  key: string,
  desktop: boolean,
  storage: CredentialStorage | null,
  setToken: (token: string) => Promise<unknown>,
): Promise<StoredCredential> {
  const trimmed = key.trim()
  if (desktop) {
    await setToken(trimmed)
    return { kind: 'apiKey', value: DESKTOP_CREDENTIAL }
  }
  if (storage) {
    tryStoreApiKey(storage, trimmed)
  }
  return {
    kind: isLoginToken(trimmed) ? 'loginToken' : 'apiKey',
    value: trimmed,
  }
}

/** Turns a login response into the in-memory credential for this mode. */
export function signInWithLoginCredential(
  token: string,
  name: string,
  desktop: boolean,
  storage: CredentialStorage | null,
): StoredCredential {
  if (desktop) {
    return { kind: 'loginToken', value: DESKTOP_CREDENTIAL }
  }
  if (storage) {
    tryStoreLoginToken(storage, token, name)
  }
  return { kind: 'loginToken', value: token }
}

/** Calls logout when needed and clears stored credentials outside desktop mode. */
export async function signOutWith(
  desktop: boolean,
  credential: StoredCredential | null,
  storage: CredentialStorage | null,
  logoutFn: (token: string) => Promise<void>,
): Promise<void> {
  if (desktop) {
    await logoutFn(DESKTOP_CREDENTIAL).catch(() => undefined)
  } else if (credential?.kind === 'loginToken') {
    await logoutFn(credential.value).catch(() => undefined)
  }
  if (!desktop && storage) {
    tryClearCredentials(storage)
  }
}

/**
 * Provides authentication state. Storage can be unavailable in private modes,
 * so credentials stay in memory when storing or clearing them fails. Signing
 * out still clears local credentials if token revocation fails.
 */
export function AuthProvider({ children }: { children: ReactNode }) {
  const queryClient = useQueryClient()
  const desktop = isDesktop()
  const desktopState = desktopInfo()
  const [credential, setCredential] = useState<StoredCredential | null>(() => {
    if (desktop) {
      return initialCredential(true, desktopState?.connected ?? false, null)
    }
    return initialCredential(false, false, browserStorage())
  })
  const [orgName, setOrgName] = useState<string | null>(() => {
    if (desktop) return initialOrgName(true, null)
    return initialOrgName(false, browserStorage())
  })
  const [desktopConnect, setDesktopConnect] = useState(false)

  const signIn = useCallback(
    async (key: string) => {
      const storage = desktop ? null : browserStorage()
      const next = await signInWithApiKeyCredential(
        key,
        desktop,
        storage,
        setDesktopToken,
      )
      queryClient.clear()
      setCredential(next)
      setOrgName(null)
    },
    [desktop, queryClient],
  )

  const signInWithLoginToken = useCallback(
    (token: string, name: string) => {
      const storage = desktop ? null : browserStorage()
      const next = signInWithLoginCredential(token, name, desktop, storage)
      queryClient.clear()
      setCredential(next)
      setOrgName(name)
    },
    [desktop, queryClient],
  )

  const signOut = useCallback(async () => {
    const storage = desktop ? null : browserStorage()
    await signOutWith(desktop, credential, storage, logout)
    queryClient.clear()
    setCredential(null)
    setOrgName(null)
  }, [credential, desktop, queryClient])

  const showDesktopConnect = useCallback(() => {
    setDesktopConnect(true)
  }, [])

  const changeDesktopInstance = useCallback(async () => {
    await signOut()
    setDesktopConnect(true)
  }, [signOut])

  useEffect(() => {
    const handleUnauthorized = () => {
      void signOut()
    }
    window.addEventListener('sf:unauthorized', handleUnauthorized)
    return () => window.removeEventListener('sf:unauthorized', handleUnauthorized)
  }, [signOut])

  const value = useMemo(
    () => ({
      apiKey: credential?.value ?? null,
      orgName,
      desktopConnect,
      signIn,
      signInWithLoginToken,
      signOut,
      showDesktopConnect,
      changeDesktopInstance,
    }),
    [
      credential,
      orgName,
      desktopConnect,
      signIn,
      signInWithLoginToken,
      signOut,
      showDesktopConnect,
      changeDesktopInstance,
    ],
  )

  return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>
}

export function useAuth(): AuthContextValue {
  const context = useContext(AuthContext)
  if (!context) {
    throw new Error('useAuth must be used within AuthProvider')
  }
  return context
}
