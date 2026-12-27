import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { AuthProvider } from '../auth'
import type { ComputerResponse } from '../types'
import { ComputerDetail } from './ComputersPage'

function computer(overrides: Partial<ComputerResponse> = {}): ComputerResponse {
  return {
    id: 'cmp_1',
    project_id: 'prj_1',
    name: 'dev',
    state: 'running',
    persistent: true,
    resources: { vcpus: 2, memory_mib: 1024, disk_gib: 10 },
    image: null,
    image_digest: null,
    egress: { default: 'deny', allow_hosts: [], deny_hosts: [] },
    ttl_secs: null,
    node_id: null,
    node_online: null,
    created_at: '2026-01-01T00:00:00Z',
    started_at: '2026-01-01T00:00:00Z',
    suspended_at: null,
    active_compute_ms: 45_000,
    suspended_ms: 12 * 60_000,
    ...overrides,
  }
}

function renderDetail(record: ComputerResponse): string {
  const client = new QueryClient()
  return renderToStaticMarkup(
    createElement(
      QueryClientProvider,
      { client },
      createElement(
        AuthProvider,
        null,
        createElement(ComputerDetail, {
          computer: record,
          owner: undefined,
          slug: 'web',
          nowMs: Date.parse('2026-01-01T01:00:00Z'),
          whoami: null,
        }),
      ),
    ),
  )
}

describe('computer detail', () => {
  it('shows suspended copy, suspended since and suspended total', () => {
    const html = renderDetail(
      computer({
        state: 'suspended',
        suspended_at: '2026-01-01T00:15:00Z',
        active_compute_ms: 45_000,
        suspended_ms: 12 * 60_000,
      }),
    )
    expect(html).toContain('Suspended. Uses no CPU or memory.')
    expect(html).toContain('Running time')
    expect(html).toContain('45 s')
    expect(html).toContain('Suspended since')
    expect(html).toContain('Suspended time')
    expect(html).toContain('12 min')
  })

  it('renders an unrecorded running time as Not recorded', () => {
    const html = renderDetail(computer({ active_compute_ms: null }))
    expect(html).toContain('Running time')
    expect(html).toContain('Not recorded')
  })

  it('says when the node is offline, except for a failed computer', () => {
    const notice = 'Its node is offline.'
    const offline = { node_id: 'nod_1', node_online: false }
    expect(renderDetail(computer(offline))).toContain(notice)
    expect(
      renderDetail(computer({ ...offline, state: 'suspended' })),
    ).toContain(notice)
    expect(
      renderDetail(computer({ ...offline, state: 'failed' })),
    ).not.toContain(notice)
    expect(
      renderDetail(computer({ node_id: 'nod_1', node_online: true })),
    ).not.toContain(notice)
    expect(renderDetail(computer())).not.toContain(notice)
  })
})
