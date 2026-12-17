import type { NodeCapacity, NodePool, Whoami } from '../types'
import { SETTINGS_PERMISSIONS, hasPermission } from './settings'

/** Formats a node's compact capacity read-out. */
export function formatNodeCapacity(capacity: NodeCapacity): string {
  return `${capacity.vcpus_free} of ${capacity.vcpus_total} vCPUs free`
}

/** Returns whether a node's agent version differs from the server's. */
export function isDifferentVersion(
  agentVersion: string,
  serverVersion: string,
): boolean {
  const normalize = (value: string) => value.split('+')[0]?.trim() ?? ''
  return normalize(agentVersion) !== normalize(serverVersion)
}

/** Builds the node WebSocket URL from the browser's origin. */
export function nodeLinkUrl(origin: string): string {
  const url = new URL(origin)
  url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:'
  url.pathname = '/v1/node/connect'
  url.search = ''
  url.hash = ''
  return url.toString()
}

/** Builds the command to run a new node with a one-time join token. */
export function joinNodeCommand(token: string, origin: string): string {
  const url = nodeLinkUrl(origin)
  return [
    'nix develop',
    'export PATH="$PWD/target/debug:$PATH"',
    `export SF_JOIN_TOKEN="${token}"`,
    'sf-node \\',
    `  --url ${url} \\`,
    '  --join-token "$SF_JOIN_TOKEN" \\',
    '  --state-dir /tmp/sf-node \\',
    '  --kernel .sf/guest/vmlinux \\',
    '  --rootfs .sf/guest/rootfs.ext4 \\',
    '  --agent-image .sf/guest/agent.ext4',
  ].join('\n')
}

/** Returns whether the caller may list pools and nodes. */
export function canViewNodes(whoami: Whoami | null | undefined): boolean {
  if (!whoami) return false
  return (
    whoami.instance_admin ||
    hasPermission(whoami, SETTINGS_PERMISSIONS.poolsView)
  )
}

/** Returns whether the caller may issue a join token for this pool. */
export function canCreateJoinToken(
  whoami: Whoami | null | undefined,
  pool: Pick<NodePool, 'instance'>,
): boolean {
  if (!whoami) return false
  if (pool.instance) return whoami.instance_admin
  return (
    whoami.instance_admin ||
    hasPermission(whoami, SETTINGS_PERMISSIONS.poolsManage)
  )
}

/** Describes whether a pool belongs to the instance or the caller's org. */
export function poolScopeLabel(pool: Pick<NodePool, 'instance'>): string {
  return pool.instance ? 'Instance pool' : 'Organisation pool'
}
