import { describe, expect, it } from 'vitest'
import type { SessionEvent } from '../types'
import { applyEvent, applyEvents, initialTranscript } from './transcript'

function base(seq: number) {
  return {
    session_id: 'ses_test',
    seq,
    run_id: null,
    ts: '2026-01-01T00:00:00Z',
  }
}

function delta(seq: number, text: string): SessionEvent {
  return {
    ...base(seq),
    type: 'message.delta',
    payload: { role: 'assistant', channel: 'text', text },
  }
}

function completed(seq: number, text: string): SessionEvent {
  return {
    ...base(seq),
    type: 'message.completed',
    payload: { role: 'assistant', channel: 'text', text },
  }
}

function toolCall(
  seq: number,
  id: string,
  status: 'pending' | 'in_progress' | 'completed' | 'failed',
  output: string | null,
  title = 'Run command',
): SessionEvent {
  return {
    ...base(seq),
    type: 'tool.call',
    payload: {
      tool_call_id: id,
      title,
      kind: 'execute',
      status,
      output,
      output_blob: null,
    },
  }
}

describe('transcript reducer', () => {
  it('replaces streamed deltas with the completed message', () => {
    const state = applyEvents(initialTranscript(), [
      delta(1, 'Hel'),
      delta(1, 'lo'),
    ])
    expect(state.items).toEqual([
      {
        kind: 'message',
        id: 'stream-assistant-text',
        role: 'assistant',
        channel: 'text',
        text: 'Hello',
        streaming: true,
        runId: null,
        ts: '2026-01-01T00:00:00Z',
      },
    ])

    const done = applyEvent(state, completed(2, 'Hello world'))
    expect(done.items).toEqual([
      {
        kind: 'message',
        id: 'message-2',
        role: 'assistant',
        channel: 'text',
        text: 'Hello world',
        streaming: false,
        runId: null,
        ts: '2026-01-01T00:00:00Z',
      },
    ])
    expect(done.lastSeq).toBe(2)
  })

  it('turns a combined goal prompt into named messages and a board notice', () => {
    const state = applyEvent(initialTranscript(), {
      ...base(7),
      type: 'message.user',
      payload: {
        text: 'Ana: hello\n\n[board update]\n- done',
        parts: [
          { author: 'Ana', text: 'hello' },
          { text: '[board update]\n- done' },
        ],
      },
    })
    expect(state.items).toEqual([
      {
        kind: 'message',
        id: 'message-7-0',
        role: 'user',
        channel: 'text',
        text: 'hello',
        streaming: false,
        runId: null,
        ts: '2026-01-01T00:00:00Z',
        author: 'Ana',
      },
      {
        kind: 'notice',
        id: 'notice-7-1',
        tone: 'info',
        text: '[board update]\n- done',
        runId: null,
      },
    ])
  })

  it('merges tool call updates by tool call id', () => {
    const state = applyEvents(initialTranscript(), [
      toolCall(1, 'call_1', 'pending', null, 'Run tests'),
      toolCall(2, 'call_1', 'in_progress', 'running', 'Run tests'),
      toolCall(3, 'call_1', 'completed', 'all green', 'Run tests'),
      toolCall(4, 'call_2', 'failed', 'boom', 'Build'),
    ])
    expect(state.items).toHaveLength(2)
    expect(state.items[0]).toMatchObject({
      kind: 'tool_call',
      toolCallId: 'call_1',
      status: 'completed',
      output: 'all green',
    })
    expect(state.items[1]).toMatchObject({
      kind: 'tool_call',
      toolCallId: 'call_2',
      status: 'failed',
      output: 'boom',
    })
  })

  it('ignores duplicate sequence numbers', () => {
    const first = applyEvent(initialTranscript(), completed(5, 'once'))
    const duplicate = applyEvent(first, completed(5, 'twice'))
    expect(duplicate).toBe(first)
    const older = applyEvent(first, completed(4, 'old'))
    expect(older).toBe(first)
  })

  it('does not double count usage on duplicate events and sums cost', () => {
    const usage = (seq: number, cost: number): SessionEvent => ({
      ...base(seq),
      type: 'model.usage',
      payload: {
        model: 'anthropic/claude',
        usage: {
          input_tokens: 10,
          cached_input_tokens: 0,
          output_tokens: 5,
          cost_micros: cost,
        },
      },
    })
    const state = applyEvents(initialTranscript(), [
      usage(1, 1200),
      usage(1, 1200),
      usage(2, 800),
    ])
    expect(state.totalCostMicros).toBe(2000)
    expect(state.items).toHaveLength(2)
  })

  it('adds a budget exhausted notice for completed runs', () => {
    const state = applyEvent(initialTranscript(), {
      ...base(1),
      type: 'run.completed',
      payload: { stop_reason: 'budget_exhausted' },
    })
    expect(state.items).toEqual([
      {
        kind: 'notice',
        id: 'notice-1',
        tone: 'warning',
        text: 'Budget exhausted',
        runId: null,
      },
    ])
  })

  it('omits a notice when a run ends normally', () => {
    const state = applyEvent(initialTranscript(), {
      ...base(1),
      type: 'run.completed',
      payload: { stop_reason: 'end_turn' },
    })
    expect(state.items).toEqual([])
  })

  it('adds distinct notices for failed runs and ended sessions', () => {
    const state = applyEvents(initialTranscript(), [
      {
        ...base(1),
        type: 'run.failed',
        payload: { error: 'boom' },
      },
      {
        ...base(2),
        type: 'session.ended',
        payload: { status: 'failed', reason: 'crashed' },
      },
    ])
    expect(state.items).toEqual([
      {
        kind: 'notice',
        id: 'notice-1',
        tone: 'error',
        text: 'Run failed: boom',
        runId: null,
      },
      {
        kind: 'notice',
        id: 'notice-2',
        tone: 'info',
        text: 'Chat ended (failed): crashed',
        runId: null,
      },
    ])
    expect(state.status).toBe('failed')
  })

  it('shows chat ended without a status when the chat completed', () => {
    const state = applyEvent(initialTranscript(), {
      ...base(1),
      type: 'session.ended',
      payload: { status: 'completed', reason: null },
    })
    expect(state.items).toEqual([
      {
        kind: 'notice',
        id: 'notice-1',
        tone: 'info',
        text: 'Chat ended',
        runId: null,
      },
    ])
  })
})
