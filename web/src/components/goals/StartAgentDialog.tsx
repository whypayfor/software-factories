import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useEffect, useId, useMemo, useState, type FormEvent } from 'react'
import { listModels, startGoalAgent } from '../../api'
import {
  startAgentErrorMessage,
  taskPrompt,
} from '../../lib/goals'
import {
  modelOptionsFromModels,
  readStoredModel,
  resolveModelChoice,
  type ModelStorage,
} from '../../lib/model'
import type {
  Goal,
  GoalAgent,
  GoalTask,
  MinionRecord,
  Placement,
} from '../../types'
import { ModelPicker } from '../ModelPicker'
import { Button } from '../ui/button'
import { Label } from '../ui/label'
import { Textarea } from '../ui/textarea'
import { PlacementChooser } from './PlacementChooser'

interface StartAgentDialogProps {
  apiKey: string | null
  goal: Goal
  task: GoalTask | null
  minion: MinionRecord | null
  onClose: () => void
  onStarted: (agent: GoalAgent) => void
}

function browserStorage(): ModelStorage | null {
  try {
    return window.localStorage
  } catch {
    return null
  }
}

export function StartAgentDialog({
  apiKey,
  goal,
  task,
  minion,
  onClose,
  onStarted,
}: StartAgentDialogProps) {
  const queryClient = useQueryClient()
  const titleId = useId()
  const [prompt, setPrompt] = useState(() => taskPrompt(task))
  const [modelInput, setModelInput] = useState(() =>
    minion
      ? (minion.default_model ?? '')
      : readStoredModel(browserStorage()),
  )
  const [placement, setPlacement] = useState<Placement>(
    goal.default_placement,
  )
  const [instructions, setInstructions] = useState('')
  const [formError, setFormError] = useState<string | null>(null)

  useEffect(() => {
    const handleKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') onClose()
    }
    window.addEventListener('keydown', handleKey)
    return () => window.removeEventListener('keydown', handleKey)
  }, [onClose])

  const modelsQuery = useQuery({
    queryKey: ['models', apiKey],
    queryFn: () => listModels(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const modelOptions = useMemo(
    () => modelOptionsFromModels(modelsQuery.data ?? []),
    [modelsQuery.data],
  )

  const effectiveModel = minion
    ? minion.can_edit
      ? modelInput
      : (minion.default_model ?? '')
    : modelsQuery.isSuccess
      ? resolveModelChoice(modelOptions, modelInput)
      : modelInput

  const startMutation = useMutation({
    mutationFn: () => {
      const trimmedPrompt = prompt.trim()
      const trimmedInstructions = instructions.trim()
      return startGoalAgent(apiKey ?? '', goal.id, {
        ...(task ? { task: task.number } : {}),
        ...(trimmedPrompt ? { prompt: trimmedPrompt } : {}),
        model: effectiveModel.trim(),
        placement,
        ...(trimmedInstructions ? { instructions: trimmedInstructions } : {}),
      })
    },
    onSuccess: (agent) => {
      queryClient.setQueryData<GoalAgent[]>(
        ['goal-agents', apiKey, goal.id],
        (current) =>
          current
            ? [...current.filter((entry) => entry.id !== agent.id), agent]
            : [agent],
      )
      void queryClient.invalidateQueries({
        queryKey: ['goal', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-tasks', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-agents', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({ queryKey: ['goals', apiKey] })
      onStarted(agent)
    },
    onError: (cause) => {
      setFormError(startAgentErrorMessage(cause))
    },
  })

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (startMutation.isPending) return
    if (effectiveModel.trim() === '') {
      setFormError(
        minion && !minion.can_edit
          ? 'this minion has no default model'
          : 'choose a model',
      )
      return
    }
    if (minion && !minion.can_edit && minion.default_model === null) {
      setFormError('this minion has no default model')
      return
    }
    setFormError(null)
    startMutation.mutate()
  }

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-bg/80 p-3 sm:p-4">
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        className="flex max-h-[90dvh] w-full max-w-lg flex-col overflow-hidden rounded-[6px] border border-line bg-panel"
      >
        <div className="flex flex-none items-start justify-between gap-3 border-b border-line px-4 py-3">
          <div className="min-w-0">
            <h2
              id={titleId}
              className="text-[14px] font-medium tracking-[-0.03em]"
            >
              Start agent
            </h2>
            <p className="mt-0.5 truncate text-[11px] text-mut">
              {task
                ? `T-${task.number} · ${task.title}`
                : 'No task. The agent works on its own.'}
            </p>
          </div>
          <Button
            type="button"
            size="sm"
            variant="ghost"
            onClick={onClose}
            aria-label="Close"
          >
            Close
          </Button>
        </div>

        <form
          onSubmit={handleSubmit}
          className="min-h-0 flex-1 space-y-4 overflow-y-auto px-4 py-4"
        >
          <div className="space-y-1.5">
            <Label htmlFor="start-agent-prompt">Prompt</Label>
            <Textarea
              id="start-agent-prompt"
              rows={4}
              value={prompt}
              onChange={(event) => {
                setPrompt(event.target.value)
                setFormError(null)
              }}
              placeholder="What should this agent do?"
            />
          </div>

          <div className="space-y-1.5">
            <Label>Model</Label>
            <div>
              <ModelPicker
                models={modelOptions}
                model={effectiveModel}
                onChange={(value) => {
                  setModelInput(value)
                  setFormError(null)
                }}
                pending={minion === null && modelsQuery.isPending}
                disabled={Boolean(minion && !minion.can_edit)}
                allowNone={minion !== null}
                ariaLabel="Model"
                placement="down"
              />
            </div>
          </div>

          <div className="space-y-1.5">
            <Label>Placement</Label>
            <PlacementChooser
              value={placement}
              onChange={(value) => {
                setPlacement(value)
                setFormError(null)
              }}
              ariaLabel="Agent placement"
              disabled={startMutation.isPending}
            />
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="start-agent-instructions">
              Extra instructions
            </Label>
            <Textarea
              id="start-agent-instructions"
              rows={2}
              value={instructions}
              onChange={(event) => {
                setInstructions(event.target.value)
                setFormError(null)
              }}
              placeholder="Anything else this agent should know"
            />
          </div>

          {formError ? (
            <p className="text-[11px] text-bad" role="alert">
              {formError}
            </p>
          ) : null}

          <div className="flex flex-wrap justify-end gap-2">
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={startMutation.isPending}
              onClick={onClose}
            >
              Cancel
            </Button>
            <Button
              type="submit"
              size="sm"
              disabled={startMutation.isPending}
            >
              {startMutation.isPending ? 'Starting...' : 'Start agent'}
            </Button>
          </div>
        </form>
      </div>
    </div>
  )
}
