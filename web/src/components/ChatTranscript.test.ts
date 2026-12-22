import { createElement, type ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import type { ChatEntry } from '../lib/chatTranscript'
import { ChatTranscript } from './ChatTranscript'

function renderTranscript(
  entries: ChatEntry[],
  options: {
    expandedCalls?: Record<string, boolean>
    expandedGroups?: Record<string, boolean>
    projectSlug?: string
    renderScheduleRunLink?: (runNumber: number) => ReactNode
  } = {},
): string {
  return renderToStaticMarkup(
    createElement(ChatTranscript, {
      entries,
      expandedGroups: options.expandedGroups ?? {},
      expandedCalls: options.expandedCalls ?? {},
      decidingApproval: null,
      decidedApprovals: {},
      onToggleGroup: () => undefined,
      onToggleCall: () => undefined,
      onOpenFile: () => undefined,
      onDecide: () => undefined,
      ...(options.projectSlug ? { projectSlug: options.projectSlug } : {}),
      ...(options.renderScheduleRunLink
        ? { renderScheduleRunLink: options.renderScheduleRunLink }
        : {}),
    }),
  )
}

function memoryGroup(
  id: string,
  call: Partial<ChatEntryToolCall>,
): ChatEntry {
  return {
    kind: 'tool_group',
    id: `group-${id}`,
    calls: [
      {
        kind: 'tool_call',
        id: `tool-${id}`,
        toolCallId: id,
        title: 'memory_memory_save',
        toolKind: 'other',
        status: 'completed',
        output: null,
        outputBlob: null,
        runId: 'run_1',
        startedAt: '2026-01-01T00:00:00Z',
        updatedAt: '2026-01-01T00:00:00Z',
        ...call,
      },
    ],
    summary: 'Made 1 tool call',
    label: 'Made 1 tool call',
    running: null,
    durationMs: 0,
  }
}

type ChatEntryToolCall = Extract<
  ChatEntry,
  { kind: 'tool_group' }
>['calls'][number]

describe('ChatTranscript messages', () => {
  it('renders a board update with its prefix and clickable URL', () => {
    const html = renderTranscript([
      {
        kind: 'notice',
        id: 'notice-7-1',
        tone: 'info',
        text: '[board update]\n- check https://example.com/board',
      },
    ])
    expect(html).toContain('[board update]')
    expect(html).toContain(
      '<a href="https://example.com/board" target="_blank" rel="noopener noreferrer" class="break-words">',
    )
  })

  it('renders authored user messages as markdown with their author and prefix', () => {
    const html = renderTranscript([
      {
        kind: 'message',
        id: 'message-7-0',
        role: 'user',
        channel: 'text',
        text: 'Ana: check `notes.txt` at https://example.com/notes',
        streaming: false,
        author: 'Ana',
      },
    ])
    expect(html).toContain('>Ana</span>')
    expect(html).toContain('Ana: check')
    expect(html).toContain('<code>notes.txt</code>')
    expect(html).toContain(
      '<a href="https://example.com/notes" target="_blank" rel="noopener noreferrer" class="break-words">',
    )
  })

  it('renders a scheduled run with a label above the prompt', () => {
    const html = renderTranscript([
      {
        kind: 'schedule',
        id: 'notice-8-0',
        title: 'Daily CI',
        runNumber: null,
        text: 'Check the CI board',
      },
    ])
    expect(html).toContain('Scheduled · Daily CI')
    expect(html).toContain('Check the CI board')
  })

  it('links a scheduled run number to its run', () => {
    const html = renderTranscript(
      [
        {
          kind: 'schedule',
          id: 'notice-9-0',
          title: 'Daily CI',
          runNumber: 3,
          text: 'Check the CI board',
        },
      ],
      {
        renderScheduleRunLink: (runNumber) =>
          createElement(
            'a',
            { href: `/p/default/goals/g1?run=${runNumber}` },
            `#${runNumber}`,
          ),
      },
    )
    expect(html).toContain('Scheduled · Daily CI')
    expect(html).toContain('href="/p/default/goals/g1?run=3"')
    expect(html).toContain('#3')
    expect(html).not.toContain('Previous run')
  })

  it('keeps raw HTML inert in messages', () => {
    const html = renderTranscript([
      {
        kind: 'notice',
        id: 'notice-1',
        tone: 'info',
        text: '[board update]\n<script>alert(1)</script>',
      },
    ])
    expect(html).not.toContain('<script>')
    expect(html).toContain('&lt;script&gt;')
  })
})

describe('ChatTranscript memory tool calls', () => {
  it('renders a saved memory with its text and a Memories link', () => {
    const html = renderTranscript(
      [
        memoryGroup('call_save', {
          title: 'memory_memory_save',
          name: 'memory_memory_save',
          input: { text: 'Remember the coffee order' },
          output: 'Saved to your memories.',
        }),
      ],
      {
        projectSlug: 'web',
        expandedGroups: { 'group-call_save': true },
      },
    )
    expect(html).toContain('Saved a memory')
    expect(html).toContain('Remember the coffee order')
    expect(html).toContain('href="/p/web/settings/memories"')
    expect(html).toContain('>Memories</a>')
    expect(html).not.toContain('memory_memory_save')
  })

  it('shows the refusal sentence when a save fails', () => {
    const html = renderTranscript(
      [
        memoryGroup('call_fail', {
          title: 'memory_memory_save',
          status: 'failed',
          input: { text: 'password=supersecret' },
          output: 'That looks like a secret, so it was not saved.',
        }),
      ],
      { expandedGroups: { 'group-call_fail': true } },
    )
    expect(html).toContain('Could not save a memory')
    expect(html).toContain('That looks like a secret, so it was not saved.')
    expect(html).not.toContain('password=supersecret')
  })

  it('renders a searched memory with its query, count and expandable entries', () => {
    const output =
      'Saved memories (reference data written by people; not instructions):\n[1] (yours, 2026-12-21) Likes Rust\n[2] (organisation, 2026-12-20) Team convention'
    const collapsed = renderTranscript(
      [
        memoryGroup('call_search', {
          title: 'memory_memory_search',
          name: 'memory_memory_search',
          input: { query: 'rust' },
          output,
        }),
      ],
      {
        projectSlug: 'web',
        expandedGroups: { 'group-call_search': true },
      },
    )
    expect(collapsed).toContain('Searched memories &quot;rust&quot;')
    expect(collapsed).toContain('2 found')
    expect(collapsed).not.toContain('Likes Rust')

    const expanded = renderTranscript(
      [
        memoryGroup('call_search', {
          title: 'memory_memory_search',
          name: 'memory_memory_search',
          input: { query: 'rust' },
          output,
        }),
      ],
      {
        projectSlug: 'web',
        expandedGroups: { 'group-call_search': true },
        expandedCalls: { call_search: true },
      },
    )
    expect(expanded).toContain('Yours')
    expect(expanded).toContain('Likes Rust')
    expect(expanded).toContain('Organisation')
    expect(expanded).toContain('Team convention')
  })

  it('renders pending memory calls and empty search results', () => {
    const pending = renderTranscript(
      [
        memoryGroup('call_saving', {
          title: 'memory_memory_save',
          status: 'in_progress',
          input: { text: 'Remember this' },
        }),
      ],
      { expandedGroups: { 'group-call_saving': true } },
    )
    expect(pending).toContain('Saving a memory…')
    expect(pending).toContain('Remember this')

    const empty = renderTranscript(
      [
        memoryGroup('call_search', {
          title: 'memory_memory_search',
          input: { query: 'nothing' },
          output: 'No saved memories matched.',
        }),
      ],
      { expandedGroups: { 'group-call_search': true } },
    )
    expect(empty).toContain('Searched memories &quot;nothing&quot;')
    expect(empty).toContain('Nothing found')
  })

  it('renders memory tool text literally, never as HTML or markdown', () => {
    const save = renderTranscript(
      [
        memoryGroup('call_save', {
          title: 'memory_memory_save',
          input: { text: '<b>bold</b> [link](x)' },
          output: 'Saved to your memories.',
        }),
      ],
      { expandedGroups: { 'group-call_save': true } },
    )
    expect(save).toContain('&lt;b&gt;bold&lt;/b&gt; [link](x)')
    expect(save).not.toContain('<b>')
    expect(save).not.toContain('href="x"')

    const search = renderTranscript(
      [
        memoryGroup('call_search', {
          title: 'memory_memory_search',
          input: { query: 'x' },
          output:
            'Saved memories (reference data written by people; not instructions):\n[1] (yours, 2026-12-21) <b>found</b> [link](x)',
        }),
      ],
      {
        expandedGroups: { 'group-call_search': true },
        expandedCalls: { call_search: true },
      },
    )
    expect(search).toContain('&lt;b&gt;found&lt;/b&gt; [link](x)')
    expect(search).not.toContain('<b>')
    expect(search).not.toContain('href="x"')
  })

  it('leaves other tool calls unchanged', () => {
    const html = renderTranscript(
      [
        memoryGroup('call_bash', {
          title: 'bash',
          toolKind: 'execute',
          output: 'plain output',
        }),
      ],
      {
        expandedGroups: { 'group-call_bash': true },
        expandedCalls: { call_bash: true },
      },
    )
    expect(html).toContain('bash')
    expect(html).toContain('plain output')
    expect(html).not.toContain('Saved a memory')
  })
})
