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

const API_KEY_STORAGE = 'sf.apiKey'

interface AuthContextValue {
  apiKey: string | null
  signIn: (apiKey: string) => void
  signOut: () => void
}

const AuthContext = createContext<AuthContextValue | null>(null)

function readStoredKey(): string | null {
  try {
    return window.localStorage.getItem(API_KEY_STORAGE)
  } catch {
    return null
  }
}

export function AuthProvider({ children }: { children: ReactNode }) {
  const queryClient = useQueryClient()
  const [apiKey, setApiKey] = useState<string | null>(() => readStoredKey())

  const signIn = useCallback(
    (key: string) => {
      const trimmed = key.trim()
      queryClient.clear()
      try {
        window.localStorage.setItem(API_KEY_STORAGE, trimmed)
      } catch {
        // Storage can be unavailable in private modes; keep the key in memory.
      }
      setApiKey(trimmed)
    },
    [queryClient],
  )

  const signOut = useCallback(() => {
    try {
      window.localStorage.removeItem(API_KEY_STORAGE)
    } catch {
      // Ignore storage failures while signing out.
    }
    queryClient.clear()
    setApiKey(null)
  }, [queryClient])

  useEffect(() => {
    const handleUnauthorized = () => signOut()
    window.addEventListener('sf:unauthorized', handleUnauthorized)
    return () => window.removeEventListener('sf:unauthorized', handleUnauthorized)
  }, [signOut])

  const value = useMemo(
    () => ({ apiKey, signIn, signOut }),
    [apiKey, signIn, signOut],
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
