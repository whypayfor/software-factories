import { describe, expect, it } from 'vitest'
import {
  APPEARANCE_STORAGE_KEYS,
  DEFAULT_APPEARANCE,
  PRE_PAINT_SCRIPT,
  TONES,
  readAppearance,
  writeAppearance,
  type AppearanceStorage,
} from './appearance'

function memoryStorage(initial: Record<string, string> = {}): AppearanceStorage {
  const values = new Map(Object.entries(initial))
  return {
    getItem: (key) => values.get(key) ?? null,
    setItem: (key, value) => {
      values.set(key, value)
    },
    removeItem: (key) => {
      values.delete(key)
    },
  }
}

function runPrePaintScript(
  entries: Record<string, string> = {},
  throwOnRead = false,
): Record<string, string> {
  const root = { dataset: {} as Record<string, string> }
  const document = { documentElement: root }
  const window = {
    localStorage: {
      getItem: (key: string) => {
        if (throwOnRead) throw new Error('blocked')
        return entries[key] ?? null
      },
    },
  }
  const run = new Function('window', 'document', PRE_PAINT_SCRIPT)
  run(window, document)
  return root.dataset
}

describe('accent tones', () => {
  it('lists the six fixed tones in order', () => {
    expect(TONES.map((tone) => [tone.id, tone.accent, tone.foreground])).toEqual([
      ['oxblood', '#b3262b', '#fff4f1'],
      ['ember', '#ef6f2e', '#1d0d04'],
      ['amber', '#e2a336', '#1f1503'],
      ['moss', '#6fab78', '#07170a'],
      ['steel', '#6c9bd1', '#06121f'],
      ['bone', '#d6d3d2', '#1d1a18'],
    ])
  })

  it('defaults to Oxblood with system mode and medium dither', () => {
    expect(DEFAULT_APPEARANCE).toEqual({
      mode: 'system',
      tone: 'oxblood',
      dither: 'medium',
    })
  })
})

describe('appearance storage', () => {
  it('reads defaults from empty storage', () => {
    expect(readAppearance(memoryStorage())).toEqual(DEFAULT_APPEARANCE)
  })

  it('round trips stored preferences', () => {
    const storage = memoryStorage()
    const appearance = {
      mode: 'light' as const,
      tone: 'steel' as const,
      dither: 'bold' as const,
    }
    writeAppearance(storage, appearance)
    expect(storage.getItem(APPEARANCE_STORAGE_KEYS.mode)).toBe('light')
    expect(readAppearance(storage)).toEqual(appearance)
  })

  it('falls back per field when a stored value is invalid', () => {
    const storage = memoryStorage({
      [APPEARANCE_STORAGE_KEYS.mode]: 'sepia',
      [APPEARANCE_STORAGE_KEYS.tone]: 'moss',
      [APPEARANCE_STORAGE_KEYS.dither]: 'loud',
    })
    expect(readAppearance(storage)).toEqual({
      mode: 'system',
      tone: 'moss',
      dither: 'medium',
    })
  })
})

describe('pre-paint appearance script', () => {
  it('sets default data attributes before React mounts', () => {
    expect(runPrePaintScript()).toEqual({
      mode: 'system',
      tone: 'oxblood',
      dither: 'medium',
    })
  })

  it('applies stored preferences', () => {
    expect(
      runPrePaintScript({
        [APPEARANCE_STORAGE_KEYS.mode]: 'dark',
        [APPEARANCE_STORAGE_KEYS.tone]: 'ember',
        [APPEARANCE_STORAGE_KEYS.dither]: 'subtle',
      }),
    ).toEqual({ mode: 'dark', tone: 'ember', dither: 'subtle' })
  })

  it('ignores invalid stored values', () => {
    expect(
      runPrePaintScript({
        [APPEARANCE_STORAGE_KEYS.mode]: 'neon',
        [APPEARANCE_STORAGE_KEYS.tone]: 'plum',
        [APPEARANCE_STORAGE_KEYS.dither]: 'extreme',
      }),
    ).toEqual({
      mode: 'system',
      tone: 'oxblood',
      dither: 'medium',
    })
  })

  it('sets defaults when storage access throws', () => {
    expect(runPrePaintScript({}, true)).toEqual({
      mode: 'system',
      tone: 'oxblood',
      dither: 'medium',
    })
  })
})
