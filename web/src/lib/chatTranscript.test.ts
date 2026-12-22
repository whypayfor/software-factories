import { describe, expect, it } from 'vitest'
import type {
  Channel,
  Principal,
  Role,
  SessionEvent,
  StopReason,
  TokenUsage,
  ToolKind,
  ToolStatus,
} from '../types'
import {
  chatReducer,
  groupTranscriptSteps,
  initialChatState,
  type ChatEntry,
  type ChatMessageEntry,
  type ChatToolGroupEntry,
  type ChatViewState,
} from './chatTranscript'
import type { ToolCallItem } from './transcript'

function base(seq: number, ts: string, runId: string | null = 'run_1') {
  return {
    session_id: 'ses_test',
    seq,
    run_id: runId,
    ts,
  }
}

function runStarted(seq: number, runId: string, ts: string): SessionEvent {
  return {
    ...base(seq, ts, runId),
    type: 'run.started',
  }
}

function runCompleted(
  seq: number,
  runId: string,
  ts: string,
  stopReason: StopReason = 'end_turn',
): SessionEvent {
  return {
    ...base(seq, ts, runId),
    type: 'run.completed',
    payload: { stop_reason: stopReason },
  }
}

function message(
  seq: number,
  ts: string,
  role: Role,
  channel: Channel,
  text: string,
  runId = 'run_1',
): SessionEvent {
  return {
    ...base(seq, ts, runId),
    type: 'message.completed',
    payload: { role, channel, text },
  }
}

function toolCall(
  seq: number,
  ts: string,
  id: string,
  kind: ToolKind,
  status: ToolStatus,
  title: string,
  output: string | null = null,
  runId = 'run_1',
): SessionEvent {
  return {
    ...base(seq, ts, runId),
    type: 'tool.call',
    payload: {
      tool_call_id: id,
      title,
      kind,
      status,
      output,
      output_blob: null,
    },
  }
}

function usage(
  seq: number,
  ts: string,
  model: string,
  value: TokenUsage,
): SessionEvent {
  return {
    ...base(seq, ts, null),
    type: 'model.usage',
    payload: { model, usage: value },
  }
}

function approvalRequested(
  seq: number,
  ts: string,
  approvalId: string,
  summary: string,
  runId = 'run_1',
): SessionEvent {
  return {
    ...base(seq, ts, runId),
    type: 'approval.requested',
    payload: { approval_id: approvalId, summary },
  }
}

function approvalResolved(
  seq: number,
  ts: string,
  approvalId: string,
  allowed: boolean,
  decidedBy: Principal,
  runId = 'run_1',
): SessionEvent {
  return {
    ...base(seq, ts, runId),
    type: 'approval.resolved',
    payload: { approval_id: approvalId, allowed, decided_by: decidedBy },
  }
}

function applyEvents(
  events: SessionEvent[],
  showThinking = false,
): ChatViewState {
  return events.reduce(
    (state, event) => chatReducer(state, { type: 'event', event }),
    initialChatState(showThinking),
  )
}

describe('chat transcript grouping reducer', () => {
  it('folds mixed consecutive tool kinds into one labelled group', () => {
    const state = applyEvents([
      runStarted(1, 'run_1', '2026-01-01T00:00:00Z'),
      message(2, '2026-01-01T00:00:00Z', 'user', 'text', 'Fix the test'),
      toolCall(
        3,
        '2026-01-01T00:00:00Z',
        'call_1',
        'read',
        'completed',
        'read a.ts',
        'a',
      ),
      toolCall(
        4,
        '2026-01-01T00:00:02Z',
        'call_2',
        'execute',
        'completed',
        'pytest',
        'ok',
      ),
      toolCall(
        5,
        '2026-01-01T00:00:04Z',
        'call_3',
        'read',
        'completed',
        'read b.ts',
        'b',
      ),
      message(
        6,
        '2026-01-01T00:00:04Z',
        'assistant',
        'text',
        'Done',
      ),
      runCompleted(7, 'run_1', '2026-01-01T00:00:05Z'),
    ])

    expect(state.entries).toEqual([
      {
        kind: 'message',
        id: 'message-2',
        role: 'user',
        channel: 'text',
        text: 'Fix the test',
        streaming: false,
      },
      {
        kind: 'tool_group',
        id: 'group-call_1',
        calls: [
          {
            kind: 'tool_call',
            id: 'tool-call_1',
            toolCallId: 'call_1',
            title: 'read a.ts',
            toolKind: 'read',
            status: 'completed',
            output: 'a',
            outputBlob: null,
            runId: 'run_1',
            startedAt: '2026-01-01T00:00:00Z',
            updatedAt: '2026-01-01T00:00:00Z',
          },
          {
            kind: 'tool_call',
            id: 'tool-call_2',
            toolCallId: 'call_2',
            title: 'pytest',
            toolKind: 'execute',
            status: 'completed',
            output: 'ok',
            outputBlob: null,
            runId: 'run_1',
            startedAt: '2026-01-01T00:00:02Z',
            updatedAt: '2026-01-01T00:00:02Z',
          },
          {
            kind: 'tool_call',
            id: 'tool-call_3',
            toolCallId: 'call_3',
            title: 'read b.ts',
            toolKind: 'read',
            status: 'completed',
            output: 'b',
            outputBlob: null,
            runId: 'run_1',
            startedAt: '2026-01-01T00:00:04Z',
            updatedAt: '2026-01-01T00:00:04Z',
          },
        ],
        summary: 'Read 2 files, ran 1 command',
        label: 'Read 2 files, ran 1 command · 4s',
        running: null,
        durationMs: 4000,
      },
      {
        kind: 'message',
        id: 'message-6',
        role: 'assistant',
        channel: 'text',
        text: 'Done',
        streaming: false,
      },
    ])
  })

  it('splits a group when a message arrives', () => {
    const state = applyEvents([
      runStarted(1, 'run_1', '2026-01-01T00:00:00Z'),
      toolCall(
        2,
        '2026-01-01T00:00:00Z',
        'call_1',
        'execute',
        'completed',
        'first',
      ),
      message(
        3,
        '2026-01-01T00:00:01Z',
        'assistant',
        'text',
        'Between',
      ),
      toolCall(
        4,
        '2026-01-01T00:00:02Z',
        'call_2',
        'execute',
        'completed',
        'second',
      ),
    ])

    expect(
      state.entries.map((entry) => ({ kind: entry.kind, id: entry.id })),
    ).toEqual([
      { kind: 'tool_group', id: 'group-call_1' },
      { kind: 'message', id: 'message-3' },
      { kind: 'tool_group', id: 'group-call_2' },
    ])
    const first = state.entries[0]
    const second = state.entries[2]
    expect(first).toMatchObject({
      summary: 'Ran 1 command',
      label: 'Ran 1 command · <1s',
    })
    expect(second).toMatchObject({
      summary: 'Ran 1 command',
      label: 'Ran 1 command · <1s',
    })
  })

  it('shows the current call live while a run is in progress', () => {
    const started = applyEvents([
      runStarted(1, 'run_1', '2026-01-01T00:00:00Z'),
      toolCall(
        2,
        '2026-01-01T00:00:00Z',
        'call_1',
        'read',
        'completed',
        'Read a.ts',
      ),
      toolCall(
        3,
        '2026-01-01T00:00:01Z',
        'call_2',
        'execute',
        'in_progress',
        'pytest -k retry',
      ),
    ])
    expect(started.entries).toHaveLength(1)
    expect(started.entries[0]).toMatchObject({
      kind: 'tool_group',
      id: 'group-call_1',
      summary: 'Read 1 file, ran 1 command',
      label: 'Read 1 file, ran 1 command · running pytest -k retry',
      running: {
        toolCallId: 'call_2',
        status: 'in_progress',
      },
    })

    const finished = chatReducer(started, {
      type: 'event',
      event: toolCall(
        4,
        '2026-01-01T00:00:04Z',
        'call_2',
        'execute',
        'completed',
        'pytest -k retry',
        '2 passed',
      ),
    })
    expect(finished.entries[0]).toMatchObject({
      kind: 'tool_group',
      label: 'Read 1 file, ran 1 command · 4s',
      running: null,
      durationMs: 4000,
    })
  })

  it('preserves expansion state when new events arrive', () => {
    const initial = applyEvents([
      runStarted(1, 'run_1', '2026-01-01T00:00:00Z'),
      toolCall(
        2,
        '2026-01-01T00:00:00Z',
        'call_1',
        'execute',
        'completed',
        'first',
        'first output',
      ),
    ])
    const expandedGroup = chatReducer(initial, {
      type: 'toggle-group',
      id: 'group-call_1',
    })
    const expanded = chatReducer(expandedGroup, {
      type: 'toggle-call',
      id: 'call_1',
    })
    expect(expanded.expandedGroups['group-call_1']).toBe(true)
    expect(expanded.expandedCalls['call_1']).toBe(true)

    const updated = chatReducer(expanded, {
      type: 'event',
      event: toolCall(
        3,
        '2026-01-01T00:00:01Z',
        'call_2',
        'read',
        'completed',
        'second',
      ),
    })
    expect(updated.expandedGroups['group-call_1']).toBe(true)
    expect(updated.expandedCalls['call_1']).toBe(true)
    expect(updated.entries).toHaveLength(1)
    const group = updated.entries[0]
    expect(group?.kind).toBe('tool_group')
    if (group?.kind === 'tool_group') {
      expect(group.id).toBe('group-call_1')
      expect(group.calls).toHaveLength(2)
    }
  })

  it('sums model usage into one cost line per run', () => {
    const state = applyEvents([
      runStarted(1, 'run_1', '2026-01-01T00:00:00Z'),
      usage(2, '2026-01-01T00:00:01Z', 'fake/fake-model', {
        input_tokens: 10,
        cached_input_tokens: 2,
        output_tokens: 5,
        cost_micros: 100,
      }),
      usage(3, '2026-01-01T00:00:02Z', 'fake/fake-model', {
        input_tokens: 20,
        cached_input_tokens: 0,
        output_tokens: 10,
        cost_micros: 250,
      }),
      runCompleted(4, 'run_1', '2026-01-01T00:00:03Z'),
      runStarted(5, 'run_2', '2026-01-01T00:00:04Z'),
      usage(6, '2026-01-01T00:00:05Z', 'fake/fake-model', {
        input_tokens: 1,
        cached_input_tokens: 0,
        output_tokens: 1,
        cost_micros: 50,
      }),
      runCompleted(7, 'run_2', '2026-01-01T00:00:06Z'),
    ])

    expect(state.entries).toEqual([
      {
        kind: 'usage',
        id: 'usage-run_1',
        runId: 'run_1',
        model: 'fake/fake-model',
        usage: {
          input_tokens: 30,
          cached_input_tokens: 2,
          output_tokens: 15,
          cost_micros: 350,
        },
      },
      {
        kind: 'usage',
        id: 'usage-run_2',
        runId: 'run_2',
        model: 'fake/fake-model',
        usage: {
          input_tokens: 1,
          cached_input_tokens: 0,
          output_tokens: 1,
          cost_micros: 50,
        },
      },
    ])
    expect(state.transcript.totalCostMicros).toBe(400)
  })

  it('excludes thinking unless the toggle is on and keeps it separate', () => {
    const events = [
      runStarted(1, 'run_1', '2026-01-01T00:00:00Z'),
      message(
        2,
        '2026-01-01T00:00:01Z',
        'assistant',
        'thought',
        'Thinking about it',
      ),
      message(
        3,
        '2026-01-01T00:00:02Z',
        'assistant',
        'text',
        'The answer',
      ),
      runCompleted(4, 'run_1', '2026-01-01T00:00:03Z'),
    ]
    const hidden = applyEvents(events, false)
    expect(hidden.entries).toEqual([
      {
        kind: 'message',
        id: 'message-3',
        role: 'assistant',
        channel: 'text',
        text: 'The answer',
        streaming: false,
      },
    ])

    const shown = chatReducer(hidden, { type: 'set-thinking', show: true })
    expect(shown.entries).toEqual([
      {
        kind: 'thinking',
        id: 'message-2',
        text: 'Thinking about it',
        streaming: false,
      },
      {
        kind: 'message',
        id: 'message-3',
        role: 'assistant',
        channel: 'text',
        text: 'The answer',
        streaming: false,
      },
    ])
  })

  it('keeps approvals inline and collapses resolved approvals', () => {
    const pending = applyEvents([
      runStarted(1, 'run_1', '2026-01-01T00:00:00Z'),
      toolCall(
        2,
        '2026-01-01T00:00:00Z',
        'call_1',
        'execute',
        'completed',
        'first',
      ),
      approvalRequested(
        3,
        '2026-01-01T00:00:01Z',
        'apr_1',
        'Delete file',
      ),
      toolCall(
        4,
        '2026-01-01T00:00:02Z',
        'call_2',
        'execute',
        'completed',
        'second',
      ),
    ])
    expect(pending.entries).toEqual([
      expect.objectContaining({
        kind: 'tool_group',
        id: 'group-call_1',
      }),
      {
        kind: 'approval',
        id: 'approval-apr_1',
        approvalId: 'apr_1',
        summary: 'Delete file',
        resolved: null,
      },
      expect.objectContaining({
        kind: 'tool_group',
        id: 'group-call_2',
      }),
    ])

    const resolved = chatReducer(pending, {
      type: 'event',
      event: approvalResolved(
        5,
        '2026-01-01T00:00:03Z',
        'apr_1',
        true,
        { kind: 'user', id: 'usr_1' },
      ),
    })
    expect(resolved.entries[1]).toEqual({
      kind: 'approval',
      id: 'approval-apr_1',
      approvalId: 'apr_1',
      summary: 'Delete file',
      resolved: { allowed: true, decidedBy: { kind: 'user', id: 'usr_1' } },
    })
  })

  it('shows edit diffs inline and folds edits without a diff', () => {
    const diff = [
      '--- a/tests/test_retry.py',
      '+++ b/tests/test_retry.py',
      '@@ -1,2 +1,2 @@',
      '-    time.sleep(0.1)',
      '+    await clock.advance(0.1)',
    ].join('\n')
    const state = applyEvents([
      runStarted(1, 'run_1', '2026-01-01T00:00:00Z'),
      toolCall(
        2,
        '2026-01-01T00:00:01Z',
        'call_1',
        'edit',
        'completed',
        'edit tests/test_retry.py',
        diff,
      ),
      toolCall(
        3,
        '2026-01-01T00:00:02Z',
        'call_2',
        'edit',
        'completed',
        'edit notes.txt',
        'updated notes.txt',
      ),
    ])
    expect(state.entries[0]).toMatchObject({
      kind: 'edit',
      id: 'edit-call_1',
      path: 'tests/test_retry.py',
      diff: {
        additions: 1,
        deletions: 1,
      },
    })
    expect(state.entries[1]).toMatchObject({
      kind: 'tool_group',
      id: 'group-call_2',
      summary: 'Edited 1 file',
    })
  })

  it('turns a scheduled goal prompt into a scheduled entry', () => {
    const state = applyEvents([
      {
        ...base(1, '2026-01-01T00:00:00Z'),
        type: 'message.user',
        payload: {
          text: '[schedule "Daily CI"] Check the CI board',
          parts: [{ text: '[schedule "Daily CI"] Check the CI board' }],
        },
      },
    ])
    expect(state.entries).toEqual([
      {
        kind: 'schedule',
        id: 'notice-1-0',
        title: 'Daily CI',
        runNumber: null,
        text: 'Check the CI board',
      },
    ])
  })
})

function textEntry(id: string, role: Role = 'assistant', text = 'Result'): ChatMessageEntry {
  return {
    kind: 'message',
    id,
    role,
    channel: 'text',
    text,
    streaming: false,
  }
}

function stepEntry(
  id: string,
  startedAt: string,
  updatedAt: string,
  options: {
    status?: ToolStatus
    summary?: string
    title?: string
  } = {},
): ChatToolGroupEntry {
  const status = options.status ?? 'completed'
  const summary = options.summary ?? 'Ran 1 command'
  const title = options.title ?? 'Run command'
  const call: ToolCallItem = {
    kind: 'tool_call',
    id: `tool-${id}`,
    toolCallId: id,
    title,
    toolKind: 'execute',
    status,
    output: null,
    outputBlob: null,
    runId: 'run_1',
    startedAt,
    updatedAt,
  }
  return {
    kind: 'tool_group',
    id: `group-${id}`,
    calls: [call],
    summary,
    label: `${summary} · 1s`,
    running: status === 'pending' || status === 'in_progress' ? call : null,
    durationMs: 1000,
  }
}

describe('chat transcript step groups', () => {
  it('groups consecutive step rows between text into one summary', () => {
    const first = stepEntry(
      'call_1',
      '2026-01-01T00:00:00Z',
      '2026-01-01T00:00:01Z',
    )
    const second = stepEntry(
      'call_2',
      '2026-01-01T00:00:03Z',
      '2026-01-01T00:00:05Z',
      { summary: 'Made 1 tool call' },
    )
    const before = textEntry('message-1', 'user', 'Fix it')
    const after = textEntry('message-2', 'assistant', 'Done')
    const rows = groupTranscriptSteps([before, first, second, after])

    expect(rows[0]).toBe(before)
    expect(rows[2]).toBe(after)
    expect(rows[1]).toMatchObject({
      kind: 'step_group',
      id: 'steps-group-call_1',
      steps: [first, second],
      label: 'Worked for 5s · 2 steps',
      durationMs: 5000,
      running: false,
      failed: false,
      needsApproval: false,
    })
  })

  it('leaves a single step row unwrapped', () => {
    const only = stepEntry(
      'call_1',
      '2026-01-01T00:00:00Z',
      '2026-01-01T00:00:01Z',
    )
    const rows = groupTranscriptSteps([
      textEntry('message-1', 'user', 'Fix it'),
      only,
      textEntry('message-2'),
    ])
    expect(rows).toEqual([
      expect.objectContaining({ id: 'message-1' }),
      only,
      expect.objectContaining({ id: 'message-2' }),
    ])
    expect(rows[1]).toBe(only)
  })

  it('splits groups around text and approval rows', () => {
    const first = stepEntry(
      'call_1',
      '2026-01-01T00:00:00Z',
      '2026-01-01T00:00:01Z',
    )
    const second = stepEntry(
      'call_2',
      '2026-01-01T00:00:01Z',
      '2026-01-01T00:00:02Z',
    )
    const third = stepEntry(
      'call_3',
      '2026-01-01T00:00:04Z',
      '2026-01-01T00:00:05Z',
    )
    const fourth = stepEntry(
      'call_4',
      '2026-01-01T00:00:05Z',
      '2026-01-01T00:00:06Z',
    )
    const text = textEntry('message-3', 'assistant', 'Between')
    const approval: ChatEntry = {
      kind: 'approval',
      id: 'approval-apr_1',
      approvalId: 'apr_1',
      summary: 'Push branch',
      resolved: null,
    }
    const rows = groupTranscriptSteps([
      first,
      second,
      text,
      third,
      approval,
      fourth,
    ])

    expect(
      rows.map((row) => ({ kind: row.kind, id: row.id })),
    ).toEqual([
      { kind: 'step_group', id: 'steps-group-call_1' },
      { kind: 'message', id: 'message-3' },
      { kind: 'tool_group', id: 'group-call_3' },
      { kind: 'approval', id: 'approval-apr_1' },
      { kind: 'tool_group', id: 'group-call_4' },
    ])
  })

  it('marks a group containing a failed step', () => {
    const first = stepEntry(
      'call_1',
      '2026-01-01T00:00:00Z',
      '2026-01-01T00:00:01Z',
    )
    const failed = stepEntry(
      'call_2',
      '2026-01-01T00:00:01Z',
      '2026-01-01T00:00:02Z',
      { status: 'failed' },
    )
    const rows = groupTranscriptSteps([first, failed])

    expect(rows[0]).toMatchObject({
      kind: 'step_group',
      failed: true,
      needsApproval: false,
    })
  })

  it('marks a group with a step waiting for approval', () => {
    const first = stepEntry(
      'call_1',
      '2026-01-01T00:00:00Z',
      '2026-01-01T00:00:01Z',
    )
    const pending = stepEntry(
      'call_2',
      '2026-01-01T00:00:01Z',
      '2026-01-01T00:00:02Z',
      { status: 'pending' },
    )
    const rows = groupTranscriptSteps([first, pending])

    expect(rows[0]).toMatchObject({
      kind: 'step_group',
      needsApproval: true,
      failed: false,
    })
  })

  it('shows the latest step live while the turn is running', () => {
    const first = stepEntry(
      'call_1',
      '2026-01-01T00:00:00Z',
      '2026-01-01T00:00:01Z',
    )
    const running = stepEntry(
      'call_2',
      '2026-01-01T00:00:01Z',
      '2026-01-01T00:00:02Z',
      { status: 'in_progress', summary: 'Made 1 tool call' },
    )
    const rows = groupTranscriptSteps([first, running])

    expect(rows[0]).toMatchObject({
      kind: 'step_group',
      label: 'Running · 2 steps · Made 1 tool call',
      running: true,
    })
  })

  it('groups edit rows with tool step rows', () => {
    const first = stepEntry(
      'call_1',
      '2026-01-01T00:00:00Z',
      '2026-01-01T00:00:01Z',
    )
    const edit: ChatEntry = {
      kind: 'edit',
      id: 'edit-call_2',
      toolCallId: 'call_2',
      title: 'write notes.txt',
      status: 'completed',
      path: 'notes.txt',
      diff: { path: 'notes.txt', lines: [], additions: 1, deletions: 0 },
      startedAt: '2026-01-01T00:00:02Z',
      updatedAt: '2026-01-01T00:00:04Z',
    }
    const rows = groupTranscriptSteps([first, edit])

    expect(rows).toHaveLength(1)
    expect(rows[0]).toMatchObject({
      kind: 'step_group',
      id: 'steps-group-call_1',
      steps: [first, edit],
      label: 'Worked for 4s · 2 steps',
      durationMs: 4000,
    })
  })

  it('keeps thinking between steps inside the group', () => {
    const first = stepEntry(
      'call_1',
      '2026-01-01T00:00:00Z',
      '2026-01-01T00:00:01Z',
    )
    const thought: ChatEntry = {
      kind: 'thinking',
      id: 'thinking-1',
      text: 'next, run the tests',
      streaming: false,
    }
    const second = stepEntry(
      'call_2',
      '2026-01-01T00:00:02Z',
      '2026-01-01T00:00:03Z',
    )
    const rows = groupTranscriptSteps([first, thought, second])

    expect(rows).toHaveLength(1)
    expect(rows[0]).toMatchObject({
      kind: 'step_group',
      steps: [first, second],
      members: [first, thought, second],
      label: 'Worked for 3s · 2 steps',
    })
  })

  it('leaves thinking beside a single step ungrouped', () => {
    const thought: ChatEntry = {
      kind: 'thinking',
      id: 'thinking-1',
      text: 'look first',
      streaming: false,
    }
    const only = stepEntry(
      'call_1',
      '2026-01-01T00:00:00Z',
      '2026-01-01T00:00:01Z',
    )
    expect(groupTranscriptSteps([thought, only])).toEqual([thought, only])
  })
})
