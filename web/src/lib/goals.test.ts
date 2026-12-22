import { describe, expect, it } from 'vitest'
import {
  GOAL_SETUP_STORAGE_KEY,
  applyTaskMove,
  buildCreateGoalRequest,
  canContinueGoalSetup,
  formatRunDuration,
  goalBoardTasks,
  goalLatestRunNumber,
  goalPollInterval,
  goalRunDurationLabel,
  goalRunStatusLabel,
  goalRunSummary,
  goalTaskCountsForRun,
  goalTaskRunLabel,
  goalPullRequestChecksLabel,
  goalPullRequestReviewLabel,
  goalPullRequestSentence,
  goalTaskProgress,
  goalWaitingCount,
  hasLiveGoalAgents,
  initialGoalSetupState,
  goalSetupReducer,
  moveTaskRequest,
  readGoalSetupPreferences,
  resolveMinionSelection,
  startAgentErrorMessage,
  taskPrompt,
  writeGoalSetupPreferences,
  type GoalSetupStorage,
} from './goals'
import type { GoalRunStatus, GoalTaskStatus } from '../types'

function memoryStorage(initial: Record<string, string> = {}): GoalSetupStorage {
  const values = new Map(Object.entries(initial))
  return {
    getItem: (key) => values.get(key) ?? null,
    setItem: (key, value) => {
      values.set(key, value)
    },
  }
}

const tasks = [{ number: 1 }, { number: 2 }, { number: 3 }]

describe('goal setup flow state', () => {
  it('moves through name, who and where one step at a time', () => {
    let state = initialGoalSetupState({
      visibility: 'private',
      minionId: '',
      placement: 'fresh',
    })
    expect(state.step).toBe(0)
    state = goalSetupReducer(state, { type: 'next' })
    expect(state.step).toBe(0)

    state = goalSetupReducer(state, { type: 'set-name', name: 'Billing runs on v2' })
    state = goalSetupReducer(state, { type: 'next' })
    expect(state.step).toBe(1)

    state = goalSetupReducer(state, { type: 'set-visibility', visibility: 'shared' })
    state = goalSetupReducer(state, { type: 'next' })
    expect(state.step).toBe(2)

    state = goalSetupReducer(state, { type: 'back' })
    expect(state.step).toBe(1)
    state = goalSetupReducer(state, { type: 'back' })
    expect(state.step).toBe(0)
    state = goalSetupReducer(state, { type: 'back' })
    expect(state.step).toBe(0)
  })

  it('requires a name and a usable minion for a shared goal', () => {
    const privateState = initialGoalSetupState({
      visibility: 'private',
      minionId: '',
      placement: 'fresh',
    })
    expect(canContinueGoalSetup(privateState, [])).toBe(false)
    const named = goalSetupReducer(privateState, {
      type: 'set-name',
      name: '  ',
    })
    expect(canContinueGoalSetup(named, [])).toBe(false)

    const sharedState = {
      ...initialGoalSetupState({
        visibility: 'shared',
        minionId: '',
        placement: 'shared',
      }),
      step: 2 as const,
      name: 'Shared work',
    }
    expect(canContinueGoalSetup(sharedState, ['mnn_default'])).toBe(false)
    expect(
      canContinueGoalSetup(
        { ...sharedState, minionId: 'mnn_missing' },
        ['mnn_default'],
      ),
    ).toBe(false)
    expect(
      canContinueGoalSetup(
        { ...sharedState, minionId: 'mnn_default' },
        ['mnn_default'],
      ),
    ).toBe(true)
  })

  it('remembers visibility, minion and placement but not the goal name', () => {
    const storage = memoryStorage()
    writeGoalSetupPreferences(storage, {
      visibility: 'shared',
      minionId: 'mnn_1',
      placement: 'shared',
    })
    expect(readGoalSetupPreferences(storage)).toEqual({
      visibility: 'shared',
      minionId: 'mnn_1',
      placement: 'shared',
    })
    expect(readGoalSetupPreferences(memoryStorage())).toEqual({
      visibility: 'private',
      minionId: '',
      placement: 'fresh',
    })
    expect(
      readGoalSetupPreferences(
        memoryStorage({ [GOAL_SETUP_STORAGE_KEY]: '{not json' }),
      ),
    ).toEqual({
      visibility: 'private',
      minionId: '',
      placement: 'fresh',
    })
  })

  it('preselects the default minion when no usable remembered one exists', () => {
    const minions = [
      { id: 'mnn_one', is_default: false },
      { id: 'mnn_default', is_default: true },
    ]
    expect(resolveMinionSelection(minions, 'mnn_one')).toBe('mnn_one')
    expect(resolveMinionSelection(minions, 'mnn_missing')).toBe('mnn_default')
    expect(resolveMinionSelection(minions, '')).toBe('mnn_default')
    expect(resolveMinionSelection([], 'mnn_one')).toBe('')
  })

  it('builds a create request with a minion only for shared goals', () => {
    const shared = {
      ...initialGoalSetupState({
        visibility: 'shared',
        minionId: 'mnn_default',
        placement: 'shared',
      }),
      name: '  Billing runs on v2  ',
    }
    expect(buildCreateGoalRequest(shared)).toEqual({
      name: 'Billing runs on v2',
      visibility: 'shared',
      minion: 'mnn_default',
      default_placement: 'shared',
    })
    const privateState = {
      ...shared,
      visibility: 'private' as const,
      minionId: 'mnn_default',
    }
    expect(buildCreateGoalRequest(privateState)).toEqual({
      name: 'Billing runs on v2',
      visibility: 'private',
      default_placement: 'shared',
    })
  })
})

describe('goal task ordering', () => {
  it('moves a task down by placing it after the next task', () => {
    const move = moveTaskRequest(tasks, 0, 'down')
    expect(move).toEqual({ number: 1, after: 2 })
    expect(applyTaskMove(tasks, move!)).toEqual([2, 1, 3])
  })

  it('moves a task up one place', () => {
    const move = moveTaskRequest(tasks, 2, 'up')
    expect(move).toEqual({ number: 3, after: 1 })
    expect(applyTaskMove(tasks, move!)).toEqual([1, 3, 2])
  })

  it('moves the second task to the top by moving the first after it', () => {
    const move = moveTaskRequest(tasks, 1, 'up')
    expect(move).toEqual({ number: 1, after: 2 })
    expect(applyTaskMove(tasks, move!)).toEqual([2, 1, 3])
  })

  it('does nothing at the ends', () => {
    expect(moveTaskRequest(tasks, 0, 'up')).toBeNull()
    expect(moveTaskRequest(tasks, 2, 'down')).toBeNull()
    expect(moveTaskRequest(tasks, 9, 'down')).toBeNull()
  })
})

describe('goal display logic', () => {
  it('counts done out of all tasks and waiting on review or blocked', () => {
    const counts = {
      todo: 2,
      in_progress: 1,
      blocked: 1,
      in_review: 2,
      done: 4,
      cancelled: 1,
    }
    expect(goalTaskProgress(counts)).toEqual({ done: 4, total: 11 })
    expect(
      goalWaitingCount({
        tasks: counts,
        agents_running: 1,
        cost_micros: 0,
      }),
    ).toBe(3)
  })

  it('prefills the start agent prompt from title and description', () => {
    expect(taskPrompt(null)).toBe('')
    expect(taskPrompt({ title: 'Ship it', description: '' })).toBe('Ship it')
    expect(
      taskPrompt({ title: 'Ship it', description: 'Run the release' }),
    ).toBe('Ship it\n\nRun the release')
  })

  it('shows the server reason for a refused start instead of a generic error', () => {
    expect(
      startAgentErrorMessage(new Error('max_agents limit reached')),
    ).toBe('max_agents limit reached')
    expect(
      startAgentErrorMessage({ status: 409, message: 'task already has a live agent' }),
    ).toBe('task already has a live agent')
    expect(startAgentErrorMessage(null)).toBe('Could not start the agent.')
  })

  it('polls only while an agent is live and the page is visible', () => {
    const live = [{ status: 'running' as const }]
    const ended = [{ status: 'completed' as const }]
    expect(hasLiveGoalAgents(live)).toBe(true)
    expect(hasLiveGoalAgents(ended)).toBe(false)
    expect(goalPollInterval(live, true)).toBe(4000)
    expect(goalPollInterval(live, false)).toBe(false)
    expect(goalPollInterval(ended, true)).toBe(false)
  })
})


describe('goal pull request presentation', () => {
  it('labels checks and review quietly', () => {
    expect(goalPullRequestChecksLabel('none')).toBe('checks none')
    expect(goalPullRequestChecksLabel('pending')).toBe('checks pending')
    expect(goalPullRequestChecksLabel('success')).toBe('checks passed')
    expect(goalPullRequestChecksLabel('failure')).toBe('checks failed')
    expect(goalPullRequestReviewLabel('none')).toBe('review none')
    expect(goalPullRequestReviewLabel('review_required')).toBe(
      'review required',
    )
    expect(goalPullRequestReviewLabel('approved')).toBe('review approved')
    expect(goalPullRequestReviewLabel('changes_requested')).toBe(
      'changes requested',
    )
  })

  it('explains unknown and failed rows in a sentence', () => {
    expect(
      goalPullRequestSentence({ state: 'unknown', failure_reason: null }),
    ).toContain('did not clearly confirm')
    expect(
      goalPullRequestSentence({
        state: 'failed',
        failure_reason: 'Resource not accessible by integration',
      }),
    ).toBe(
      'Opening this pull request failed: Resource not accessible by integration.',
    )
    expect(
      goalPullRequestSentence({ state: 'failed', failure_reason: null }),
    ).toBe('Opening this pull request failed.')
    expect(
      goalPullRequestSentence({ state: 'open', failure_reason: null }),
    ).toBeNull()
  })
})


describe('goal runs and task filtering', () => {
  it('uses the open run number, else the latest run count', () => {
    expect(goalLatestRunNumber({ current_run: null, run_count: 0 })).toBeNull()
    expect(goalLatestRunNumber({ current_run: null, run_count: 4 })).toBe(4)
    expect(
      goalLatestRunNumber({
        current_run: {
          number: 2,
          title: 'Daily',
          started_at: '2026-12-22T09:00:00Z',
          cost_micros: 0,
        },
        run_count: 5,
      }),
    ).toBe(2)
  })

  it('shows only the latest run, tasks with no run and unfinished older tasks', () => {
    const make = (
      number: number,
      runNumber: number | null,
      status: GoalTaskStatus,
    ) => ({ number, run_number: runNumber, status })
    const tasks = [
      make(1, 1, 'done'),
      make(2, 2, 'in_review'),
      make(3, 2, 'done'),
      make(4, 3, 'done'),
      make(5, 3, 'in_progress'),
      make(6, null, 'todo'),
      make(7, 2, 'cancelled'),
    ]
    expect(goalBoardTasks(tasks, 3).map((task) => task.number)).toEqual([
      2, 4, 5, 6,
    ])
    expect(goalBoardTasks(tasks, null).map((task) => task.number)).toEqual([
      1, 2, 3, 4, 5, 6, 7,
    ])
    expect(goalTaskRunLabel(tasks[1]!, 3)).toBe('Run 2')
    expect(goalTaskRunLabel(tasks[4]!, 3)).toBeNull()
    expect(goalTaskRunLabel(tasks[5]!, 3)).toBeNull()
  })

  it('counts tasks only for the selected run', () => {
    const tasks = [
      { run_number: 2, status: 'done' as const },
      { run_number: 2, status: 'in_progress' as const },
      { run_number: 3, status: 'todo' as const },
    ]
    expect(goalTaskCountsForRun(tasks, 2)).toEqual({
      todo: 0,
      in_progress: 1,
      blocked: 0,
      in_review: 0,
      done: 1,
      cancelled: 0,
    })
  })

  it('formats run durations and running elapsed time', () => {
    expect(formatRunDuration(0)).toBe('0s')
    expect(formatRunDuration(45)).toBe('45s')
    expect(formatRunDuration(60)).toBe('1m')
    expect(formatRunDuration(125)).toBe('2m 5s')
    expect(formatRunDuration(3600)).toBe('1h')
    expect(formatRunDuration(3660)).toBe('1h 1m')
    expect(formatRunDuration(90_000)).toBe('1d 1h')
    expect(
      goalRunDurationLabel({
        status: 'done',
        started_at: '2026-12-22T09:00:00Z',
        ended_at: '2026-12-22T09:02:05Z',
      }),
    ).toBe('2m 5s')
    expect(
      goalRunDurationLabel(
        {
          status: 'running',
          started_at: '2026-12-22T09:00:00Z',
          ended_at: null,
        },
        new Date('2026-12-22T09:00:42Z').getTime(),
      ),
    ).toBe('42s')
  })

  it('labels and summarises each run status', () => {
    const statuses: GoalRunStatus[] = [
      'running',
      'done',
      'needs_person',
      'unfinished',
      'limit_reached',
    ]
    expect(statuses.map(goalRunStatusLabel)).toEqual([
      'Running',
      'Done',
      'Needs you',
      'Unfinished',
      'Limit reached',
    ])
    expect(
      goalRunSummary({
        status: 'running',
        title: 'Daily check',
        summary: '',
      }),
    ).toBe('Daily check')
    expect(
      goalRunSummary({
        status: 'done',
        title: 'Daily check',
        summary: 'All clear',
      }),
    ).toBe('All clear')
    expect(
      goalRunSummary({
        status: 'unfinished',
        title: 'Daily check',
        summary: '',
      }),
    ).toBe('Daily check')
  })
})
