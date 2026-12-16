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
        try {
          storeApiKey(storage, trimmed)
        } catch {
          // Storage can be unavailable in private modes; keep the key in memory.
        }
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
        try {
          storeLoginToken(storage, token, name)
        } catch {
          // Storage can be unavailable in private modes; keep the token in memory.
        }
      }
      queryClient.clear()
      setCredential({ kind: 'loginToken', value: token })
      setOrgName(name)
    },
    [queryClient],
  )

  const signOut = useCallback(async () => {
    if (credential?.kind === 'loginToken') {
      try {
        await logout(credential.value)
      } catch {
        // Signing out must still clear local credentials if revocation fails.
      }
    }
    const storage = browserStorage()
    if (storage) {
      try {
        clearCredentials(storage)
      } catch {
        // Ignore storage failures while signing out.
      }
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
