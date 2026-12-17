import {
  isLiveGoalAgent,
  placementLabel,
} from '../../lib/goals'
import {
  sessionStatusLabel,
  sessionStatusVariant,
} from '../../lib/format'
import { formatCost } from '../../lib/money'
import { cn } from '../../lib/utils'
import type { GoalAgent } from '../../types'
import { Dither } from '../Dither'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'

interface GoalAgentsTabProps {
  agents: GoalAgent[]
  selectedAgentId: string | null
  pending: boolean
  error: unknown
  onSelectAgent: (agentId: string) => void
  onStartAgent: () => void
}

export function GoalAgentsTab({
  agents,
  selectedAgentId,
  pending,
  error,
  onSelectAgent,
  onStartAgent,
}: GoalAgentsTabProps) {
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex flex-none items-center justify-between gap-2 border-b border-line px-3 py-2">
        <span className="label-mono">Goal agents</span>
        <Button type="button" size="sm" onClick={onStartAgent}>
          Start agent
        </Button>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-3">
        {pending ? (
          <p className="text-[12px] text-mut">Loading agents...</p>
        ) : null}
        {error ? (
          <p className="text-[12px] text-bad" role="alert">
            {error instanceof Error ? error.message : 'Failed to load agents.'}
          </p>
        ) : null}
        {!pending && !error && agents.length === 0 ? (
          <p className="text-[12px] text-mut">
            No agents yet. Start one from a task or start one without a task.
          </p>
        ) : null}
        <ul className="space-y-2">
          {agents.map((agent) => {
            const live = isLiveGoalAgent(agent)
            const selected = selectedAgentId === agent.id
            return (
              <li key={agent.id}>
                <button
                  type="button"
                  aria-pressed={selected}
                  onClick={() => onSelectAgent(agent.id)}
                  className={cn(
                    'block w-full rounded-[5px] border px-3 py-2 text-left transition-colors outline-none focus-visible:ring-1 focus-visible:ring-acc',
                    selected
                      ? 'border-acc bg-panel2'
                      : 'border-line bg-panel hover:bg-panel2',
                  )}
                >
                  <div className="flex min-w-0 items-center gap-2">
                    {live ? (
                      <Dither
                        kind="dot"
                        value={0.85}
                        className="size-2.5 shrink-0 animate-pulse rounded-full"
                      />
                    ) : null}
                    <span className="min-w-0 flex-1 truncate text-[12.5px] font-medium">
                      {agent.title || 'Untitled agent'}
                    </span>
                    <Badge variant={sessionStatusVariant(agent.status)}>
                      {sessionStatusLabel(agent.status)}
                    </Badge>
                  </div>
                  <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 font-mono text-[10px] text-mut">
                    <span>
                      {agent.task_number !== null
                        ? `T-${agent.task_number}`
                        : 'No task'}
                    </span>
                    <span className="break-all">{agent.model}</span>
                    <span>{placementLabel(agent.placement)}</span>
                    <span>{formatCost(agent.cost_micros)}</span>
                  </div>
                </button>
              </li>
            )
          })}
        </ul>
      </div>
    </div>
  )
}
