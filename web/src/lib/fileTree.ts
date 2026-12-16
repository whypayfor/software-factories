import type { FileEntry } from '../types'

export type DirectoryStatus = 'idle' | 'loading' | 'loaded' | 'error'

export interface DirectoryState {
  status: DirectoryStatus
  entries: FileEntry[]
  truncated: boolean
  error: string | null
}

export interface FileTreeState {
  root: string
  expanded: Record<string, boolean>
  directories: Record<string, DirectoryState>
}

export type FileTreeAction =
  | { type: 'reset'; root: string }
  | { type: 'expand'; path: string }
  | { type: 'collapse'; path: string }
  | { type: 'toggle'; path: string }
  | { type: 'load-start'; path: string }
  | {
      type: 'load-success'
      path: string
      entries: FileEntry[]
      truncated: boolean
    }
  | { type: 'load-error'; path: string; message: string }
  | { type: 'refresh-start' }

function emptyDirectory(): DirectoryState {
  return { status: 'idle', entries: [], truncated: false, error: null }
}

export function initialFileTreeState(root: string): FileTreeState {
  return { root, expanded: {}, directories: {} }
}

export function isDirectoryExpanded(
  state: FileTreeState,
  path: string,
): boolean {
  return state.expanded[path] === true
}

export function openDirectoryPaths(state: FileTreeState): string[] {
  const paths = [state.root]
  for (const [path, open] of Object.entries(state.expanded)) {
    if (open && path !== state.root) paths.push(path)
  }
  return paths
}

export function fileTreeReducer(
  state: FileTreeState,
  action: FileTreeAction,
): FileTreeState {
  switch (action.type) {
    case 'reset':
      return initialFileTreeState(action.root)
    case 'expand':
      return {
        ...state,
        expanded: { ...state.expanded, [action.path]: true },
        directories: state.directories[action.path]
          ? state.directories
          : { ...state.directories, [action.path]: emptyDirectory() },
      }
    case 'collapse': {
      const prefix = `${action.path}/`
      const expanded: Record<string, boolean> = {}
      for (const [path, open] of Object.entries(state.expanded)) {
        if (path === action.path || path.startsWith(prefix)) continue
        expanded[path] = open
      }
      return { ...state, expanded }
    }
    case 'toggle':
      return isDirectoryExpanded(state, action.path)
        ? fileTreeReducer(state, { type: 'collapse', path: action.path })
        : fileTreeReducer(state, { type: 'expand', path: action.path })
    case 'load-start': {
      const current = state.directories[action.path] ?? emptyDirectory()
      return {
        ...state,
        directories: {
          ...state.directories,
          [action.path]: { ...current, status: 'loading', error: null },
        },
      }
    }
    case 'load-success':
      return {
        ...state,
        directories: {
          ...state.directories,
          [action.path]: {
            status: 'loaded',
            entries: action.entries,
            truncated: action.truncated,
            error: null,
          },
        },
      }
    case 'load-error': {
      const current = state.directories[action.path] ?? emptyDirectory()
      return {
        ...state,
        directories: {
          ...state.directories,
          [action.path]: {
            ...current,
            status: 'error',
            error: action.message,
          },
        },
      }
    }
    case 'refresh-start': {
      const directories = { ...state.directories }
      for (const path of openDirectoryPaths(state)) {
        const current = directories[path] ?? emptyDirectory()
        directories[path] = { ...current, status: 'loading', error: null }
      }
      return { ...state, directories }
    }
  }
}
