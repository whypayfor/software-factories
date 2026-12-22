import type {
  Goal,
  GoalAgent,
  GoalCounts,
  GoalPullRequest,
  GoalPullRequestChecks,
  GoalPullRequestReview,
  GoalPullRequestState,
  GoalRun,
  GoalRunStatus,
  GoalStatus,
  GoalTask,
  GoalTaskCounts,
  GoalTaskStatus,
  GoalVisibility,
  MinionRecord,
  Placement,
  SessionStatus,
  Team,
  Whoami,
} from '../types'
import type { BadgeVariant } from './format'
import { mayUseMinion } from './minions'
import { SETTINGS_PERMISSIONS, hasPermission } from './settings'

export const GOAL_SETUP_STORAGE_KEY = 'sf.goal.setup'

export interface GoalSetupPreferences {
  visibility: GoalVisibility
  minionId: string
  placement: Placement
}

export interface GoalSetupStorage {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
}

export const DEFAULT_GOAL_SETUP_PREFERENCES: GoalSetupPreferences = {
  visibility: 'private',
  minionId: '',
  placement: 'fresh',
}

export function readGoalSetupPreferences(
  storage: GoalSetupStorage | null,
): GoalSetupPreferences {
  if (!storage) return { ...DEFAULT_GOAL_SETUP_PREFERENCES }
  try {
    const raw = storage.getItem(GOAL_SETUP_STORAGE_KEY)
    if (!raw) return { ...DEFAULT_GOAL_SETUP_PREFERENCES }
    const parsed = JSON.parse(raw) as Partial<Record<string, unknown>>
    const visibility: GoalVisibility =
      parsed.visibility === 'shared' ? 'shared' : 'private'
    const placement: Placement =
      parsed.placement === 'shared' ? 'shared' : 'fresh'
    const minionId =
      typeof parsed.minionId === 'string' ? parsed.minionId : ''
    return { visibility, minionId, placement }
  } catch {
    return { ...DEFAULT_GOAL_SETUP_PREFERENCES }
  }
}

export function writeGoalSetupPreferences(
  storage: GoalSetupStorage | null,
  preferences: GoalSetupPreferences,
): void {
  if (!storage) return
  try {
    storage.setItem(GOAL_SETUP_STORAGE_KEY, JSON.stringify(preferences))
  } catch {
    return
  }
}

export type GoalSetupStep = 0 | 1 | 2

export interface GoalSetupState {
  step: GoalSetupStep
  name: string
  visibility: GoalVisibility
  minionId: string
  placement: Placement
}

export type GoalSetupAction =
  | { type: 'set-name'; name: string }
  | { type: 'set-visibility'; visibility: GoalVisibility }
  | { type: 'set-minion'; minionId: string }
  | { type: 'set-placement'; placement: Placement }
  | { type: 'next' }
  | { type: 'back' }

export function initialGoalSetupState(
  preferences: GoalSetupPreferences,
): GoalSetupState {
  return {
    step: 0,
    name: '',
    visibility: preferences.visibility,
    minionId: preferences.minionId,
    placement: preferences.placement,
  }
}

export function goalSetupReducer(
  state: GoalSetupState,
  action: GoalSetupAction,
): GoalSetupState {
  switch (action.type) {
    case 'set-name':
      return { ...state, name: action.name }
    case 'set-visibility':
      return { ...state, visibility: action.visibility }
    case 'set-minion':
      return { ...state, minionId: action.minionId }
    case 'set-placement':
      return { ...state, placement: action.placement }
    case 'next':
      if (state.step === 0 && state.name.trim() === '') return state
      if (state.step === 0) return { ...state, step: 1 }
      if (state.step === 1) return { ...state, step: 2 }
      return state
    case 'back':
      if (state.step === 0) return state
      return { ...state, step: (state.step - 1) as GoalSetupStep }
  }
}

export function canContinueGoalSetup(
  state: GoalSetupState,
  usableMinionIds: readonly string[],
): boolean {
  if (state.step === 0) return state.name.trim() !== ''
  if (state.step === 1) return true
  if (state.visibility === 'shared') {
    return state.minionId !== '' && usableMinionIds.includes(state.minionId)
  }
  return true
}

export function resolveMinionSelection(
  minions: readonly Pick<MinionRecord, 'id' | 'is_default'>[],
  preferredId: string,
): string {
  if (preferredId && minions.some((minion) => minion.id === preferredId)) {
    return preferredId
  }
  return (
    minions.find((minion) => minion.is_default)?.id ??
    minions[0]?.id ??
    ''
  )
}

export function usableGoalMinions(
  minions: readonly MinionRecord[],
  whoami: Whoami | null | undefined,
  teams: readonly Team[] = [],
): MinionRecord[] {
  if (!whoami) return []
  if (!hasPermission(whoami, SETTINGS_PERMISSIONS.serviceAccountsManage)) {
    return [...minions]
  }
  return minions.filter((minion) => mayUseMinion(minion, whoami, teams))
}

export function buildCreateGoalRequest(state: GoalSetupState): {
  name: string
  visibility: GoalVisibility
  minion?: string
  default_placement: Placement
} {
  const request: {
    name: string
    visibility: GoalVisibility
    minion?: string
    default_placement: Placement
  } = {
    name: state.name.trim(),
    visibility: state.visibility,
    default_placement: state.placement,
  }
  if (state.visibility === 'shared') request.minion = state.minionId
  return request
}

export interface PlacementChoice {
  value: Placement
  title: string
  description: string
}

export const PLACEMENT_CHOICES: readonly PlacementChoice[] = [
  {
    value: 'fresh',
    title: 'Fresh computer',
    description: 'A new computer for each agent, destroyed when it ends.',
  },
  {
    value: 'shared',
    title: 'Shared computer',
    description: 'One shared computer for the goal, kept while it is active.',
  },
]

export function placementLabel(placement: Placement): string {
  return placement === 'shared' ? 'Shared computer' : 'Fresh computer'
}

export function goalVisibilityDescription(
  goal: Pick<Goal, 'visibility' | 'minion_id'>,
  minions: readonly Pick<MinionRecord, 'id' | 'name'>[],
): string {
  if (goal.visibility === 'private') return 'Private'
  const minion = minions.find((entry) => entry.id === goal.minion_id)
  return minion ? `Shared as ${minion.name}` : 'Shared'
}

export function taskPrompt(
  task: Pick<GoalTask, 'title' | 'description'> | null,
): string {
  if (!task) return ''
  const title = task.title.trim()
  const description = task.description.trim()
  if (!description) return title
  return `${title}\n\n${description}`
}

export interface TaskMoveRequest {
  number: number
  after: number
}

export function moveTaskRequest(
  tasks: readonly Pick<GoalTask, 'number'>[],
  index: number,
  direction: 'up' | 'down',
): TaskMoveRequest | null {
  if (index < 0 || index >= tasks.length) return null
  const current = tasks[index]
  if (!current) return null
  if (direction === 'up') {
    if (index === 0) return null
    if (index === 1) {
      const previous = tasks[0]
      if (!previous) return null
      return { number: previous.number, after: current.number }
    }
    const beforePrevious = tasks[index - 2]
    if (!beforePrevious) return null
    return { number: current.number, after: beforePrevious.number }
  }
  if (index === tasks.length - 1) return null
  const next = tasks[index + 1]
  if (!next) return null
  return { number: current.number, after: next.number }
}

export function applyTaskMove(
  tasks: readonly Pick<GoalTask, 'number'>[],
  move: TaskMoveRequest,
): number[] {
  const numbers = tasks.map((task) => task.number)
  const sourceIndex = numbers.indexOf(move.number)
  if (sourceIndex === -1) return numbers
  numbers.splice(sourceIndex, 1)
  const afterIndex = numbers.indexOf(move.after)
  if (afterIndex === -1) return tasks.map((task) => task.number)
  numbers.splice(afterIndex + 1, 0, move.number)
  return numbers
}

export function goalTaskProgress(counts: GoalTaskCounts): {
  done: number
  total: number
} {
  const total =
    counts.todo +
    counts.in_progress +
    counts.blocked +
    counts.in_review +
    counts.done +
    counts.cancelled
  return { done: counts.done, total }
}

export function goalWaitingCount(counts: GoalCounts): number {
  return counts.tasks.in_review + counts.tasks.blocked
}

export function goalStatusLabel(status: GoalStatus): string {
  return status
}

export function goalStatusVariant(status: GoalStatus): BadgeVariant {
  switch (status) {
    case 'active':
      return 'default'
    case 'paused':
      return 'warning'
    case 'done':
      return 'success'
    case 'archived':
      return 'outline'
  }
}

export function goalTaskStatusLabel(status: GoalTaskStatus): string {
  return status.replace(/_/g, ' ')
}

export function goalTaskStatusVariant(status: GoalTaskStatus): BadgeVariant {
  switch (status) {
    case 'todo':
      return 'outline'
    case 'in_progress':
      return 'default'
    case 'blocked':
    case 'in_review':
      return 'warning'
    case 'done':
      return 'success'
    case 'cancelled':
      return 'secondary'
  }
}

const LIVE_AGENT_STATUSES: readonly SessionStatus[] = [
  'starting',
  'running',
  'idle',
  'awaiting_approval',
]

export function isLiveGoalAgent(
  agent: Pick<GoalAgent, 'status'>,
): boolean {
  return LIVE_AGENT_STATUSES.includes(agent.status)
}

export function hasLiveGoalAgents(
  agents: readonly Pick<GoalAgent, 'status'>[],
): boolean {
  return agents.some(isLiveGoalAgent)
}

export function goalPollInterval(
  agents: readonly Pick<GoalAgent, 'status'>[],
  pageVisible: boolean,
  intervalMs = 4000,
): number | false {
  if (!pageVisible) return false
  return hasLiveGoalAgents(agents) ? intervalMs : false
}

export function startAgentErrorMessage(
  error: unknown,
  fallback = 'Could not start the agent.',
): string {
  if (error instanceof Error && error.message.trim() !== '') {
    return error.message
  }
  if (
    typeof error === 'object' &&
    error !== null &&
    'message' in error &&
    typeof error.message === 'string' &&
    error.message.trim() !== ''
  ) {
    return error.message
  }
  return fallback
}

export function updateGoalErrorMessage(
  error: unknown,
  fallback = 'Could not save the goal.',
): string {
  return startAgentErrorMessage(error, fallback)
}



export function goalLatestRunNumber(
  goal: Pick<Goal, 'current_run' | 'run_count'>,
): number | null {
  if (goal.current_run) return goal.current_run.number
  return goal.run_count > 0 ? goal.run_count : null
}

export function isFinishedGoalTaskStatus(status: GoalTaskStatus): boolean {
  return status === 'done' || status === 'cancelled'
}

export function goalBoardTasks<
  T extends Pick<GoalTask, 'run_number' | 'status'>,
>(tasks: readonly T[], latestRunNumber: number | null): T[] {
  if (latestRunNumber === null) return [...tasks]
  return tasks.filter((task) => {
    if (task.run_number === null) return true
    if (task.run_number >= latestRunNumber) return true
    return !isFinishedGoalTaskStatus(task.status)
  })
}

export function goalTaskRunLabel(
  task: Pick<GoalTask, 'run_number'>,
  latestRunNumber: number | null,
): string | null {
  if (task.run_number === null) return null
  if (latestRunNumber !== null && task.run_number === latestRunNumber) {
    return null
  }
  return `Run ${task.run_number}`
}

export function goalTaskCounts(
  tasks: readonly Pick<GoalTask, 'status'>[],
): GoalTaskCounts {
  const counts: GoalTaskCounts = {
    todo: 0,
    in_progress: 0,
    blocked: 0,
    in_review: 0,
    done: 0,
    cancelled: 0,
  }
  for (const task of tasks) counts[task.status] += 1
  return counts
}

export function goalTaskCountsForRun(
  tasks: readonly Pick<GoalTask, 'status' | 'run_number'>[],
  runNumber: number,
): GoalTaskCounts {
  return goalTaskCounts(
    tasks.filter((task) => task.run_number === runNumber),
  )
}

export function formatRunDuration(totalSeconds: number): string {
  const seconds = Math.max(0, Math.floor(totalSeconds))
  if (seconds < 60) return `${seconds}s`
  const minutes = Math.floor(seconds / 60)
  const remainingSeconds = seconds % 60
  if (minutes < 60) {
    return remainingSeconds === 0
      ? `${minutes}m`
      : `${minutes}m ${remainingSeconds}s`
  }
  const hours = Math.floor(minutes / 60)
  const remainingMinutes = minutes % 60
  if (hours < 24) {
    return remainingMinutes === 0
      ? `${hours}h`
      : `${hours}h ${remainingMinutes}m`
  }
  const days = Math.floor(hours / 24)
  const remainingHours = hours % 24
  return remainingHours === 0
    ? `${days}d`
    : `${days}d ${remainingHours}h`
}

export function goalRunDurationLabel(
  run: Pick<GoalRun, 'started_at' | 'ended_at' | 'status'>,
  now = Date.now(),
): string {
  const started = new Date(run.started_at).getTime()
  if (Number.isNaN(started)) return ''
  const ended = run.ended_at
    ? new Date(run.ended_at).getTime()
    : run.status === 'running'
      ? now
      : Number.NaN
  if (Number.isNaN(ended)) return ''
  return formatRunDuration((ended - started) / 1000)
}

export function goalRunStatusLabel(status: GoalRunStatus): string {
  switch (status) {
    case 'running':
      return 'Running'
    case 'done':
      return 'Done'
    case 'needs_person':
      return 'Needs you'
    case 'unfinished':
      return 'Unfinished'
    case 'limit_reached':
      return 'Limit reached'
  }
}

export function goalRunStatusVariant(status: GoalRunStatus): BadgeVariant {
  switch (status) {
    case 'running':
      return 'default'
    case 'done':
      return 'success'
    case 'needs_person':
      return 'warning'
    case 'unfinished':
      return 'outline'
    case 'limit_reached':
      return 'destructive'
  }
}

export function goalRunSummary(
  run: Pick<GoalRun, 'status' | 'summary' | 'title'>,
): string {
  const summary = run.summary.trim()
  if (run.status === 'running') {
    return run.title.trim() || summary || 'Running'
  }
  return summary || run.title.trim()
}

export function goalPullRequestStateLabel(state: GoalPullRequestState): string {
  return state
}

export function goalPullRequestChecksLabel(
  checks: GoalPullRequestChecks,
): string {
  switch (checks) {
    case 'none':
      return 'checks none'
    case 'pending':
      return 'checks pending'
    case 'success':
      return 'checks passed'
    case 'failure':
      return 'checks failed'
  }
}

export function goalPullRequestReviewLabel(
  review: GoalPullRequestReview,
): string {
  switch (review) {
    case 'none':
      return 'review none'
    case 'review_required':
      return 'review required'
    case 'approved':
      return 'review approved'
    case 'changes_requested':
      return 'changes requested'
  }
}

export function goalPullRequestSentence(
  pull: Pick<GoalPullRequest, 'state' | 'failure_reason'>,
): string | null {
  if (pull.state === 'unknown') {
    return 'GitHub did not clearly confirm whether this pull request was opened; the server is checking before it can be retried.'
  }
  if (pull.state === 'failed') {
    const reason = pull.failure_reason?.trim()
    if (reason) {
      const sentence = reason.endsWith('.') ? reason : `${reason}.`
      return `Opening this pull request failed: ${sentence}`
    }
    return 'Opening this pull request failed.'
  }
  if (pull.state === 'opening') {
    return 'The server is opening this pull request.'
  }
  return null
}
