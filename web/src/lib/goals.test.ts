import { describe, expect, it } from 'vitest'
import {
  GOAL_SETUP_STORAGE_KEY,
  applyTaskMove,
  buildCreateGoalRequest,
  canContinueGoalSetup,
  goalPollInterval,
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
