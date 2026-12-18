import { describe, expect, it } from 'vitest'
import {
  appendEnvRow,
  buildCreateComputerRequest,
  computerErrorField,
  computerStateDot,
  editEnvRow,
  emptyComputerForm,
  formatComputerLifetime,
  formatLifetimeRemaining,
  removeEnvRow,
  validateComputerForm,
  type ComputerFormValues,
} from './computers'

function form(patch: Partial<ComputerFormValues> = {}): ComputerFormValues {
  return { ...emptyComputerForm(), ...patch }
}

describe('lifetime formatting', () => {
  const created = '2026-01-01T00:00:00Z'

  it('formats remaining hours, minutes and seconds', () => {
    const now = Date.parse(created)
    expect(formatLifetimeRemaining(7200, created, now)).toBe('2h')
    expect(formatLifetimeRemaining(5400, created, now)).toBe('1h 30m')
    expect(formatLifetimeRemaining(120, created, now)).toBe('2m')
    expect(formatLifetimeRemaining(45, created, now)).toBe('45s')
  })

  it('reports expired when the lifetime has passed', () => {
    const now = Date.parse(created) + 7200 * 1000
    expect(formatLifetimeRemaining(7200, created, now)).toBe('expired')
  })

  it('shows persistent computers as persistent', () => {
    expect(
      formatComputerLifetime(
        { persistent: true, ttl_secs: null, created_at: created },
        Date.parse(created),
      ),
    ).toBe('Persistent')
    expect(
      formatComputerLifetime(
        { persistent: false, ttl_secs: 7200, created_at: created },
        Date.parse(created),
      ),
    ).toBe('2h left')
  })
})

describe('computer status dot', () => {
  it('uses a dense dot while running and a sparse dot when stopped', () => {
    expect(computerStateDot('running')).toBe(1)
    expect(computerStateDot('stopped')).toBe(0.25)
    expect(computerStateDot('running')).toBeGreaterThan(
      computerStateDot('stopped'),
    )
    expect(computerStateDot('pending')).toBeGreaterThan(
      computerStateDot('paused'),
    )
    expect(computerStateDot('crashed')).toBe(0.65)
    expect(computerStateDot('unknown')).toBe(0.25)
  })
})

describe('environment row editing', () => {
  it('appends, edits and removes rows without mutating the original', () => {
    const rows = appendEnvRow([], 'row-1')
    expect(rows).toEqual([{ id: 'row-1', key: '', value: '' }])
    const keyed = editEnvRow(rows, 'row-1', 'key', 'API_KEY')
    const valued = editEnvRow(keyed, 'row-1', 'value', 'secret')
    expect(valued).toEqual([{ id: 'row-1', key: 'API_KEY', value: 'secret' }])
    expect(rows).toEqual([{ id: 'row-1', key: '', value: '' }])
    expect(removeEnvRow(valued, 'row-1')).toEqual([])
  })
})

describe('computer form validation', () => {
  it('accepts defaults with no values', () => {
    expect(validateComputerForm(form())).toEqual({})
    expect(buildCreateComputerRequest(form())).toEqual({
      persistent: false,
      egress: { default: 'deny', allow_hosts: [], deny_hosts: [] },
    })
  })

  it('validates resources, lifetime and image like the server', () => {
    const errors = validateComputerForm(
      form({
        image: 'ghcr.io/acme/dev@sha256:abc',
        vcpus: '0',
        memoryMib: '64',
        diskGib: '2000',
        ttlSecs: '59',
      }),
    )
    expect(errors.image).toBe(
      'image digest must be sha256 followed by 64 hex characters',
    )
    expect(errors.vcpus).toBe('vcpus must be between 1 and 64')
    expect(errors.memory_mib).toBe('memory_mib must be between 128 and 262144')
    expect(errors.disk_gib).toBe('disk_gib must be between 1 and 1024')
    expect(errors.ttl_secs).toBe('ttl_secs must be between 60 and 43200')

    expect(
      validateComputerForm(
        form({
          image: 'ghcr.io/acme/dev:1.2',
          vcpus: '4',
          memoryMib: '4096',
          diskGib: '20',
          ttlSecs: '7200',
        }),
      ),
    ).toEqual({})
    expect(validateComputerForm(form({ image: 'https://bad/image' })).image).toBe(
      'invalid image reference: https://bad/image',
    )
    expect(
      validateComputerForm(form({ image: 'localhost:5000/acme/dev:latest' })),
    ).toEqual({})
  })

  it('validates environment variable names, duplicates and total size', () => {
    const errors = validateComputerForm(
      form({
        env: [
          { id: 'a', key: '1BAD', value: 'x' },
          { id: 'b', key: 'SF_SECRET', value: 'x' },
          { id: 'c', key: 'GOOD', value: '1' },
          { id: 'd', key: 'GOOD', value: '2' },
        ],
      }),
    )
    expect(errors.envRows).toEqual({
      a: 'invalid environment variable name: 1BAD',
      b: 'environment variable names may not start with SF_: SF_SECRET',
      d: 'duplicate environment variable: GOOD',
    })
    const tooBig = validateComputerForm(
      form({ env: [{ id: 'a', key: 'BIG', value: 'x'.repeat(32 * 1024) }] }),
    )
    expect(tooBig.env).toBe('env exceeds 32768 bytes')
  })

  it('validates egress host lists', () => {
    expect(
      validateComputerForm(form({ allowHosts: 'example.com\n*.github.com' })),
    ).toEqual({})
    expect(validateComputerForm(form({ allowHosts: 'http://example.com' })))
      .toMatchObject({
        allow_hosts: 'invalid host in allow_hosts: http://example.com',
      })
    expect(validateComputerForm(form({ denyHosts: '10.0.0.1' })).deny_hosts).toBe(
      'invalid host in deny_hosts: 10.0.0.1',
    )
    expect(validateComputerForm(form({ allowHosts: '*.' })).allow_hosts).toBe(
      'invalid host in allow_hosts: *.',
    )
  })

  it('builds a request with a custom lifetime and environment', () => {
    const request = buildCreateComputerRequest(
      form({
        name: ' dev ',
        image: 'ghcr.io/acme/dev:1.2',
        vcpus: '4',
        memoryMib: '4096',
        diskGib: '20',
        ttlSecs: '7200',
        env: [
          { id: 'a', key: 'E2E_GREETING', value: 'hello' },
          { id: 'b', key: '', value: '' },
        ],
        egressDefault: 'allow',
        allowHosts: 'example.com, *.github.com',
        denyHosts: 'evil.example',
      }),
    )
    expect(request).toEqual({
      name: 'dev',
      image: 'ghcr.io/acme/dev:1.2',
      resources: { vcpus: 4, memory_mib: 4096, disk_gib: 20 },
      persistent: false,
      ttl_secs: 7200,
      env: { E2E_GREETING: 'hello' },
      egress: {
        default: 'allow',
        allow_hosts: ['example.com', '*.github.com'],
        deny_hosts: ['evil.example'],
      },
    })
  })

  it('maps server error messages to their fields', () => {
    expect(computerErrorField('invalid image reference: x')).toBe('image')
    expect(computerErrorField('vcpus must be between 1 and 64')).toBe('vcpus')
    expect(computerErrorField('memory_mib must be between 128 and 262144')).toBe(
      'memory_mib',
    )
    expect(computerErrorField('disk_gib must be between 1 and 1024')).toBe(
      'disk_gib',
    )
    expect(computerErrorField('ttl_secs must be between 60 and 43200')).toBe(
      'ttl_secs',
    )
    expect(computerErrorField('invalid host in allow_hosts: x')).toBe(
      'allow_hosts',
    )
    expect(computerErrorField('env must have at most 64 entries')).toBe('env')
    expect(computerErrorField('no pool available for org')).toBe('form')
  })
})
