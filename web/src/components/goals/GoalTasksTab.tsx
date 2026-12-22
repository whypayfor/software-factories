import { useMutation, useQueryClient } from '@tanstack/react-query'
import {
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type FormEvent,
} from 'react'
import { createGoalTask, updateGoalTask } from '../../api'
import {
  goalBoardTasks,
  goalLatestRunNumber,
  goalTaskRunLabel,
  goalTaskStatusLabel,
  goalTaskStatusVariant,
  moveTaskRequest,
  updateGoalErrorMessage,
} from '../../lib/goals'
import {
  sessionStatusLabel,
  sessionStatusVariant,
} from '../../lib/format'
import type {
  Goal,
  GoalAgent,
  GoalTask,
  GoalTaskStatus,
} from '../../types'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'
import { Label } from '../ui/label'
import { Input } from '../ui/input'
import { Textarea } from '../ui/textarea'

const TASK_STATUSES: readonly GoalTaskStatus[] = [
  'todo',
  'in_progress',
  'blocked',
  'in_review',
  'done',
  'cancelled',
]

interface GoalTasksTabProps {
  apiKey: string | null
  goal: Goal
  tasks: GoalTask[]
  agents: GoalAgent[]
  pending: boolean
  error: unknown
  focusAddToken: number
  onSelectAgent: (agentId: string) => void
  onStartAgent: (task: GoalTask) => void
}

interface TaskEditorProps {
  apiKey: string | null
  goal: Goal
  task: GoalTask
  allTasks: GoalTask[]
  onClose: () => void
}

function TaskEditor({
  apiKey,
  goal,
  task,
  allTasks,
  onClose,
}: TaskEditorProps) {
  const queryClient = useQueryClient()
  const titleId = useId()
  const [title, setTitle] = useState(task.title)
  const [description, setDescription] = useState(task.description)
  const [status, setStatus] = useState<GoalTaskStatus>(task.status)
  const [dependsOn, setDependsOn] = useState<number[]>(task.depends_on)
  const [error, setError] = useState<string | null>(null)
  const otherTasks = useMemo(
    () =>
      allTasks
        .filter((entry) => entry.number !== task.number)
        .sort((a, b) => a.number - b.number),
    [allTasks, task.number],
  )

  const saveMutation = useMutation({
    mutationFn: () =>
      updateGoalTask(apiKey ?? '', goal.id, task.number, {
        title: title.trim(),
        description,
        status,
        depends_on: [...dependsOn].sort((a, b) => a - b),
      }),
    onSuccess: () => {
      setError(null)
      void queryClient.invalidateQueries({
        queryKey: ['goal', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-tasks', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-agents', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-runs', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-run', apiKey, goal.id],
      })
      onClose()
    },
    onError: (cause) => {
      setError(updateGoalErrorMessage(cause, 'Could not save the task.'))
    },
  })

  function toggleDependency(number: number) {
    setDependsOn((current) =>
      current.includes(number)
        ? current.filter((entry) => entry !== number)
        : [...current, number].sort((a, b) => a - b),
    )
    setError(null)
  }

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (saveMutation.isPending) return
    setError(null)
    saveMutation.mutate()
  }

  return (
    <form
      onSubmit={handleSubmit}
      className="space-y-3 border-t border-line bg-bg px-3 py-3"
    >
      <div className="space-y-1.5">
        <Label htmlFor={`${titleId}-title`}>Title</Label>
        <Input
          id={`${titleId}-title`}
          value={title}
          onChange={(event) => setTitle(event.target.value)}
          autoComplete="off"
        />
      </div>
      <div className="space-y-1.5">
        <Label htmlFor={`${titleId}-description`}>Description</Label>
        <TextareaField
          id={`${titleId}-description`}
          value={description}
          onChange={setDescription}
        />
      </div>
      <div className="grid gap-3 @xl:grid-cols-[160px_1fr]">
        <div className="space-y-1.5">
          <Label htmlFor={`${titleId}-status`}>Status</Label>
          <select
            id={`${titleId}-status`}
            value={status}
            onChange={(event) =>
              setStatus(event.target.value as GoalTaskStatus)
            }
            className="h-8 w-full min-w-0 rounded-[4px] border border-line bg-panel px-2 font-mono text-[11px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc"
          >
            {TASK_STATUSES.map((entry) => (
              <option key={entry} value={entry}>
                {goalTaskStatusLabel(entry)}
              </option>
            ))}
          </select>
        </div>
        <fieldset className="min-w-0 space-y-1.5">
          <legend className="font-mono text-[10px] font-medium tracking-[0.09em] text-mut uppercase">
            Dependencies
          </legend>
          {otherTasks.length === 0 ? (
            <p className="text-[11px] text-mut">No other tasks.</p>
          ) : (
            <div className="flex flex-wrap gap-2 pt-1">
              {otherTasks.map((entry) => (
                <label
                  key={entry.number}
                  className="inline-flex items-center gap-1.5 rounded-[3px] border border-line bg-panel px-2 py-1 font-mono text-[10.5px] text-fg"
                >
                  <input
                    type="checkbox"
                    checked={dependsOn.includes(entry.number)}
                    onChange={() => toggleDependency(entry.number)}
                    className="size-3.5 accent-[var(--acc)]"
                  />
                  T-{entry.number}
                </label>
              ))}
            </div>
          )}
        </fieldset>
      </div>
      <div className="space-y-1.5">
        <Label>Result</Label>
        {task.result.trim() !== '' ? (
          <pre className="max-h-48 overflow-auto rounded-[4px] border border-line bg-panel p-2 font-mono text-[11px] whitespace-pre-wrap break-words text-fg">
            {task.result}
          </pre>
        ) : (
          <p className="text-[11px] text-mut">No result yet.</p>
        )}
      </div>
      {error ? (
        <p className="text-[11px] text-bad" role="alert">
          {error}
        </p>
      ) : null}
      <div className="flex flex-wrap gap-2">
        <Button type="submit" size="sm" disabled={saveMutation.isPending}>
          {saveMutation.isPending ? 'Saving...' : 'Save task'}
        </Button>
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={saveMutation.isPending}
          onClick={onClose}
        >
          Cancel
        </Button>
      </div>
    </form>
  )
}

function TextareaField({
  id,
  value,
  onChange,
}: {
  id: string
  value: string
  onChange: (value: string) => void
}) {
  return (
    <Textarea
      id={id}
      rows={3}
      value={value}
      onChange={(event) => onChange(event.target.value)}
    />
  )
}

export function GoalTasksTab({
  apiKey,
  goal,
  tasks,
  agents,
  pending,
  error,
  focusAddToken,
  onSelectAgent,
  onStartAgent,
}: GoalTasksTabProps) {
  const queryClient = useQueryClient()
  const addInputRef = useRef<HTMLInputElement | null>(null)
  const [newTitle, setNewTitle] = useState('')
  const [createError, setCreateError] = useState<string | null>(null)
  const [orderError, setOrderError] = useState<string | null>(null)
  const [selectedNumber, setSelectedNumber] = useState<number | null>(null)
  const latestRunNumber = goalLatestRunNumber(goal)
  const boardTasks = useMemo(
    () => goalBoardTasks(tasks, latestRunNumber),
    [tasks, latestRunNumber],
  )

  useEffect(() => {
    if (focusAddToken > 0) addInputRef.current?.focus()
  }, [focusAddToken])

  const createMutation = useMutation({
    mutationFn: () =>
      createGoalTask(apiKey ?? '', goal.id, { title: newTitle.trim() }),
    onSuccess: () => {
      setNewTitle('')
      setCreateError(null)
      void queryClient.invalidateQueries({
        queryKey: ['goal', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-tasks', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-agents', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-runs', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-run', apiKey, goal.id],
      })
    },
    onError: (cause) => {
      setCreateError(updateGoalErrorMessage(cause, 'Could not add the task.'))
    },
  })

  const moveMutation = useMutation({
    mutationFn: (move: { number: number; after: number }) =>
      updateGoalTask(apiKey ?? '', goal.id, move.number, {
        after: move.after,
      }),
    onSuccess: () => {
      setOrderError(null)
      void queryClient.invalidateQueries({
        queryKey: ['goal', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-tasks', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-runs', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-run', apiKey, goal.id],
      })
    },
    onError: (cause) => {
      setOrderError(updateGoalErrorMessage(cause, 'Could not reorder tasks.'))
    },
  })

  function handleCreate(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (createMutation.isPending) return
    if (newTitle.trim() === '') return
    setCreateError(null)
    createMutation.mutate()
  }

  function moveTask(index: number, direction: 'up' | 'down') {
    const move = moveTaskRequest(boardTasks, index, direction)
    if (!move || moveMutation.isPending) return
    setOrderError(null)
    moveMutation.mutate(move)
  }

  return (
    <div className="@container flex h-full min-h-0 flex-col">
      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-3">
        {pending ? (
          <p className="text-[12px] text-mut">Loading tasks...</p>
        ) : null}
        {error ? (
          <p className="text-[12px] text-bad" role="alert">
            {error instanceof Error ? error.message : 'Failed to load tasks.'}
          </p>
        ) : null}
        {orderError ? (
          <p className="mb-2 text-[11px] text-bad" role="alert">
            {orderError}
          </p>
        ) : null}
        {!pending && !error && boardTasks.length === 0 ? (
          <p className="pb-2 text-[12px] text-mut">
            {latestRunNumber !== null && tasks.length > 0
              ? 'No tasks in the current run. Finished tasks from earlier runs are under Runs.'
              : 'No tasks yet. Add the first task below.'}
          </p>
        ) : null}

        <ol className="space-y-2">
          {boardTasks.map((task, index) => {
            const agent = task.agent
              ? agents.find((entry) => entry.id === task.agent?.session_id)
              : null
            const selected = selectedNumber === task.number
            const runLabel = goalTaskRunLabel(task, latestRunNumber)
            return (
              <li
                key={task.number}
                data-task-number={task.number}
                className="rounded-[5px] border border-line bg-panel"
              >
                <div className="flex flex-wrap items-start gap-x-2 gap-y-1.5 px-3 py-2">
                  <div className="flex min-w-0 flex-1 basis-56 items-start gap-2">
                    <span className="shrink-0 font-mono text-[10.5px] text-mut">
                      T-{task.number}
                    </span>
                    {runLabel ? (
                      <span className="shrink-0 rounded-[2px] border border-line bg-panel2 px-1 font-mono text-[9.5px] text-mut">
                        {runLabel}
                      </span>
                    ) : null}
                    <div className="min-w-0 flex-1">
                      <button
                        type="button"
                        aria-expanded={selected}
                        onClick={() =>
                          setSelectedNumber(selected ? null : task.number)
                        }
                        className="block w-full text-left text-[12.5px] font-medium break-words outline-none hover:text-acc focus-visible:ring-1 focus-visible:ring-acc"
                      >
                        {task.title}
                      </button>
                      <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-1 font-mono text-[10px] text-mut">
                        <Badge variant={goalTaskStatusVariant(task.status)}>
                          {goalTaskStatusLabel(task.status)}
                        </Badge>
                        {task.depends_on.length > 0 ? (
                          <span>
                            depends on{' '}
                            {task.depends_on
                              .map((number) => `T-${number}`)
                              .join(', ')}
                          </span>
                        ) : null}
                        {task.agent ? (
                          <button
                            type="button"
                            onClick={() =>
                              onSelectAgent(task.agent!.session_id)
                            }
                            className="inline-flex min-w-0 items-center gap-1.5 rounded-[3px] px-1 py-0.5 text-left text-[10px] text-mut outline-none hover:bg-panel2 hover:text-fg focus-visible:ring-1 focus-visible:ring-acc"
                          >
                            <span className="truncate">
                              {agent?.title || 'Agent'}
                            </span>
                            <Badge
                              variant={sessionStatusVariant(task.agent.status)}
                            >
                              {sessionStatusLabel(task.agent.status)}
                            </Badge>
                          </button>
                        ) : null}
                        {task.pull_request &&
                        task.pull_request.url !== '' ? (
                          <a
                            href={task.pull_request.url}
                            target="_blank"
                            rel="noopener noreferrer"
                            className="truncate text-acc underline-offset-2 hover:underline"
                          >
                            {task.pull_request.repository}
                            {task.pull_request.number !== null
                              ? `#${task.pull_request.number}`
                              : ''}
                          </a>
                        ) : null}
                      </div>
                    </div>
                  </div>

                  <div className="flex shrink-0 flex-wrap items-center gap-1">
                    <Button
                      type="button"
                      size="sm"
                      variant="ghost"
                      aria-label={`Move T-${task.number} up`}
                      title="Move up"
                      disabled={index === 0 || moveMutation.isPending}
                      onClick={() => moveTask(index, 'up')}
                      className="h-6 px-1.5"
                    >
                      ↑
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="ghost"
                      aria-label={`Move T-${task.number} down`}
                      title="Move down"
                      disabled={
                        index === boardTasks.length - 1 ||
                        moveMutation.isPending
                      }
                      onClick={() => moveTask(index, 'down')}
                      className="h-6 px-1.5"
                    >
                      ↓
                    </Button>
                    {task.status === 'todo' || task.status === 'blocked' ? (
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="h-6 px-2 text-[10.5px]"
                        onClick={() => onStartAgent(task)}
                      >
                        Start agent
                      </Button>
                    ) : null}
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      className="h-6 px-2 text-[10.5px]"
                      aria-expanded={selected}
                      onClick={() =>
                        setSelectedNumber(selected ? null : task.number)
                      }
                    >
                      {selected ? 'Close' : 'Edit'}
                    </Button>
                  </div>
                </div>
                {selected ? (
                  <TaskEditor
                    apiKey={apiKey}
                    goal={goal}
                    task={task}
                    allTasks={tasks.filter(
                      (entry) =>
                        boardTasks.includes(entry) ||
                        task.depends_on.includes(entry.number),
                    )}
                    onClose={() => setSelectedNumber(null)}
                  />
                ) : null}
              </li>
            )
          })}
        </ol>
      </div>

      <form
        onSubmit={handleCreate}
        className="flex-none border-t border-line bg-panel px-3 py-3"
      >
        <Label htmlFor="goal-new-task">Add a task</Label>
        <div className="mt-1.5 flex flex-wrap items-center gap-2">
          <Input
            ref={addInputRef}
            id="goal-new-task"
            value={newTitle}
            onChange={(event) => {
              setNewTitle(event.target.value)
              setCreateError(null)
            }}
            placeholder="Task title"
            autoComplete="off"
            className="min-w-0 flex-1 basis-48"
          />
          <Button
            type="submit"
            size="sm"
            disabled={createMutation.isPending || newTitle.trim() === ''}
          >
            {createMutation.isPending ? 'Adding...' : 'Add task'}
          </Button>
        </div>
        {createError ? (
          <p className="mt-1.5 text-[11px] text-bad" role="alert">
            {createError}
          </p>
        ) : null}
      </form>
    </div>
  )
}
