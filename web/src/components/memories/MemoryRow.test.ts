import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { AuthProvider } from '../../auth'
import { MemoryRow } from './MemoryRow'
import type { MemoryRecord } from '../../types'

const created = new Date(2026, 0, 15, 12, 0, 0).toISOString()

function memory(overrides: Partial<MemoryRecord> = {}): MemoryRecord {
  return {
    id: 'mem_1',
    scope: 'user',
    text: 'Line one\nLine two',
    author: { id: 'usr_1', name: 'Owner' },
    source_session_id: null,
    created_at: created,
    updated_at: created,
    ...overrides,
  }
}

function renderRow(record: MemoryRecord, canManage = true): string {
  const client = new QueryClient()
  return renderToStaticMarkup(
    createElement(
      QueryClientProvider,
      { client },
      createElement(
        AuthProvider,
        null,
        createElement(MemoryRow, {
          memory: record,
          view: 'personal',
          slug: 'web',
          canManage,
          onDelete: () => undefined,
        }),
      ),
    ),
  )
}

describe('memory row', () => {
  it('renders memory text as escaped plain text with line breaks preserved', () => {
    const html = renderRow(
      memory({ text: '<script>alert(1)</script>\nplain *markdown*' }),
      false,
    )
    expect(html).toContain('&lt;script&gt;alert(1)&lt;/script&gt;\nplain *markdown*')
    expect(html).not.toContain('<script>')
    expect(html).toContain('whitespace-pre-wrap')
  })

  it('shows provenance, date and management controls based on permission', () => {
    const editable = renderRow(memory())
    expect(editable).toContain('Added by you')
    expect(editable).toContain('Jan 15, 2026')
    expect(editable).toContain('>Edit</button>')
    expect(editable).toContain('>Delete</button>')

    const readOnly = renderRow(
      memory({
        updated_at: new Date(2026, 0, 16, 12, 0, 0).toISOString(),
      }),
      false,
    )
    expect(readOnly).toContain('Jan 15, 2026 · edited Jan 16, 2026')
    expect(readOnly).not.toContain('>Edit</button>')
    expect(readOnly).not.toContain('>Delete</button>')
  })

  it('shows the author for organisation rows', () => {
    const client = new QueryClient()
    const html = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client },
        createElement(
          AuthProvider,
          null,
          createElement(MemoryRow, {
            memory: memory({ scope: 'org' }),
            view: 'organisation',
            slug: 'web',
            canManage: false,
            onDelete: () => undefined,
          }),
        ),
      ),
    )
    expect(html).toContain('Added by Owner')
  })
})
