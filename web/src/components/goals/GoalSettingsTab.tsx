import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useNavigate } from '@tanstack/react-router'
import { useMemo, useState, type FormEvent } from 'react'
import {
  addGoalMember,
  listMembers,
  listModels,
  removeGoalMember,
  updateGoal,
} from '../../api'
import { useWhoami } from '../../hooks/useWhoami'
import { updateGoalErrorMessage } from '../../lib/goals'
import { formatCost, parseDollarsToMicros } from '../../lib/money'
import {
  modelOptionsFromModels,
} from '../../lib/model'
import {
  SETTINGS_PERMISSIONS,
  hasPermission,
} from '../../lib/settings'
import type { Goal, Placement } from '../../types'
import { ConfirmDialog } from '../people/peopleUi'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Input } from '../ui/input'
import { Label } from '../ui/label'
import { ModelPicker } from '../ModelPicker'
import { PlacementChooser } from './PlacementChooser'

interface GoalSettingsTabProps {
  apiKey: string | null
  slug: string
  goal: Goal
}

function dollarInput(micros: number | null): string {
  if (micros === null) return ''
  return formatCost(micros).replace(/^\$/, '')
}

export function GoalSettingsTab({
  apiKey,
  slug,
  goal,
}: GoalSettingsTabProps) {
  const queryClient = useQueryClient()
  const navigate = useNavigate()
  const whoami = useWhoami().data
  const canListMembers = hasPermission(
    whoami,
    SETTINGS_PERMISSIONS.membersView,
  )
  const [name, setName] = useState(goal.name)
  const [nameError, setNameError] = useState<string | null>(null)
  const [nameSaved, setNameSaved] = useState(false)
  const [maxAgents, setMaxAgents] = useState(String(goal.max_agents))
  const [spendCap, setSpendCap] = useState(() =>
    dollarInput(goal.max_cost_micros),
  )
  const [runLimit, setRunLimit] = useState(() =>
    dollarInput(goal.max_run_cost_micros),
  )
  const [limitsError, setLimitsError] = useState<string | null>(null)
  const [limitsSaved, setLimitsSaved] = useState(false)
  const [placement, setPlacement] = useState<Placement>(
    goal.default_placement,
  )
  const [placementError, setPlacementError] = useState<string | null>(null)
  const [placementSaved, setPlacementSaved] = useState(false)
  const [orchestratorModel, setOrchestratorModel] = useState(
    goal.orchestrator_model ?? '',
  )
  const [orchestratorModelError, setOrchestratorModelError] = useState<
    string | null
  >(null)
  const [orchestratorModelSaved, setOrchestratorModelSaved] = useState(false)
  const [selectedUser, setSelectedUser] = useState('')
  const [memberEmail, setMemberEmail] = useState('')
  const [addError, setAddError] = useState<string | null>(null)
  const [removeError, setRemoveError] = useState<string | null>(null)
  const [archiveOpen, setArchiveOpen] = useState(false)
  const [archiveError, setArchiveError] = useState<string | null>(null)

  const modelsQuery = useQuery({
    queryKey: ['models', apiKey],
    queryFn: () => listModels(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const modelOptions = useMemo(
    () => modelOptionsFromModels(modelsQuery.data ?? []),
    [modelsQuery.data],
  )

  const membersQuery = useQuery({
    queryKey: ['members', apiKey],
    queryFn: () => listMembers(apiKey ?? ''),
    enabled:
      apiKey !== null &&
      goal.visibility === 'shared' &&
      canListMembers,
  })

  const availableMembers = useMemo(() => {
    const existing = new Set(goal.members.map((member) => member.user))
    return (membersQuery.data ?? [])
      .filter((member) => !existing.has(member.user))
      .sort((a, b) =>
        (a.display_name || a.email).localeCompare(b.display_name || b.email),
      )
  }, [goal.members, membersQuery.data])

  function invalidateGoal() {
    void queryClient.invalidateQueries({
      queryKey: ['goal', apiKey, goal.id],
    })
    void queryClient.invalidateQueries({ queryKey: ['goals', apiKey] })
  }

  const renameMutation = useMutation({
    mutationFn: () => updateGoal(apiKey ?? '', goal.id, { name: name.trim() }),
    onSuccess: (saved) => {
      setName(saved.name)
      setNameError(null)
      setNameSaved(true)
      invalidateGoal()
    },
    onError: (cause) => {
      setNameSaved(false)
      setNameError(updateGoalErrorMessage(cause, 'Could not rename the goal.'))
    },
  })

  const limitsMutation = useMutation({
    mutationFn: (body: {
      max_agents: number
      max_cost_micros: number | null
      max_run_cost_micros: number | null
    }) => updateGoal(apiKey ?? '', goal.id, body),
    onSuccess: (saved) => {
      setMaxAgents(String(saved.max_agents))
      setSpendCap(dollarInput(saved.max_cost_micros))
      setRunLimit(dollarInput(saved.max_run_cost_micros))
      setLimitsError(null)
      setLimitsSaved(true)
      invalidateGoal()
    },
    onError: (cause) => {
      setLimitsSaved(false)
      setLimitsError(updateGoalErrorMessage(cause, 'Could not save the limits.'))
    },
  })

  const placementMutation = useMutation({
    mutationFn: (next: Placement) =>
      updateGoal(apiKey ?? '', goal.id, { default_placement: next }),
    onSuccess: (saved) => {
      setPlacement(saved.default_placement)
      setPlacementError(null)
      setPlacementSaved(true)
      invalidateGoal()
    },
    onError: (cause) => {
      setPlacementSaved(false)
      setPlacementError(
        updateGoalErrorMessage(cause, 'Could not save the placement.'),
      )
    },
  })

  const orchestratorModelMutation = useMutation({
    mutationFn: (model: string) => {
      const trimmed = model.trim()
      return updateGoal(apiKey ?? '', goal.id, {
        orchestrator_model: trimmed === '' ? null : trimmed,
      })
    },
    onSuccess: (saved) => {
      setOrchestratorModel(saved.orchestrator_model ?? '')
      setOrchestratorModelError(null)
      setOrchestratorModelSaved(true)
      invalidateGoal()
    },
    onError: (cause) => {
      setOrchestratorModelSaved(false)
      setOrchestratorModelError(
        updateGoalErrorMessage(
          cause,
          'Could not save the orchestrator model.',
        ),
      )
    },
  })

  const addMutation = useMutation({
    mutationFn: (body: { user?: string; email?: string }) =>
      addGoalMember(apiKey ?? '', goal.id, body),
    onSuccess: () => {
      setSelectedUser('')
      setMemberEmail('')
      setAddError(null)
      invalidateGoal()
    },
    onError: (cause) => {
      setAddError(
        updateGoalErrorMessage(cause, 'Could not add the member.'),
      )
    },
  })

  const removeMutation = useMutation({
    mutationFn: (userId: string) =>
      removeGoalMember(apiKey ?? '', goal.id, userId),
    onSuccess: () => {
      setRemoveError(null)
      invalidateGoal()
    },
    onError: (cause) => {
      setRemoveError(
        updateGoalErrorMessage(cause, 'Could not remove the member.'),
      )
    },
  })

  const archiveMutation = useMutation({
    mutationFn: () => updateGoal(apiKey ?? '', goal.id, { status: 'archived' }),
    onSuccess: () => {
      setArchiveOpen(false)
      setArchiveError(null)
      invalidateGoal()
      void navigate({ to: '/p/$slug/goals', params: { slug } })
    },
    onError: (cause) => {
      setArchiveError(
        updateGoalErrorMessage(cause, 'Could not archive the goal.'),
      )
    },
  })

  function handleRename(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (renameMutation.isPending) return
    setNameSaved(false)
    if (name.trim() === '') {
      setNameError('name must be between 1 and 64 characters')
      return
    }
    setNameError(null)
    renameMutation.mutate()
  }

  function handleLimits(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (limitsMutation.isPending) return
    setLimitsSaved(false)
    const agents = Number(maxAgents.trim())
    if (!Number.isInteger(agents) || agents < 1 || agents > 50) {
      setLimitsError('max_agents must be between 1 and 50')
      return
    }
    let micros: number | null
    let runMicros: number | null
    try {
      micros = parseDollarsToMicros(spendCap)
      runMicros = parseDollarsToMicros(runLimit)
    } catch (error) {
      setLimitsError(
        error instanceof Error ? error.message : 'invalid spend limit',
      )
      return
    }
    setLimitsError(null)
    limitsMutation.mutate({
      max_agents: agents,
      max_cost_micros: micros,
      max_run_cost_micros: runMicros,
    })
  }

  function handleAddMember(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (addMutation.isPending) return
    setAddError(null)
    if (canListMembers) {
      if (selectedUser === '') return
      addMutation.mutate({ user: selectedUser })
    } else {
      const email = memberEmail.trim()
      if (email === '') return
      addMutation.mutate({ email })
    }
  }

  return (
    <div className="@container h-full min-h-0 overflow-y-auto px-3 py-3">
      <div className="space-y-3">
        <Card>
          <CardContent className="space-y-3 p-4">
            <div>
              <h2 className="text-[14px] font-medium tracking-[-0.03em]">
                Name
              </h2>
              <p className="mt-0.5 text-[11px] text-mut">
                Written as an outcome, like "Billing runs on v2".
              </p>
            </div>
            <form onSubmit={handleRename} className="space-y-2">
              <Label htmlFor="goal-settings-name">Goal name</Label>
              <div className="mt-1.5 flex flex-wrap items-center gap-2">
                <Input
                  id="goal-settings-name"
                  value={name}
                  onChange={(event) => {
                    setName(event.target.value)
                    setNameSaved(false)
                    setNameError(null)
                  }}
                  className="min-w-0 flex-1 basis-48"
                />
                <Button type="submit" size="sm" disabled={renameMutation.isPending}>
                  {renameMutation.isPending ? 'Saving...' : 'Save name'}
                </Button>
              </div>
              {nameError ? (
                <p className="mt-1.5 text-[11px] text-bad" role="alert">
                  {nameError}
                </p>
              ) : null}
              {nameSaved ? (
                <p className="mt-1.5 text-[11px] text-ok" role="status">
                  Saved.
                </p>
              ) : null}
            </form>
          </CardContent>
        </Card>

        <Card>
          <CardContent className="space-y-3 p-4">
            <div>
              <h2 className="text-[14px] font-medium tracking-[-0.03em]">
                Limits
              </h2>
              <p className="mt-0.5 text-[11px] text-mut">
                Enforced by the server whenever an agent starts.
              </p>
            </div>
            <form onSubmit={handleLimits} className="space-y-3">
              <div className="grid gap-3 @md:grid-cols-3">
                <div className="space-y-1.5">
                  <Label htmlFor="goal-settings-max-agents">
                    Agents at once
                  </Label>
                  <Input
                    id="goal-settings-max-agents"
                    type="number"
                    min={1}
                    max={50}
                    value={maxAgents}
                    onChange={(event) => {
                      setMaxAgents(event.target.value)
                      setLimitsSaved(false)
                      setLimitsError(null)
                    }}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="goal-settings-spend-cap">
                    Limit for the whole goal
                  </Label>
                  <Input
                    id="goal-settings-spend-cap"
                    inputMode="decimal"
                    value={spendCap}
                    placeholder="No limit"
                    onChange={(event) => {
                      setSpendCap(event.target.value)
                      setLimitsSaved(false)
                      setLimitsError(null)
                    }}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="goal-settings-run-limit">
                    Limit per run
                  </Label>
                  <Input
                    id="goal-settings-run-limit"
                    inputMode="decimal"
                    value={runLimit}
                    placeholder="No limit"
                    onChange={(event) => {
                      setRunLimit(event.target.value)
                      setLimitsSaved(false)
                      setLimitsError(null)
                    }}
                  />
                </div>
              </div>
              {limitsError ? (
                <p className="text-[11px] text-bad" role="alert">
                  {limitsError}
                </p>
              ) : null}
              <div className="flex flex-wrap items-center gap-2">
                <Button type="submit" size="sm" disabled={limitsMutation.isPending}>
                  {limitsMutation.isPending ? 'Saving...' : 'Save limits'}
                </Button>
                {limitsSaved ? (
                  <span className="text-[11px] text-ok" role="status">
                    Saved.
                  </span>
                ) : null}
              </div>
            </form>
          </CardContent>
        </Card>

        <Card>
          <CardContent className="space-y-3 p-4">
            <div>
              <h2 className="text-[14px] font-medium tracking-[-0.03em]">
                Default placement
              </h2>
              <p className="mt-0.5 text-[11px] text-mut">
                Preselected when someone starts an agent.
              </p>
            </div>
            <PlacementChooser
              value={placement}
              onChange={(value) => {
                setPlacement(value)
                setPlacementSaved(false)
                setPlacementError(null)
              }}
              ariaLabel="Goal default placement"
              disabled={placementMutation.isPending}
            />
            {placementError ? (
              <p className="text-[11px] text-bad" role="alert">
                {placementError}
              </p>
            ) : null}
            <div className="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                size="sm"
                disabled={
                  placementMutation.isPending ||
                  placement === goal.default_placement
                }
                onClick={() => placementMutation.mutate(placement)}
              >
                {placementMutation.isPending ? 'Saving...' : 'Save placement'}
              </Button>
              {placementSaved ? (
                <span className="text-[11px] text-ok" role="status">
                  Saved.
                </span>
              ) : null}
            </div>
          </CardContent>
        </Card>

        <Card>
          <CardContent className="space-y-3 p-4">
            <div>
              <h2 className="text-[14px] font-medium tracking-[-0.03em]">
                Orchestrator model
              </h2>
              <p className="mt-0.5 text-[11px] text-mut">
                Model used by the goal thread's orchestrator. The default uses
                the minion's default model for a shared goal, otherwise the
                first available model.
              </p>
            </div>
            <div>
              <ModelPicker
                models={modelOptions}
                model={orchestratorModel}
                onChange={(value) => {
                  setOrchestratorModel(value)
                  setOrchestratorModelSaved(false)
                  setOrchestratorModelError(null)
                }}
                pending={modelsQuery.isPending}
                allowNone
                noneLabel="default"
                ariaLabel="Orchestrator model"
                placement="down"
              />
            </div>
            {orchestratorModelError ? (
              <p className="text-[11px] text-bad" role="alert">
                {orchestratorModelError}
              </p>
            ) : null}
            <div className="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                size="sm"
                disabled={orchestratorModelMutation.isPending}
                onClick={() => orchestratorModelMutation.mutate(orchestratorModel)}
              >
                {orchestratorModelMutation.isPending
                  ? 'Saving...'
                  : 'Save model'}
              </Button>
              {orchestratorModelSaved ? (
                <span className="text-[11px] text-ok" role="status">
                  Saved.
                </span>
              ) : null}
            </div>
          </CardContent>
        </Card>

        {goal.visibility === 'shared' ? (
          <Card>
            <CardContent className="space-y-3 p-4">
              <div>
                <h2 className="text-[14px] font-medium tracking-[-0.03em]">
                  Members
                </h2>
                <p className="mt-0.5 text-[11px] text-mut">
                  People who can follow and steer this shared goal.
                </p>
              </div>

              <ul className="divide-y divide-line overflow-hidden rounded-[4px] border border-line bg-bg">
                {goal.members.map((member) => {
                  const isCreator = member.user === goal.created_by
                  return (
                    <li
                      key={member.user}
                      className="flex flex-wrap items-center gap-2 px-3 py-2"
                    >
                      <div className="min-w-0 flex-1">
                        <div className="truncate text-[12px] text-fg">
                          {member.display_name || member.email}
                        </div>
                        <div className="truncate font-mono text-[10px] text-mut">
                          {member.email}
                        </div>
                      </div>
                      {isCreator ? (
                        <Badge variant="secondary">Creator</Badge>
                      ) : (
                        <Button
                          type="button"
                          size="sm"
                          variant="outline"
                          className="h-6 px-2 text-[10.5px]"
                          disabled={removeMutation.isPending}
                          aria-label={`Remove ${member.display_name || member.email}`}
                          onClick={() => {
                            setRemoveError(null)
                            removeMutation.mutate(member.user)
                          }}
                        >
                          Remove
                        </Button>
                      )}
                    </li>
                  )
                })}
              </ul>
              {removeError ? (
                <p className="text-[11px] text-bad" role="alert">
                  {removeError}
                </p>
              ) : null}

              <form onSubmit={handleAddMember} className="space-y-1.5">
                {canListMembers ? (
                  <>
                    <Label htmlFor="goal-settings-add-member">
                      Add from organisation
                    </Label>
                    {membersQuery.isPending ? (
                      <p className="text-[11px] text-mut">Loading members...</p>
                    ) : null}
                    {membersQuery.isError ? (
                      <p className="text-[11px] text-bad" role="alert">
                        {membersQuery.error instanceof Error
                          ? membersQuery.error.message
                          : 'Could not load organisation members.'}
                      </p>
                    ) : null}
                    <div className="flex flex-wrap items-center gap-2">
                      <select
                        id="goal-settings-add-member"
                        aria-label="Add member"
                        value={selectedUser}
                        onChange={(event) => {
                          setSelectedUser(event.target.value)
                          setAddError(null)
                        }}
                        disabled={
                          membersQuery.isPending ||
                          membersQuery.isError ||
                          availableMembers.length === 0
                        }
                        className="h-8 min-w-0 flex-1 basis-48 rounded-[4px] border border-line bg-panel px-2 font-mono text-[11px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:opacity-50"
                      >
                        <option value="">
                          {availableMembers.length === 0
                            ? 'Everyone is already a member'
                            : 'Choose a person'}
                        </option>
                        {availableMembers.map((member) => (
                          <option key={member.user} value={member.user}>
                            {member.display_name
                              ? `${member.display_name} · ${member.email}`
                              : member.email}
                          </option>
                        ))}
                      </select>
                      <Button
                        type="submit"
                        size="sm"
                        disabled={
                          addMutation.isPending || selectedUser === ''
                        }
                      >
                        {addMutation.isPending ? 'Adding...' : 'Add member'}
                      </Button>
                    </div>
                  </>
                ) : (
                  <>
                    <Label htmlFor="goal-settings-add-member-email">
                      Add member by email
                    </Label>
                    <div className="flex flex-wrap items-center gap-2">
                      <Input
                        id="goal-settings-add-member-email"
                        type="email"
                        value={memberEmail}
                        placeholder="name@example.com"
                        onChange={(event) => {
                          setMemberEmail(event.target.value)
                          setAddError(null)
                        }}
                        className="min-w-0 flex-1 basis-48"
                      />
                      <Button
                        type="submit"
                        size="sm"
                        disabled={
                          addMutation.isPending || memberEmail.trim() === ''
                        }
                      >
                        {addMutation.isPending ? 'Adding...' : 'Add member'}
                      </Button>
                    </div>
                  </>
                )}
                {addError ? (
                  <p className="text-[11px] text-bad" role="alert">
                    {addError}
                  </p>
                ) : null}
              </form>
            </CardContent>
          </Card>
        ) : null}

        <Card>
          <CardContent className="space-y-3 p-4">
            <div>
              <h2 className="text-[14px] font-medium tracking-[-0.03em]">
                Archive
              </h2>
              <p className="mt-0.5 text-[11px] text-mut">
                {goal.status === 'archived'
                  ? 'This goal is archived.'
                  : 'Archived goals are kept for their history but cannot start agents.'}
              </p>
            </div>
            <Button
              type="button"
              size="sm"
              variant="destructive"
              disabled={goal.status === 'archived'}
              onClick={() => {
                setArchiveError(null)
                setArchiveOpen(true)
              }}
            >
              Archive goal
            </Button>
          </CardContent>
        </Card>
      </div>

      {archiveOpen ? (
        <ConfirmDialog
          title="Archive goal?"
          description={
            <p>
              Archive{' '}
              <span className="font-medium text-fg">{goal.name}</span>? Agents
              will no longer start on this goal.
            </p>
          }
          confirmLabel="Archive goal"
          pendingLabel="Archiving..."
          pending={archiveMutation.isPending}
          error={archiveError}
          onCancel={() => {
            setArchiveOpen(false)
            setArchiveError(null)
          }}
          onConfirm={() => archiveMutation.mutate()}
        />
      ) : null}
    </div>
  )
}
