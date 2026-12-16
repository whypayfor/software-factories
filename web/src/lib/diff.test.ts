import { describe, expect, it } from 'vitest'
import { extractEditDiff } from './diff'

describe('extractEditDiff', () => {
  it('parses a unified diff with file header and counts', () => {
    const diff = extractEditDiff(
      [
        'diff --git a/src/retry.py b/src/retry.py',
        'index 111..222 100644',
        '--- a/src/retry.py',
        '+++ b/src/retry.py',
        '@@ -1,2 +1,2 @@',
        ' def retry():',
        '-    time.sleep(0.1)',
        '+    await clock.advance(0.1)',
      ].join('\n'),
    )
    expect(diff).toEqual({
      path: 'src/retry.py',
      additions: 1,
      deletions: 1,
      lines: [
        { kind: 'hunk', text: '@@ -1,2 +1,2 @@' },
        { kind: 'context', text: 'def retry():' },
        { kind: 'delete', text: '    time.sleep(0.1)' },
        { kind: 'add', text: '    await clock.advance(0.1)' },
      ],
    })
  })

  it('builds a diff from old and new content JSON', () => {
    const diff = extractEditDiff(
      JSON.stringify({
        path: 'src/a.ts',
        old: 'line one\nold line\nline three',
        new: 'line one\nnew line\nline three',
      }),
    )
    expect(diff).toEqual({
      path: 'src/a.ts',
      additions: 1,
      deletions: 1,
      lines: [
        { kind: 'context', text: 'line one' },
        { kind: 'delete', text: 'old line' },
        { kind: 'add', text: 'new line' },
        { kind: 'context', text: 'line three' },
      ],
    })
  })

  it('returns null when the output does not carry a diff', () => {
    expect(extractEditDiff(null)).toBeNull()
    expect(extractEditDiff('updated notes.txt')).toBeNull()
    expect(extractEditDiff('{"summary":"changed"}')).toBeNull()
    expect(extractEditDiff('- just a bullet\n+ another line')).toBeNull()
  })
})
