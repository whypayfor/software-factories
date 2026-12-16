import { describe, expect, it } from 'vitest'
import { ApiError } from '../api'
import { loginErrorMessage } from './loginErrors'

describe('loginErrorMessage', () => {
  it('maps invalid credentials to a generic message', () => {
    expect(
      loginErrorMessage(
        new ApiError(401, 'invalid_credentials', 'invalid credentials'),
      ),
    ).toBe('Wrong email or password.')
  })

  it('maps rate limiting to a retry message', () => {
    expect(
      loginErrorMessage(
        new ApiError(429, 'too_many_attempts', 'too many attempts'),
      ),
    ).toBe('Too many attempts. Try again in a few minutes.')
  })

  it('maps network failures to an unreachable server message', () => {
    expect(
      loginErrorMessage(new ApiError(0, 'network', 'Failed to fetch')),
    ).toBe('Could not reach the server.')
  })

  it('falls back to the error message for other errors', () => {
    expect(loginErrorMessage(new ApiError(400, 'org_required', 'pass org'))).toBe(
      'pass org',
    )
    expect(loginErrorMessage(new Error('boom'))).toBe('boom')
    expect(loginErrorMessage('boom')).toBe('Sign in failed.')
  })
})
