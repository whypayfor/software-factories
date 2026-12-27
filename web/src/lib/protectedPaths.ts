import type {
  ProtectedFile,
  ProtectedPathRule,
  ProtectedPathsMode,
  ProtectedPathsSettings,
} from '../types'

/** The three answers to a protected change, in the order they are offered. */
export const PROTECTED_PATHS_MODES: readonly {
  value: ProtectedPathsMode
  label: string
  description: string
}[] = [
  {
    value: 'ask',
    label: 'Warn',
    description:
      'The pull request opens as a draft with a notice that lists the files.',
  },
  {
    value: 'deny',
    label: 'Block',
    description:
      'Agents cannot open the pull request. One a person opens becomes a draft with a notice.',
  },
  {
    value: 'allow',
    label: 'Off',
    description: 'Pull requests are not checked.',
  },
]

/** The rules as two lists of patterns, one per line. */
export interface ProtectedPathsDraft {
  mode: ProtectedPathsMode
  additionsOnly: string
  noChange: string
}

/** Splits saved rules into the two lists the form edits. */
export function protectedPathsDraft(
  settings: ProtectedPathsSettings,
): ProtectedPathsDraft {
  const list = (allowAdditions: boolean) =>
    settings.rules
      .filter((rule) => rule.allow_additions === allowAdditions)
      .map((rule) => rule.pattern)
      .join('\n')
  return {
    mode: settings.on_match,
    additionsOnly: list(true),
    noChange: list(false),
  }
}

/** Builds rules from the two lists; a pattern in both lists allows no change. */
export function protectedPathRules(
  draft: ProtectedPathsDraft,
): ProtectedPathRule[] {
  const patterns = (text: string) => [
    ...new Set(
      text
        .split('\n')
        .map((line) => line.trim())
        .filter((line) => line !== ''),
    ),
  ]
  const noChange = patterns(draft.noChange)
  const additionsOnly = patterns(draft.additionsOnly).filter(
    (pattern) => !noChange.includes(pattern),
  )
  return [
    ...additionsOnly.map((pattern) => ({ pattern, allow_additions: true })),
    ...noChange.map((pattern) => ({ pattern, allow_additions: false })),
  ]
}

/** Describes how a pull request changes one protected file. */
export function protectedFileLabel(file: ProtectedFile): string {
  const name = file.previous_path
    ? `${file.previous_path} → ${file.path}`
    : file.path
  if (file.removed) return `${name}, removed`
  if (file.additions === 0 && file.deletions === 0) return name
  return `${name}, +${file.additions} −${file.deletions}`
}
