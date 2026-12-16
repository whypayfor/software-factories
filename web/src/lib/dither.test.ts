import { describe, expect, it } from 'vitest'
import {
  avatarDensity,
  avatarGrid,
  bayerThreshold,
  dotGrid,
  progressDensity,
  progressPixels,
} from './dither'

describe('Bayer threshold', () => {
  it('returns the 8x8 ordered thresholds', () => {
    expect(bayerThreshold(0, 0)).toBe(0.5 / 64)
    expect(bayerThreshold(1, 0)).toBe(32.5 / 64)
    expect(bayerThreshold(0, 1)).toBe(48.5 / 64)
    expect(bayerThreshold(7, 7)).toBe(21.5 / 64)
  })

  it('repeats every eight pixels', () => {
    expect(bayerThreshold(8, 8)).toBe(bayerThreshold(0, 0))
    expect(bayerThreshold(13, 10)).toBe(bayerThreshold(5, 2))
  })
})

describe('progress bar edge', () => {
  it('is solid before the leading edge and empty after it', () => {
    expect(progressDensity(0, 0.5)).toBe(1)
    expect(progressDensity(0.3, 0.5)).toBe(1)
    expect(progressDensity(0.5, 0.5)).toBe(0)
    expect(progressDensity(0.7, 0.5)).toBe(0)
    expect(progressDensity(0.49, 0.5)).toBeCloseTo(0.2917, 3)
  })

  it('fades the last 18 percent before the edge', () => {
    const samples = [0.33, 0.38, 0.43, 0.48].map((u) =>
      progressDensity(u, 0.5),
    )
    for (let index = 1; index < samples.length; index += 1) {
      expect(samples[index]!).toBeLessThan(samples[index - 1]!)
    }
    expect(progressDensity(0.99, 1)).toBeCloseTo(0.2917, 3)
    expect(progressDensity(0, 0)).toBe(0)
  })

  it('dithers only up to the progress edge', () => {
    const pixels = progressPixels(100, 2, 0.5)
    for (const row of pixels) {
      expect(row.slice(0, 32).every(Boolean)).toBe(true)
      expect(row.slice(50).every((filled) => !filled)).toBe(true)
      expect(row.slice(32, 50).some(Boolean)).toBe(true)
      expect(row.slice(32, 50).some((filled) => !filled)).toBe(true)
    }
  })
})

describe('avatar generation', () => {
  it('is deterministic for the same seed', () => {
    expect(avatarGrid('api-agent')).toEqual(avatarGrid('api-agent'))
    expect(avatarGrid('api-agent')).not.toEqual(avatarGrid('db-agent'))
  })

  it('is symmetric across the vertical axis', () => {
    const density = avatarDensity('api-agent')
    const grid = avatarGrid('api-agent')
    for (let y = 0; y < 8; y += 1) {
      for (let x = 0; x < 4; x += 1) {
        expect(density[y]![x]).toBe(density[y]![7 - x])
        expect(grid[y]![x]).toBe(grid[y]![7 - x])
      }
    }
  })

  it('matches a known pattern for a seed', () => {
    expect(avatarGrid('api-agent').map((row) => row.map(Number).join(''))).toEqual([
      '10111101',
      '01011010',
      '11111111',
      '01011010',
      '11111111',
      '01111110',
      '10111101',
      '00011000',
    ])
  })
})

describe('status dot', () => {
  it('draws nothing at zero and everything at one', () => {
    expect(dotGrid(0).flat().some(Boolean)).toBe(false)
    expect(dotGrid(1).flat().every(Boolean)).toBe(true)
    expect(dotGrid(0.5).flat().some(Boolean)).toBe(true)
    expect(dotGrid(0.5).flat().some((filled) => !filled)).toBe(true)
  })
})
