import {
  Fragment,
  useCallback,
  useEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
  type DragEvent,
} from 'react'
import {
  deleteFile,
  fetchFileBlob,
  fetchFileBytes,
  listFiles,
  uploadFile,
} from '../api'
import type { ChangedFile } from '../lib/changes'
import {
  changedPathSet,
  CHAT_WORKING_DIR,
  findChangedFile,
  formatBytes,
  isHiddenName,
  joinPath,
  TRUNCATED_NOTICE,
  uploadSizeError,
} from '../lib/files'
import {
  fileTreeReducer,
  initialFileTreeState,
  isDirectoryExpanded,
  openDirectoryPaths,
} from '../lib/fileTree'
import { cn } from '../lib/utils'
import type { FileEntry, FileUploadResponse } from '../types'
import { FileViewer, type FileViewerSource } from './FileViewer'
import { Button } from './ui/button'

interface FilesTabProps {
  apiKey: string
  computerId: string
  changedFiles: ChangedFile[]
  runRevision: number
  onShowChanges: (path: string) => void
}

interface SelectedFile {
  path: string
  entry: FileEntry
}

interface DeleteTarget {
  path: string
  name: string
  kind: FileEntry['kind']
  parent: string
}

function Spinner({ label = 'Loading' }: { label?: string }) {
  return (
    <span
      aria-label={label}
      className="inline-block size-2.5 shrink-0 animate-spin rounded-full border border-line border-t-acc"
    />
  )
}

export function FilesTab({
  apiKey,
  computerId,
  changedFiles,
  runRevision,
  onShowChanges,
}: FilesTabProps) {
  const [currentDir, setCurrentDir] = useState(CHAT_WORKING_DIR)
  const [tree, dispatch] = useReducer(fileTreeReducer, CHAT_WORKING_DIR, (root) =>
    initialFileTreeState(root),
  )
  const [selected, setSelected] = useState<SelectedFile | null>(null)
  const [viewerRevision, setViewerRevision] = useState(0)
  const [uploading, setUploading] = useState<{
    name: string
    percent: number
  } | null>(null)
  const [uploadMessage, setUploadMessage] = useState<string | null>(null)
  const [uploadError, setUploadError] = useState<string | null>(null)
  const [actionError, setActionError] = useState<string | null>(null)
  const [dragging, setDragging] = useState(false)
  const [deleteTarget, setDeleteTarget] = useState<DeleteTarget | null>(null)
  const [deleteError, setDeleteError] = useState<string | null>(null)
  const [deleting, setDeleting] = useState(false)
  const fileInputRef = useRef<HTMLInputElement | null>(null)
  const lastRunRevision = useRef(runRevision)

  const viewerSource = useMemo<FileViewerSource>(
    () => ({
      fetchBytes: (path, range) =>
        fetchFileBytes(apiKey, computerId, path, range),
      fetchBlob: (path) => fetchFileBlob(apiKey, computerId, path),
    }),
    [apiKey, computerId],
  )
  const changedPaths = useMemo(
    () => changedPathSet(changedFiles.map((file) => file.path)),
    [changedFiles],
  )
  const selectedChangedFile = useMemo(
    () =>
      selected ? findChangedFile(changedFiles, selected.path) : null,
    [changedFiles, selected],
  )

  const loadDirectory = useCallback(
    async (path: string) => {
      dispatch({ type: 'load-start', path })
      try {
        const response = await listFiles(apiKey, computerId, path)
        dispatch({
          type: 'load-success',
          path,
          entries: response.entries,
          truncated: response.truncated,
        })
      } catch (error) {
        dispatch({
          type: 'load-error',
          path,
          message:
            error instanceof Error ? error.message : 'failed to load directory',
        })
      }
    },
    [apiKey, computerId],
  )

  useEffect(() => {
    dispatch({ type: 'reset', root: currentDir })
    void loadDirectory(currentDir)
  }, [currentDir, loadDirectory])

  const refreshOpenDirectories = useCallback(() => {
    const paths = openDirectoryPaths(tree)
    dispatch({ type: 'refresh-start' })
    for (const path of paths) {
      void loadDirectory(path)
    }
    setViewerRevision((value) => value + 1)
  }, [loadDirectory, tree])

  useEffect(() => {
    if (lastRunRevision.current === runRevision) return
    lastRunRevision.current = runRevision
    refreshOpenDirectories()
  }, [runRevision, refreshOpenDirectories])

  function navigateTo(path: string) {
    if (path === currentDir) return
    setCurrentDir(path)
    setSelected(null)
    setUploadMessage(null)
    setUploadError(null)
    setActionError(null)
  }

  function toggleDirectory(path: string) {
    const expanded = isDirectoryExpanded(tree, path)
    if (expanded) {
      dispatch({ type: 'collapse', path })
      return
    }
    dispatch({ type: 'expand', path })
    const state = tree.directories[path]
    if (!state || state.status === 'idle' || state.status === 'error') {
      void loadDirectory(path)
    }
  }

  function openFile(entry: FileEntry, path: string) {
    setSelected({ path, entry })
    setUploadMessage(null)
    setUploadError(null)
  }

  async function uploadToDirectory(file: File) {
    const sizeError = uploadSizeError(file.size)
    if (sizeError) {
      setUploadError(sizeError)
      setUploadMessage(null)
      return
    }
    const path = joinPath(currentDir, file.name)
    setUploadError(null)
    setActionError(null)
    setUploadMessage(null)
    setUploading({ name: file.name, percent: 0 })
    try {
      const result: FileUploadResponse = await uploadFile(
        apiKey,
        computerId,
        path,
        file,
        (percent) => setUploading({ name: file.name, percent }),
      )
      setUploading(null)
      setUploadMessage(
        `Uploaded ${file.name} · ${formatBytes(result.size)} · sha256 ${result.sha256.slice(0, 12)}…`,
      )
      await loadDirectory(currentDir)
    } catch (error) {
      setUploading(null)
      setUploadError(
        error instanceof Error ? error.message : 'failed to upload file',
      )
    }
  }

  function handleFileInput(file: File | undefined) {
    if (file) void uploadToDirectory(file)
  }

  function handleDragOver(event: DragEvent<HTMLDivElement>) {
    event.preventDefault()
    if (event.dataTransfer.types.includes('Files')) setDragging(true)
  }

  function handleDrop(event: DragEvent<HTMLDivElement>) {
    event.preventDefault()
    setDragging(false)
    const file = event.dataTransfer.files[0]
    if (file) void uploadToDirectory(file)
  }

  async function confirmDelete() {
    if (!deleteTarget) return
    setDeleting(true)
    setDeleteError(null)
    try {
      await deleteFile(apiKey, computerId, deleteTarget.path)
      const removed = deleteTarget
      setDeleteTarget(null)
      setSelected((current) =>
        current &&
        (current.path === removed.path ||
          current.path.startsWith(`${removed.path}/`))
          ? null
          : current,
      )
      await loadDirectory(removed.parent)
    } catch (error) {
      setDeleteError(
        error instanceof Error ? error.message : 'failed to delete',
      )
    } finally {
      setDeleting(false)
    }
  }

  function renderEntries(
    dirPath: string,
    entries: FileEntry[],
    depth: number,
  ) {
    return entries.map((entry) => {
      const path = joinPath(dirPath, entry.name)
      const isDir = entry.kind === 'dir'
      const expanded = isDir && isDirectoryExpanded(tree, path)
      const dirState = tree.directories[path]
      const changed = changedPaths.has(path)
      const active = selected?.path === path
      const hidden = isHiddenName(entry.name)
      return (
        <div key={path}>
          <div
            className="group flex items-center gap-1 rounded-[3px] px-1 py-0.5 hover:bg-panel2"
            style={{ paddingLeft: `${depth * 12 + 4}px` }}
          >
            {isDir ? (
              <button
                type="button"
                aria-label={`${expanded ? 'Collapse' : 'Expand'} ${entry.name}`}
                aria-expanded={expanded}
                onClick={() => toggleDirectory(path)}
                className="grid size-4 shrink-0 place-items-center rounded-[2px] font-mono text-[9px] text-mut outline-none hover:text-fg focus-visible:ring-1 focus-visible:ring-acc"
              >
                {expanded ? '▾' : '▸'}
              </button>
            ) : (
              <span className="size-4 shrink-0" />
            )}
            <button
              type="button"
              title={entry.target ? `${entry.name} → ${entry.target}` : path}
              onClick={() =>
                isDir ? toggleDirectory(path) : openFile(entry, path)
              }
              className={cn(
                'flex min-w-0 flex-1 items-center gap-1.5 rounded-[2px] py-0.5 text-left font-mono text-[11px] outline-none focus-visible:ring-1 focus-visible:ring-acc',
                hidden ? 'text-mut' : active ? 'text-fg' : 'text-fg/90',
                active && 'font-medium',
              )}
            >
              {changed ? (
                <span
                  aria-label="Changed in this chat"
                  className="size-1.5 shrink-0 rounded-full bg-acc"
                />
              ) : null}
              <span
                className={cn(
                  'min-w-0 flex-1 truncate',
                  active && 'underline decoration-line underline-offset-2',
                )}
              >
                {entry.name}
              </span>
              {entry.kind === 'symlink' ? (
                <span className="shrink-0 truncate text-[10px] text-mut">
                  → {entry.target ?? ''}
                </span>
              ) : null}
              {isDir &&
              expanded &&
              dirState?.status === 'loading' &&
              dirState.entries.length > 0 ? (
                <Spinner label={`Refreshing ${entry.name}`} />
              ) : null}
            </button>
            {entry.kind !== 'other' ? (
              <button
                type="button"
                aria-label={`Delete ${entry.name}`}
                title={`Delete ${entry.name}`}
                onClick={() => {
                  setDeleteError(null)
                  setDeleteTarget({
                    path,
                    name: entry.name,
                    kind: entry.kind,
                    parent: dirPath,
                  })
                }}
                className="grid size-4 shrink-0 place-items-center rounded-[2px] font-mono text-[11px] text-mut opacity-70 outline-none hover:text-bad focus-visible:ring-1 focus-visible:ring-acc md:opacity-0 md:group-hover:opacity-100 md:focus-visible:opacity-100"
              >
                ×
              </button>
            ) : null}
          </div>
          {isDir && expanded ? (
            <div>
              {dirState?.status === 'loading' &&
              dirState.entries.length === 0 ? (
                <div
                  className="flex items-center gap-1.5 py-1 font-mono text-[10px] text-mut"
                  style={{ paddingLeft: `${(depth + 1) * 12 + 8}px` }}
                >
                  <Spinner label={`Loading ${entry.name}`} />
                  Loading...
                </div>
              ) : null}
              {dirState?.status === 'error' ? (
                <div
                  className="flex items-center gap-2 py-1 font-mono text-[10px] text-bad"
                  style={{ paddingLeft: `${(depth + 1) * 12 + 8}px` }}
                >
                  <span>{dirState.error ?? 'failed to load'}</span>
                  <button
                    type="button"
                    onClick={() => void loadDirectory(path)}
                    className="text-mut underline-offset-2 outline-none hover:text-fg hover:underline focus-visible:ring-1 focus-visible:ring-acc"
                  >
                    Retry
                  </button>
                </div>
              ) : null}
              {dirState?.entries.length
                ? renderEntries(path, dirState.entries, depth + 1)
                : null}
              {dirState?.status === 'loaded' &&
              dirState.entries.length === 0 ? (
                <div
                  className="py-1 font-mono text-[10px] text-mut"
                  style={{ paddingLeft: `${(depth + 1) * 12 + 8}px` }}
                >
                  Empty directory
                </div>
              ) : null}
              {dirState?.truncated ? (
                <div
                  className="py-1 font-mono text-[10px] text-mut"
                  style={{ paddingLeft: `${(depth + 1) * 12 + 8}px` }}
                >
                  {TRUNCATED_NOTICE}
                </div>
              ) : null}
            </div>
          ) : null}
        </div>
      )
    })
  }

  const rootState = tree.directories[currentDir]
  const crumbs = useMemo(() => {
    const parts = currentDir.split('/').filter((part) => part.length > 0)
    const result = [{ label: '/', path: '/' }]
    let current = ''
    for (const part of parts) {
      current = `${current}/${part}`
      result.push({ label: part, path: current })
    }
    return result
  }, [currentDir])

  const uploadErrorText = uploadError ?? actionError

  return (
    <div
      className="relative flex h-full min-h-0 flex-col"
      onDragOver={handleDragOver}
      onDragLeave={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget as Node)) {
          setDragging(false)
        }
      }}
      onDrop={handleDrop}
    >
      <div className="flex flex-none flex-wrap items-center gap-2 border-b border-line px-3 py-2">
        <nav
          aria-label="Current directory"
          className="flex min-w-0 flex-1 items-center gap-0.5 overflow-x-auto font-mono text-[10.5px] whitespace-nowrap"
        >
          {crumbs.map((crumb, index) => (
            <Fragment key={crumb.path}>
              {index > 1 ? <span className="text-mut">/</span> : null}
              <button
                type="button"
                aria-current={crumb.path === currentDir ? 'location' : undefined}
                onClick={() => navigateTo(crumb.path)}
                className={cn(
                  'shrink-0 rounded-[2px] px-1 py-0.5 outline-none focus-visible:ring-1 focus-visible:ring-acc',
                  crumb.path === currentDir
                    ? 'text-fg'
                    : 'text-mut hover:text-fg',
                )}
              >
                {crumb.label}
              </button>
            </Fragment>
          ))}
        </nav>
        {rootState?.status === 'loading' && rootState.entries.length > 0 ? (
          <Spinner label="Refreshing directory" />
        ) : null}
        <div className="flex shrink-0 items-center gap-1.5">
          <Button
            size="sm"
            variant="ghost"
            onClick={() => {
              setActionError(null)
              refreshOpenDirectories()
            }}
          >
            Refresh
          </Button>
          <Button
            size="sm"
            variant="outline"
            disabled={Boolean(uploading)}
            onClick={() => fileInputRef.current?.click()}
          >
            Upload
          </Button>
          <input
            ref={fileInputRef}
            type="file"
            aria-label="Upload file"
            className="hidden"
            onChange={(event) => {
              const file = event.target.files?.[0]
              event.target.value = ''
              handleFileInput(file)
            }}
          />
        </div>
      </div>

      {uploading || uploadMessage || uploadErrorText ? (
        <div className="flex-none space-y-1 border-b border-line px-3 py-2">
          {uploading ? (
            <div className="space-y-1">
              <p className="font-mono text-[10.5px] text-mut">
                Uploading {uploading.name}… {uploading.percent}%
              </p>
              <div className="h-1 overflow-hidden rounded-full bg-line">
                <div
                  className="h-full bg-acc transition-[width]"
                  style={{ width: `${uploading.percent}%` }}
                />
              </div>
            </div>
          ) : null}
          {uploadMessage ? (
            <p className="font-mono text-[10.5px] break-all text-ok">
              {uploadMessage}
            </p>
          ) : null}
          {uploadErrorText ? (
            <p className="text-[11px] text-bad" role="alert">
              {uploadErrorText}
            </p>
          ) : null}
        </div>
      ) : null}

      <div className="flex min-h-0 flex-1">
        <div
          className={cn(
            'min-w-0 overflow-y-auto p-2',
            selected
              ? 'flex-1 md:w-[42%] md:flex-none md:border-r md:border-line'
              : 'flex-1',
          )}
        >
          {!rootState ||
          (rootState.status === 'loading' &&
            rootState.entries.length === 0) ? (
            <div className="flex items-center gap-1.5 p-1 font-mono text-[10px] text-mut">
              <Spinner label="Loading directory" />
              Loading...
            </div>
          ) : null}
          {rootState?.status === 'error' ? (
            <div className="flex items-center gap-2 p-1 font-mono text-[10px] text-bad">
              <span>{rootState.error ?? 'failed to load'}</span>
              <button
                type="button"
                onClick={() => void loadDirectory(currentDir)}
                className="text-mut underline-offset-2 outline-none hover:text-fg hover:underline focus-visible:ring-1 focus-visible:ring-acc"
              >
                Retry
              </button>
            </div>
          ) : null}
          {rootState?.entries.length
            ? renderEntries(currentDir, rootState.entries, 0)
            : null}
          {rootState?.status === 'loaded' &&
          rootState.entries.length === 0 ? (
            <p className="p-1 font-mono text-[10px] text-mut">
              Empty directory
            </p>
          ) : null}
          {rootState?.truncated ? (
            <p className="p-1 font-mono text-[10px] text-mut">
              {TRUNCATED_NOTICE}
            </p>
          ) : null}
        </div>

        {selected ? (
          <div className="absolute inset-0 z-10 flex min-h-0 flex-col bg-bg md:static md:z-auto md:min-w-0 md:flex-1">
            <FileViewer
              key={`${selected.path}:${viewerRevision}`}
              path={selected.path}
              entry={selected.entry}
              source={viewerSource}
              changed={changedPaths.has(selected.path)}
              revision={viewerRevision}
              onClose={() => setSelected(null)}
              onShowChanges={() => {
                if (selectedChangedFile) {
                  onShowChanges(selectedChangedFile.path)
                }
              }}
            />
          </div>
        ) : (
          <div className="hidden min-w-0 flex-1 items-center justify-center p-6 text-center text-[11px] text-mut md:flex">
            Select a file to view it.
          </div>
        )}
      </div>

      {dragging ? (
        <div className="pointer-events-none absolute inset-0 z-20 flex items-center justify-center border-2 border-dashed border-acc bg-bg/85 p-4 text-center">
          <p className="text-[12px] font-medium">
            Drop a file to upload to{' '}
            <span className="font-mono">{currentDir}</span>
          </p>
        </div>
      ) : null}

      {deleteTarget ? (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-bg/80 p-4">
          <div
            role="dialog"
            aria-modal="true"
            aria-labelledby="delete-file-title"
            className="w-full max-w-sm rounded-[6px] border border-line bg-panel p-4"
          >
            <h2
              id="delete-file-title"
              className="text-[15px] font-semibold tracking-[-0.03em]"
            >
              Delete {deleteTarget.kind === 'dir' ? 'directory' : 'file'}?
            </h2>
            <p className="mt-2 text-[12px] text-mut">
              Delete{' '}
              <span className="font-mono break-all text-fg">
                {deleteTarget.path}
              </span>
              ? This cannot be undone.
            </p>
            {deleteError ? (
              <p className="mt-2 text-[11px] text-bad" role="alert">
                {deleteError}
              </p>
            ) : null}
            <div className="mt-4 flex justify-end gap-2">
              <Button
                size="sm"
                variant="outline"
                disabled={deleting}
                onClick={() => setDeleteTarget(null)}
              >
                Cancel
              </Button>
              <Button
                size="sm"
                variant="destructive"
                disabled={deleting}
                onClick={() => void confirmDelete()}
              >
                {deleting ? 'Deleting...' : 'Delete'}
              </Button>
            </div>
          </div>
        </div>
      ) : null}
    </div>
  )
}
