import { describe, expect, it } from 'vitest'
import { computerStateLabel } from './format'

describe('computer state label', () => {
  it('labels crashed as Restarting and keeps other states', () => {
    expect(computerStateLabel('crashed')).toBe('Restarting')
    expect(computerStateLabel('failed')).toBe('failed')
    expect(computerStateLabel('running')).toBe('running')
  })
})
