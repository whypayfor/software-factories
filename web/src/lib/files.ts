export const CHAT_WORKING_DIR = '/workspace'
export const TEXT_CHUNK_BYTES = 512 * 1024
export const MAX_IMAGE_BYTES = 5 * 1024 * 1024
export const MAX_UPLOAD_BYTES = 1024 * 1024 * 1024
export const BINARY_SNIFF_BYTES = 8 * 1024
export const TRUNCATED_NOTICE = 'truncated: showing the first 2,000 entries'

export type FilePreviewKind = 'text' | 'binary' | 'image'

export interface FilePreviewPolicy {
  imageMimeType(name: string): string | null
  classify(name: string, size: number, bytes?: Uint8Array): FilePreviewKind
}

export interface ByteRange {
  start: number
  end: number
}

export interface ContentRange {
  start: number
  end: number
  total: number
}

export function normalizeAbsolutePath(path: string): string {
  const parts = path.split('/').filter((part) => part.length > 0)
  return `/${parts.join('/')}`
}

export function parentPath(path: string): string | null {
  const normalized = normalizeAbsolutePath(path)
  if (normalized === '/') return null
  const parts = normalized.split('/').filter((part) => part.length > 0)
  parts.pop()
  return parts.length === 0 ? '/' : `/${parts.join('/')}`
}

export function joinPath(directory: string, name: string): string {
  const normalized = normalizeAbsolutePath(directory)
  if (normalized === '/') return `/${name}`
  return `${normalized}/${name}`
}

export function breadcrumbs(path: string): Array<{ label: string; path: string }> {
  const normalized = normalizeAbsolutePath(path)
  const crumbs = [{ label: '/', path: '/' }]
  if (normalized === '/') return crumbs
  const parts = normalized.split('/').filter((part) => part.length > 0)
  let current = ''
  for (const part of parts) {
    current = `${current}/${part}`
    crumbs.push({ label: part, path: current })
  }
  return crumbs
}

export function isHiddenName(name: string): boolean {
  return name.startsWith('.') && name !== '.' && name !== '..'
}

export function imageMimeType(name: string): string | null {
  const dot = name.lastIndexOf('.')
  if (dot === -1) return null
  switch (name.slice(dot + 1).toLowerCase()) {
    case 'png':
      return 'image/png'
    case 'jpg':
    case 'jpeg':
      return 'image/jpeg'
    case 'gif':
      return 'image/gif'
    case 'webp':
      return 'image/webp'
    case 'svg':
      return 'image/svg+xml'
    default:
      return null
  }
}

export function isImageName(name: string): boolean {
  return imageMimeType(name) !== null
}

export function hasNulByte(
  bytes: Uint8Array,
  limit = BINARY_SNIFF_BYTES,
): boolean {
  const end = Math.min(bytes.length, limit)
  for (let index = 0; index < end; index += 1) {
    if (bytes[index] === 0) return true
  }
  return false
}

export function classifyFile(
  name: string,
  size: number,
  bytes?: Uint8Array,
): FilePreviewKind {
  if (isImageName(name)) {
    if (size < MAX_IMAGE_BYTES) return 'image'
    return 'binary'
  }
  if (bytes && hasNulByte(bytes)) return 'binary'
  return 'text'
}

export const DEFAULT_FILE_PREVIEW_POLICY: FilePreviewPolicy = {
  imageMimeType,
  classify: classifyFile,
}

export function initialTextRange(size: number): ByteRange | null {
  if (size <= 0) return null
  return { start: 0, end: Math.min(size, TEXT_CHUNK_BYTES) - 1 }
}

export function nextTextRange(
  loadedBytes: number,
  totalSize: number,
): ByteRange | null {
  if (loadedBytes >= totalSize) return null
  return {
    start: loadedBytes,
    end: Math.min(totalSize, loadedBytes + TEXT_CHUNK_BYTES) - 1,
  }
}

export function rangeHeader(range: ByteRange): string {
  return `bytes=${range.start}-${range.end}`
}

export function parseContentRange(value: string | null): ContentRange | null {
  if (!value) return null
  const match = /^bytes (\d+)-(\d+)\/(\d+)$/.exec(value.trim())
  if (!match) return null
  const start = Number(match[1])
  const end = Number(match[2])
  const total = Number(match[3])
  if (
    !Number.isSafeInteger(start) ||
    !Number.isSafeInteger(end) ||
    !Number.isSafeInteger(total)
  ) {
    return null
  }
  return { start, end, total }
}

export function uploadSizeError(size: number): string | null {
  if (size > MAX_UPLOAD_BYTES) return 'file is larger than 1 GiB'
  return null
}

export function formatBytes(size: number): string {
  if (size < 1024) return `${size} B`
  const units = ['KiB', 'MiB', 'GiB', 'TiB']
  let value = size / 1024
  let unit = units[0]!
  for (let index = 1; index < units.length; index += 1) {
    if (value < 1024) break
    value /= 1024
    unit = units[index]!
  }
  const rounded = value >= 10 ? value.toFixed(0) : value.toFixed(1)
  return `${rounded.replace(/\.0$/, '')} ${unit}`
}

export function formatMode(mode: number): string {
  return (mode & 0o7777).toString(8).padStart(4, '0')
}

export function absoluteChangedPath(
  path: string,
  root = CHAT_WORKING_DIR,
): string {
  const trimmed = path.trim()
  if (trimmed.startsWith('/')) return normalizeAbsolutePath(trimmed)
  return joinPath(root, trimmed.replace(/^\.\//, ''))
}

export function changedPathSet(
  paths: string[],
  root = CHAT_WORKING_DIR,
): Set<string> {
  return new Set(paths.map((path) => absoluteChangedPath(path, root)))
}

export function findChangedFile<T extends { path: string }>(
  files: T[],
  absolutePath: string,
  root = CHAT_WORKING_DIR,
): T | null {
  const normalized = normalizeAbsolutePath(absolutePath)
  return (
    files.find(
      (file) => absoluteChangedPath(file.path, root) === normalized,
    ) ?? null
  )
}
