import { describe, expect, it } from 'vitest'
import type { ComputerResponse, ComputerState } from '../types'
import {
  COMPUTER_GONE_DETAIL,
  COMPUTER_GONE_TITLE,
  resolveComputerAvailability,
} from './computerState'

function computer(state: ComputerState, reason?: string): ComputerResponse {
  return {
    id: 'cmp_1',
    project_id: 'prj_1',
    name: null,
    state,
    reason,
    persistent: false,
    resources: { vcpus: 1, memory_mib: 512, disk_gib: 1 },
    image: null,
    image_digest: null,
    egress: { default: 'deny', allow_hosts: [], deny_hosts: [] },
    ttl_secs: 3600,
    node_id: null,
    node_online: null,
    created_at: '2026-01-01T00:00:00Z',
    started_at: null,
    suspended_at: null,
    active_compute_ms: 0,
    suspended_ms: 0,
  }
}

describe('computer availability', () => {
  it('treats a chat without a computer as gone', () => {
    const result = resolveComputerAvailability({
      computerId: null,
      isPending: false,
      error: null,
      computer: null,
    })
    expect(result).toEqual({
      kind: 'gone',
      cause: 'missing',
      title: COMPUTER_GONE_TITLE,
      detail: COMPUTER_GONE_DETAIL,
    })
  })

  it('treats a missing computer response as gone instead of an error', () => {
    const result = resolveComputerAvailability({
      computerId: 'cmp_1',
      isPending: false,
      error: { status: 404, message: 'not found' },
      computer: null,
    })
    expect(result.kind).toBe('gone')
    if (result.kind === 'gone') expect(result.cause).toBe('missing')
  })

  it('treats a destroyed computer as gone', () => {
    const result = resolveComputerAvailability({
      computerId: 'cmp_1',
      isPending: false,
      error: null,
      computer: computer('destroyed'),
    })
    expect(result).toEqual({
      kind: 'gone',
      cause: 'destroyed',
      title: COMPUTER_GONE_TITLE,
      detail: COMPUTER_GONE_DETAIL,
    })
  })

  it('offers a Start button for a stopped computer', () => {
    const result = resolveComputerAvailability({
      computerId: 'cmp_1',
      isPending: false,
      error: null,
      computer: computer('stopped'),
    })
    expect(result.kind).toBe('stopped')
    if (result.kind === 'stopped') {
      expect(result.title).toBe("This chat's computer is stopped")
      expect(result.canStart).toBe(true)
    }
  })

  it('reports other non-running states with their reason', () => {
    const result = resolveComputerAvailability({
      computerId: 'cmp_1',
      isPending: false,
      error: null,
      computer: computer('failed', 'boot failed'),
    })
    expect(result.kind).toBe('not-running')
    if (result.kind === 'not-running') {
      expect(result.detail).toBe('failed: boot failed')
      expect(result.canStart).toBe(true)
    }
  })

  it('labels a crashed computer as restarting and does not offer Start', () => {
    const result = resolveComputerAvailability({
      computerId: 'cmp_1',
      isPending: false,
      error: null,
      computer: computer('crashed', 'firecracker exited unexpectedly'),
    })
    expect(result.kind).toBe('not-running')
    if (result.kind === 'not-running') {
      expect(result.detail).toBe(
        'Restarting: firecracker exited unexpectedly',
      )
      expect(result.canStart).toBe(false)
    }
  })

  it('returns running and error states', () => {
    expect(
      resolveComputerAvailability({
        computerId: 'cmp_1',
        isPending: false,
        error: null,
        computer: computer('running'),
      }).kind,
    ).toBe('running')
    expect(
      resolveComputerAvailability({
        computerId: 'cmp_1',
        isPending: true,
        error: null,
        computer: null,
      }).kind,
    ).toBe('checking')
    const failure = resolveComputerAvailability({
      computerId: 'cmp_1',
      isPending: false,
      error: new Error('network down'),
      computer: null,
    })
    expect(failure).toEqual({ kind: 'error', message: 'network down' })
  })
})
