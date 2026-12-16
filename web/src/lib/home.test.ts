import { describe, expect, it } from 'vitest'
import { BIG_REQUEST_LENGTH, looksBigRequest } from './home'

describe('looksBigRequest', () => {
  it('is false for a short single-service request', () => {
    expect(looksBigRequest('Fix the flaky retry test')).toBe(false)
    expect(looksBigRequest('Say hello')).toBe(false)
    expect(looksBigRequest('')).toBe(false)
  })

  it('is true when the request is over 400 characters', () => {
    expect(looksBigRequest('a'.repeat(BIG_REQUEST_LENGTH))).toBe(false)
    expect(looksBigRequest('a'.repeat(BIG_REQUEST_LENGTH + 1))).toBe(true)
  })

  it('is true when the request names several services', () => {
    expect(
      looksBigRequest(
        'Migrate billing from v1 to v2 across api, web and worker',
      ),
    ).toBe(true)
    expect(
      looksBigRequest('Update the clients across api, web, and mobile'),
    ).toBe(true)
  })

  it('is true when the request names several repositories', () => {
    expect(
      looksBigRequest('Change the deploy config in acme/api and acme/worker'),
    ).toBe(true)
  })

  it('ignores a single repository or a two-item list', () => {
    expect(looksBigRequest('Fix the build in acme/api')).toBe(false)
    expect(looksBigRequest('Update api and web')).toBe(false)
  })
})
