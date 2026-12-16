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

function cleanPath(raw: string): string | null {
  const withoutTimestamp = raw.split('\t')[0]?.trim() ?? ''
  if (!withoutTimestamp || withoutTimestamp === '/dev/null') return null
  if (withoutTimestamp.startsWith('a/') || withoutTimestamp.startsWith('b/')) {
    return withoutTimestamp.slice(2)
  }
  return withoutTimestamp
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

function parseOldNew(output: string): EditDiff | null {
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
    path: pathValue,
    lines,
    additions: newMiddle.length,
    deletions: oldMiddle.length,
  }
}

export function extractEditDiff(output: string | null): EditDiff | null {
  if (!output || output.trim() === '') return null
  return parseUnifiedDiff(output) ?? parseOldNew(output)
}
