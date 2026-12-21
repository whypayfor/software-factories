import { describe, expect, it } from 'vitest'
import type { NodeCapacity, Whoami } from '../types'
import {
  canCreateJoinToken,
  canViewNodes,
  formatNodeCapacity,
  isDifferentVersion,
  joinNodeCommand,
  nodeLinkUrl,
  poolScopeLabel,
} from './nodes'

function whoami(
  permissions: string[],
  instanceAdmin = false,
): Whoami {
  return {
    principal: { kind: 'user', id: 'usr_1' },
    org: 'org_1',
    org_name: null,
    user: null,
    instance_admin: instanceAdmin,
    permissions,
  }
}

describe('node display helpers', () => {
  it('formats free capacity in vCPUs', () => {
    const capacity: NodeCapacity = {
      vcpus_total: 64,
      vcpus_free: 12,
      memory_mib_total: 65536,
      memory_mib_free: 32768,
      disk_gib_total: 2000,
      disk_gib_free: 1500,
    }
    expect(formatNodeCapacity(capacity)).toBe('12 of 64 vCPUs free')
  })

  it('marks differing versions and ignores build metadata', () => {
    expect(isDifferentVersion('0.0.0+abc1234', '0.0.0')).toBe(false)
    expect(isDifferentVersion('0.1.0+abc1234', '0.0.0')).toBe(true)
    expect(isDifferentVersion('1.0.0', '2.0.0')).toBe(true)
  })

  it('labels pool scope', () => {
    expect(poolScopeLabel({ instance: true })).toBe('Instance pool')
    expect(poolScopeLabel({ instance: false })).toBe('Organisation pool')
  })
})

describe('join node command', () => {
  it('uses ws for http origins and wss for https origins', () => {
    expect(nodeLinkUrl('http://127.0.0.1:8080')).toBe(
      'ws://127.0.0.1:8080/v1/node/connect',
    )
    expect(nodeLinkUrl('https://factories.example.com')).toBe(
      'wss://factories.example.com/v1/node/connect',
    )
  })

  it('includes the token and browser server url in the quickstart command', () => {
    const command = joinNodeCommand(
      'abc123',
      'http://127.0.0.1:8080',
    )
    expect(command).toContain('export SF_JOIN_TOKEN="abc123"')
    expect(command).toContain('--url ws://127.0.0.1:8080/v1/node/connect')
    expect(command).toContain('--join-token "$SF_JOIN_TOKEN"')
    expect(command).toContain('--state-dir /tmp/sf-node')
    expect(command).toContain('--kernel .sf/guest/vmlinux')
    expect(command).toContain('--rootfs .sf/guest/rootfs.ext4')
    expect(command).toContain('--agent-image .sf/guest/agent.ext4')
  })
})

describe('node permissions', () => {
  it('lets pools.view see nodes and only managers add nodes', () => {
    const member = whoami(['pools.view'])
    expect(canViewNodes(member)).toBe(true)
    expect(canCreateJoinToken(member, { instance: false })).toBe(false)
    expect(canCreateJoinToken(member, { instance: true })).toBe(false)

    const owner = whoami(['pools.view', 'pools.manage'])
    expect(canViewNodes(owner)).toBe(true)
    expect(canCreateJoinToken(owner, { instance: false })).toBe(true)
    expect(canCreateJoinToken(owner, { instance: true })).toBe(false)
  })

  it('lets an instance admin add nodes to any pool', () => {
    const admin = whoami([], true)
    expect(canViewNodes(admin)).toBe(true)
    expect(canCreateJoinToken(admin, { instance: false })).toBe(true)
    expect(canCreateJoinToken(admin, { instance: true })).toBe(true)
    expect(canViewNodes(whoami([]))).toBe(false)
  })
})
