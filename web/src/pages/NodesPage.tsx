import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
import { createJoinToken, listNodes } from '../api'
import { useAuth } from '../auth'
import { Dither } from '../components/Dither'
import { CopyButton } from '../components/people/peopleUi'
import { Badge } from '../components/ui/badge'
import { Button } from '../components/ui/button'
import { Card, CardContent } from '../components/ui/card'
import { Input } from '../components/ui/input'
import { useWhoami } from '../hooks/useWhoami'
import { instanceOrigin } from '../lib/desktop'
import { formatDateTime, formatRelativeTime } from '../lib/format'
import {
  canCreateJoinToken,
  canViewNodes,
  formatNodeCapacity,
  isDifferentVersion,
  joinNodeCommand,
  poolScopeLabel,
} from '../lib/nodes'
import type { CreatedJoinToken, NodePool, NodeRecord } from '../types'

function apiMessage(error: unknown, fallback: string): string {
  return error instanceof Error && error.message ? error.message : fallback
}

function nodeDisplayName(node: NodeRecord): string {
  return node.name || node.id
}

function nodeStatus(node: NodeRecord): string {
  return node.online ? 'online' : 'offline'
}

function labelsText(labels: Record<string, string>): string {
  return Object.entries(labels)
    .sort(([left], [right]) => left.localeCompare(right))
    .map(([key, value]) => `${key}=${value}`)
    .join(' ')
}

function NodeStatus({ node }: { node: NodeRecord }) {
  return (
    <span className="inline-flex items-center gap-1.5">
      <Dither
        kind="dot"
        value={node.online ? 0.9 : 0.15}
        className="size-2.5 shrink-0"
      />
      <span className="font-mono text-[11px]">{nodeStatus(node)}</span>
    </span>
  )
}

function NodeVersion({
  node,
  serverVersion,
}: {
  node: NodeRecord
  serverVersion: string
}) {
  const different = isDifferentVersion(node.agent_version, serverVersion)
  return (
    <span className="flex flex-wrap items-center gap-1.5">
      <span className="font-mono text-[11px] break-all">
        {node.agent_version}
      </span>
      {different ? (
        <Badge variant="warning">different version</Badge>
      ) : null}
    </span>
  )
}

function NodeDetails({ node }: { node: NodeRecord }) {
  const labels = labelsText(node.labels)
  return (
    <div className="space-y-0.5">
      <div className="break-words text-[13px] font-medium">
        {nodeDisplayName(node)}
      </div>
      {nodeDisplayName(node) !== node.id ? (
        <div className="font-mono text-[10px] break-all text-mut">
          {node.id}
        </div>
      ) : null}
      <div className="font-mono text-[10px] text-mut">
        {node.capabilities.backend} · {node.capabilities.arch}
        {labels ? ` · ${labels}` : ''}
      </div>
    </div>
  )
}

function JoinTokenPanel({
  pool,
  token,
  origin,
  onDismiss,
}: {
  pool: NodePool
  token: CreatedJoinToken
  origin: string
  onDismiss: () => void
}) {
  const command = joinNodeCommand(token.token, origin)
  return (
    <Card role="group" aria-label={`Add node to ${pool.name}`}>
      <CardContent className="space-y-3 p-4">
        <div className="flex flex-wrap items-start justify-between gap-2">
          <div className="min-w-0">
            <h3 className="text-[13px] font-medium tracking-[-0.02em]">
              Add a node to {pool.name}
            </h3>
            <p className="mt-0.5 text-[11px] text-mut">
              This token is shown once. Copy it or run the command below on the
              new machine before {formatDateTime(token.expires_at)}.
            </p>
          </div>
          <Button type="button" variant="ghost" size="sm" onClick={onDismiss}>
            Done
          </Button>
        </div>
        <div className="space-y-1.5">
          <div className="label-mono">Join token</div>
          <div className="flex flex-wrap gap-2">
            <Input
              readOnly
              aria-label="Join token"
              value={token.token}
              className="min-w-0 flex-1 font-mono text-[11px]"
              onFocus={(event) => event.target.select()}
            />
            <CopyButton value={token.token} label="Copy token" />
          </div>
        </div>
        <div className="space-y-1.5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="label-mono">Run on the new machine</div>
            <CopyButton value={command} label="Copy command" />
          </div>
          <pre
            aria-label="Node join command"
            className="max-w-full overflow-x-auto rounded-[4px] border border-line bg-bg p-3 font-mono text-[10.5px] leading-relaxed text-fg"
          >
            <code>{command}</code>
          </pre>
        </div>
      </CardContent>
    </Card>
  )
}

function NodesTable({
  nodes,
  serverVersion,
}: {
  nodes: NodeRecord[]
  serverVersion: string
}) {
  return (
    <div className="hidden overflow-hidden rounded-[6px] border border-line bg-panel md:block">
      <table className="w-full border-collapse text-left">
        <thead>
          <tr className="border-b border-line">
            <th scope="col" className="w-24 px-3 py-2">
              <span className="label-mono">Status</span>
            </th>
            <th scope="col" className="px-3 py-2">
              <span className="label-mono">Node</span>
            </th>
            <th scope="col" className="w-48 px-3 py-2">
              <span className="label-mono">Version</span>
            </th>
            <th scope="col" className="w-48 px-3 py-2">
              <span className="label-mono">Capacity</span>
            </th>
            <th scope="col" className="w-28 px-3 py-2">
              <span className="label-mono">Computers</span>
            </th>
            <th scope="col" className="w-32 px-3 py-2">
              <span className="label-mono">Last seen</span>
            </th>
          </tr>
        </thead>
        <tbody>
          {nodes.map((node) => (
            <tr
              key={node.id}
              className="border-b border-line align-top last:border-0"
            >
              <td className="px-3 py-3">
                <NodeStatus node={node} />
              </td>
              <td className="min-w-0 px-3 py-3">
                <NodeDetails node={node} />
              </td>
              <td className="hidden px-3 py-3 md:table-cell">
                <NodeVersion node={node} serverVersion={serverVersion} />
              </td>
              <td className="px-3 py-3 font-mono text-[11px]">
                {formatNodeCapacity(node.capacity)}
              </td>
              <td className="px-3 py-3 font-mono text-[11px]">
                {node.live_computers}
              </td>
              <td className="px-3 py-3 font-mono text-[10.5px] text-mut">
                {node.last_heartbeat_at ? (
                  <span title={formatDateTime(node.last_heartbeat_at)}>
                    {formatRelativeTime(node.last_heartbeat_at)}
                  </span>
                ) : (
                  'never'
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}

function NodesCards({
  nodes,
  serverVersion,
}: {
  nodes: NodeRecord[]
  serverVersion: string
}) {
  return (
    <div className="space-y-2 md:hidden">
      {nodes.map((node) => (
        <Card key={node.id}>
          <CardContent className="space-y-3 p-3">
            <div className="flex flex-wrap items-start justify-between gap-2">
              <div className="min-w-0 flex-1">
                <div className="break-words text-[13px] font-medium">
                  {nodeDisplayName(node)}
                </div>
                {nodeDisplayName(node) !== node.id ? (
                  <div className="font-mono text-[10px] break-all text-mut">
                    {node.id}
                  </div>
                ) : null}
              </div>
              <NodeStatus node={node} />
            </div>
            <div className="grid grid-cols-2 gap-2 text-[11px]">
              <div className="col-span-2">
                <div className="label-mono">Version</div>
                <div className="mt-0.5">
                  <NodeVersion node={node} serverVersion={serverVersion} />
                </div>
              </div>
              <div>
                <div className="label-mono">Capacity</div>
                <div className="mt-0.5 font-mono">
                  {formatNodeCapacity(node.capacity)}
                </div>
              </div>
              <div>
                <div className="label-mono">Computers</div>
                <div className="mt-0.5 font-mono">{node.live_computers}</div>
              </div>
              <div>
                <div className="label-mono">Last seen</div>
                <div className="mt-0.5 font-mono text-mut">
                  {node.last_heartbeat_at
                    ? formatRelativeTime(node.last_heartbeat_at)
                    : 'never'}
                </div>
              </div>
              <div>
                <div className="label-mono">Capabilities</div>
                <div className="mt-0.5 font-mono">
                  {node.capabilities.backend} · {node.capabilities.arch}
                </div>
              </div>
              {Object.keys(node.labels).length > 0 ? (
                <div className="col-span-2">
                  <div className="label-mono">Labels</div>
                  <div className="mt-0.5 font-mono text-mut">
                    {labelsText(node.labels)}
                  </div>
                </div>
              ) : null}
            </div>
          </CardContent>
        </Card>
      ))}
    </div>
  )
}

export function NodesPage() {
  const { apiKey } = useAuth()
  const whoamiQuery = useWhoami()
  const whoami = whoamiQuery.data
  const queryClient = useQueryClient()
  const [created, setCreated] = useState<
    { pool: NodePool; token: CreatedJoinToken } | null
  >(null)
  const [creatingPoolId, setCreatingPoolId] = useState<string | null>(null)
  const [createError, setCreateError] = useState<string | null>(null)

  const canView = canViewNodes(whoami)
  const nodesQuery = useQuery({
    queryKey: ['nodes', apiKey],
    queryFn: () => listNodes(apiKey ?? ''),
    enabled: apiKey !== null && canView,
    refetchInterval: 5000,
  })

  const createMutation = useMutation({
    mutationFn: (pool: NodePool) =>
      createJoinToken(apiKey ?? '', pool.id),
    onSuccess: (token, pool) => {
      setCreated({ pool, token })
      setCreateError(null)
      void queryClient.invalidateQueries({ queryKey: ['nodes', apiKey] })
    },
    onError: (cause) => {
      setCreateError(apiMessage(cause, 'Could not create a join token.'))
    },
    onSettled: () => {
      setCreatingPoolId(null)
    },
  })

  function handleAddNode(pool: NodePool) {
    setCreateError(null)
    setCreatingPoolId(pool.id)
    createMutation.mutate(pool)
  }

  const pools = nodesQuery.data?.pools ?? []
  const serverVersion = nodesQuery.data?.server_version ?? ''
  const origin = instanceOrigin()

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Instance</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">Nodes</h1>
        <p className="mt-1 max-w-3xl text-[12px] text-mut">
          A node is a machine that runs computers for agents. Each session&apos;s
          microVM starts on one of these.
        </p>
        <p className="mt-1 max-w-3xl text-[12px] text-mut">
          Pools group the machines that run computers. A node dials the control
          plane and keeps its capacity and labels up to date.
        </p>
      </div>

      {whoamiQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading...</p>
      ) : null}
      {whoamiQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {apiMessage(whoamiQuery.error, 'Could not load your permissions.')}
        </p>
      ) : null}
      {whoamiQuery.isSuccess && !canView ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            You do not have permission to see pools and nodes.
          </CardContent>
        </Card>
      ) : null}

      {canView && nodesQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading nodes...</p>
      ) : null}
      {nodesQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {apiMessage(nodesQuery.error, 'Could not load nodes.')}
        </p>
      ) : null}
      {createError ? (
        <p className="text-[12px] text-bad" role="alert">
          {createError}
        </p>
      ) : null}

      {canView && nodesQuery.isSuccess && pools.length === 0 ? (
        <Card>
          <CardContent className="space-y-1 p-4 text-[12px] text-mut">
            <p className="text-fg">No pools yet.</p>
            <p>
              Ask an instance admin to create a pool before adding the first
              node.
            </p>
          </CardContent>
        </Card>
      ) : null}

      {canView && nodesQuery.isSuccess && pools.length > 0
        ? pools.map((pool) => {
            const allowAdd = canCreateJoinToken(whoami, pool)
            const busy = creatingPoolId === pool.id
            const showToken = created?.pool.id === pool.id
            return (
              <section
                key={pool.id}
                aria-labelledby={`pool-title-${pool.id}`}
                className="space-y-2"
              >
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      <h2
                        id={`pool-title-${pool.id}`}
                        className="text-[14px] font-medium tracking-[-0.03em] break-words"
                      >
                        {pool.name}
                      </h2>
                      <Badge variant="outline">
                        {poolScopeLabel(pool)}
                      </Badge>
                      <span className="font-mono text-[10px] break-all text-mut">
                        {pool.id}
                      </span>
                    </div>
                  </div>
                  {allowAdd ? (
                    <Button
                      type="button"
                      size="sm"
                      disabled={busy}
                      onClick={() => handleAddNode(pool)}
                    >
                      {busy ? 'Creating...' : 'Add a node'}
                    </Button>
                  ) : null}
                </div>

                {showToken && created ? (
                  <JoinTokenPanel
                    pool={pool}
                    token={created.token}
                    origin={origin}
                    onDismiss={() => setCreated(null)}
                  />
                ) : null}

                {pool.nodes.length === 0 ? (
                  <Card>
                    <CardContent className="space-y-1 p-4 text-[12px] text-mut">
                      <p className="text-fg">No nodes in this pool yet.</p>
                      <p>
                        {allowAdd
                          ? 'Use Add a node to create a join token, then run the shown sf-node command on the new machine.'
                          : 'Ask an admin with pools.manage to create a join token, then run sf-node on the new machine.'}
                      </p>
                    </CardContent>
                  </Card>
                ) : (
                  <>
                    <NodesTable
                      nodes={pool.nodes}
                      serverVersion={serverVersion}
                    />
                    <NodesCards
                      nodes={pool.nodes}
                      serverVersion={serverVersion}
                    />
                  </>
                )}
              </section>
            )
          })
        : null}
    </div>
  )
}
