import { describe, expect, it } from 'vitest'
import {
  computerStateLabel,
  formatDuration,
  sessionDisplayStatusLabel,
  sessionStatusLabel,
} from './format'

describe('duration formatting', () => {
  it('formats seconds, minutes, hours and days compactly', () => {
    expect(formatDuration(0)).toBe('0 s')
    expect(formatDuration(45_000)).toBe('45 s')
    expect(formatDuration(12 * 60_000)).toBe('12 min')
    expect(formatDuration((2 * 60 + 14) * 60_000)).toBe('2 h 14 min')
    expect(formatDuration((3 * 24 + 4) * 60 * 60_000)).toBe('3 d 4 h')
  })

  it('renders a missing duration as Not recorded', () => {
    expect(formatDuration(null)).toBe('Not recorded')
  })
})

describe('computer state label', () => {
  it('labels crashed as Restarting, suspended as Suspended and keeps other states', () => {
    expect(computerStateLabel('crashed')).toBe('Restarting')
    expect(computerStateLabel('suspended')).toBe('Suspended')
    expect(computerStateLabel('failed')).toBe('failed')
    expect(computerStateLabel('running')).toBe('running')
  })
})

describe('session display status label', () => {
  it('shows Resuming computer while a prompt waits for resume', () => {
    expect(sessionDisplayStatusLabel('idle', true)).toBe('Resuming computer')
    expect(sessionDisplayStatusLabel('running', true)).toBe(
      'Resuming computer',
    )
  })

  it('keeps the normal session status label otherwise', () => {
    expect(sessionDisplayStatusLabel('idle', false)).toBe(
      sessionStatusLabel('idle'),
    )
    expect(sessionDisplayStatusLabel('awaiting_approval', false)).toBe(
      'awaiting approval',
    )
  })
})
