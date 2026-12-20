import { describe, expect, it } from 'vitest'
import {
  computerStateLabel,
  sessionDisplayStatusLabel,
  sessionStatusLabel,
} from './format'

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
