import { describe, expect, it } from 'vitest'
import {
  GOAL_THREAD_EXAMPLES,
  describeBoardToolCall,
  orchestratorState,
  orchestratorStatusLabel,
} from './goalThread'

describe('goal thread helpers', () => {
  it('reports whether the orchestrator is working, idle or not started', () => {
    expect(orchestratorState([])).toBe('not_started')
    expect(orchestratorState([
      { id: 'a', status: 'failed', started_at: '', ended_at: '' },
    ])).toBe('not_started')
    expect(orchestratorState([
      { id: 'a', status: 'idle', started_at: '', ended_at: null },
    ])).toBe('idle')
    expect(orchestratorState([
      { id: 'a', status: 'failed', started_at: '', ended_at: '' },
      { id: 'b', status: 'running', started_at: '', ended_at: null },
    ])).toBe('working')
    expect(orchestratorStatusLabel('working')).toBe('Orchestrator working')
    expect(orchestratorStatusLabel('idle')).toBe('Orchestrator idle')
    expect(orchestratorStatusLabel('not_started')).toBe(
      'Orchestrator not started',
    )
  })

  it('renders board tool calls as compact named rows', () => {
    expect(
      describeBoardToolCall({
        title: 'goal_task_create',
        output: 'created T-4 "Add retry to uploader"',
      }),
    ).toBe('Created T-4 "Add retry to uploader"')
    expect(
      describeBoardToolCall({
        title: 'goal_agent_start',
        output: 'ses_abc123',
      }),
    ).toBe('Started agent ses_abc123')
    expect(
      describeBoardToolCall({
        title: 'goal_agent_start T-2',
        output: 'ses_abc123',
      }),
    ).toBe('Started agent on T-2')
    expect(
      describeBoardToolCall({ title: 'goal_board_read', output: '' }),
    ).toBe('Reading the board')
    expect(
      describeBoardToolCall({
        title: 'goal_run_finish',
        output: 'finished run 3 as done',
      }),
    ).toBe('Finished run #3')
    expect(
      describeBoardToolCall({ title: 'bash', output: 'ok' }),
    ).toBeNull()
  })

  it('offers example outcomes for the empty thread', () => {
    expect(GOAL_THREAD_EXAMPLES.length).toBeGreaterThanOrEqual(2)
    expect(GOAL_THREAD_EXAMPLES.length).toBeLessThanOrEqual(3)
  })
})
