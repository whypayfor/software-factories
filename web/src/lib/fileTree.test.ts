import { describe, expect, it } from 'vitest'
import type { FileEntry } from '../types'
import {
  fileTreeReducer,
  initialFileTreeState,
  isDirectoryExpanded,
  openDirectoryPaths,
} from './fileTree'

function entry(name: string, kind: FileEntry['kind'] = 'file'): FileEntry {
  return {
    name,
    kind,
    size: 1,
    mode: 0o644,
    modified: '2026-01-01T00:00:00Z',
  }
}

describe('file tree state', () => {
  it('expands and collapses directories while keeping cached entries', () => {
    let state = initialFileTreeState('/workspace')
    state = fileTreeReducer(state, { type: 'expand', path: '/workspace/src' })
    expect(isDirectoryExpanded(state, '/workspace/src')).toBe(true)
    expect(state.directories['/workspace/src']?.status).toBe('idle')
    state = fileTreeReducer(state, {
      type: 'load-success',
      path: '/workspace/src',
      entries: [entry('main.ts')],
      truncated: false,
    })
    expect(state.directories['/workspace/src']?.status).toBe('loaded')
    state = fileTreeReducer(state, { type: 'collapse', path: '/workspace/src' })
    expect(isDirectoryExpanded(state, '/workspace/src')).toBe(false)
    expect(state.directories['/workspace/src']?.entries).toHaveLength(1)
  })

  it('drops expanded descendants when a directory collapses', () => {
    let state = initialFileTreeState('/workspace')
    state = fileTreeReducer(state, { type: 'expand', path: '/workspace/src' })
    state = fileTreeReducer(state, { type: 'expand', path: '/workspace/src/lib' })
    expect(openDirectoryPaths(state)).toEqual([
      '/workspace',
      '/workspace/src',
      '/workspace/src/lib',
    ])
    state = fileTreeReducer(state, { type: 'collapse', path: '/workspace/src' })
    expect(openDirectoryPaths(state)).toEqual(['/workspace'])
  })

  it('records truncation and loading errors for a directory', () => {
    let state = initialFileTreeState('/workspace')
    state = fileTreeReducer(state, { type: 'load-start', path: '/workspace' })
    expect(state.directories['/workspace']?.status).toBe('loading')
    state = fileTreeReducer(state, {
      type: 'load-success',
      path: '/workspace',
      entries: [entry('f0')],
      truncated: true,
    })
    expect(state.directories['/workspace']?.truncated).toBe(true)
    state = fileTreeReducer(state, {
      type: 'load-error',
      path: '/workspace',
      message: 'not found',
    })
    expect(state.directories['/workspace']?.status).toBe('error')
    expect(state.directories['/workspace']?.error).toBe('not found')
    expect(state.directories['/workspace']?.entries).toHaveLength(1)
  })

  it('marks only open directories loading on refresh', () => {
    let state = initialFileTreeState('/workspace')
    state = fileTreeReducer(state, {
      type: 'load-success',
      path: '/workspace',
      entries: [entry('src', 'dir'), entry('other', 'dir')],
      truncated: false,
    })
    state = fileTreeReducer(state, { type: 'expand', path: '/workspace/src' })
    state = fileTreeReducer(state, {
      type: 'load-success',
      path: '/workspace/src',
      entries: [entry('a.ts')],
      truncated: false,
    })
    state = fileTreeReducer(state, { type: 'expand', path: '/workspace/other' })
    state = fileTreeReducer(state, { type: 'collapse', path: '/workspace/other' })
    state = fileTreeReducer(state, { type: 'refresh-start' })
    expect(state.directories['/workspace']?.status).toBe('loading')
    expect(state.directories['/workspace/src']?.status).toBe('loading')
    expect(state.directories['/workspace/src']?.entries).toHaveLength(1)
    expect(state.directories['/workspace/other']?.status).toBe('idle')
  })

  it('resets the tree when the root directory changes', () => {
    let state = initialFileTreeState('/workspace')
    state = fileTreeReducer(state, { type: 'expand', path: '/workspace/src' })
    state = fileTreeReducer(state, { type: 'reset', root: '/' })
    expect(state).toEqual({ root: '/', expanded: {}, directories: {} })
  })
})
