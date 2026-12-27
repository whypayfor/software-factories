import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import {
  Fragment,
  useEffect,
  useMemo,
  useState,
  type FormEvent,
  type MouseEvent,
} from 'react'
import {
  createComputer,
  deleteComputer,
  listComputers,
  listSessions,
  startComputer,
  stopComputer,
} from '../api'
import { useAuth } from '../auth'
import { ActivitySection } from '../components/ActivitySection'
import { Dither } from '../components/Dither'
import { Button, buttonVariants } from '../components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '../components/ui/card'
import { Input } from '../components/ui/input'
import { Label } from '../components/ui/label'
import { SegmentedControl } from '../components/ui/segmented'
import { Textarea } from '../components/ui/textarea'
import {
  appendEnvRow,
  buildCreateComputerRequest,
  computerErrorField,
  computerStateDot,
  DEFAULT_DISK_GIB,
  DEFAULT_IMAGE,
  DEFAULT_MEMORY_MIB,
  DEFAULT_TTL_SECS,
  DEFAULT_VCPUS,
  editEnvRow,
  emptyComputerForm,
  formatComputerLifetime,
  removeEnvRow,
  validateComputerForm,
  type ComputerFormErrors,
  type ComputerFormField,
  type ComputerFormValues,
} from '../lib/computers'
import { useProjects } from '../hooks/useProjects'
import { useWhoami } from '../hooks/useWhoami'
import { computerStateLabel, formatDateTime, formatDuration } from '../lib/format'
import { currentProjectName, hasProjectChoice } from '../lib/projects'
import { cn } from '../lib/utils'
import type {
  ComputerResponse,
  ComputerState,
  SessionResponse,
  Whoami,
} from '../types'

function computerLabel(computer: ComputerResponse): string {
  return computer.name || computer.id
}

function resourcesLabel(computer: ComputerResponse): string {
  return `${computer.resources.vcpus} vCPU / ${computer.resources.memory_mib} MiB / ${computer.resources.disk_gib} GiB`
}

function canStop(state: ComputerState): boolean {
  return !['stopped', 'destroyed', 'failed', 'crashed'].includes(state)
}

function canStart(state: ComputerState): boolean {
  return ['stopped', 'suspended', 'paused', 'failed'].includes(state)
}

interface ComputerActionsProps {
  computer: ComputerResponse
  slug: string
  busy: boolean
  onStop: () => void
  onStart: () => void
  onDelete: () => void
}

function CopyableId({ id }: { id: string }) {
  const [copied, setCopied] = useState(false)

  useEffect(() => {
    if (!copied) return
    const timer = window.setTimeout(() => setCopied(false), 1200)
    return () => window.clearTimeout(timer)
  }, [copied])

  async function handleCopy(event: MouseEvent<HTMLButtonElement>) {
    event.stopPropagation()
    try {
      await navigator.clipboard.writeText(id)
      setCopied(true)
    } catch {
      setCopied(false)
    }
  }

  return (
    <button
      type="button"
      title={copied ? 'Copied' : id}
      aria-label={copied ? 'Copied computer id' : `Copy computer id ${id}`}
      onClick={(event) => {
        void handleCopy(event)
      }}
      className="block max-w-full truncate text-left font-mono text-[10.5px] text-mut transition-colors hover:text-fg"
    >
      {id}
    </button>
  )
}

function ComputerActions({
  computer,
  slug,
  busy,
  onStop,
  onStart,
  onDelete,
}: ComputerActionsProps) {
  return (
    <>
      <Link
        to="/p/$slug/computers/$computerId/terminal"
        params={{ slug, computerId: computer.id }}
        className={cn(buttonVariants({ variant: 'ghost', size: 'sm' }), 'px-1.5')}
      >
        Terminal
      </Link>
      {canStop(computer.state) ? (
        <Button
          size="sm"
          variant="ghost"
          className="px-1.5"
          disabled={busy}
          onClick={onStop}
        >
          Stop
        </Button>
      ) : null}
      {canStart(computer.state) ? (
        <Button
          size="sm"
          variant="ghost"
          className="px-1.5"
          disabled={busy}
          onClick={onStart}
        >
          Start
        </Button>
      ) : null}
      <Button
        size="sm"
        variant="ghost"
        className="px-1.5 text-mut hover:text-bad"
        disabled={busy}
        onClick={onDelete}
      >
        Delete
      </Button>
    </>
  )
}

interface ComputerDetailProps {
  computer: ComputerResponse
  owner: SessionResponse | undefined
  slug: string
  nowMs: number
  whoami: Whoami | null | undefined
}

function isNodeOffline(computer: ComputerResponse): boolean {
  return computer.node_online === false && computer.state !== 'failed'
}

export function ComputerDetail({
  computer,
  owner,
  slug,
  nowMs,
  whoami,
}: ComputerDetailProps) {
  return (
    <div className="space-y-3 rounded-[4px] border border-line bg-bg p-3">
      {isNodeOffline(computer) ? (
        <p className="text-[11px] text-warn">
          Its node is offline. You can use the computer again when the node is
          back.
        </p>
      ) : null}
      {computer.state === 'suspended' ? (
        <p className="text-[11px] text-mut">
          Suspended. Uses no CPU or memory.
        </p>
      ) : null}
      {computer.state === 'failed' && computer.reason ? (
        <p className="text-[12px] text-bad" role="alert">
          Failure: {computer.reason}
        </p>
      ) : null}
      <dl className="grid gap-x-4 gap-y-2 text-[11px] sm:grid-cols-2 lg:grid-cols-3">
        <div>
          <dt className="label-mono">Computer</dt>
          <dd className="mt-0.5 break-all font-mono">{computer.id}</dd>
        </div>
        <div>
          <dt className="label-mono">Image</dt>
          <dd className="mt-0.5 break-all font-mono">
            {computer.image ?? DEFAULT_IMAGE}
            {computer.image_digest ? (
              <span className="block text-mut">{computer.image_digest}</span>
            ) : null}
          </dd>
        </div>
        <div>
          <dt className="label-mono">Resources</dt>
          <dd className="mt-0.5 font-mono">{resourcesLabel(computer)}</dd>
        </div>
        <div>
          <dt className="label-mono">Lifetime</dt>
          <dd className="mt-0.5 font-mono">
            {computer.persistent
              ? 'Persistent'
              : `${computer.ttl_secs ?? 0}s (${formatComputerLifetime(computer, nowMs)})`}
          </dd>
        </div>
        <div>
          <dt className="label-mono">Running time</dt>
          <dd className="mt-0.5 font-mono">
            {formatDuration(computer.active_compute_ms)}
          </dd>
        </div>
        {computer.state === 'suspended' ? (
          <>
            <div>
              <dt className="label-mono">Suspended since</dt>
              <dd className="mt-0.5 font-mono">
                {computer.suspended_at
                  ? formatDateTime(computer.suspended_at)
                  : 'unknown'}
              </dd>
            </div>
            <div>
              <dt className="label-mono">Suspended time</dt>
              <dd className="mt-0.5 font-mono">
                {formatDuration(computer.suspended_ms)}
              </dd>
            </div>
          </>
        ) : null}
        <div>
          <dt className="label-mono">Network</dt>
          <dd className="mt-0.5 break-all font-mono">
            {computer.egress.default === 'allow' ? 'Allow all' : 'Deny all'}
            {computer.egress.allow_hosts.length > 0 ? (
              <span className="block">
                allow: {computer.egress.allow_hosts.join(', ')}
              </span>
            ) : null}
            {computer.egress.deny_hosts.length > 0 ? (
              <span className="block">
                deny: {computer.egress.deny_hosts.join(', ')}
              </span>
            ) : null}
          </dd>
        </div>
        <div>
          <dt className="label-mono">Node</dt>
          <dd className="mt-0.5 break-all font-mono">
            {computer.node_id ?? 'unassigned'}
          </dd>
        </div>
        <div>
          <dt className="label-mono">Created</dt>
          <dd className="mt-0.5 font-mono">
            {formatDateTime(computer.created_at)}
          </dd>
        </div>
        <div>
          <dt className="label-mono">Started</dt>
          <dd className="mt-0.5 font-mono">
            {computer.started_at
              ? formatDateTime(computer.started_at)
              : 'not started'}
          </dd>
        </div>
        <div>
          <dt className="label-mono">Chat</dt>
          <dd className="mt-0.5">
            {owner ? (
              <Link
                to="/p/$slug/sessions/$sessionId"
                params={{ slug, sessionId: owner.id }}
                className="text-acc underline-offset-2 hover:underline"
              >
                {owner.title || 'Untitled chat'}
              </Link>
            ) : (
              <span className="text-mut">No chat owns this computer</span>
            )}
          </dd>
        </div>
      </dl>
      <ActivitySection
        target={{ kind: 'computer', id: computer.id }}
        whoami={whoami}
      />
    </div>
  )
}

export function ComputersPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()
  const projectsQuery = useProjects()
  const projects = projectsQuery.data ?? []
  const projectChoice = hasProjectChoice(projects, slug)
  const whoamiQuery = useWhoami()
  const whoami = whoamiQuery.data
  const queryClient = useQueryClient()
  const [pendingIds, setPendingIds] = useState<Record<string, boolean>>({})
  const [actionError, setActionError] = useState<string | null>(null)
  const [expandedId, setExpandedId] = useState<string | null>(null)
  const [deleteTarget, setDeleteTarget] = useState<ComputerResponse | null>(null)
  const [formOpen, setFormOpen] = useState(false)
  const [form, setForm] = useState<ComputerFormValues>(emptyComputerForm)
  const [formErrors, setFormErrors] = useState<ComputerFormErrors>({})
  const [creating, setCreating] = useState(false)
  const [nextEnvId, setNextEnvId] = useState(1)
  const [nowMs, setNowMs] = useState(() => Date.now())
  const [wideTable, setWideTable] = useState(
    () =>
      typeof window === 'undefined' ||
      window.matchMedia('(min-width: 1100px)').matches,
  )

  useEffect(() => {
    const timer = window.setInterval(() => setNowMs(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [])

  useEffect(() => {
    const media = window.matchMedia('(min-width: 1100px)')
    const handleChange = () => setWideTable(media.matches)
    handleChange()
    media.addEventListener('change', handleChange)
    return () => media.removeEventListener('change', handleChange)
  }, [])

  const computersQuery = useQuery({
    queryKey: ['computers', apiKey, slug],
    queryFn: () => listComputers(apiKey ?? '', slug),
    enabled: apiKey !== null && slug !== '',
    refetchInterval: 5000,
  })

  const sessionsQuery = useQuery({
    queryKey: ['sessions', apiKey, slug],
    queryFn: () => listSessions(apiKey ?? '', slug),
    enabled: apiKey !== null && slug !== '',
    refetchInterval: 5000,
  })

  const computers = useMemo(
    () =>
      (computersQuery.data ?? []).filter(
        (computer) => computer.state !== 'destroyed',
      ),
    [computersQuery.data],
  )

  const ownerByComputer = useMemo(() => {
    const owners = new Map<string, SessionResponse>()
    const sessions = [...(sessionsQuery.data ?? [])].sort(
      (a, b) =>
        new Date(b.created_at).getTime() - new Date(a.created_at).getTime(),
    )
    for (const session of sessions) {
      if (session.computer_id && !owners.has(session.computer_id)) {
        owners.set(session.computer_id, session)
      }
    }
    return owners
  }, [sessionsQuery.data])

  function markPending(id: string, pending: boolean) {
    setPendingIds((previous) => {
      if (pending) return { ...previous, [id]: true }
      const next = { ...previous }
      delete next[id]
      return next
    })
  }

  async function updateComputer(
    computer: ComputerResponse,
    optimisticState: ComputerState,
    action: () => Promise<ComputerResponse>,
  ) {
    const key = ['computers', apiKey, slug]
    const previous = queryClient.getQueryData<ComputerResponse[]>(key)
    queryClient.setQueryData<ComputerResponse[]>(key, (old) =>
      (old ?? []).map((item) =>
        item.id === computer.id
          ? { ...item, state: optimisticState, reason: undefined }
          : item,
      ),
    )
    markPending(computer.id, true)
    setActionError(null)
    try {
      const updated = await action()
      queryClient.setQueryData<ComputerResponse[]>(key, (old) =>
        (old ?? []).map((item) =>
          item.id === computer.id ? updated : item,
        ),
      )
    } catch (error) {
      if (previous) queryClient.setQueryData(key, previous)
      setActionError(error instanceof Error ? error.message : 'action failed')
    } finally {
      markPending(computer.id, false)
    }
  }

  async function handleDelete(computer: ComputerResponse) {
    const key = ['computers', apiKey, slug]
    const previous = queryClient.getQueryData<ComputerResponse[]>(key)
    queryClient.setQueryData<ComputerResponse[]>(key, (old) =>
      (old ?? []).filter((item) => item.id !== computer.id),
    )
    markPending(computer.id, true)
    setActionError(null)
    try {
      await deleteComputer(apiKey ?? '', computer.id)
    } catch (error) {
      if (previous) queryClient.setQueryData(key, previous)
      setActionError(error instanceof Error ? error.message : 'delete failed')
    } finally {
      markPending(computer.id, false)
    }
  }

  function clearFieldError(field: ComputerFormField) {
    setFormErrors((previous) => {
      const next = { ...previous }
      delete next[field]
      if (field !== 'form') delete next.form
      return next
    })
  }

  function updateForm(patch: Partial<ComputerFormValues>) {
    setForm((previous) => ({ ...previous, ...patch }))
    setFormErrors({})
  }

  function handleAddEnvRow() {
    const id = `env-${nextEnvId}`
    setNextEnvId((value) => value + 1)
    setForm((previous) => ({
      ...previous,
      env: appendEnvRow(previous.env, id),
    }))
    setFormErrors({})
  }

  function handleEditEnvRow(
    id: string,
    field: 'key' | 'value',
    value: string,
  ) {
    setForm((previous) => ({
      ...previous,
      env: editEnvRow(previous.env, id, field, value),
    }))
    setFormErrors({})
  }

  function handleRemoveEnvRow(id: string) {
    setForm((previous) => ({
      ...previous,
      env: removeEnvRow(previous.env, id),
    }))
    setFormErrors({})
  }

  function closeForm() {
    setFormOpen(false)
    setForm(emptyComputerForm())
    setFormErrors({})
  }

  async function handleCreateSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const errors = validateComputerForm(form)
    if (Object.keys(errors).length > 0) {
      setFormErrors(errors)
      return
    }
    setFormErrors({})
    setCreating(true)
    try {
      const request = buildCreateComputerRequest(form)
      const created = await createComputer(apiKey ?? '', slug, request)
      const key = ['computers', apiKey, slug]
      queryClient.setQueryData<ComputerResponse[]>(key, (old) => [
        created,
        ...(old ?? []),
      ])
      closeForm()
    } catch (error) {
      const message =
        error instanceof Error ? error.message : 'failed to create computer'
      const field = computerErrorField(message)
      setFormErrors(
        field === 'form' ? { form: message } : { [field]: message },
      )
    } finally {
      setCreating(false)
    }
  }

  function renderActions(computer: ComputerResponse) {
    return (
      <ComputerActions
        computer={computer}
        slug={slug}
        busy={Boolean(pendingIds[computer.id])}
        onStop={() => {
          void updateComputer(computer, 'stopped', () =>
            stopComputer(apiKey ?? '', computer.id, 'shutdown'),
          )
        }}
        onStart={() => {
          void updateComputer(computer, 'running', () =>
            startComputer(apiKey ?? '', computer.id),
          )
        }}
        onDelete={() => setDeleteTarget(computer)}
      />
    )
  }

  function renderState(computer: ComputerResponse) {
    return (
      <span className="inline-flex items-center gap-1.5">
        <Dither
          kind="dot"
          value={computerStateDot(computer.state)}
          className="size-2.5 shrink-0"
        />
        <span className="font-mono text-[11px]">
          {computerStateLabel(computer.state)}
          {isNodeOffline(computer) ? (
            <span className="block text-[10px] text-warn">Node offline</span>
          ) : null}
        </span>
      </span>
    )
  }

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          {projectChoice ? (
            <div className="label-mono">
              {currentProjectName(projects, slug)}
            </div>
          ) : null}
          <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
            Computers
          </h1>
        </div>
        <Button onClick={() => setFormOpen(true)}>New computer</Button>
      </div>

      {formOpen ? (
        <Card>
          <CardHeader>
            <div className="flex flex-wrap items-start justify-between gap-2">
              <div>
                <CardTitle className="text-[15px]">New computer</CardTitle>
                <CardDescription>
                  Boot a microVM in {projectChoice ? "this project's" : 'the'}{' '}
                  default pool.
                </CardDescription>
              </div>
              <Button variant="ghost" size="sm" onClick={closeForm}>
                Close
              </Button>
            </div>
          </CardHeader>
          <CardContent>
            <form onSubmit={handleCreateSubmit} className="space-y-4" noValidate>
              <div className="grid gap-4 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label htmlFor="computer-name">Name</Label>
                  <Input
                    id="computer-name"
                    value={form.name}
                    onChange={(event) =>
                      updateForm({ name: event.target.value })
                    }
                    placeholder="optional name"
                  />
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="computer-image">Image</Label>
                  <Input
                    id="computer-image"
                    value={form.image}
                    onChange={(event) =>
                      updateForm({ image: event.target.value })
                    }
                    placeholder={DEFAULT_IMAGE}
                  />
                  {formErrors.image ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {formErrors.image}
                    </p>
                  ) : null}
                </div>
              </div>

              <div className="grid gap-4 sm:grid-cols-3">
                <div className="space-y-1.5">
                  <Label htmlFor="computer-vcpus">vCPUs</Label>
                  <Input
                    id="computer-vcpus"
                    inputMode="numeric"
                    value={form.vcpus}
                    onChange={(event) =>
                      updateForm({ vcpus: event.target.value })
                    }
                    placeholder={String(DEFAULT_VCPUS)}
                  />
                  {formErrors.vcpus ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {formErrors.vcpus}
                    </p>
                  ) : null}
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="computer-memory">Memory (MiB)</Label>
                  <Input
                    id="computer-memory"
                    inputMode="numeric"
                    value={form.memoryMib}
                    onChange={(event) =>
                      updateForm({ memoryMib: event.target.value })
                    }
                    placeholder={String(DEFAULT_MEMORY_MIB)}
                  />
                  {formErrors.memory_mib ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {formErrors.memory_mib}
                    </p>
                  ) : null}
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="computer-disk">Disk (GiB)</Label>
                  <Input
                    id="computer-disk"
                    inputMode="numeric"
                    value={form.diskGib}
                    onChange={(event) =>
                      updateForm({ diskGib: event.target.value })
                    }
                    placeholder={String(DEFAULT_DISK_GIB)}
                  />
                  {formErrors.disk_gib ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {formErrors.disk_gib}
                    </p>
                  ) : null}
                </div>
              </div>

              <div className="space-y-2">
                <div className="label-mono">Retention</div>
                <SegmentedControl
                  ariaLabel="Retention"
                  value={form.persistent ? 'persistent' : 'ephemeral'}
                  onChange={(value) =>
                    updateForm({ persistent: value === 'persistent' })
                  }
                  options={[
                    { value: 'ephemeral', label: 'Lifetime' },
                    { value: 'persistent', label: 'Persistent' },
                  ]}
                />
                {form.persistent ? (
                  <p className="text-[11px] text-mut">
                    Persistent computers stay until stopped or deleted.
                  </p>
                ) : (
                  <div className="max-w-xs space-y-1.5">
                    <Label htmlFor="computer-ttl">Lifetime (seconds)</Label>
                    <Input
                      id="computer-ttl"
                      inputMode="numeric"
                      value={form.ttlSecs}
                      onChange={(event) =>
                        updateForm({ ttlSecs: event.target.value })
                      }
                      placeholder={String(DEFAULT_TTL_SECS)}
                    />
                    {formErrors.ttl_secs ? (
                      <p className="text-[11px] text-bad" role="alert">
                        {formErrors.ttl_secs}
                      </p>
                    ) : null}
                  </div>
                )}
              </div>

              <div className="space-y-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="label-mono">Environment variables</div>
                  <Button
                    size="sm"
                    variant="outline"
                    onClick={handleAddEnvRow}
                  >
                    Add variable
                  </Button>
                </div>
                {form.env.length === 0 ? (
                  <p className="text-[11px] text-mut">
                    No environment variables.
                  </p>
                ) : (
                  <div className="space-y-2">
                    {form.env.map((row, index) => {
                      const rowError = formErrors.envRows?.[row.id]
                      return (
                        <div key={row.id} className="space-y-1">
                          <div className="grid gap-2 sm:grid-cols-[1fr_1fr_auto]">
                            <Input
                              aria-label={`Environment variable ${index + 1} name`}
                              value={row.key}
                              onChange={(event) =>
                                handleEditEnvRow(
                                  row.id,
                                  'key',
                                  event.target.value,
                                )
                              }
                              placeholder="KEY"
                            />
                            <Input
                              aria-label={`Environment variable ${index + 1} value`}
                              value={row.value}
                              onChange={(event) =>
                                handleEditEnvRow(
                                  row.id,
                                  'value',
                                  event.target.value,
                                )
                              }
                              placeholder="value"
                            />
                            <Button
                              size="sm"
                              variant="ghost"
                              aria-label={`Remove environment variable ${index + 1}`}
                              onClick={() => handleRemoveEnvRow(row.id)}
                            >
                              Remove
                            </Button>
                          </div>
                          {rowError ? (
                            <p className="text-[11px] text-bad" role="alert">
                              {rowError}
                            </p>
                          ) : null}
                        </div>
                      )
                    })}
                  </div>
                )}
                {formErrors.env ? (
                  <p className="text-[11px] text-bad" role="alert">
                    {formErrors.env}
                  </p>
                ) : null}
              </div>

              <div className="space-y-2">
                <div className="label-mono">Network</div>
                <SegmentedControl
                  ariaLabel="Network"
                  value={form.egressDefault}
                  onChange={(value) => updateForm({ egressDefault: value })}
                  options={[
                    { value: 'deny', label: 'Deny all' },
                    { value: 'allow', label: 'Allow all' },
                  ]}
                />
                <div className="grid gap-3 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label htmlFor="computer-allow-hosts">Allow hosts</Label>
                    <Textarea
                      id="computer-allow-hosts"
                      rows={2}
                      value={form.allowHosts}
                      onChange={(event) => {
                        updateForm({ allowHosts: event.target.value })
                        clearFieldError('allow_hosts')
                      }}
                      placeholder="example.com, *.github.com"
                    />
                    {formErrors.allow_hosts ? (
                      <p className="text-[11px] text-bad" role="alert">
                        {formErrors.allow_hosts}
                      </p>
                    ) : null}
                  </div>
                  <div className="space-y-1.5">
                    <Label htmlFor="computer-deny-hosts">Deny hosts</Label>
                    <Textarea
                      id="computer-deny-hosts"
                      rows={2}
                      value={form.denyHosts}
                      onChange={(event) => {
                        updateForm({ denyHosts: event.target.value })
                        clearFieldError('deny_hosts')
                      }}
                      placeholder="telemetry.example"
                    />
                    {formErrors.deny_hosts ? (
                      <p className="text-[11px] text-bad" role="alert">
                        {formErrors.deny_hosts}
                      </p>
                    ) : null}
                  </div>
                </div>
              </div>

              {formErrors.form ? (
                <p className="text-[12px] text-bad" role="alert">
                  {formErrors.form}
                </p>
              ) : null}

              <div className="flex flex-wrap gap-2">
                <Button type="submit" disabled={creating}>
                  {creating ? 'Creating...' : 'Create computer'}
                </Button>
                <Button variant="outline" onClick={closeForm}>
                  Cancel
                </Button>
              </div>
            </form>
          </CardContent>
        </Card>
      ) : null}

      {computersQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading computers...</p>
      ) : null}
      {computersQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {computersQuery.error instanceof Error
            ? computersQuery.error.message
            : 'failed to load computers'}
        </p>
      ) : null}
      {actionError ? (
        <p className="text-[12px] text-bad" role="alert">
          {actionError}
        </p>
      ) : null}
      {computersQuery.isSuccess && computers.length === 0 ? (
        <p className="text-[12px] text-mut">No computers yet.</p>
      ) : null}

      {computers.length > 0 ? (
        <>
          <div className="hidden overflow-hidden rounded-[6px] border border-line bg-panel md:block">
            <table className="w-full table-fixed border-collapse text-left">
              <thead>
                <tr className="border-b border-line">
                  <th scope="col" className="w-[72px] px-2 py-2">
                    <span className="label-mono">Details</span>
                  </th>
                  <th scope="col" className="px-2 py-2">
                    <span className="label-mono">Name</span>
                  </th>
                  <th scope="col" className="w-20 px-2 py-2">
                    <span className="label-mono">State</span>
                  </th>
                  <th scope="col" className="w-[84px] px-2 py-2">
                    <span className="label-mono">Image</span>
                  </th>
                  <th scope="col" className="w-[132px] px-2 py-2">
                    <span className="label-mono">Resources</span>
                  </th>
                  <th scope="col" className="w-[88px] px-2 py-2">
                    <span className="label-mono">Lifetime</span>
                  </th>
                  <th scope="col" className="w-[96px] px-2 py-2">
                    <span className="label-mono">Running time</span>
                  </th>
                  {wideTable ? (
                    <th scope="col" className="w-[120px] px-2 py-2">
                      <span className="label-mono">Created</span>
                    </th>
                  ) : null}
                  <th scope="col" className="w-40 px-2 py-2">
                    <span className="label-mono">Actions</span>
                  </th>
                </tr>
              </thead>
              <tbody>
                {computers.map((computer) => {
                  const expanded = expandedId === computer.id
                  return (
                    <Fragment key={computer.id}>
                      <tr className="border-b border-line align-top last:border-0">
                        <td className="px-2 py-2.5">
                          <button
                            type="button"
                            aria-expanded={expanded}
                            aria-label={`${expanded ? 'Hide' : 'Show'} details for ${computerLabel(computer)}`}
                            onClick={() =>
                              setExpandedId(expanded ? null : computer.id)
                            }
                            className="rounded-[3px] border border-line px-1.5 py-0.5 font-mono text-[10px] text-mut transition-colors hover:bg-panel2 hover:text-fg"
                          >
                            {expanded ? 'Hide' : 'Details'}
                          </button>
                        </td>
                        <td className="min-w-0 px-2 py-2.5">
                          {computer.name ? (
                            <span className="block break-words font-medium">
                              {computer.name}
                            </span>
                          ) : null}
                          <CopyableId id={computer.id} />
                          {computer.state === 'suspended' ? (
                            <span className="mt-0.5 block text-[10px] text-mut">
                              Suspended. Uses no CPU or memory.
                            </span>
                          ) : null}
                        </td>
                        <td className="px-2 py-2.5 whitespace-nowrap">
                          {renderState(computer)}
                        </td>
                        <td className="px-2 py-2.5 font-mono text-[11px] break-all">
                          {computer.image ?? DEFAULT_IMAGE}
                        </td>
                        <td className="px-2 py-2.5 font-mono text-[11px] break-words">
                          {resourcesLabel(computer)}
                        </td>
                        <td className="px-2 py-2.5 font-mono text-[11px] whitespace-nowrap">
                          {formatComputerLifetime(computer, nowMs)}
                        </td>
                        <td className="px-2 py-2.5 font-mono text-[11px] whitespace-nowrap">
                          {formatDuration(computer.active_compute_ms)}
                        </td>
                        {wideTable ? (
                          <td className="px-2 py-2.5 font-mono text-[10.5px] break-words text-mut">
                            {formatDateTime(computer.created_at)}
                          </td>
                        ) : null}
                        <td className="px-2 py-2.5">
                          <div className="flex flex-nowrap gap-0.5">
                            {renderActions(computer)}
                          </div>
                        </td>
                      </tr>
                      {expanded ? (
                        <tr className="border-b border-line last:border-0">
                          <td colSpan={wideTable ? 9 : 8} className="px-3 pb-3">
                            <ComputerDetail
                              computer={computer}
                              owner={ownerByComputer.get(computer.id)}
                              slug={slug}
                              nowMs={nowMs}
                              whoami={whoami}
                            />
                          </td>
                        </tr>
                      ) : null}
                    </Fragment>
                  )
                })}
              </tbody>
            </table>
          </div>

          <div className="space-y-2 md:hidden">
            {computers.map((computer) => {
              const expanded = expandedId === computer.id
              return (
                <Card key={computer.id}>
                  <CardContent className="space-y-3 p-3">
                    <div className="flex items-start justify-between gap-2">
                      <div className="min-w-0">
                        {computer.name ? (
                          <div className="break-words text-[13px] font-medium">
                            {computer.name}
                          </div>
                        ) : null}
                        <CopyableId id={computer.id} />
                        {computer.state === 'suspended' ? (
                          <span className="mt-0.5 block text-[10px] text-mut">
                            Suspended. Uses no CPU or memory.
                          </span>
                        ) : null}
                      </div>
                      {renderState(computer)}
                    </div>
                    <div className="grid grid-cols-2 gap-2 text-[11px]">
                      <div>
                        <div className="label-mono">Image</div>
                        <div className="mt-0.5 break-all font-mono">
                          {computer.image ?? DEFAULT_IMAGE}
                        </div>
                      </div>
                      <div>
                        <div className="label-mono">Lifetime</div>
                        <div className="mt-0.5 font-mono">
                          {formatComputerLifetime(computer, nowMs)}
                        </div>
                      </div>
                      <div>
                        <div className="label-mono">Running time</div>
                        <div className="mt-0.5 font-mono">
                          {formatDuration(computer.active_compute_ms)}
                        </div>
                      </div>
                      <div className="col-span-2">
                        <div className="label-mono">Resources</div>
                        <div className="mt-0.5 font-mono">
                          {resourcesLabel(computer)}
                        </div>
                      </div>
                    </div>
                    <div className="flex flex-wrap gap-1.5">
                      {renderActions(computer)}
                    </div>
                    <div>
                      <button
                        type="button"
                        aria-expanded={expanded}
                        onClick={() =>
                          setExpandedId(expanded ? null : computer.id)
                        }
                        className="rounded-[3px] border border-line px-2 py-1 font-mono text-[10px] text-mut transition-colors hover:bg-panel2 hover:text-fg"
                      >
                        {expanded ? 'Hide details' : 'Show details'}
                      </button>
                    </div>
                    {expanded ? (
                      <ComputerDetail
                        computer={computer}
                        owner={ownerByComputer.get(computer.id)}
                        slug={slug}
                        nowMs={nowMs}
                        whoami={whoami}
                      />
                    ) : null}
                  </CardContent>
                </Card>
              )
            })}
          </div>
        </>
      ) : null}

      {deleteTarget ? (
        <div className="fixed inset-0 z-40 flex items-center justify-center bg-bg/80 p-4">
          <div
            role="dialog"
            aria-modal="true"
            aria-labelledby="delete-computer-title"
            className="w-full max-w-sm rounded-[6px] border border-line bg-panel p-4"
          >
            <h2
              id="delete-computer-title"
              className="text-[15px] font-semibold tracking-[-0.03em]"
            >
              Delete computer?
            </h2>
            <p className="mt-2 text-[12px] text-mut">
              Delete{' '}
              <span className="break-all font-mono text-fg">
                {deleteTarget.name
                  ? `${deleteTarget.name} (${deleteTarget.id})`
                  : deleteTarget.id}
              </span>
              ? This cannot be undone.
            </p>
            <div className="mt-4 flex justify-end gap-2">
              <Button
                size="sm"
                variant="outline"
                onClick={() => setDeleteTarget(null)}
              >
                Cancel
              </Button>
              <Button
                size="sm"
                variant="destructive"
                disabled={Boolean(pendingIds[deleteTarget.id])}
                onClick={() => {
                  const target = deleteTarget
                  setDeleteTarget(null)
                  void handleDelete(target)
                }}
              >
                Delete
              </Button>
            </div>
          </div>
        </div>
      ) : null}
    </div>
  )
}
