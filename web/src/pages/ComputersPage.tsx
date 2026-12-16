import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import { useState } from 'react'
import {
  deleteComputer,
  listComputers,
  startComputer,
  stopComputer,
} from '../api'
import { useAuth } from '../auth'
import { Badge } from '../components/ui/badge'
import { Button, buttonVariants } from '../components/ui/button'
import { Card, CardContent } from '../components/ui/card'
import { computerStateVariant } from '../lib/format'
import { cn } from '../lib/utils'

export function ComputersPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const [busyId, setBusyId] = useState<string | null>(null)
  const [actionError, setActionError] = useState<string | null>(null)

  const computersQuery = useQuery({
    queryKey: ['computers', apiKey, slug],
    queryFn: () => listComputers(apiKey ?? '', slug),
    enabled: apiKey !== null && slug !== '',
    refetchInterval: 3000,
  })

  async function runAction(id: string, action: () => Promise<unknown>) {
    setBusyId(id)
    setActionError(null)
    try {
      await action()
      await queryClient.invalidateQueries({
        queryKey: ['computers', apiKey, slug],
      })
    } catch (error) {
      setActionError(error instanceof Error ? error.message : 'action failed')
    } finally {
      setBusyId(null)
    }
  }

  const computers = computersQuery.data ?? []

  return (
    <div className="space-y-4">
      <h1 className="text-lg font-semibold">Computers</h1>
      {computersQuery.isPending ? (
        <p className="text-sm text-muted-foreground">Loading computers...</p>
      ) : null}
      {computersQuery.isError ? (
        <p className="text-sm text-destructive" role="alert">
          {computersQuery.error instanceof Error
            ? computersQuery.error.message
            : 'failed to load computers'}
        </p>
      ) : null}
      {actionError ? (
        <p className="text-sm text-destructive" role="alert">
          {actionError}
        </p>
      ) : null}
      {computersQuery.isSuccess && computers.length === 0 ? (
        <p className="text-sm text-muted-foreground">No computers yet.</p>
      ) : null}

      <div className="space-y-3">
        {computers.map((computer) => {
          const busy = busyId === computer.id
          const canStop = !['stopped', 'destroyed', 'failed'].includes(
            computer.state,
          )
          const canStart = ['stopped', 'suspended', 'paused', 'failed'].includes(
            computer.state,
          )
          return (
            <Card key={computer.id}>
              <CardContent className="space-y-3 p-4">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="min-w-0 flex-1 break-all font-mono text-xs">
                    {computer.id}
                  </span>
                  <Badge variant={computerStateVariant(computer.state)}>
                    {computer.state}
                  </Badge>
                </div>
                {computer.name ? (
                  <p className="text-sm font-medium">{computer.name}</p>
                ) : null}
                <div className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
                  <Badge variant="outline">
                    {computer.persistent ? 'Persistent' : 'Ephemeral'}
                  </Badge>
                  <span>
                    {computer.resources.vcpus} vCPU ·{' '}
                    {computer.resources.memory_mib} MiB RAM ·{' '}
                    {computer.resources.disk_gib} GiB disk
                  </span>
                </div>
                {computer.reason ? (
                  <p className="text-sm text-destructive">{computer.reason}</p>
                ) : null}
                <div className="flex flex-wrap gap-2">
                  {computer.state === 'running' ? (
                    <Link
                      to="/p/$slug/computers/$computerId/terminal"
                      params={{ slug, computerId: computer.id }}
                      className={cn(
                        buttonVariants({ variant: 'outline', size: 'sm' }),
                      )}
                    >
                      Terminal
                    </Link>
                  ) : null}
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={busy || !canStop}
                    onClick={() =>
                      void runAction(computer.id, () =>
                        stopComputer(apiKey ?? '', computer.id, 'shutdown'),
                      )
                    }
                  >
                    Stop
                  </Button>
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={busy || !canStart}
                    onClick={() =>
                      void runAction(computer.id, () =>
                        startComputer(apiKey ?? '', computer.id),
                      )
                    }
                  >
                    Start
                  </Button>
                  <Button
                    size="sm"
                    variant="destructive"
                    disabled={busy}
                    onClick={() => {
                      if (
                        !window.confirm(
                          `Delete computer ${computer.id}? This cannot be undone.`,
                        )
                      ) {
                        return
                      }
                      void runAction(computer.id, () =>
                        deleteComputer(apiKey ?? '', computer.id),
                      )
                    }}
                  >
                    Delete
                  </Button>
                </div>
              </CardContent>
            </Card>
          )
        })}
      </div>
    </div>
  )
}
