import { describe, expect, it } from 'vitest'
import { formatCost, parseDollarsToMicros } from './money'

describe('parseDollarsToMicros', () => {
  it('converts whole and fractional dollar amounts to micros', () => {
    expect(parseDollarsToMicros('0')).toBe(0)
    expect(parseDollarsToMicros('1')).toBe(1_000_000)
    expect(parseDollarsToMicros('1.5')).toBe(1_500_000)
    expect(parseDollarsToMicros('0.01')).toBe(10_000)
    expect(parseDollarsToMicros(' 2.345678 ')).toBe(2_345_678)
    expect(parseDollarsToMicros('.25')).toBe(250_000)
  })

  it('returns null for blank input', () => {
    expect(parseDollarsToMicros('')).toBeNull()
    expect(parseDollarsToMicros('   ')).toBeNull()
  })

  it('rejects malformed, negative and over-precise amounts', () => {
    expect(() => parseDollarsToMicros('abc')).toThrow()
    expect(() => parseDollarsToMicros('-1')).toThrow()
    expect(() => parseDollarsToMicros('1,000')).toThrow()
    expect(() => parseDollarsToMicros('0.0000001')).toThrow()
  })
})

describe('formatCost', () => {
  it('formats micros as dollars with at least two decimals', () => {
    expect(formatCost(0)).toBe('$0.00')
    expect(formatCost(10_000)).toBe('$0.01')
    expect(formatCost(1_234_567)).toBe('$1.234567')
  })
})
