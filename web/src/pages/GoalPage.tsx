import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import {
  useCallback,
  useMemo,
  useState,
} from 'react'
import {
  getGoal,
  listGoalAgents,
  listGoalTasks,
  listMinions,
  updateGoal,
} from '../api'
import { useAuth } from '../auth'
import { ActivitySection } from '../components/ActivitySection'
import { ChatView } from '../components/ChatView'
import { GoalAgentsTab } from '../components/goals/GoalAgentsTab'
import { GoalSettingsTab } from '../components/goals/GoalSettingsTab'
import { GoalStatusStrip } from '../components/goals/GoalStatusStrip'
import { GoalTasksTab } from '../components/goals/GoalTasksTab'
import { StartAgentDialog } from '../components/goals/StartAgentDialog'
import { Badge } from '../components/ui/badge'
import { Button } from '../components/ui/button'
import { Tabs } from '../components/ui/tabs'
import { useChatSession } from '../hooks/useChatSession'
import { useDocumentVisible } from '../hooks/useDocumentVisible'
import { useWhoami } from '../hooks/useWhoami'
import {
  canReadActivity,
  type ActivityTarget,
} from '../lib/activity'
import {
  goalPollInterval,
  placementLabel,
  updateGoalErrorMessage,
} from '../lib/goals'
import {
  sessionStatusLabel,
  sessionStatusVariant,
} from '../lib/format'
import type {
  GoalAgent,
  GoalStatus,
  GoalTask,
  SessionEvent,
  SessionStatus,
} from '../types'

type GoalTab = 'tasks' | 'agents' | 'prs' | 'files' | 'activity' | 'settings'

interface GoalChatProps {
  apiKey: string | null
  slug: string
  goalId: string
  sessionId: string
  fallbackStatus: SessionStatus
}

function GoalChat({
  apiKey,
  slug,
  goalId,
  sessionId,
  fallbackStatus,
}: GoalChatProps) {
  const queryClient = useQueryClient()
  const onEvent = useCallback(
    (event: SessionEvent) => {
      if (
        event.type === 'session.ended' ||
        event.type === 'run.completed' ||
        event.type === 'run.failed'
      ) {
        void queryClient.invalidateQueries({
          queryKey: ['goal', apiKey, goalId],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-tasks', apiKey, goalId],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-agents', apiKey, goalId],
        })
      }
    },
    [apiKey, goalId, queryClient],
  )
  const chat = useChatSession({
    apiKey,
    sessionId,
    slug,
    fallbackStatus,
    onEvent,
  })
  return <ChatView chat={chat} />
}

export function GoalPage() {
  const params = useParams({ strict: false }) as {
    slug?: string
    goalId?: string
  }
  const slug = params.slug ?? ''
  const goalId = params.goalId ?? ''
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const whoamiQuery = useWhoami()
  const pageVisible = useDocumentVisible()
  const [activeTab, setActiveTab] = useState<GoalTab>('tasks')
  const [selectedAgentId, setSelectedAgentId] = useState<string | null>(null)
  const [startDialog, setStartDialog] = useState<{
    task: GoalTask | null
  } | null>(null)
  const [focusAddToken, setFocusAddToken] = useState(0)
  const [statusError, setStatusError] = useState<string | null>(null)

  const agentsQuery = useQuery({
    queryKey: ['goal-agents', apiKey, goalId],
    queryFn: () => listGoalAgents(apiKey ?? '', goalId),
    enabled: apiKey !== null && goalId !== '',
    refetchInterval: (query) =>
      goalPollInterval(query.state.data ?? [], pageVisible),
  })

  const agents = useMemo(() => agentsQuery.data ?? [], [agentsQuery.data])
  const pollWhileLive = goalPollInterval(agents, pageVisible)

  const goalQuery = useQuery({
    queryKey: ['goal', apiKey, goalId],
    queryFn: () => getGoal(apiKey ?? '', goalId),
    enabled: apiKey !== null && goalId !== '',
    refetchInterval: pollWhileLive,
  })

  const tasksQuery = useQuery({
    queryKey: ['goal-tasks', apiKey, goalId],
    queryFn: () => listGoalTasks(apiKey ?? '', goalId),
    enabled: apiKey !== null && goalId !== '',
    refetchInterval: pollWhileLive,
  })

  const minionsQuery = useQuery({
    queryKey: ['minions', apiKey],
    queryFn: () => listMinions(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const statusMutation = useMutation({
    mutationFn: (status: GoalStatus) =>
      updateGoal(apiKey ?? '', goalId, { status }),
    onSuccess: (saved) => {
      setStatusError(null)
      queryClient.setQueryData(['goal', apiKey, goalId], saved)
      void queryClient.invalidateQueries({ queryKey: ['goals', apiKey] })
      void queryClient.invalidateQueries({
        queryKey: ['goal-tasks', apiKey, goalId],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-agents', apiKey, goalId],
      })
    },
    onError: (cause) => {
      setStatusError(
        updateGoalErrorMessage(cause, 'Could not change the goal status.'),
      )
    },
  })

  const goal = goalQuery.data
  const tasks = tasksQuery.data ?? []
  const selectedAgent =
    agents.find((agent) => agent.id === selectedAgentId) ?? null
  const minion = goal
    ? ((minionsQuery.data ?? []).find(
        (entry) => entry.id === goal.minion_id,
      ) ?? null)
    : null

  const activityTarget: ActivityTarget | null = goal
    ? {
        kind: 'goal',
        id: goal.id,
        isMember:
          whoamiQuery.data?.principal.kind === 'user' &&
          goal.members.some(
            (member) =>
              member.user ===
              (whoamiQuery.data?.principal.kind === 'user'
                ? whoamiQuery.data.principal.id
                : ''),
          ),
      }
    : null

  function selectAgent(agentId: string) {
    setSelectedAgentId(agentId)
  }

  function handleStarted(agent: GoalAgent) {
    setStartDialog(null)
    setSelectedAgentId(agent.id)
  }

  function openNewTask() {
    setActiveTab('tasks')
    setFocusAddToken((value) => value + 1)
  }

  if (goalQuery.isPending) {
    return (
      <div className="space-y-3 p-4">
        <Link
          to="/p/$slug/goals"
          params={{ slug }}
          className="inline-block text-[11px] text-mut underline-offset-2 hover:text-fg hover:underline"
        >
          ← Goals
        </Link>
        <p className="text-[12px] text-mut">Loading goal...</p>
      </div>
    )
  }

  if (goalQuery.isError || !goal) {
    return (
      <div className="space-y-3 p-4">
        <Link
          to="/p/$slug/goals"
          params={{ slug }}
          className="inline-block text-[11px] text-mut underline-offset-2 hover:text-fg hover:underline"
        >
          ← Goals
        </Link>
        <p className="text-[12px] text-bad" role="alert">
          {goalQuery.error instanceof Error
            ? goalQuery.error.message
            : 'Failed to load the goal.'}
        </p>
      </div>
    )
  }

  const canReadGoalActivity =
    activityTarget !== null &&
    canReadActivity(whoamiQuery.data, activityTarget)

  return (
    <div className="flex h-[calc(100dvh-4rem)] min-h-0 w-full flex-col overflow-hidden bg-bg text-fg md:h-dvh">
      <GoalStatusStrip
        slug={slug}
        goal={goal}
        minions={minionsQuery.data ?? []}
        statusPending={statusMutation.isPending}
        error={statusError}
        onStatusChange={(status) => {
          setStatusError(null)
          statusMutation.mutate(status)
        }}
        onReview={() => setActiveTab('tasks')}
      />

      <div className="flex min-h-0 flex-1 flex-col lg:flex-row">
        {selectedAgent ? (
          <section
            aria-label="Agent chat"
            className="fixed inset-0 z-40 flex h-full min-h-0 w-full flex-col bg-bg lg:static lg:z-auto lg:w-[46%] lg:shrink-0 lg:border-r lg:border-line"
          >
            <div className="flex flex-none items-center gap-2 border-b border-line px-3 py-2">
              <div className="min-w-0 flex-1">
                <div className="flex min-w-0 items-center gap-2">
                  <h2
                    title={selectedAgent.title}
                    className="min-w-0 flex-1 truncate text-[13px] font-medium tracking-[-0.02em]"
                  >
                    {selectedAgent.title || 'Untitled agent'}
                  </h2>
                  <Badge variant={sessionStatusVariant(selectedAgent.status)}>
                    {sessionStatusLabel(selectedAgent.status)}
                  </Badge>
                </div>
                <div className="mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-[10px] text-mut">
                  {selectedAgent.task_number !== null ? (
                    <span>T-{selectedAgent.task_number}</span>
                  ) : (
                    <span>No task</span>
                  )}
                  <span className="break-all">{selectedAgent.model}</span>
                  <span>{placementLabel(selectedAgent.placement)}</span>
                </div>
              </div>
              <Button
                type="button"
                size="sm"
                variant="outline"
                className="lg:hidden"
                onClick={() => setSelectedAgentId(null)}
              >
                Close
              </Button>
            </div>
            <GoalChat
              key={selectedAgent.id}
              apiKey={apiKey}
              slug={slug}
              goalId={goal.id}
              sessionId={selectedAgent.id}
              fallbackStatus={selectedAgent.status}
            />
          </section>
        ) : (
          <section
            aria-label="Goal chat"
            className="flex flex-none flex-col border-b border-line bg-bg px-4 py-4 lg:min-h-0 lg:w-[46%] lg:flex-1 lg:justify-center lg:border-r lg:border-b-0 lg:px-6 lg:py-10"
          >
            <div className="mx-auto flex w-full max-w-md flex-col gap-2">
              <div className="label-mono">Chat</div>
              <h2 className="text-[15px] font-medium tracking-[-0.03em]">
                No agent selected
              </h2>
              <p className="text-[12px] text-mut">
                The orchestrator arrives in a later step. Agents are started
                from tasks; pick one on the right to read its chat.
              </p>
              <div className="pt-1">
                <Button type="button" size="sm" onClick={openNewTask}>
                  New task
                </Button>
              </div>
            </div>
          </section>
        )}

        <section
          aria-label="Goal panel"
          className="flex min-h-0 min-w-0 flex-1 flex-col"
        >
          <div className="flex-none px-3 pt-2">
            <Tabs
              ariaLabel="Goal sections"
              className="flex-wrap gap-x-3 gap-y-1"
              value={activeTab}
              onChange={setActiveTab}
              items={[
                { value: 'tasks', label: 'Tasks' },
                { value: 'agents', label: 'Agents' },
                {
                  value: 'prs',
                  label: (
                    <span className="inline-flex items-center gap-1">
                      Pull requests
                      <span className="font-mono text-[9px] text-mut">
                        coming
                      </span>
                    </span>
                  ),
                  disabled: true,
                  title: 'coming soon',
                },
                {
                  value: 'files',
                  label: (
                    <span className="inline-flex items-center gap-1">
                      Files
                      <span className="font-mono text-[9px] text-mut">
                        coming
                      </span>
                    </span>
                  ),
                  disabled: true,
                  title: 'coming soon',
                },
                { value: 'activity', label: 'Activity' },
                { value: 'settings', label: 'Settings' },
              ]}
            />
          </div>
          <div className="min-h-0 flex-1 overflow-hidden">
            {activeTab === 'tasks' ? (
              <GoalTasksTab
                apiKey={apiKey}
                goal={goal}
                tasks={tasks}
                agents={agents}
                pending={tasksQuery.isPending}
                error={tasksQuery.error}
                focusAddToken={focusAddToken}
                onSelectAgent={selectAgent}
                onStartAgent={(task) => setStartDialog({ task })}
              />
            ) : null}
            {activeTab === 'agents' ? (
              <GoalAgentsTab
                agents={agents}
                selectedAgentId={selectedAgentId}
                pending={agentsQuery.isPending}
                error={agentsQuery.error}
                onSelectAgent={selectAgent}
                onStartAgent={() => setStartDialog({ task: null })}
              />
            ) : null}
            {activeTab === 'activity' && activityTarget ? (
              <div className="h-full min-h-0 overflow-y-auto px-3 py-3">
                {canReadGoalActivity ? (
                  <ActivitySection
                    target={activityTarget}
                    whoami={whoamiQuery.data}
                  />
                ) : whoamiQuery.isPending ? (
                  <p className="text-[12px] text-mut">Loading activity...</p>
                ) : (
                  <p className="text-[12px] text-mut">
                    Activity is visible to goal members.
                  </p>
                )}
              </div>
            ) : null}
            {activeTab === 'settings' ? (
              <GoalSettingsTab
                key={goal.id}
                apiKey={apiKey}
                slug={slug}
                goal={goal}
              />
            ) : null}
          </div>
        </section>
      </div>

      {startDialog ? (
        <StartAgentDialog
          apiKey={apiKey}
          goal={goal}
          task={startDialog.task}
          minion={goal.visibility === 'shared' ? minion : null}
          onClose={() => setStartDialog(null)}
          onStarted={handleStarted}
        />
      ) : null}
    </div>
  )
}
