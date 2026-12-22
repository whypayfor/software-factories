import { describe, expect, it } from 'vitest'
import {
  DEFAULT_SPLIT,
  SPLIT_STORAGE_KEY,
  clampSplit,
  handleSplitKey,
  readSplit,
  splitBounds,
  splitPercentages,
  writeSplit,
  type SplitStorage,
} from './split'

function memoryStorage(initial: Record<string, string> = {}): SplitStorage {
  const values = new Map(Object.entries(initial))
  return {
    getItem: (key) => values.get(key) ?? null,
    setItem: (key, value) => {
      values.set(key, value)
    },
  }
}

describe('split clamping', () => {
  it('keeps a wide container within both minimum widths', () => {
    expect(clampSplit(0.62, 1200)).toBe(0.62)
    expect(clampSplit(0.9, 1200)).toBeCloseTo(840 / 1200)
    expect(clampSplit(0.1, 1200)).toBeCloseTo(420 / 1200)
    expect(splitBounds(1200)).toEqual({ min: 0.35, max: 0.7 })
  })

  it('lets the panel keep 360px when both limits do not fit', () => {
    expect(clampSplit(0.62, 700)).toBeCloseTo(340 / 700)
    expect(clampSplit(0.1, 700)).toBeCloseTo(340 / 700)
    expect(clampSplit(0.9, 700)).toBeCloseTo(340 / 700)
    expect(clampSplit(0.62, 700) * 700).toBeCloseTo(340)
    expect(splitBounds(700)).toEqual({
      min: 340 / 700,
      max: 340 / 700,
    })
  })

  it('keeps the chat at 420px when the limits meet exactly', () => {
    expect(clampSplit(0.5, 780)).toBeCloseTo(420 / 780)
    expect(clampSplit(0.9, 780)).toBeCloseTo(420 / 780)
    expect(clampSplit(0.62, 780) * 780).toBeCloseTo(420)
  })

  it('rounds aria percentages from the clamped chat width', () => {
    expect(splitPercentages(0.62, 1024)).toEqual({
      now: 62,
      min: 41,
      max: 65,
    })
    expect(splitPercentages(0.62, 700)).toEqual({
      now: 49,
      min: 49,
      max: 49,
    })
  })
})

describe('split keyboard handling', () => {
  it('moves the divider by 2% with arrow keys', () => {
    expect(handleSplitKey(0.5, 'ArrowLeft', 1200)).toBeCloseTo(0.48)
    expect(handleSplitKey(0.5, 'ArrowRight', 1200)).toBeCloseTo(0.52)
  })

  it('clamps arrow keys and jumps to the limits', () => {
    expect(handleSplitKey(0.36, 'ArrowLeft', 1200)).toBeCloseTo(0.35)
    expect(handleSplitKey(0.69, 'ArrowRight', 1200)).toBeCloseTo(0.7)
    expect(handleSplitKey(0.5, 'Home', 1200)).toBeCloseTo(0.35)
    expect(handleSplitKey(0.5, 'End', 1200)).toBeCloseTo(0.7)
  })

  it('returns to the default on Enter and ignores other keys', () => {
    expect(handleSplitKey(0.5, 'Enter', 1200)).toBe(DEFAULT_SPLIT)
    expect(handleSplitKey(0.5, 'Tab', 1200)).toBeNull()
    expect(handleSplitKey(0.5, 'a', 1200)).toBeNull()
  })

  it('stays fixed when both limits do not fit', () => {
    expect(handleSplitKey(0.62, 'ArrowLeft', 700)).toBeCloseTo(340 / 700)
    expect(handleSplitKey(0.62, 'ArrowRight', 700)).toBeCloseTo(340 / 700)
    expect(handleSplitKey(0.1, 'Home', 700)).toBeCloseTo(340 / 700)
    expect(handleSplitKey(0.9, 'End', 700)).toBeCloseTo(340 / 700)
  })
})

describe('split storage', () => {
  it('defaults when the value is missing', () => {
    expect(readSplit(memoryStorage())).toBe(DEFAULT_SPLIT)
  })

  it('round trips a stored fraction', () => {
    const storage = memoryStorage()
    writeSplit(storage, 0.71)
    expect(storage.getItem(SPLIT_STORAGE_KEY)).toBe('0.71')
    expect(readSplit(storage)).toBe(0.71)
  })

  it('defaults for invalid stored values', () => {
    for (const raw of ['', 'abc', '0', '1', '-0.4', '1.4', 'NaN', 'Infinity']) {
      expect(readSplit(memoryStorage({ [SPLIT_STORAGE_KEY]: raw }))).toBe(
        DEFAULT_SPLIT,
      )
    }
  })

  it('defaults when reading storage throws', () => {
    const storage: SplitStorage = {
      getItem: () => {
        throw new Error('blocked')
      },
      setItem: () => undefined,
    }
    expect(readSplit(storage)).toBe(DEFAULT_SPLIT)
  })

  it('ignores storage write errors and invalid fractions', () => {
    const storage: SplitStorage = {
      getItem: () => null,
      setItem: () => {
        throw new Error('blocked')
      },
    }
    expect(() => writeSplit(storage, 0.7)).not.toThrow()
    const values = memoryStorage()
    writeSplit(values, 1.2)
    expect(values.getItem(SPLIT_STORAGE_KEY)).toBeNull()
  })
})
