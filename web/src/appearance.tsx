import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from 'react'
import {
  applyAppearance,
  DEFAULT_APPEARANCE,
  readAppearance,
  writeAppearance,
  type Appearance,
  type AppearanceMode,
  type AppearanceStorage,
  type DitherLevel,
  type ToneId,
} from './lib/appearance'

interface AppearanceContextValue {
  appearance: Appearance
  setMode: (mode: AppearanceMode) => void
  setTone: (tone: ToneId) => void
  setDither: (dither: DitherLevel) => void
}

const AppearanceContext = createContext<AppearanceContextValue | null>(null)

function browserStorage(): AppearanceStorage | null {
  try {
    return window.localStorage
  } catch {
    return null
  }
}

/** Provides and persists the appearance preferences. */
export function AppearanceProvider({ children }: { children: ReactNode }) {
  const [appearance, setAppearance] = useState<Appearance>(() => {
    const storage = browserStorage()
    return storage ? readAppearance(storage) : DEFAULT_APPEARANCE
  })

  useEffect(() => {
    applyAppearance(document.documentElement, appearance)
    const storage = browserStorage()
    if (storage) {
      try {
        writeAppearance(storage, appearance)
      } catch {
        return
      }
    }
  }, [appearance])

  const update = useCallback((patch: Partial<Appearance>) => {
    setAppearance((previous) => ({ ...previous, ...patch }))
  }, [])

  const value = useMemo(
    () => ({
      appearance,
      setMode: (mode: AppearanceMode) => update({ mode }),
      setTone: (tone: ToneId) => update({ tone }),
      setDither: (dither: DitherLevel) => update({ dither }),
    }),
    [appearance, update],
  )

  return (
    <AppearanceContext.Provider value={value}>
      {children}
    </AppearanceContext.Provider>
  )
}

/** Returns the current appearance preferences and their setters. */
export function useAppearance(): AppearanceContextValue {
  const context = useContext(AppearanceContext)
  if (!context) {
    throw new Error('useAppearance must be used within AppearanceProvider')
  }
  return context
}
