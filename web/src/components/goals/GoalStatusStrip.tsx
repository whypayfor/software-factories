import { Link } from '@tanstack/react-router'
import {
  goalLatestRunNumber,
  goalTaskCountsForRun,
  goalTaskProgress,
  goalVisibilityDescription,
  goalWaitingCount,
} from '../../lib/goals'
import { formatDateTime, formatDuration } from '../../lib/format'
import {
  orchestratorStatusLabel,
  type OrchestratorState,
} from '../../lib/goalThread'
import { formatCost } from '../../lib/money'
import { cn } from '../../lib/utils'
import type { Goal, GoalStatus, GoalTask, MinionRecord } from '../../types'

const STATUS_OPTIONS: readonly GoalStatus[] = ['active', 'paused', 'done']

interface GoalStatusStripProps {
  slug: string
  goal: Goal
  tasks: GoalTask[]
  minions: readonly MinionRecord[]
  statusPending: boolean
  error: string | null
  orchestrator: OrchestratorState
  stoppingOrchestrator: boolean
  onStopOrchestrator: () => void
  onOpenPanel: () => void
  onStatusChange: (status: GoalStatus) => void
  onReview: () => void
}

function TaskStatusBar({
  goal,
  tasks,
}: {
  goal: Goal
  tasks: GoalTask[]
}) {
  const latestRunNumber = goalLatestRunNumber(goal)
  const counts =
    latestRunNumber === null
      ? goal.counts.tasks
      : goalTaskCountsForRun(tasks, latestRunNumber)
  const progress = goalTaskProgress(counts)
  const segments = [
    { key: 'done', label: 'done', count: counts.done, className: 'bg-ok' },
    {
      key: 'in_progress',
      label: 'in progress',
      count: counts.in_progress,
      className: 'bg-acc',
    },
    {
      key: 'in_review',
      label: 'in review',
      count: counts.in_review,
      className: 'bg-warn',
    },
    {
      key: 'blocked',
      label: 'blocked',
      count: counts.blocked,
      className: 'bg-warn/60',
    },
    { key: 'todo', label: 'todo', count: counts.todo, className: 'bg-line' },
    {
      key: 'cancelled',
      label: 'cancelled',
      count: counts.cancelled,
      className: 'bg-mut/40',
    },
  ].filter((segment) => segment.count > 0)
  const summary = segments
    .map((segment) => `${segment.count} ${segment.label}`)
    .join(', ')

  return (
    <div className="flex items-center gap-2">
      <div
        role="img"
        aria-label={
          progress.total === 0 ? 'No tasks yet' : `Tasks: ${summary}`
        }
        className="flex h-1.5 w-24 overflow-hidden rounded-[2px] bg-panel2"
      >
        {progress.total === 0 ? (
          <div className="flex-1 bg-line" />
        ) : (
          segments.map((segment) => (
            <div
              key={segment.key}
              title={`${segment.count} ${segment.label}`}
              style={{ flexGrow: segment.count }}
              className={segment.className}
            />
          ))
        )}
      </div>
      <span className="font-mono text-[10.5px] whitespace-nowrap text-mut">
        {progress.done} / {progress.total} tasks
      </span>
    </div>
  )
}

export function GoalStatusStrip({
  slug,
  goal,
  tasks,
  minions,
  statusPending,
  error,
  orchestrator,
  stoppingOrchestrator,
  onStopOrchestrator,
  onOpenPanel,
  onStatusChange,
  onReview,
}: GoalStatusStripProps) {
  const waiting = goalWaitingCount(goal.counts)
  const statuses = STATUS_OPTIONS.includes(goal.status)
    ? STATUS_OPTIONS
    : [...STATUS_OPTIONS, goal.status]

  return (
    <header
      aria-label="Goal status"
      className="flex flex-none flex-col gap-1.5 border-b border-line bg-panel px-3 py-2 sm:px-4"
    >
      <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
        <div className="flex min-w-0 flex-1 basis-full flex-col gap-0.5 sm:basis-48">
          <div className="flex min-w-0 items-center gap-2">
            <Link
              to="/p/$slug/goals"
              params={{ slug }}
              aria-label="All goals"
              className="label-mono shrink-0 underline-offset-2 outline-none hover:text-fg hover:underline focus-visible:ring-1 focus-visible:ring-acc"
            >
              Goal
            </Link>
            <h1
              title={goal.name}
              className="min-w-0 flex-1 truncate text-[15px] font-medium tracking-[-0.03em]"
            >
              {goal.name}
            </h1>
          </div>
          <div className="font-mono text-[10px] text-mut">
            {goalVisibilityDescription(goal, minions)}
          </div>
        </div>

        <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
          <select
            aria-label="Goal status"
            value={goal.status}
            disabled={statusPending}
            onChange={(event) =>
              onStatusChange(event.target.value as GoalStatus)
            }
            className="h-7 rounded-[3px] border border-line bg-bg px-2 font-mono text-[10.5px] text-fg transition-colors outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:opacity-50"
          >
            {statuses.map((status) => (
              <option
                key={status}
                value={status}
                disabled={
                  status === 'archived' && goal.status === 'archived'
                }
              >
                {status}
              </option>
            ))}
          </select>

          <TaskStatusBar goal={goal} tasks={tasks} />

          <span className="font-mono text-[10.5px] whitespace-nowrap text-mut">
            Agents{' '}
            <span className="text-fg">{goal.counts.agents_running}</span> /{' '}
            {goal.max_agents}
          </span>

          <span className="font-mono text-[10.5px] whitespace-nowrap text-mut">
            Cost{' '}
            <span className="text-fg">
              {formatCost(goal.counts.cost_micros)}
            </span>
            {goal.max_cost_micros !== null
              ? ` / ${formatCost(goal.max_cost_micros)}`
              : ''}
          </span>

          <span className="font-mono text-[10.5px] whitespace-nowrap text-mut">
            Computer time{' '}
            <span className="text-fg">
              {formatDuration(goal.counts.active_compute_ms)}
            </span>
          </span>

          {goal.next_run_at && goal.status === 'active' ? (
            <span
              title={formatDateTime(goal.next_run_at)}
              className="font-mono text-[10.5px] text-mut"
            >
              Next run {formatDateTime(goal.next_run_at)}
            </span>
          ) : null}

          {waiting > 0 ? (
            <button
              type="button"
              onClick={onReview}
              className={cn(
                'inline-flex items-center gap-1.5 rounded-[3px] px-1 py-0.5 font-mono text-[10.5px] text-warn transition-colors outline-none hover:bg-panel2 focus-visible:ring-1 focus-visible:ring-acc',
              )}
            >
              <span
                aria-hidden="true"
                className="size-1.5 shrink-0 rounded-full bg-warn"
              />
              {waiting} waiting on you
            </button>
          ) : (
            <span className="font-mono text-[10.5px] text-mut">
              Nothing waiting
            </span>
          )}

          <span className="font-mono text-[10.5px] whitespace-nowrap text-mut">
            {orchestratorStatusLabel(orchestrator)}
          </span>
          {orchestrator === 'working' ? (
            <button
              type="button"
              disabled={stoppingOrchestrator}
              onClick={onStopOrchestrator}
              className="rounded-[3px] border border-line px-1.5 py-0.5 font-mono text-[10.5px] text-mut transition-colors outline-none hover:bg-panel2 hover:text-fg focus-visible:ring-1 focus-visible:ring-acc disabled:opacity-50"
            >
              {stoppingOrchestrator ? 'Stopping...' : 'Stop'}
            </button>
          ) : null}

          <button
            type="button"
            onClick={onOpenPanel}
            className="rounded-[3px] border border-line px-1.5 py-0.5 font-mono text-[10.5px] text-mut transition-colors outline-none hover:bg-panel2 hover:text-fg focus-visible:ring-1 focus-visible:ring-acc lg:hidden"
          >
            Goal panel
          </button>
        </div>
      </div>
      {error ? (
        <p className="text-[11px] text-bad" role="alert">
          {error}
        </p>
      ) : null}
    </header>
  )
}
