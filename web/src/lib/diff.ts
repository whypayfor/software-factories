export type DiffLineKind = 'add' | 'delete' | 'context' | 'hunk'

export interface DiffLine {
  kind: DiffLineKind
  text: string
}

export interface EditDiff {
  path: string | null
  lines: DiffLine[]
  additions: number
  deletions: number
}

export type DiffFileStatus = 'created' | 'edited' | 'deleted'

export interface DiffFile {
  path: string
  status: DiffFileStatus
  diff: EditDiff
}

function cleanPath(raw: string): string | null {
  const withoutTimestamp = raw.split('\t')[0]?.trim() ?? ''
  if (!withoutTimestamp || withoutTimestamp === '/dev/null') return null
  if (withoutTimestamp.startsWith('a/') || withoutTimestamp.startsWith('b/')) {
    return withoutTimestamp.slice(2)
  }
  return withoutTimestamp
}

interface DiffSection {
  gitOldPath: string | null
  gitNewPath: string | null
  oldPath: string | null
  newPath: string | null
  oldIsNull: boolean
  newIsNull: boolean
  isNew: boolean
  isDeleted: boolean
  renameFrom: string | null
  renameTo: string | null
  hasFileHeader: boolean
  hasHunk: boolean
  lines: DiffLine[]
  additions: number
  deletions: number
}

function emptySection(): DiffSection {
  return {
    gitOldPath: null,
    gitNewPath: null,
    oldPath: null,
    newPath: null,
    oldIsNull: false,
    newIsNull: false,
    isNew: false,
    isDeleted: false,
    renameFrom: null,
    renameTo: null,
    hasFileHeader: false,
    hasHunk: false,
    lines: [],
    additions: 0,
    deletions: 0,
  }
}

function hasSectionContent(section: DiffSection): boolean {
  return (
    section.oldPath !== null ||
    section.newPath !== null ||
    section.lines.length > 0 ||
    section.hasHunk ||
    section.isNew ||
    section.isDeleted ||
    section.renameFrom !== null ||
    section.renameTo !== null
  )
}

function hasSectionBody(section: DiffSection): boolean {
  return (
    section.oldPath !== null ||
    section.newPath !== null ||
    section.lines.length > 0 ||
    section.hasHunk
  )
}

function parseUnifiedSections(output: string): DiffSection[] {
  const rawLines = output.replace(/\r\n/g, '\n').split('\n')
  const sections: DiffSection[] = []
  let current = emptySection()

  const finishSection = () => {
    if (current.hasFileHeader || hasSectionContent(current)) {
      sections.push(current)
    }
    current = emptySection()
  }

  for (const raw of rawLines) {
    if (raw.startsWith('diff --git ')) {
      if (current.gitOldPath !== null || hasSectionContent(current)) {
        finishSection()
      }
      current.hasFileHeader = true
      const match = /^diff --git a\/(.+) b\/(.+)$/.exec(raw)
      if (match?.[1]) current.gitOldPath = match[1]
      if (match?.[2]) current.gitNewPath = match[2]
      continue
    }
    if (raw.startsWith('--- ')) {
      if (
        hasSectionBody(current) ||
        (current.gitOldPath === null && hasSectionContent(current))
      ) {
        finishSection()
      }
      current.hasFileHeader = true
      const path = cleanPath(raw.slice(4))
      if (path === null) {
        current.oldIsNull = true
      } else {
        current.oldPath = path
      }
      continue
    }
    if (raw.startsWith('+++ ')) {
      current.hasFileHeader = true
      const path = cleanPath(raw.slice(4))
      if (path === null) {
        current.newIsNull = true
      } else {
        current.newPath = path
      }
      continue
    }
    if (raw.startsWith('@@')) {
      current.hasHunk = true
      current.lines.push({ kind: 'hunk', text: raw })
      continue
    }
    if (raw.startsWith('new file mode')) {
      current.hasFileHeader = true
      current.isNew = true
      continue
    }
    if (raw.startsWith('deleted file mode')) {
      current.hasFileHeader = true
      current.isDeleted = true
      continue
    }
    if (raw.startsWith('rename from ')) {
      current.hasFileHeader = true
      current.renameFrom = cleanPath(raw.slice('rename from '.length))
      continue
    }
    if (raw.startsWith('rename to ')) {
      current.hasFileHeader = true
      current.renameTo = cleanPath(raw.slice('rename to '.length))
      continue
    }
    if (
      raw.startsWith('index ') ||
      raw.startsWith('old mode') ||
      raw.startsWith('new mode') ||
      raw.startsWith('similarity index') ||
      raw.startsWith('dissimilarity index') ||
      raw.startsWith('\\ No newline')
    ) {
      continue
    }
    if (raw.startsWith('+')) {
      current.lines.push({ kind: 'add', text: raw.slice(1) })
      current.additions += 1
      continue
    }
    if (raw.startsWith('-')) {
      current.lines.push({ kind: 'delete', text: raw.slice(1) })
      current.deletions += 1
      continue
    }
    if (raw.startsWith(' ')) {
      current.lines.push({ kind: 'context', text: raw.slice(1) })
      continue
    }
  }

  finishSection()
  return sections
}

function isCreationHunk(lines: DiffLine[]): boolean {
  const firstHunk = lines.find((line) => line.kind === 'hunk')
  return firstHunk ? /^@@ -0(?:,0)? \+/.test(firstHunk.text) : false
}

function sectionToFiles(section: DiffSection): DiffFile[] {
  if (!section.hasFileHeader && !section.hasHunk) return []
  const oldPath =
    section.oldPath ?? section.gitOldPath ?? section.renameFrom ?? null
  const newPath =
    section.newPath ?? section.gitNewPath ?? section.renameTo ?? null
  const renameFrom = section.renameFrom
  const renameTo = section.renameTo
  const renamed =
    (renameFrom !== null && renameTo !== null && renameFrom !== renameTo) ||
    (oldPath !== null &&
      newPath !== null &&
      !section.oldIsNull &&
      !section.newIsNull &&
      oldPath !== newPath)
  const hasRenameMetadata = renameFrom !== null || renameTo !== null

  if (
    section.lines.length === 0 &&
    !section.isNew &&
    !section.isDeleted &&
    !section.oldIsNull &&
    !section.newIsNull &&
    !hasRenameMetadata
  ) {
    return []
  }

  if (renamed) {
    const source = renameFrom ?? oldPath
    const target = renameTo ?? newPath
    if (!source || !target) return []
    const sourceLines = section.lines.filter((line) => line.kind !== 'add')
    const targetLines = section.lines.filter((line) => line.kind !== 'delete')
    return [
      {
        path: source,
        status: 'deleted',
        diff: {
          path: source,
          lines: sourceLines,
          additions: 0,
          deletions: section.deletions,
        },
      },
      {
        path: target,
        status: 'created',
        diff: {
          path: target,
          lines: targetLines,
          additions: section.additions,
          deletions: 0,
        },
      },
    ]
  }

  let status: DiffFileStatus = 'edited'
  if (section.oldIsNull || section.isNew) {
    status = 'created'
  } else if (section.newIsNull || section.isDeleted) {
    status = 'deleted'
  } else if (isCreationHunk(section.lines)) {
    status = 'created'
  }

  const path =
    status === 'created'
      ? (newPath ?? oldPath)
      : status === 'deleted'
        ? (oldPath ?? newPath)
        : (newPath ?? oldPath)
  if (!path) return []
  if (section.lines.length === 0 && status === 'edited') return []

  return [
    {
      path,
      status,
      diff: {
        path,
        lines: section.lines,
        additions: section.additions,
        deletions: section.deletions,
      },
    },
  ]
}

function parseUnifiedDiff(output: string): EditDiff | null {
  const rawLines = output.replace(/\r\n/g, '\n').split('\n')
  let path: string | null = null
  let hasFileHeader = false
  let hasHunk = false
  const lines: DiffLine[] = []
  let additions = 0
  let deletions = 0

  for (const raw of rawLines) {
    if (raw.startsWith('diff --git ')) {
      hasFileHeader = true
      const match = /^diff --git a\/(.+) b\/(.+)$/.exec(raw)
      if (match?.[2]) path = match[2]
      continue
    }
    if (raw.startsWith('--- ')) {
      hasFileHeader = true
      path = cleanPath(raw.slice(4)) ?? path
      continue
    }
    if (raw.startsWith('+++ ')) {
      hasFileHeader = true
      path = cleanPath(raw.slice(4)) ?? path
      continue
    }
    if (raw.startsWith('@@')) {
      hasHunk = true
      lines.push({ kind: 'hunk', text: raw })
      continue
    }
    if (
      raw.startsWith('index ') ||
      raw.startsWith('new file mode') ||
      raw.startsWith('deleted file mode') ||
      raw.startsWith('old mode') ||
      raw.startsWith('new mode') ||
      raw.startsWith('similarity index') ||
      raw.startsWith('rename from') ||
      raw.startsWith('rename to') ||
      raw.startsWith('\\ No newline')
    ) {
      continue
    }
    if (raw.startsWith('+')) {
      lines.push({ kind: 'add', text: raw.slice(1) })
      additions += 1
      continue
    }
    if (raw.startsWith('-')) {
      lines.push({ kind: 'delete', text: raw.slice(1) })
      deletions += 1
      continue
    }
    if (raw.startsWith(' ')) {
      lines.push({ kind: 'context', text: raw.slice(1) })
      continue
    }
  }

  if ((!hasHunk && !hasFileHeader) || lines.length === 0) return null
  return { path, lines, additions, deletions }
}

interface OldNewDiff {
  diff: EditDiff
  oldText: string
  newText: string
}

function parseOldNew(output: string): OldNewDiff | null {
  let value: unknown
  try {
    value = JSON.parse(output.trim())
  } catch {
    return null
  }
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    return null
  }
  const record = value as Record<string, unknown>
  const pairs: ReadonlyArray<readonly [string, string]> = [
    ['old', 'new'],
    ['old_content', 'new_content'],
    ['oldContent', 'newContent'],
    ['old_text', 'new_text'],
    ['oldText', 'newText'],
    ['old_string', 'new_string'],
    ['before', 'after'],
  ]
  let oldText: string | null = null
  let newText: string | null = null
  for (const [oldKey, newKey] of pairs) {
    if (
      typeof record[oldKey] === 'string' &&
      typeof record[newKey] === 'string'
    ) {
      oldText = record[oldKey] as string
      newText = record[newKey] as string
      break
    }
  }
  if (oldText === null || newText === null) return null
  if (oldText === newText) return null

  const pathValue =
    typeof record.path === 'string'
      ? record.path
      : typeof record.file === 'string'
        ? record.file
        : typeof record.filename === 'string'
          ? record.filename
          : typeof record.name === 'string'
            ? record.name
            : null

  const oldLines =
    oldText === '' ? [] : oldText.replace(/\r\n/g, '\n').split('\n')
  const newLines =
    newText === '' ? [] : newText.replace(/\r\n/g, '\n').split('\n')
  let prefix = 0
  while (
    prefix < oldLines.length &&
    prefix < newLines.length &&
    oldLines[prefix] === newLines[prefix]
  ) {
    prefix += 1
  }
  let suffix = 0
  while (
    suffix < oldLines.length - prefix &&
    suffix < newLines.length - prefix &&
    oldLines[oldLines.length - 1 - suffix] ===
      newLines[newLines.length - 1 - suffix]
  ) {
    suffix += 1
  }

  const lines: DiffLine[] = []
  for (let index = 0; index < prefix; index += 1) {
    lines.push({ kind: 'context', text: oldLines[index] ?? '' })
  }
  const oldMiddle = oldLines.slice(prefix, oldLines.length - suffix)
  const newMiddle = newLines.slice(prefix, newLines.length - suffix)
  for (const line of oldMiddle) {
    lines.push({ kind: 'delete', text: line })
  }
  for (const line of newMiddle) {
    lines.push({ kind: 'add', text: line })
  }
  for (let index = oldLines.length - suffix; index < oldLines.length; index += 1) {
    lines.push({ kind: 'context', text: oldLines[index] ?? '' })
  }
  return {
    diff: {
      path: pathValue,
      lines,
      additions: newMiddle.length,
      deletions: oldMiddle.length,
    },
    oldText,
    newText,
  }
}

export function extractEditDiff(output: string | null): EditDiff | null {
  if (!output || output.trim() === '') return null
  return parseUnifiedDiff(output) ?? parseOldNew(output)?.diff ?? null
}

export function extractDiffFiles(output: string | null): DiffFile[] {
  if (!output || output.trim() === '') return []
  const files = parseUnifiedSections(output).flatMap(sectionToFiles)
  if (files.length > 0) return files
  const oldNew = parseOldNew(output)
  if (!oldNew || !oldNew.diff.path) return []
  const status: DiffFileStatus =
    oldNew.oldText === ''
      ? 'created'
      : oldNew.newText === ''
        ? 'deleted'
        : 'edited'
  return [
    {
      path: oldNew.diff.path,
      status,
      diff: oldNew.diff,
    },
  ]
}
