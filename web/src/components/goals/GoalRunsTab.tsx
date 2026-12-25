import { useInfiniteQuery, useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { getGoalRun, listGoalRuns } from '../../api'
import { useDocumentVisible } from '../../hooks/useDocumentVisible'
import { formatDateTime, formatDuration } from '../../lib/format'
import {
  goalPullRequestStateLabel,
  goalRunDurationLabel,
  goalRunStatusLabel,
  goalRunStatusVariant,
  goalRunSummary,
  goalTaskStatusLabel,
  goalTaskStatusVariant,
  updateGoalErrorMessage,
} from '../../lib/goals'
import { formatCost } from '../../lib/money'
import { cn } from '../../lib/utils'
import type { Goal, GoalRun } from '../../types'
import { MarkdownContent } from '../MarkdownContent'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'

interface GoalRunsTabProps {
  apiKey: string | null
  slug: string
  goal: Goal
  selectedRunNumber: number | null
  onSelectRun: (number: number | null) => void
}

export function GoalRunMeta({
  run,
  className,
}: {
  run: GoalRun
  className?: string
}) {
  const duration = goalRunDurationLabel(run)
  return (
    <div
      className={cn(
        'flex flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-[10px] text-mut',
        className,
      )}
    >
      <span title={formatDateTime(run.started_at)}>
        {formatDateTime(run.started_at)}
      </span>
      {duration ? (
        <span>
          {run.ended_at ? 'Took' : 'Running for'} {duration}
        </span>
      ) : null}
      <span>Computer time {formatDuration(run.active_compute_ms)}</span>
      <span>{formatCost(run.cost_micros)}</span>
    </div>
  )
}

export function GoalRunsTab({
  apiKey,
  slug,
  goal,
  selectedRunNumber,
  onSelectRun,
}: GoalRunsTabProps) {
  const pageVisible = useDocumentVisible()
  const runsQuery = useInfiniteQuery({
    queryKey: ['goal-runs', apiKey, goal.id],
    queryFn: ({ pageParam }) =>
      listGoalRuns(apiKey ?? '', goal.id, pageParam),
    initialPageParam: undefined as number | undefined,
    getNextPageParam: (lastPage) => lastPage.next_before ?? undefined,
    enabled: apiKey !== null && goal.id !== '',
    refetchInterval:
      selectedRunNumber === null && pageVisible ? 4000 : false,
  })
  const detailQuery = useQuery({
    queryKey: ['goal-run', apiKey, goal.id, selectedRunNumber],
    queryFn: () => getGoalRun(apiKey ?? '', goal.id, selectedRunNumber ?? 0),
    enabled:
      apiKey !== null && goal.id !== '' && selectedRunNumber !== null,
    refetchInterval: selectedRunNumber !== null && pageVisible ? 4000 : false,
  })

  const runs = runsQuery.data?.pages.flatMap((page) => page.runs) ?? []
  const run = detailQuery.data
  const headerLabel =
    selectedRunNumber !== null ? `Run #${selectedRunNumber}` : 'Runs'

  return (
    <div className="@container flex h-full min-h-0 flex-col">
      <div className="flex flex-none items-center justify-between gap-2 border-b border-line px-3 py-2">
        <span className="label-mono">{headerLabel}</span>
        {selectedRunNumber !== null ? (
          <Button
            type="button"
            size="sm"
            variant="outline"
            className="h-6 px-2 text-[10.5px]"
            onClick={() => onSelectRun(null)}
          >
            Back to runs
          </Button>
        ) : null}
      </div>

      {selectedRunNumber !== null ? (
        <div className="min-h-0 flex-1 overflow-y-auto px-3 py-3">
          {detailQuery.isPending ? (
            <p className="text-[12px] text-mut">Loading run...</p>
          ) : null}
          {detailQuery.isError ? (
            <p className="text-[12px] text-bad" role="alert">
              {updateGoalErrorMessage(
                detailQuery.error,
                'Failed to load the run.',
              )}
            </p>
          ) : null}
          {run ? (
            <div className="space-y-4">
              <div className="space-y-1">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="font-mono text-[11px] font-medium text-fg">
                    {`#${run.number}`}
                  </span>
                  <Badge variant={goalRunStatusVariant(run.status)}>
                    {goalRunStatusLabel(run.status)}
                  </Badge>
                  <span className="min-w-0 flex-1 basis-40 text-[12.5px] font-medium break-words">
                    {goalRunSummary(run)}
                  </span>
                </div>
                <GoalRunMeta run={run} />
              </div>

              <section aria-label="Run report" className="space-y-1.5">
                <div className="label-mono">Report</div>
                {run.status === 'running' ? (
                  <p className="text-[12px] text-mut">
                    The report will appear when this run ends.
                  </p>
                ) : run.report.trim() !== '' ? (
                  <div className="@container rounded-[4px] border border-line bg-panel px-3 py-3 text-[12.5px] break-words">
                    <MarkdownContent text={run.report} />
                  </div>
                ) : (
                  <p className="text-[12px] text-mut">No report was written.</p>
                )}
              </section>

              <section aria-label="Run tasks" className="space-y-1.5">
                <div className="label-mono">Tasks</div>
                {run.tasks.length === 0 ? (
                  <p className="text-[12px] text-mut">No tasks in this run.</p>
                ) : (
                  <ul className="space-y-2">
                    {run.tasks.map((task) => (
                      <li
                        key={task.number}
                        data-run-task-number={task.number}
                        className="rounded-[5px] border border-line bg-panel px-3 py-2"
                      >
                        <div className="flex flex-wrap items-start gap-x-2 gap-y-1">
                          <span className="shrink-0 font-mono text-[10.5px] text-mut">
                            {`T-${task.number}`}
                          </span>
                          <span className="min-w-0 flex-1 basis-40 text-[12.5px] break-words">
                            {task.title}
                          </span>
                          <Badge variant={goalTaskStatusVariant(task.status)}>
                            {goalTaskStatusLabel(task.status)}
                          </Badge>
                        </div>
                        {task.pull_request ? (
                          <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-[10px] text-mut">
                            {task.pull_request.url !== '' ? (
                              <a
                                href={task.pull_request.url}
                                target="_blank"
                                rel="noopener noreferrer"
                                className="break-all text-acc underline-offset-2 hover:underline"
                              >
                                {task.pull_request.repository}
                                {task.pull_request.number !== null
                                  ? `#${task.pull_request.number}`
                                  : ''}
                              </a>
                            ) : (
                              <span>
                                {task.pull_request.repository}
                                {task.pull_request.number !== null
                                  ? `#${task.pull_request.number}`
                                  : ''}
                              </span>
                            )}
                            <span>
                              {goalPullRequestStateLabel(
                                task.pull_request.state,
                              )}
                            </span>
                          </div>
                        ) : null}
                      </li>
                    ))}
                  </ul>
                )}
              </section>
            </div>
          ) : null}
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto px-3 py-3">
          {runsQuery.isPending ? (
            <p className="text-[12px] text-mut">Loading runs...</p>
          ) : null}
          {runsQuery.isError ? (
            <p className="text-[12px] text-bad" role="alert">
              {updateGoalErrorMessage(
                runsQuery.error,
                'Failed to load runs.',
              )}
            </p>
          ) : null}
          {runsQuery.isSuccess && runs.length === 0 ? (
            <div className="space-y-1 text-[12px] text-mut">
              <p>No runs yet.</p>
              {goal.next_run_at ? (
                <p>
                  {`The first run is due ${formatDateTime(goal.next_run_at)}.`}
                </p>
              ) : (
                <p>Runs open when a schedule fires.</p>
              )}
            </div>
          ) : null}
          <ul className="space-y-2">
            {runs.map((entry) => (
              <li key={entry.id} data-run-number={entry.number}>
                <Link
                  to="/p/$slug/goals/$goalId"
                  params={{ slug, goalId: goal.id }}
                  search={(prev) => ({ ...prev, run: entry.number })}
                  className="block rounded-[5px] border border-line bg-panel px-3 py-2 transition-colors outline-none hover:bg-panel2 focus-visible:ring-1 focus-visible:ring-acc"
                >
                  <div className="flex flex-wrap items-start gap-x-2 gap-y-1">
                    <span className="shrink-0 font-mono text-[11px] font-medium text-fg">
                      {`#${entry.number}`}
                    </span>
                    <span className="min-w-0 flex-1 basis-40 text-[12.5px] break-words">
                      {goalRunSummary(entry)}
                    </span>
                    <Badge variant={goalRunStatusVariant(entry.status)}>
                      {goalRunStatusLabel(entry.status)}
                    </Badge>
                  </div>
                  <GoalRunMeta run={entry} className="mt-1" />
                </Link>
              </li>
            ))}
          </ul>
          {runsQuery.hasNextPage ? (
            <div className="pt-3">
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={runsQuery.isFetchingNextPage}
                onClick={() => void runsQuery.fetchNextPage()}
              >
                {runsQuery.isFetchingNextPage ? 'Loading...' : 'Load more'}
              </Button>
            </div>
          ) : null}
        </div>
      )}
    </div>
  )
}
