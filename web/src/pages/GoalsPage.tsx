import { useQuery } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import { listGoals, listMinions } from '../api'
import { useAuth } from '../auth'
import { Badge } from '../components/ui/badge'
import { buttonVariants } from '../components/ui/button'
import { Card, CardContent } from '../components/ui/card'
import { useProjects } from '../hooks/useProjects'
import {
  goalStatusVariant,
  goalTaskProgress,
  goalVisibilityDescription,
  goalWaitingCount,
} from '../lib/goals'
import { formatCost } from '../lib/money'
import { currentProjectName, hasProjectChoice } from '../lib/projects'
import { cn } from '../lib/utils'

export function GoalsPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()
  const projectsQuery = useProjects()
  const projects = projectsQuery.data ?? []

  const goalsQuery = useQuery({
    queryKey: ['goals', apiKey, slug],
    queryFn: () => listGoals(apiKey ?? '', slug),
    enabled: apiKey !== null && slug !== '',
    refetchInterval: 5000,
  })

  const minionsQuery = useQuery({
    queryKey: ['minions', apiKey],
    queryFn: () => listMinions(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const goals = goalsQuery.data ?? []
  const minions = minionsQuery.data ?? []

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          {hasProjectChoice(projects, slug) ? (
            <div className="label-mono">
              {currentProjectName(projects, slug)}
            </div>
          ) : null}
          <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
            Goals
          </h1>
          <p className="mt-1 max-w-3xl text-[12px] text-mut">
            Outcome-level work, with tasks and the agents working on them.
          </p>
        </div>
        {goals.length > 0 ? (
          <Link
            to="/p/$slug/goals/new"
            params={{ slug }}
            className={cn(buttonVariants({ size: 'sm' }))}
          >
            New goal
          </Link>
        ) : null}
      </div>

      {goalsQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading goals...</p>
      ) : null}
      {goalsQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {goalsQuery.error instanceof Error
            ? goalsQuery.error.message
            : 'Failed to load goals.'}
        </p>
      ) : null}

      {goalsQuery.isSuccess && goals.length === 0 ? (
        <Card>
          <CardContent className="flex flex-col items-center gap-3 px-4 py-8 text-center">
            <p className="text-[13px] text-fg">No goals yet.</p>
            <p className="max-w-sm text-[12px] text-mut">
              A goal is shared, outcome-level work. Start one with a name and
              who it is for.
            </p>
            <Link
              to="/p/$slug/goals/new"
              params={{ slug }}
              className={cn(buttonVariants({ size: 'sm' }))}
            >
              New goal
            </Link>
          </CardContent>
        </Card>
      ) : null}

      <div className="space-y-2">
        {goals.map((goal) => {
          const progress = goalTaskProgress(goal.counts.tasks)
          const waiting = goalWaitingCount(goal.counts) > 0
          return (
            <Link
              key={goal.id}
              to="/p/$slug/goals/$goalId"
              params={{ slug, goalId: goal.id }}
              className="block rounded-[6px] border border-line bg-panel px-3 py-2.5 transition-colors hover:bg-panel2"
            >
              <div className="flex flex-wrap items-center gap-2">
                {waiting ? (
                  <span
                    aria-label="Needs you"
                    title="A task is blocked or waiting for review"
                    className="size-1.5 shrink-0 rounded-full bg-warn"
                  />
                ) : null}
                <span className="min-w-0 flex-1 truncate text-[13px] font-medium">
                  {goal.name}
                </span>
                <Badge variant={goalStatusVariant(goal.status)}>
                  {goal.status}
                </Badge>
              </div>
              <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 font-mono text-[10.5px] text-mut">
                <span>{goalVisibilityDescription(goal, minions)}</span>
                <span>
                  {progress.done} / {progress.total} tasks
                </span>
                <span>
                  {goal.counts.agents_running}{' '}
                  {goal.counts.agents_running === 1 ? 'agent' : 'agents'}{' '}
                  running
                </span>
                <span>{formatCost(goal.counts.cost_micros)}</span>
              </div>
            </Link>
          )
        })}
      </div>
    </div>
  )
}
