import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import type { GoalRun } from '../../types'
import { GoalRunMeta } from './GoalRunsTab'

function run(overrides: Partial<GoalRun> = {}): GoalRun {
  return {
    id: 'grun_1',
    number: 2,
    schedule_id: null,
    title: 'Nightly',
    trigger: 'manual',
    status: 'done',
    summary: 'Nightly run',
    started_at: '2026-12-22T09:00:00Z',
    ended_at: '2026-12-22T09:02:05Z',
    cost_micros: 1_250_000,
    active_compute_ms: (2 * 60 + 14) * 60_000,
    task_counts: {
      todo: 0,
      in_progress: 0,
      blocked: 0,
      in_review: 0,
      done: 0,
      cancelled: 0,
    },
    ...overrides,
  }
}

describe('goal run meta', () => {
  it('shows computer time beside cost on a run row', () => {
    const html = renderToStaticMarkup(createElement(GoalRunMeta, { run: run() }))
    expect(html).toContain('2 min')
    expect(html).toContain('Computer time 2 h 14 min')
    expect(html).toContain('$1.25')
  })

  it('shows Not recorded when computer time is missing', () => {
    const html = renderToStaticMarkup(
      createElement(GoalRunMeta, { run: run({ active_compute_ms: null }) }),
    )
    expect(html).toContain('Computer time Not recorded')
  })
})
