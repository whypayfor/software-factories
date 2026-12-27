import { describe, expect, it } from 'vitest'
import {
  protectedFileLabel,
  protectedPathRules,
  protectedPathsDraft,
} from './protectedPaths'

describe('protected paths form', () => {
  it('keeps the rules when nothing is edited', () => {
    const rules = [
      { pattern: '**/tests/**', allow_additions: true },
      { pattern: '**/*.spec.*', allow_additions: true },
      { pattern: '.github/**', allow_additions: false },
    ]
    const draft = protectedPathsDraft({
      rules,
      on_match: 'deny',
      is_default: false,
    })
    expect(draft).toEqual({
      mode: 'deny',
      additionsOnly: '**/tests/**\n**/*.spec.*',
      noChange: '.github/**',
    })
    expect(protectedPathRules(draft)).toEqual(rules)
  })

  it('drops blank and repeated lines and lets the stricter list win', () => {
    expect(
      protectedPathRules({
        mode: 'ask',
        additionsOnly: ' a/** \n\na/**\nb\n',
        noChange: 'b\n',
      }),
    ).toEqual([
      { pattern: 'a/**', allow_additions: true },
      { pattern: 'b', allow_additions: false },
    ])
  })
})

describe('protectedFileLabel', () => {
  const file = { path: 'tests/a.rs', removed: false, additions: 3, deletions: 1 }

  it('names edits, renames and removals', () => {
    expect(protectedFileLabel(file)).toBe('tests/a.rs, +3 −1')
    expect(protectedFileLabel({ ...file, removed: true })).toBe(
      'tests/a.rs, removed',
    )
    expect(
      protectedFileLabel({
        ...file,
        previous_path: 'tests/b.rs',
        additions: 0,
        deletions: 0,
      }),
    ).toBe('tests/b.rs → tests/a.rs')
  })
})
