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
import { logout } from './api'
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

interface AuthContextValue {
  apiKey: string | null
  orgName: string | null
  signIn: (apiKey: string) => void
  signInWithLoginToken: (token: string, orgName: string) => void
  signOut: () => Promise<void>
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

/**
 * Provides authentication state. Storage can be unavailable in private modes,
 * so credentials stay in memory when storing or clearing them fails. Signing
 * out still clears local credentials if token revocation fails.
 */
export function AuthProvider({ children }: { children: ReactNode }) {
  const queryClient = useQueryClient()
  const [credential, setCredential] = useState<StoredCredential | null>(() => {
    const storage = browserStorage()
    return storage ? readCredential(storage) : null
  })
  const [orgName, setOrgName] = useState<string | null>(() => {
    const storage = browserStorage()
    return storage ? readOrgName(storage) : null
  })

  const signIn = useCallback(
    (key: string) => {
      const trimmed = key.trim()
      const storage = browserStorage()
      if (storage) {
        tryStoreApiKey(storage, trimmed)
      }
      queryClient.clear()
      setCredential({
        kind: isLoginToken(trimmed) ? 'loginToken' : 'apiKey',
        value: trimmed,
      })
      setOrgName(null)
    },
    [queryClient],
  )

  const signInWithLoginToken = useCallback(
    (token: string, name: string) => {
      const storage = browserStorage()
      if (storage) {
        tryStoreLoginToken(storage, token, name)
      }
      queryClient.clear()
      setCredential({ kind: 'loginToken', value: token })
      setOrgName(name)
    },
    [queryClient],
  )

  const signOut = useCallback(async () => {
    if (credential?.kind === 'loginToken') {
      await logout(credential.value).catch(() => undefined)
    }
    const storage = browserStorage()
    if (storage) {
      tryClearCredentials(storage)
    }
    queryClient.clear()
    setCredential(null)
    setOrgName(null)
  }, [credential, queryClient])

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
      signIn,
      signInWithLoginToken,
      signOut,
    }),
    [credential, orgName, signIn, signInWithLoginToken, signOut],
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
