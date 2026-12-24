import { describe, expect, it } from 'vitest'
import type { SessionEvent, SessionResponse } from '../types'
import { filterChats, summarizeChatEvents } from './chats'

function chat(
  id: string,
  title: string,
  status: SessionResponse['status'],
): SessionResponse {
  return {
    id,
    org_id: 'org_1',
    project_id: 'prj_1',
    created_by: { kind: 'user', id: 'usr_1' },
    computer_id: null,
    agent: 'opencode',
    model: 'fake/fake-model',
    status,
    title,
    created_at: '2026-01-01T00:00:00Z',
    cost_micros: 0,
    active_compute_ms: null,
  }
}

function usageEvent(seq: number, ts: string, costMicros: number): SessionEvent {
  return {
    session_id: 'ses_1',
    seq,
    run_id: null,
    ts,
    type: 'model.usage',
    payload: {
      model: 'fake/fake-model',
      usage: {
        input_tokens: 10,
        cached_input_tokens: 0,
        output_tokens: 5,
        cost_micros: costMicros,
      },
    },
  }
}

describe('chat filtering', () => {
  const chats = [
    chat('ses_1', 'Fix flaky retry test', 'running'),
    chat('ses_2', 'Bump dependencies', 'completed'),
    chat('ses_3', 'Explain the scheduler', 'failed'),
  ]

  it('filters by status', () => {
    expect(
      filterChats(chats, { status: 'running', query: '' }).map((c) => c.id),
    ).toEqual(['ses_1'])
    expect(
      filterChats(chats, { status: 'all', query: '' }).map((c) => c.id),
    ).toEqual(['ses_1', 'ses_2', 'ses_3'])
  })

  it('searches titles case-insensitively', () => {
    expect(
      filterChats(chats, { status: 'all', query: 'SCHEDULER' }).map((c) => c.id),
    ).toEqual(['ses_3'])
    expect(
      filterChats(chats, { status: 'all', query: 'test' }).map((c) => c.id),
    ).toEqual(['ses_1'])
    expect(filterChats(chats, { status: 'completed', query: 'test' })).toEqual(
      [],
    )
  })

  it('matches untitled chats by their displayed title', () => {
    const untitled = [chat('ses_4', '', 'idle')]
    expect(
      filterChats(untitled, { status: 'all', query: 'untitled' }).map(
        (c) => c.id,
      ),
    ).toEqual(['ses_4'])
  })
})

describe('chat event summary', () => {
  it('sums model usage costs and takes the latest event time', () => {
    const events = [
      usageEvent(1, '2026-01-01T00:01:00Z', 1500),
      usageEvent(2, '2026-01-01T00:03:00Z', 2500),
    ]
    expect(summarizeChatEvents(events, '2026-01-01T00:00:00Z')).toEqual({
      costMicros: 4000,
      lastActivity: '2026-01-01T00:03:00Z',
    })
  })

  it('falls back to the creation time without events', () => {
    expect(summarizeChatEvents([], '2026-01-01T00:00:00Z')).toEqual({
      costMicros: 0,
      lastActivity: '2026-01-01T00:00:00Z',
    })
  })
})
