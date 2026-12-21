import { describe, expect, it } from 'vitest'
import { ApiError } from '../api'
import {
  formatMemoryDate,
  memoryCounterText,
  memoryDateText,
  memoryDisabledMessage,
  memoryErrorMessage,
  memorySourceLabel,
} from './memories'

describe('memory error sentences', () => {
  it('maps every memory error code to its sentence', () => {
    expect(
      memoryErrorMessage(new ApiError(409, 'memory_duplicate', 'memory already exists')),
    ).toBe('That is already saved.')
    expect(
      memoryErrorMessage(
        new ApiError(409, 'memory_limit_reached', 'memory limit reached'),
      ),
    ).toBe('You have reached the limit. Delete some first.')
    expect(
      memoryErrorMessage(
        new ApiError(400, 'memory_looks_like_secret', 'memory looks like a secret'),
      ),
    ).toBe('That looks like a password or token, so it was not saved.')
    expect(
      memoryErrorMessage(
        new ApiError(409, 'memories_disabled', 'memories are disabled'),
      ),
    ).toBe('Memories are turned off.')
    expect(
      memoryErrorMessage(
        new ApiError(
          400,
          'bad_request',
          'memory text must be between 1 and 2000 characters',
        ),
      ),
    ).toBe('Keep it under 2,000 characters.')
  })

  it('falls back to the error message for other failures', () => {
    expect(
      memoryErrorMessage(new ApiError(500, 'internal', 'database unavailable')),
    ).toBe('database unavailable')
    expect(memoryErrorMessage(new Error('network down'))).toBe('network down')
    expect(memoryErrorMessage(null, 'Could not save the memory.')).toBe(
      'Could not save the memory.',
    )
  })
})

describe('memory row labels', () => {
  const author = { id: 'usr_1', name: 'Owner' }

  it('labels manual and session-sourced personal memories', () => {
    expect(
      memorySourceLabel(
        { source_session_id: null, author },
        'personal',
      ),
    ).toBe('Added by you')
    expect(
      memorySourceLabel(
        { source_session_id: 'ses_1', author },
        'personal',
      ),
    ).toBe('Saved in a chat')
  })

  it('shows the author for organisation memories', () => {
    expect(
      memorySourceLabel(
        { source_session_id: null, author },
        'organisation',
      ),
    ).toBe('Added by Owner')
    expect(
      memorySourceLabel(
        { source_session_id: 'ses_1', author },
        'organisation',
      ),
    ).toBe('Saved in a chat')
    expect(
      memorySourceLabel(
        { source_session_id: null, author: null },
        'organisation',
      ),
    ).toBe('Added by an agent')
  })
})

describe('memory date text', () => {
  const created = new Date(2026, 0, 15, 12, 0, 0).toISOString()
  const edited = new Date(2026, 0, 16, 12, 0, 0).toISOString()

  it('formats dates as short month, day and year', () => {
    expect(formatMemoryDate(created)).toBe('Jan 15, 2026')
    expect(formatMemoryDate('not a date')).toBe('not a date')
  })

  it('adds the edited date only when the memory changed', () => {
    expect(memoryDateText({ created_at: created, updated_at: created })).toBe(
      'Jan 15, 2026',
    )
    expect(memoryDateText({ created_at: created, updated_at: edited })).toBe(
      'Jan 15, 2026 · edited Jan 16, 2026',
    )
  })

  it('names the right switch in the disabled message', () => {
    expect(
      memoryDisabledMessage({
        instance_enabled: false,
        organisation_enabled: true,
        enabled: false,
      }),
    ).toBe('Memories are turned off for this installation.')
    expect(
      memoryDisabledMessage({
        instance_enabled: true,
        organisation_enabled: false,
        enabled: false,
      }),
    ).toBe('Memories are turned off for this organisation.')
  })

  it('shows the character counter only past 1,800 characters', () => {
    expect(memoryCounterText(1800)).toBeNull()
    expect(memoryCounterText(1801)).toBe('1801 / 2,000')
  })
})
