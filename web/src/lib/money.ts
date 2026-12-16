const MICROS_PER_DOLLAR = 1_000_000

/**
 * Parses a dollar amount into micro-dollars without floating point rounding.
 * Returns null for blank input and throws for malformed or oversized amounts.
 */
export function parseDollarsToMicros(input: string): number | null {
  const trimmed = input.trim()
  if (trimmed === '') return null

  const match = /^(?:(\d+)(?:\.(\d{1,6}))?|\.(\d{1,6}))$/.exec(trimmed)
  if (!match) {
    throw new Error('enter dollars with at most 6 decimal places')
  }

  const wholeText = match[1] ?? '0'
  const fractionText = (match[2] ?? match[3] ?? '').padEnd(6, '0')
  const whole = Number(wholeText)
  const fraction = Number(fractionText)
  const micros = whole * MICROS_PER_DOLLAR + fraction

  if (!Number.isSafeInteger(whole) || !Number.isSafeInteger(micros)) {
    throw new Error('amount is too large')
  }
  return micros
}

export function formatCost(micros: number): string {
  const sign = micros < 0 ? '-' : ''
  const absolute = Math.abs(micros)
  const whole = Math.floor(absolute / MICROS_PER_DOLLAR)
  const fraction = String(absolute % MICROS_PER_DOLLAR)
    .padStart(6, '0')
    .replace(/0+$/, '')
    .padEnd(2, '0')
  return `${sign}$${whole}.${fraction}`
}
