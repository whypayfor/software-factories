import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  Link,
  useNavigate,
  useParams,
  useSearch,
} from '@tanstack/react-router'
import {
  useCallback,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
} from 'react'
import {
  cancelGoalThread,
  getGoal,
  getGoalThread,
  listGoalAgents,
  listGoalSchedules,
  listGoalTasks,
  listMinions,
  updateGoal,
} from '../api'
import { useAuth } from '../auth'
import { ActivitySection } from '../components/ActivitySection'
import { ChatView } from '../components/ChatView'
import { GoalAgentsTab } from '../components/goals/GoalAgentsTab'
import { GoalFilesTab } from '../components/goals/GoalFilesTab'
import { GoalPullRequestsTab } from '../components/goals/GoalPullRequestsTab'
import { GoalRunsTab } from '../components/goals/GoalRunsTab'
import { GoalSchedulesTab } from '../components/goals/GoalSchedulesTab'
import { GoalSettingsTab } from '../components/goals/GoalSettingsTab'
import { GoalStatusStrip } from '../components/goals/GoalStatusStrip'
import { GoalTasksTab } from '../components/goals/GoalTasksTab'
import { GoalThreadChat } from '../components/goals/GoalThreadChat'
import { StartAgentDialog } from '../components/goals/StartAgentDialog'
import { ConfirmDialog } from '../components/people/peopleUi'
import { Badge } from '../components/ui/badge'
import { Button } from '../components/ui/button'
import { SplitHandle } from '../components/ui/split-handle'
import { Tabs } from '../components/ui/tabs'
import { useChatSession } from '../hooks/useChatSession'
import { useDocumentVisible } from '../hooks/useDocumentVisible'
import { useMediaQuery } from '../hooks/useMediaQuery'
import { useWhoami } from '../hooks/useWhoami'
import {
  canReadActivity,
  type ActivityTarget,
} from '../lib/activity'
import { normalizeAbsolutePath, parentPath } from '../lib/files'
import {
  goalPollInterval,
  placementLabel,
  updateGoalErrorMessage,
} from '../lib/goals'
import { orchestratorState } from '../lib/goalThread'
import {
  sessionStatusLabel,
  sessionStatusVariant,
} from '../lib/format'
import {
  DEFAULT_SPLIT,
  clampSplit,
  readSplit,
  writeSplit,
} from '../lib/split'
import type {
  GoalAgent,
  GoalStatus,
  GoalTask,
  SessionEvent,
  SessionStatus,
} from '../types'

type GoalTab =
  | 'tasks'
  | 'runs'
  | 'agents'
  | 'prs'
  | 'schedules'
  | 'files'
  | 'activity'
  | 'settings'

interface GoalChatProps {
  apiKey: string | null
  slug: string
  goalId: string
  sessionId: string
  fallbackStatus: SessionStatus
}

function readInitialSplit(): number {
  if (typeof window === 'undefined') return DEFAULT_SPLIT
  try {
    return readSplit(window.localStorage)
  } catch {
    return DEFAULT_SPLIT
  }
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
        void queryClient.invalidateQueries({
          queryKey: ['goal-prs', apiKey, goalId],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-schedules', apiKey, goalId],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-thread', apiKey, goalId],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-runs', apiKey, goalId],
        })
        void queryClient.invalidateQueries({
          queryKey: ['goal-run', apiKey, goalId],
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
  const search = useSearch({ strict: false }) as {
    agent?: string
    dir?: string
    file?: string
    run?: number
  }
  const navigate = useNavigate()
  const slug = params.slug ?? ''
  const goalId = params.goalId ?? ''
  const selectedAgentId =
    typeof search.agent === 'string' && search.agent !== ''
      ? search.agent
      : null
  const selectedRunNumber =
    typeof search.run === 'number' && Number.isSafeInteger(search.run)
      ? search.run
      : null
  const filesFile =
    typeof search.file === 'string' && search.file !== ''
      ? normalizeAbsolutePath(search.file)
      : null
  const filesDir =
    typeof search.dir === 'string' && search.dir !== ''
      ? normalizeAbsolutePath(search.dir)
      : filesFile
        ? (parentPath(filesFile) ?? '/')
        : '/'
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const whoamiQuery = useWhoami()
  const pageVisible = useDocumentVisible()
  const isMobilePanel = useMediaQuery('(max-width: 1023px)')
  const [activeTab, setActiveTab] = useState<GoalTab>(() =>
    selectedRunNumber !== null
      ? 'runs'
      : search.dir || search.file
        ? 'files'
        : 'tasks',
  )
  const [panelOpen, setPanelOpen] = useState(
    () =>
      isMobilePanel && (Boolean(search.file) || selectedRunNumber !== null),
  )
  const [startDialog, setStartDialog] = useState<{
    task: GoalTask | null
  } | null>(null)
  const [statusError, setStatusError] = useState<string | null>(null)
  const [confirmDoneOpen, setConfirmDoneOpen] = useState(false)
  const [splitFraction, setSplitFraction] = useState(readInitialSplit)
  const [containerWidth, setContainerWidth] = useState(0)
  const layoutRef = useRef<HTMLDivElement | null>(null)
  const [layoutNode, setLayoutNode] = useState<HTMLDivElement | null>(null)
  const setLayoutRef = useCallback((node: HTMLDivElement | null) => {
    layoutRef.current = node
    setLayoutNode(node)
    if (node) setContainerWidth(node.getBoundingClientRect().width)
  }, [])
  const previewSplit = useCallback((next: number) => {
    layoutRef.current?.style.setProperty(
      '--goal-chat-width',
      `${next * 100}%`,
    )
  }, [])
  const commitSplit = useCallback((next: number) => {
    setSplitFraction(next)
    try {
      writeSplit(window.localStorage, next)
    } catch {
      return
    }
  }, [])

  useLayoutEffect(() => {
    if (!layoutNode) return
    const observer = new ResizeObserver((entries) => {
      const entry = entries[0]
      if (entry) setContainerWidth(entry.contentRect.width)
    })
    observer.observe(layoutNode)
    return () => observer.disconnect()
  }, [layoutNode])

  const agentsQuery = useQuery({
    queryKey: ['goal-agents', apiKey, goalId],
    queryFn: () => listGoalAgents(apiKey ?? '', goalId),
    enabled: apiKey !== null && goalId !== '',
    refetchInterval: (query) =>
      goalPollInterval(query.state.data ?? [], pageVisible),
  })

  const agents = useMemo(() => agentsQuery.data ?? [], [agentsQuery.data])
  const goalAgents = useMemo(
    () => agents.filter((agent) => agent.role === 'agent'),
    [agents],
  )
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

  const schedulesQuery = useQuery({
    queryKey: ['goal-schedules', apiKey, goalId],
    queryFn: () => listGoalSchedules(apiKey ?? '', goalId),
    enabled: apiKey !== null && goalId !== '',
    refetchInterval: pollWhileLive,
  })

  const threadQuery = useQuery({
    queryKey: ['goal-thread', apiKey, goalId],
    queryFn: () => getGoalThread(apiKey ?? '', goalId),
    enabled: apiKey !== null && goalId !== '',
    refetchInterval: pageVisible ? 2000 : false,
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
      setConfirmDoneOpen(false)
      queryClient.setQueryData(['goal', apiKey, goalId], saved)
      void queryClient.invalidateQueries({ queryKey: ['goals', apiKey] })
      void queryClient.invalidateQueries({
        queryKey: ['goal-tasks', apiKey, goalId],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-agents', apiKey, goalId],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-schedules', apiKey, goalId],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-thread', apiKey, goalId],
      })
    },
    onError: (cause) => {
      setStatusError(
        updateGoalErrorMessage(cause, 'Could not change the goal status.'),
      )
    },
  })

  const cancelThreadMutation = useMutation({
    mutationFn: () => cancelGoalThread(apiKey ?? '', goalId),
    onSuccess: () => {
      void queryClient.invalidateQueries({
        queryKey: ['goal-thread', apiKey, goalId],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-agents', apiKey, goalId],
      })
    },
    onError: (cause) => {
      setStatusError(
        updateGoalErrorMessage(cause, 'Could not stop the orchestrator.'),
      )
    },
  })

  const goal = goalQuery.data
  const tasks = tasksQuery.data ?? []
  const thread = threadQuery.data
  const selectedAgent =
    goalAgents.find((agent) => agent.id === selectedAgentId) ?? null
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

  function selectAgent(agentId: string | null) {
    setPanelOpen(false)
    const nextSearch: { agent?: string; dir?: string; file?: string } = {}
    if (typeof search.dir === 'string' && search.dir !== '') {
      nextSearch.dir = search.dir
    }
    if (typeof search.file === 'string' && search.file !== '') {
      nextSearch.file = search.file
    }
    if (agentId) nextSearch.agent = agentId
    void navigate({
      to: '/p/$slug/goals/$goalId',
      params: { slug, goalId },
      search: nextSearch,
    })
  }

  function handleStarted(agent: GoalAgent) {
    setStartDialog(null)
    selectAgent(agent.id)
  }

  function selectRun(runNumber: number | null) {
    setActiveTab('runs')
    const nextSearch: {
      agent?: string
      dir?: string
      file?: string
      run?: number
    } = {}
    if (typeof search.agent === 'string' && search.agent !== '') {
      nextSearch.agent = search.agent
    }
    if (typeof search.dir === 'string' && search.dir !== '') {
      nextSearch.dir = search.dir
    }
    if (typeof search.file === 'string' && search.file !== '') {
      nextSearch.file = search.file
    }
    if (runNumber !== null) nextSearch.run = runNumber
    void navigate({
      to: '/p/$slug/goals/$goalId',
      params: { slug, goalId },
      search: nextSearch,
    })
  }

  function changeTab(next: GoalTab) {
    if (next !== 'runs' && selectedRunNumber !== null) {
      const nextSearch: {
        agent?: string
        dir?: string
        file?: string
      } = {}
      if (typeof search.agent === 'string' && search.agent !== '') {
        nextSearch.agent = search.agent
      }
      if (typeof search.dir === 'string' && search.dir !== '') {
        nextSearch.dir = search.dir
      }
      if (typeof search.file === 'string' && search.file !== '') {
        nextSearch.file = search.file
      }
      void navigate({
        to: '/p/$slug/goals/$goalId',
        params: { slug, goalId },
        search: nextSearch,
      })
    }
    setActiveTab(next)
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

  const activeGoal = goal
  const canReadGoalActivity =
    activityTarget !== null &&
    canReadActivity(whoamiQuery.data, activityTarget)
  const orchestrator = orchestratorState(thread?.sessions ?? [])
  const schedules = schedulesQuery.data ?? []
  const hasRunsTab = activeGoal.run_count > 0 || schedules.length > 0
  const hasEnabledSchedules = schedules.some((schedule) => schedule.enabled)
  const shownTab: GoalTab =
    selectedRunNumber !== null ? 'runs' : activeTab
  const tabItems = [
    { value: 'tasks' as const, label: 'Tasks' },
    ...(hasRunsTab ? [{ value: 'runs' as const, label: 'Runs' }] : []),
    { value: 'agents' as const, label: 'Agents' },
    { value: 'prs' as const, label: 'Pull requests' },
    { value: 'schedules' as const, label: 'Schedules' },
    { value: 'files' as const, label: 'Files' },
    { value: 'activity' as const, label: 'Activity' },
    { value: 'settings' as const, label: 'Settings' },
  ]

  function renderPanel() {
    return (
      <>
        <div className="flex-none px-3 pt-2">
          <Tabs
            ariaLabel="Goal sections"
            className="flex-wrap gap-x-3 gap-y-1"
            value={shownTab}
            onChange={changeTab}
            items={tabItems}
          />
        </div>
        <div className="min-h-0 flex-1 overflow-hidden">
          {shownTab === 'tasks' ? (
            <GoalTasksTab
              apiKey={apiKey}
              goal={activeGoal}
              tasks={tasks}
              agents={goalAgents}
              pending={tasksQuery.isPending}
              error={tasksQuery.error}
              focusAddToken={0}
              onSelectAgent={(agentId) => selectAgent(agentId)}
              onStartAgent={(task) => setStartDialog({ task })}
            />
          ) : null}
          {shownTab === 'runs' ? (
            <GoalRunsTab
              apiKey={apiKey}
              slug={slug}
              goal={activeGoal}
              selectedRunNumber={selectedRunNumber}
              onSelectRun={selectRun}
            />
          ) : null}
          {shownTab === 'agents' ? (
            <GoalAgentsTab
              agents={goalAgents}
              selectedAgentId={selectedAgentId}
              pending={agentsQuery.isPending}
              error={agentsQuery.error}
              onSelectAgent={(agentId) => selectAgent(agentId)}
              onStartAgent={() => setStartDialog({ task: null })}
            />
          ) : null}
          {shownTab === 'prs' ? (
            <GoalPullRequestsTab
              apiKey={apiKey}
              slug={slug}
              goal={activeGoal}
              agents={agents}
              pollInterval={pollWhileLive}
            />
          ) : null}
          {shownTab === 'schedules' ? (
            <GoalSchedulesTab
              apiKey={apiKey}
              goal={activeGoal}
              pollInterval={pollWhileLive}
            />
          ) : null}
          {shownTab === 'files' ? (
            <GoalFilesTab
              apiKey={apiKey}
              goal={activeGoal}
              agents={goalAgents}
              pollInterval={pollWhileLive}
              dir={filesDir}
              filePath={filesFile}
              onNavigate={(next) => {
                const nextSearch: {
                  agent?: string
                  dir: string
                  file?: string
                } = { dir: next.dir }
                if (selectedAgentId) nextSearch.agent = selectedAgentId
                if (next.file) nextSearch.file = next.file
                void navigate({
                  to: '/p/$slug/goals/$goalId',
                  params: { slug, goalId },
                  search: nextSearch,
                  replace: true,
                })
              }}
              onSelectAgent={(agentId) => selectAgent(agentId)}
            />
          ) : null}
          {shownTab === 'activity' && activityTarget ? (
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
          {shownTab === 'settings' ? (
            <GoalSettingsTab
              key={activeGoal.id}
              apiKey={apiKey}
              slug={slug}
              goal={activeGoal}
            />
          ) : null}
        </div>
      </>
    )
  }

  const effectiveSplit =
    containerWidth > 0
      ? clampSplit(splitFraction, containerWidth)
      : splitFraction
  const layoutStyle = {
    '--goal-chat-width': `${effectiveSplit * 100}%`,
  } as CSSProperties

  return (
    <div className="flex h-[calc(100dvh-4rem)] min-h-0 w-full flex-col overflow-hidden bg-bg text-fg md:h-dvh">
      <GoalStatusStrip
        slug={slug}
        goal={goal}
        tasks={tasks}
        minions={minionsQuery.data ?? []}
        statusPending={statusMutation.isPending}
        error={statusError}
        orchestrator={orchestrator}
        stoppingOrchestrator={cancelThreadMutation.isPending}
        onStopOrchestrator={() => {
          setStatusError(null)
          cancelThreadMutation.mutate()
        }}
        onOpenPanel={() => setPanelOpen(true)}
        onStatusChange={(status) => {
          setStatusError(null)
          if (status === 'done' && hasEnabledSchedules) {
            setConfirmDoneOpen(true)
            return
          }
          statusMutation.mutate(status)
        }}
        onReview={() => {
          changeTab('tasks')
          setPanelOpen(true)
        }}
      />

      <div
        ref={setLayoutRef}
        style={layoutStyle}
        className="relative flex min-h-0 flex-1 flex-col lg:flex-row"
      >
        {selectedAgent ? (
          <section
            aria-label="Agent chat"
            className="flex min-h-0 w-full flex-col bg-bg lg:w-[var(--goal-chat-width)] lg:shrink-0 lg:min-w-0"
          >
            <div className="flex flex-none items-center gap-2 border-b border-line px-3 py-2">
              <Button
                type="button"
                size="sm"
                variant="outline"
                onClick={() => selectAgent(null)}
              >
                Back to thread
              </Button>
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
            className="flex min-h-0 w-full flex-col border-b border-line bg-bg lg:w-[var(--goal-chat-width)] lg:shrink-0 lg:min-w-0 lg:border-b-0"
          >
            <div className="flex flex-none items-center justify-between border-b border-line px-4 py-2 sm:px-6">
              <span className="label-mono">Thread</span>
            </div>
            <GoalThreadChat
              apiKey={apiKey}
              slug={slug}
              goal={goal}
              onOpenRun={() => setPanelOpen(true)}
              thread={thread}
              pending={threadQuery.isPending}
              error={threadQuery.error}
            />
          </section>
        )}

        <SplitHandle
          fraction={effectiveSplit}
          containerWidth={containerWidth}
          onPreview={previewSplit}
          onCommit={commitSplit}
        />

        <section
          aria-label="Goal panel"
          className="hidden min-h-0 min-w-0 flex-1 flex-col lg:flex"
        >
          {renderPanel()}
        </section>

        {panelOpen ? (
          <div
            role="dialog"
            aria-modal="true"
            aria-label="Goal panel"
            className="fixed inset-0 z-50 flex flex-col bg-bg lg:hidden"
          >
            <div className="flex flex-none items-center justify-between border-b border-line px-3 py-2">
              <span className="label-mono">Goal panel</span>
              <Button
                type="button"
                size="sm"
                variant="outline"
                onClick={() => setPanelOpen(false)}
              >
                Close
              </Button>
            </div>
            {renderPanel()}
          </div>
        ) : null}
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

      {confirmDoneOpen ? (
        <ConfirmDialog
          title="Mark goal done?"
          description={
            <p>
              Mark{' '}
              <span className="font-medium text-fg">{goal.name}</span> done?
              Its scheduled runs will be skipped.
            </p>
          }
          confirmLabel="Mark done"
          pendingLabel="Saving..."
          pending={statusMutation.isPending}
          error={statusError}
          onCancel={() => {
            setConfirmDoneOpen(false)
            setStatusError(null)
          }}
          onConfirm={() => {
            setStatusError(null)
            statusMutation.mutate('done')
          }}
        />
      ) : null}
    </div>
  )
}
