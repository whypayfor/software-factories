import { describe, expect, it } from 'vitest'
import {
  absoluteChangedPath,
  breadcrumbs,
  changedPathSet,
  classifyFile,
  findChangedFile,
  formatBytes,
  formatMode,
  hasNulByte,
  imageMimeType,
  initialTextRange,
  joinPath,
  MAX_IMAGE_BYTES,
  MAX_UPLOAD_BYTES,
  nextTextRange,
  parentPath,
  parseContentRange,
  rangeHeader,
  TEXT_CHUNK_BYTES,
  uploadSizeError,
} from './files'

describe('file paths', () => {
  it('builds breadcrumbs from root to the working directory', () => {
    expect(breadcrumbs('/workspace')).toEqual([
      { label: '/', path: '/' },
      { label: 'workspace', path: '/workspace' },
    ])
    expect(breadcrumbs('/workspace/src/lib')).toEqual([
      { label: '/', path: '/' },
      { label: 'workspace', path: '/workspace' },
      { label: 'src', path: '/workspace/src' },
      { label: 'lib', path: '/workspace/src/lib' },
    ])
    expect(breadcrumbs('/')).toEqual([{ label: '/', path: '/' }])
  })

  it('joins and walks paths without losing the root', () => {
    expect(joinPath('/', 'etc')).toBe('/etc')
    expect(joinPath('/workspace', 'notes.txt')).toBe('/workspace/notes.txt')
    expect(parentPath('/workspace/notes.txt')).toBe('/workspace')
    expect(parentPath('/workspace')).toBe('/')
    expect(parentPath('/')).toBeNull()
  })

  it('maps relative changed paths into the chat working directory', () => {
    expect(absoluteChangedPath('notes.txt')).toBe('/workspace/notes.txt')
    expect(absoluteChangedPath('./src/a.ts')).toBe('/workspace/src/a.ts')
    expect(absoluteChangedPath('/tmp/x')).toBe('/tmp/x')
    const set = changedPathSet(['notes.txt', 'src/a.ts'])
    expect(set.has('/workspace/notes.txt')).toBe(true)
    expect(set.has('/workspace/src/a.ts')).toBe(true)
    expect(
      findChangedFile([{ path: 'notes.txt' }], '/workspace/notes.txt'),
    ).toEqual({ path: 'notes.txt' })
  })
})

describe('file classification', () => {
  it('detects a NUL byte only in the first 8 KiB', () => {
    const early = new Uint8Array(16).fill(1)
    early[10] = 0
    expect(hasNulByte(early)).toBe(true)
    const late = new Uint8Array(9000).fill(1)
    late[8500] = 0
    expect(hasNulByte(late)).toBe(false)
    expect(classifyFile('data.txt', late.length, late)).toBe('text')
  })

  it('classifies text, binary and images by extension and size', () => {
    expect(classifyFile('notes.txt', 12, new TextEncoder().encode('hello\n'))).toBe(
      'text',
    )
    expect(
      classifyFile('archive.bin', 4, new Uint8Array([1, 0, 2, 3])),
    ).toBe('binary')
    expect(classifyFile('photo.png', 1024)).toBe('image')
    expect(classifyFile('icon.svg', 100)).toBe('image')
    expect(classifyFile('photo.webp', MAX_IMAGE_BYTES)).toBe('binary')
    expect(imageMimeType('photo.JPG')).toBe('image/jpeg')
    expect(imageMimeType('notes.txt')).toBeNull()
  })
})

describe('range paging', () => {
  it('requests a range for the whole small file and chunks larger files', () => {
    expect(initialTextRange(0)).toBeNull()
    expect(initialTextRange(10)).toEqual({ start: 0, end: 9 })
    expect(rangeHeader(initialTextRange(10)!)).toBe('bytes=0-9')
    expect(initialTextRange(TEXT_CHUNK_BYTES + 5)).toEqual({
      start: 0,
      end: TEXT_CHUNK_BYTES - 1,
    })
  })

  it('pages through the rest of a large file until the end', () => {
    const total = TEXT_CHUNK_BYTES * 2 + 7
    const first = nextTextRange(TEXT_CHUNK_BYTES, total)
    expect(first).toEqual({
      start: TEXT_CHUNK_BYTES,
      end: TEXT_CHUNK_BYTES * 2 - 1,
    })
    const second = nextTextRange(TEXT_CHUNK_BYTES * 2, total)
    expect(second).toEqual({ start: TEXT_CHUNK_BYTES * 2, end: total - 1 })
    expect(nextTextRange(total, total)).toBeNull()
  })

  it('reads the total size from a content-range header', () => {
    expect(parseContentRange('bytes 0-9/25')).toEqual({
      start: 0,
      end: 9,
      total: 25,
    })
    expect(parseContentRange('bytes */25')).toBeNull()
    expect(parseContentRange(null)).toBeNull()
  })
})

describe('upload limits and formatting', () => {
  it('refuses files over 1 GiB and allows exactly 1 GiB', () => {
    expect(uploadSizeError(MAX_UPLOAD_BYTES)).toBeNull()
    expect(uploadSizeError(MAX_UPLOAD_BYTES + 1)).toBe(
      'file is larger than 1 GiB',
    )
  })

  it('formats sizes and octal modes', () => {
    expect(formatBytes(0)).toBe('0 B')
    expect(formatBytes(1024)).toBe('1 KiB')
    expect(formatBytes(1536)).toBe('1.5 KiB')
    expect(formatBytes(5 * 1024 * 1024)).toBe('5 MiB')
    expect(formatMode(0o644)).toBe('0644')
    expect(formatMode(0o4755)).toBe('4755')
  })
})
