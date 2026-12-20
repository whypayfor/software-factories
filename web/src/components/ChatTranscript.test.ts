import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import type { ChatEntry } from '../lib/chatTranscript'
import { ChatTranscript } from './ChatTranscript'

function renderTranscript(entries: ChatEntry[]): string {
  return renderToStaticMarkup(
    createElement(ChatTranscript, {
      entries,
      expandedGroups: {},
      expandedCalls: {},
      decidingApproval: null,
      decidedApprovals: {},
      onToggleGroup: () => undefined,
      onToggleCall: () => undefined,
      onOpenFile: () => undefined,
      onDecide: () => undefined,
    }),
  )
}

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
        text: 'Check the CI board',
      },
    ])
    expect(html).toContain('Scheduled · Daily CI')
    expect(html).toContain('Check the CI board')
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
