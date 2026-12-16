import { describe, expect, it } from 'vitest'
import type { ToolStatus } from '../types'
import {
  buildChangeList,
  extractWrittenContent,
  resolveSelectedPath,
} from './changes'
import type { ToolCallItem, TranscriptItem } from './transcript'

function toolCall(
  id: string,
  title: string,
  output: string | null,
  updatedAt: string,
  status: ToolStatus = 'completed',
): ToolCallItem {
  return {
    kind: 'tool_call',
    id: `tool-${id}`,
    toolCallId: id,
    title,
    toolKind: 'edit',
    status,
    output,
    outputBlob: null,
    runId: 'run_1',
    startedAt: updatedAt,
    updatedAt,
  }
}

function editDiff(path: string, oldLine: string, newLine: string): string {
  return [
    `--- a/${path}`,
    `+++ b/${path}`,
    '@@ -1 +1 @@',
    `-${oldLine}`,
    `+${newLine}`,
  ].join('\n')
}

function items(...entries: ToolCallItem[]): TranscriptItem[] {
  return entries
}

describe('buildChangeList', () => {
  it('keeps several edits to one file in order and sums their counts', () => {
    const first = [
      '--- a/src/retry.py',
      '+++ b/src/retry.py',
      '@@ -1,2 +1,2 @@',
      ' def retry():',
      '-    time.sleep(0.1)',
      '+    clock.advance(0.1)',
    ].join('\n')
    const second = [
      '--- a/src/retry.py',
      '+++ b/src/retry.py',
      '@@ -3,2 +3,3 @@',
      '     return client',
      '-    raise RetryError()',
      '+    log.warn("retry")',
      '+    raise RetryError()',
    ].join('\n')
    const files = buildChangeList(
      items(
        toolCall('call_1', 'edit src/retry.py', first, '2026-01-01T00:00:01Z'),
        toolCall('call_2', 'edit src/retry.py', second, '2026-01-01T00:00:02Z'),
      ),
    )
    expect(files).toEqual([
      {
        path: 'src/retry.py',
        badge: 'edited',
        additions: 3,
        deletions: 2,
        changes: [
          {
            toolCallId: 'call_1',
            title: 'edit src/retry.py',
            badge: 'edited',
            content: null,
            diff: {
              path: 'src/retry.py',
              additions: 1,
              deletions: 1,
              lines: [
                { kind: 'hunk', text: '@@ -1,2 +1,2 @@' },
                { kind: 'context', text: 'def retry():' },
                { kind: 'delete', text: '    time.sleep(0.1)' },
                { kind: 'add', text: '    clock.advance(0.1)' },
              ],
            },
          },
          {
            toolCallId: 'call_2',
            title: 'edit src/retry.py',
            badge: 'edited',
            content: null,
            diff: {
              path: 'src/retry.py',
              additions: 2,
              deletions: 1,
              lines: [
                { kind: 'hunk', text: '@@ -3,2 +3,3 @@' },
                { kind: 'context', text: '    return client' },
                { kind: 'delete', text: '    raise RetryError()' },
                { kind: 'add', text: '    log.warn("retry")' },
                { kind: 'add', text: '    raise RetryError()' },
              ],
            },
          },
        ],
      },
    ])
  })

  it('merges a write and a later edit of the same file', () => {
    const files = buildChangeList(
      items(
        toolCall(
          'call_write',
          'write notes.txt',
          'Created file successfully: notes.txt',
          '2026-01-01T00:00:01Z',
        ),
        toolCall(
          'call_edit',
          'edit notes.txt',
          [
            '--- a/notes.txt',
            '+++ b/notes.txt',
            '@@ -1,2 +1,2 @@',
            ' alpha',
            '-beta',
            '+BETA',
          ].join('\n'),
          '2026-01-01T00:00:02Z',
        ),
      ),
    )
    expect(files).toEqual([
      {
        path: 'notes.txt',
        badge: 'written',
        additions: 1,
        deletions: 1,
        changes: [
          {
            toolCallId: 'call_write',
            title: 'write notes.txt',
            badge: 'written',
            diff: null,
            content: null,
          },
          {
            toolCallId: 'call_edit',
            title: 'edit notes.txt',
            badge: 'edited',
            diff: {
              path: 'notes.txt',
              additions: 1,
              deletions: 1,
              lines: [
                { kind: 'hunk', text: '@@ -1,2 +1,2 @@' },
                { kind: 'context', text: 'alpha' },
                { kind: 'delete', text: 'beta' },
                { kind: 'add', text: 'BETA' },
              ],
            },
            content: null,
          },
        ],
      },
    ])
  })

  it('splits a rename into a delete and a create', () => {
    const rename = [
      'diff --git a/src/old.ts b/src/new.ts',
      'similarity index 80%',
      'rename from src/old.ts',
      'rename to src/new.ts',
      '--- a/src/old.ts',
      '+++ b/src/new.ts',
      '@@ -1,2 +1,2 @@',
      ' keep',
      '-old name',
      '+new name',
    ].join('\n')
    const files = buildChangeList(
      items(toolCall('call_1', 'edit', rename, '2026-01-01T00:00:01Z')),
    )
    expect(files).toEqual([
      {
        path: 'src/old.ts',
        badge: 'edited',
        additions: 0,
        deletions: 1,
        changes: [
          {
            toolCallId: 'call_1',
            title: 'edit',
            badge: 'edited',
            content: null,
            diff: {
              path: 'src/old.ts',
              additions: 0,
              deletions: 1,
              lines: [
                { kind: 'hunk', text: '@@ -1,2 +1,2 @@' },
                { kind: 'context', text: 'keep' },
                { kind: 'delete', text: 'old name' },
              ],
            },
          },
        ],
      },
      {
        path: 'src/new.ts',
        badge: 'created',
        additions: 1,
        deletions: 0,
        changes: [
          {
            toolCallId: 'call_1',
            title: 'edit',
            badge: 'created',
            content: null,
            diff: {
              path: 'src/new.ts',
              additions: 1,
              deletions: 0,
              lines: [
                { kind: 'hunk', text: '@@ -1,2 +1,2 @@' },
                { kind: 'context', text: 'keep' },
                { kind: 'add', text: 'new name' },
              ],
            },
          },
        ],
      },
    ])
  })

  it('marks a new file diff as created', () => {
    const diff = [
      '--- a/hello.txt',
      '+++ b/hello.txt',
      '@@ -0,0 +1,2 @@',
      '+one',
      '+two',
    ].join('\n')
    const files = buildChangeList(
      items(toolCall('call_1', 'edit hello.txt', diff, '2026-01-01T00:00:01Z')),
    )
    expect(files).toEqual([
      {
        path: 'hello.txt',
        badge: 'created',
        additions: 2,
        deletions: 0,
        changes: [
          {
            toolCallId: 'call_1',
            title: 'edit hello.txt',
            badge: 'created',
            content: null,
            diff: {
              path: 'hello.txt',
              additions: 2,
              deletions: 0,
              lines: [
                { kind: 'hunk', text: '@@ -0,0 +1,2 @@' },
                { kind: 'add', text: 'one' },
                { kind: 'add', text: 'two' },
              ],
            },
          },
        ],
      },
    ])
  })

  it('orders files by their most recent change and keeps selection on live updates', () => {
    const first = buildChangeList(
      items(
        toolCall(
          'call_1',
          'edit a.ts',
          editDiff('a.ts', 'a', 'A'),
          '2026-01-01T00:00:01Z',
        ),
        toolCall(
          'call_2',
          'edit b.ts',
          editDiff('b.ts', 'b', 'B'),
          '2026-01-01T00:00:02Z',
        ),
      ),
    )
    expect(first.map((file) => file.path)).toEqual(['b.ts', 'a.ts'])
    expect(resolveSelectedPath(first, 'a.ts')).toBe('a.ts')
    expect(resolveSelectedPath(first, null)).toBe('b.ts')

    const updated = buildChangeList(
      items(
        toolCall(
          'call_1',
          'edit a.ts',
          editDiff('a.ts', 'a', 'A'),
          '2026-01-01T00:00:01Z',
        ),
        toolCall(
          'call_2',
          'edit b.ts',
          editDiff('b.ts', 'b', 'B'),
          '2026-01-01T00:00:02Z',
        ),
        toolCall(
          'call_3',
          'edit c.ts',
          editDiff('c.ts', 'c', 'C'),
          '2026-01-01T00:00:03Z',
        ),
      ),
    )
    expect(updated.map((file) => file.path)).toEqual(['c.ts', 'b.ts', 'a.ts'])
    expect(resolveSelectedPath(updated, 'a.ts')).toBe('a.ts')
    expect(resolveSelectedPath(updated, 'missing.ts')).toBe('c.ts')
  })
})

describe('extractWrittenContent', () => {
  it('returns content from a write output JSON and ignores status text', () => {
    expect(
      extractWrittenContent(
        JSON.stringify({ path: 'notes.txt', content: 'alpha\nbeta\n' }),
      ),
    ).toBe('alpha\nbeta\n')
    expect(extractWrittenContent('Created file successfully: notes.txt')).toBe(
      null,
    )
    expect(extractWrittenContent('line one\nline two')).toBe(
      'line one\nline two',
    )
  })
})
