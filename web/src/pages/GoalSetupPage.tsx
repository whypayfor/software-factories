import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link, useNavigate, useParams } from '@tanstack/react-router'
import { useEffect, useMemo, useReducer, useState, type FormEvent } from 'react'
import { createGoal, listMinions, listTeams } from '../api'
import { useAuth } from '../auth'
import { PlacementChooser } from '../components/goals/PlacementChooser'
import { Button, buttonVariants } from '../components/ui/button'
import { Input } from '../components/ui/input'
import { Label } from '../components/ui/label'
import { useWhoami } from '../hooks/useWhoami'
import {
  buildCreateGoalRequest,
  canContinueGoalSetup,
  goalSetupReducer,
  initialGoalSetupState,
  readGoalSetupPreferences,
  resolveMinionSelection,
  usableGoalMinions,
  updateGoalErrorMessage,
  writeGoalSetupPreferences,
  type GoalSetupStorage,
} from '../lib/goals'
import {
  SETTINGS_PERMISSIONS,
  hasPermission,
} from '../lib/settings'
import { cn } from '../lib/utils'
import type { GoalVisibility } from '../types'

function browserStorage(): GoalSetupStorage | null {
  try {
    return window.localStorage
  } catch {
    return null
  }
}

const STEP_LABELS: readonly { step: 0 | 1 | 2; label: string }[] = [
  { step: 0, label: '1 Goal' },
  { step: 1, label: '2 Who' },
  { step: 2, label: '3 Where' },
]

const VISIBILITY_CHOICES: readonly {
  value: GoalVisibility
  title: string
  description: string
}[] = [
  {
    value: 'private',
    title: 'Private',
    description:
      'Only you. Runs as you, with your credentials and budget.',
  },
  {
    value: 'shared',
    title: 'Shared',
    description: 'Teammates can follow and steer it. Runs as a minion.',
  },
]

export function GoalSetupPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const whoamiQuery = useWhoami()
  const [state, dispatch] = useReducer(
    goalSetupReducer,
    null,
    () => initialGoalSetupState(readGoalSetupPreferences(browserStorage())),
  )
  const [formError, setFormError] = useState<string | null>(null)

  const minionsQuery = useQuery({
    queryKey: ['minions', apiKey],
    queryFn: () => listMinions(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const canManageMinions = hasPermission(
    whoamiQuery.data,
    SETTINGS_PERMISSIONS.serviceAccountsManage,
  )

  const teamsQuery = useQuery({
    queryKey: ['teams', apiKey],
    queryFn: () => listTeams(apiKey ?? ''),
    enabled: apiKey !== null && whoamiQuery.isSuccess && canManageMinions,
  })

  const usableMinions = useMemo(
    () =>
      usableGoalMinions(
        minionsQuery.data ?? [],
        whoamiQuery.data,
        teamsQuery.data ?? [],
      ),
    [minionsQuery.data, teamsQuery.data, whoamiQuery.data],
  )

  const usableIds = useMemo(
    () => usableMinions.map((minion) => minion.id),
    [usableMinions],
  )

  useEffect(() => {
    if (minionsQuery.isSuccess && usableMinions.length > 0) {
      const resolved = resolveMinionSelection(usableMinions, state.minionId)
      if (resolved !== state.minionId) {
        dispatch({ type: 'set-minion', minionId: resolved })
      }
    }
  }, [minionsQuery.isSuccess, state.minionId, usableMinions])

  useEffect(() => {
    writeGoalSetupPreferences(browserStorage(), {
      visibility: state.visibility,
      minionId: state.minionId,
      placement: state.placement,
    })
  }, [state.minionId, state.placement, state.visibility])

  const createMutation = useMutation({
    mutationFn: () =>
      createGoal(apiKey ?? '', slug, buildCreateGoalRequest(state)),
    onSuccess: (goal) => {
      writeGoalSetupPreferences(browserStorage(), {
        visibility: state.visibility,
        minionId: state.minionId,
        placement: state.placement,
      })
      void queryClient.invalidateQueries({ queryKey: ['goals', apiKey] })
      void navigate({
        to: '/p/$slug/goals/$goalId',
        params: { slug, goalId: goal.id },
      })
    },
    onError: (cause) => {
      setFormError(
        updateGoalErrorMessage(cause, 'Could not create the goal.'),
      )
    },
  })

  const canContinue = canContinueGoalSetup(state, usableIds)

  function advance() {
    if (!canContinue || createMutation.isPending) return
    setFormError(null)
    if (state.step < 2) {
      dispatch({ type: 'next' })
      return
    }
    createMutation.mutate()
  }

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    advance()
  }

  return (
    <div className="flex min-h-[70vh] flex-col items-center justify-center px-1 py-8">
      <div className="flex w-full max-w-xl flex-col items-center gap-5 text-center">
        <div
          aria-label="Setup progress"
          className="flex items-center gap-2 font-mono text-[9.5px] font-medium tracking-[0.08em] text-mut uppercase"
        >
          {STEP_LABELS.map((entry, index) => (
            <span key={entry.step} className="inline-flex items-center gap-2">
              {index > 0 ? (
                <span aria-hidden="true" className="h-px w-4 bg-line" />
              ) : null}
              {entry.step === state.step ? (
                <span className="text-fg" aria-current="step">
                  {entry.label}
                </span>
              ) : (
                <span>{entry.label}</span>
              )}
            </span>
          ))}
        </div>

        <form
          onSubmit={handleSubmit}
          className="flex w-full flex-col items-center gap-4"
        >
          {state.step === 0 ? (
            <div className="flex w-full max-w-[470px] flex-col items-center gap-3">
              <h1 className="text-lg font-medium tracking-[-0.035em] sm:text-xl">
                What is this goal?
              </h1>
              <p className="text-[12px] text-mut">
                Write it as an outcome, like "Billing runs on v2".
              </p>
              <div className="w-full space-y-1.5 text-left">
                <Label htmlFor="goal-setup-name">Goal name</Label>
                <Input
                  id="goal-setup-name"
                  value={state.name}
                  autoFocus
                  autoComplete="off"
                  onChange={(event) => {
                    dispatch({ type: 'set-name', name: event.target.value })
                    setFormError(null)
                  }}
                  placeholder="Billing runs on v2"
                />
              </div>
            </div>
          ) : null}

          {state.step === 1 ? (
            <div className="flex w-full flex-col items-center gap-3">
              <h1 className="text-lg font-medium tracking-[-0.035em] sm:text-xl">
                Who is this goal for?
              </h1>
              <div
                role="radiogroup"
                aria-label="Goal visibility"
                className="grid w-full max-w-[470px] gap-2 sm:grid-cols-2"
              >
                {VISIBILITY_CHOICES.map((choice) => {
                  const selected = state.visibility === choice.value
                  return (
                    <button
                      key={choice.value}
                      type="button"
                      role="radio"
                      aria-checked={selected}
                      onClick={() => {
                        dispatch({
                          type: 'set-visibility',
                          visibility: choice.value,
                        })
                        setFormError(null)
                      }}
                      className={cn(
                        'min-w-0 rounded-[5px] border bg-panel px-3 py-2.5 text-left transition-colors outline-none focus-visible:ring-1 focus-visible:ring-acc',
                        selected
                          ? 'border-acc [box-shadow:inset_0_0_0_1px_var(--acc)]'
                          : 'border-line hover:bg-panel2',
                      )}
                    >
                      <span className="block text-[12px] font-medium text-fg">
                        {choice.title}
                      </span>
                      <span className="mt-0.5 block text-[11px] leading-snug text-mut">
                        {choice.description}
                      </span>
                    </button>
                  )
                })}
              </div>
            </div>
          ) : null}

          {state.step === 2 ? (
            <div className="flex w-full max-w-[470px] flex-col gap-4 text-left">
              <h1 className="text-center text-lg font-medium tracking-[-0.035em] sm:text-xl">
                Where should agents run?
              </h1>

              {state.visibility === 'shared' ? (
                <div className="space-y-1.5">
                  <Label htmlFor="goal-setup-minion">Minion</Label>
                  {minionsQuery.isPending ? (
                    <p className="text-[11px] text-mut">Loading minions...</p>
                  ) : null}
                  {minionsQuery.isError ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {minionsQuery.error instanceof Error
                        ? minionsQuery.error.message
                        : 'Could not load minions.'}
                    </p>
                  ) : null}
                  {minionsQuery.isSuccess && usableMinions.length === 0 ? (
                    <p className="text-[11px] text-mut">
                      No minion you can use yet.
                    </p>
                  ) : null}
                  {usableMinions.length > 0 ? (
                    <>
                      <select
                        id="goal-setup-minion"
                        value={state.minionId}
                        onChange={(event) => {
                          dispatch({
                            type: 'set-minion',
                            minionId: event.target.value,
                          })
                          setFormError(null)
                        }}
                        className="h-8 w-full min-w-0 rounded-[4px] border border-line bg-panel px-2 font-mono text-[11px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc"
                      >
                        {usableMinions.map((minion) => (
                          <option key={minion.id} value={minion.id}>
                            {minion.name}
                          </option>
                        ))}
                      </select>
                      <p className="text-[10.5px] text-mut">
                        Shared goals run as this minion, with its credentials
                        and budget.
                      </p>
                    </>
                  ) : null}
                </div>
              ) : null}

              <div className="space-y-1.5">
                <Label>Default placement</Label>
                <PlacementChooser
                  value={state.placement}
                  onChange={(value) => {
                    dispatch({ type: 'set-placement', placement: value })
                    setFormError(null)
                  }}
                  ariaLabel="Where agents run"
                />
              </div>
            </div>
          ) : null}

          {formError ? (
            <p className="text-[11px] text-bad" role="alert">
              {formError}
            </p>
          ) : null}

          <div className="flex flex-wrap items-center justify-center gap-2">
            {state.step > 0 ? (
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={createMutation.isPending}
                onClick={() => {
                  setFormError(null)
                  dispatch({ type: 'back' })
                }}
              >
                Back
              </Button>
            ) : (
              <Link
                to="/p/$slug/goals"
                params={{ slug }}
                className={cn(buttonVariants({ size: 'sm', variant: 'outline' }))}
              >
                Cancel
              </Link>
            )}
            <Button
              type="submit"
              size="sm"
              disabled={!canContinue || createMutation.isPending}
            >
              {state.step < 2
                ? 'Continue'
                : createMutation.isPending
                  ? 'Creating...'
                  : 'Create goal'}
            </Button>
          </div>
        </form>
      </div>
    </div>
  )
}
