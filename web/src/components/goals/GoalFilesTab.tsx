import { useInfiniteQuery, useQueryClient } from '@tanstack/react-query'
import {
  Fragment,
  useId,
  useMemo,
  useRef,
  useState,
  type DragEvent,
  type FormEvent,
  type ReactNode,
} from 'react'
import {
  createGoalDirectory,
  deleteGoalFile,
  fetchGoalFileBlob,
  fetchGoalFileBytes,
  listGoalFiles,
  renameGoalFile,
  uploadGoalFile,
} from '../../api'
import { useWhoami } from '../../hooks/useWhoami'
import {
  breadcrumbs,
  formatBytes,
  joinPath,
  normalizeAbsolutePath,
  parentPath,
} from '../../lib/files'
import {
  GOAL_FILE_PREVIEW_POLICY,
  canWriteGoalFiles,
  describeGoalFileAuthor,
  isQuotaWarning,
  sortGoalFileEntries,
} from '../../lib/goalFiles'
import { formatDateTime, formatRelativeTime } from '../../lib/format'
import { cn } from '../../lib/utils'
import type {
  Goal,
  GoalAgent,
  GoalFileEntry,
  GoalFileUsage,
} from '../../types'
import { FileViewer, type FileViewerSource } from '../FileViewer'
import { ConfirmDialog } from '../people/peopleUi'
import { Button } from '../ui/button'
import { Input } from '../ui/input'
import { Label } from '../ui/label'

interface GoalFilesTabProps {
  apiKey: string | null
  goal: Goal
  agents: GoalAgent[]
  pollInterval: number | false
  dir: string
  filePath: string | null
  onNavigate: (next: { dir: string; file: string | null }) => void
  onSelectAgent: (agentId: string) => void
}

interface UploadItem {
  id: number
  name: string
  size: number
  percent: number
  status: 'uploading' | 'done' | 'error'
  error: string | null
}

function errorMessage(error: unknown, fallback: string): string {
  if (error instanceof Error && error.message.trim() !== '') {
    return error.message
  }
  return fallback
}

function Spinner({ label = 'Loading' }: { label?: string }) {
  return (
    <span
      aria-label={label}
      className="inline-block size-2.5 shrink-0 animate-spin rounded-full border border-line border-t-acc"
    />
  )
}

function QuotaMeter({
  label,
  used,
  quota,
  formatValue,
}: {
  label: string
  used: number
  quota: number
  formatValue: (value: number) => string
}) {
  const warning = isQuotaWarning(used, quota)
  const ratio =
    quota <= 0 ? (used > 0 ? 1 : 0) : Math.min(1, Math.max(0, used / quota))
  return (
    <div className="min-w-0 flex-1">
      <div className="flex items-baseline justify-between gap-2 font-mono text-[10px]">
        <span className="text-mut">{label}</span>
        <span className={cn(warning ? 'text-warn' : 'text-mut')}>
          {formatValue(used)} / {formatValue(quota)}
        </span>
      </div>
      <div
        role="meter"
        aria-label={`${label} usage`}
        aria-valuemin={0}
        aria-valuemax={quota}
        aria-valuenow={used}
        className="mt-1 h-1 overflow-hidden rounded-[2px] bg-panel2"
      >
        <div
          className={cn(
            'h-full transition-[width]',
            warning ? 'bg-warn' : 'bg-mut/60',
          )}
          style={{ width: `${ratio * 100}%` }}
        />
      </div>
    </div>
  )
}

function GoalFileTextDialog({
  title,
  description,
  label,
  value,
  onValueChange,
  error,
  pending,
  submitLabel,
  pendingLabel,
  onCancel,
  onSubmit,
}: {
  title: string
  description: ReactNode
  label: string
  value: string
  onValueChange: (value: string) => void
  error: string | null
  pending: boolean
  submitLabel: string
  pendingLabel: string
  onCancel: () => void
  onSubmit: (event: FormEvent<HTMLFormElement>) => void
}) {
  const titleId = useId()
  const inputId = useId()
  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-bg/80 p-4">
      <form
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        onSubmit={onSubmit}
        className="w-full max-w-sm rounded-[6px] border border-line bg-panel p-4"
      >
        <h2
          id={titleId}
          className="text-[15px] font-semibold tracking-[-0.03em]"
        >
          {title}
        </h2>
        <p className="mt-2 text-[12px] text-mut">{description}</p>
        <div className="mt-3 space-y-1.5">
          <Label htmlFor={inputId}>{label}</Label>
          <Input
            id={inputId}
            value={value}
            autoComplete="off"
            autoFocus
            onChange={(event) => onValueChange(event.target.value)}
          />
        </div>
        {error ? (
          <p className="mt-2 text-[11px] text-bad" role="alert">
            {error}
          </p>
        ) : null}
        <div className="mt-4 flex justify-end gap-2">
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={pending}
            onClick={onCancel}
          >
            Cancel
          </Button>
          <Button
            type="submit"
            size="sm"
            disabled={pending || value.trim() === ''}
          >
            {pending ? pendingLabel : submitLabel}
          </Button>
        </div>
      </form>
    </div>
  )
}

const ROW_GRID =
  'grid items-center gap-x-1.5 px-2 grid-cols-[minmax(0,1fr)_auto] @xl:grid-cols-[minmax(0,1fr)_52px_48px_58px_minmax(0,104px)_auto]'

export function GoalFilesTab({
  apiKey,
  goal,
  agents,
  pollInterval,
  dir,
  filePath,
  onNavigate,
  onSelectAgent,
}: GoalFilesTabProps) {
  const queryClient = useQueryClient()
  const whoami = useWhoami().data
  const canWrite = canWriteGoalFiles(goal, whoami)
  const [uploads, setUploads] = useState<UploadItem[]>([])
  const [dragging, setDragging] = useState(false)
  const [newFolderOpen, setNewFolderOpen] = useState(false)
  const [newFolderName, setNewFolderName] = useState('')
  const [newFolderError, setNewFolderError] = useState<string | null>(null)
  const [creatingFolder, setCreatingFolder] = useState(false)
  const [renameTarget, setRenameTarget] = useState<GoalFileEntry | null>(null)
  const [renamePath, setRenamePath] = useState('')
  const [renameError, setRenameError] = useState<string | null>(null)
  const [renaming, setRenaming] = useState(false)
  const [deleteTarget, setDeleteTarget] = useState<GoalFileEntry | null>(null)
  const [deleteError, setDeleteError] = useState<string | null>(null)
  const [deleting, setDeleting] = useState(false)
  const fileInputRef = useRef<HTMLInputElement | null>(null)
  const nextUploadId = useRef(1)

  const filesQuery = useInfiniteQuery({
    queryKey: ['goal-files', apiKey, goal.id, dir],
    queryFn: ({ pageParam }) =>
      listGoalFiles(apiKey ?? '', goal.id, dir, pageParam),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (lastPage) => lastPage.next_cursor ?? undefined,
    enabled: apiKey !== null && goal.id !== '',
    refetchInterval: pollInterval,
  })

  const entries = useMemo(() => {
    const byPath = new Map<string, GoalFileEntry>()
    for (const page of filesQuery.data?.pages ?? []) {
      for (const entry of page.entries) byPath.set(entry.path, entry)
    }
    return sortGoalFileEntries([...byPath.values()])
  }, [filesQuery.data])

  const usage: GoalFileUsage | undefined =
    filesQuery.data?.pages[filesQuery.data.pages.length - 1]?.usage
  const selectedEntry =
    filePath === null
      ? null
      : (entries.find(
          (entry) => entry.path === filePath && entry.kind === 'file',
        ) ?? null)

  const viewerSource = useMemo<FileViewerSource>(
    () => ({
      fetchBytes: (path, range) =>
        fetchGoalFileBytes(apiKey ?? '', goal.id, path, range),
      fetchBlob: (path) => fetchGoalFileBlob(apiKey ?? '', goal.id, path),
    }),
    [apiKey, goal.id],
  )

  function refreshFiles() {
    return queryClient.invalidateQueries({
      queryKey: ['goal-files', apiKey, goal.id],
    })
  }

  function updateUpload(id: number, patch: Partial<UploadItem>) {
    setUploads((current) =>
      current.map((item) => (item.id === id ? { ...item, ...patch } : item)),
    )
  }

  async function uploadFiles(files: File[]) {
    if (!canWrite || files.length === 0) return
    const batch = files.map((file) => {
      const id = nextUploadId.current
      nextUploadId.current += 1
      const item: UploadItem = {
        id,
        name: file.name,
        size: file.size,
        percent: 0,
        status: 'uploading',
        error: null,
      }
      return { file, item, path: joinPath(dir, file.name) }
    })
    setUploads((current) => [...current, ...batch.map(({ item }) => item)])
    await Promise.all(
      batch.map(async ({ file, item, path }) => {
        try {
          await uploadGoalFile(apiKey ?? '', goal.id, path, file, (percent) =>
            updateUpload(item.id, { percent }),
          )
          updateUpload(item.id, { status: 'done', percent: 100 })
          await refreshFiles()
        } catch (cause) {
          updateUpload(item.id, {
            status: 'error',
            error: errorMessage(cause, 'upload failed'),
          })
          await refreshFiles().catch(() => undefined)
        }
      }),
    )
  }

  function handleFileInput(event: FormEvent<HTMLInputElement>) {
    const files = Array.from(event.currentTarget.files ?? [])
    event.currentTarget.value = ''
    if (files.length > 0) void uploadFiles(files)
  }

  function handleDragOver(event: DragEvent<HTMLDivElement>) {
    if (!canWrite) return
    event.preventDefault()
    if (event.dataTransfer.types.includes('Files')) setDragging(true)
  }

  function handleDrop(event: DragEvent<HTMLDivElement>) {
    if (!canWrite) return
    event.preventDefault()
    setDragging(false)
    const files = Array.from(event.dataTransfer.files)
    if (files.length > 0) void uploadFiles(files)
  }

  async function handleCreateFolder(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (creatingFolder) return
    const name = newFolderName.trim()
    if (name === '') {
      setNewFolderError('enter a folder name')
      return
    }
    setCreatingFolder(true)
    setNewFolderError(null)
    try {
      await createGoalDirectory(
        apiKey ?? '',
        goal.id,
        normalizeAbsolutePath(joinPath(dir, name)),
      )
      setNewFolderOpen(false)
      setNewFolderName('')
      await refreshFiles()
    } catch (cause) {
      setNewFolderError(errorMessage(cause, 'could not create folder'))
    } finally {
      setCreatingFolder(false)
    }
  }

  async function handleRename(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (!renameTarget || renaming) return
    const from = renameTarget.path
    const to = normalizeAbsolutePath(renamePath.trim())
    if (to === from) {
      setRenameTarget(null)
      return
    }
    setRenaming(true)
    setRenameError(null)
    try {
      const saved = await renameGoalFile(apiKey ?? '', goal.id, from, to)
      setRenameTarget(null)
      if (filePath && (filePath === from || filePath.startsWith(`${from}/`))) {
        const nextFile = `${saved.path}${filePath.slice(from.length)}`
        onNavigate({
          dir: parentPath(nextFile) ?? '/',
          file: nextFile,
        })
      } else if (dir === from || dir.startsWith(`${from}/`)) {
        onNavigate({ dir: `${saved.path}${dir.slice(from.length)}`, file: null })
      }
      await refreshFiles()
    } catch (cause) {
      setRenameError(errorMessage(cause, 'could not rename'))
    } finally {
      setRenaming(false)
    }
  }

  async function confirmDelete() {
    if (!deleteTarget || deleting) return
    const target = deleteTarget
    setDeleting(true)
    setDeleteError(null)
    try {
      await deleteGoalFile(apiKey ?? '', goal.id, target.path)
      setDeleteTarget(null)
      if (
        filePath &&
        (filePath === target.path || filePath.startsWith(`${target.path}/`))
      ) {
        onNavigate({ dir, file: null })
      }
      await refreshFiles()
    } catch (cause) {
      setDeleteError(errorMessage(cause, 'could not delete'))
    } finally {
      setDeleting(false)
    }
  }

  function navigateToDirectory(nextDir: string) {
    const normalized = normalizeAbsolutePath(nextDir)
    if (normalized === dir && filePath === null) return
    onNavigate({ dir: normalized, file: null })
  }

  function openFile(entry: GoalFileEntry) {
    onNavigate({ dir, file: entry.path })
  }

  function closeFile() {
    onNavigate({ dir, file: null })
  }

  function renderAuthor(entry: GoalFileEntry): ReactNode {
    const author = describeGoalFileAuthor(
      entry.modified_by,
      goal.members,
      agents,
    )
    if (author.kind === 'agent' && author.sessionId) {
      const sessionId = author.sessionId
      return (
        <button
          type="button"
          title={author.title}
          onClick={() => onSelectAgent(sessionId)}
          className="inline-flex min-w-0 max-w-full items-center gap-1 rounded-[2px] text-left outline-none hover:text-fg focus-visible:ring-1 focus-visible:ring-acc"
        >
          <span className="truncate">{author.label}</span>
          {author.detail ? (
            <span className="shrink-0 font-mono text-[9.5px] text-mut">
              {author.detail}
            </span>
          ) : null}
        </button>
      )
    }
    return (
      <span
        title={author.title}
        className="block min-w-0 truncate"
      >
        {author.label}
        {author.detail ? ` · ${author.detail}` : ''}
      </span>
    )
  }

  const crumbs = breadcrumbs(dir)
  const timeFormatter = (iso: string) => ({
    relative: formatRelativeTime(iso),
    exact: formatDateTime(iso),
  })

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
      {filePath === null ? (
      <div className="flex-none space-y-2 border-b border-line px-3 py-2">
        <div className="flex flex-wrap items-center gap-2">
          <nav
            aria-label="Current directory"
            className="flex min-w-0 flex-1 items-center gap-0.5 overflow-x-auto font-mono text-[10.5px] whitespace-nowrap"
          >
            {crumbs.map((crumb, index) => (
              <Fragment key={crumb.path}>
                {index > 1 ? <span className="text-mut">/</span> : null}
                <button
                  type="button"
                  aria-current={crumb.path === dir ? 'location' : undefined}
                  onClick={() => navigateToDirectory(crumb.path)}
                  className={cn(
                    'shrink-0 rounded-[2px] px-1 py-0.5 outline-none focus-visible:ring-1 focus-visible:ring-acc',
                    crumb.path === dir
                      ? 'text-fg'
                      : 'text-mut hover:text-fg',
                  )}
                >
                  {crumb.label}
                </button>
              </Fragment>
            ))}
          </nav>
          {filesQuery.isFetching && !filesQuery.isPending ? (
            <Spinner label="Refreshing files" />
          ) : null}
          {canWrite ? (
            <div className="flex shrink-0 items-center gap-1.5">
              <Button
                type="button"
                size="sm"
                variant="outline"
                onClick={() => {
                  setNewFolderName('')
                  setNewFolderError(null)
                  setNewFolderOpen(true)
                }}
              >
                New folder
              </Button>
              <Button
                type="button"
                size="sm"
                variant="outline"
                onClick={() => fileInputRef.current?.click()}
              >
                Upload
              </Button>
              <input
                ref={fileInputRef}
                type="file"
                multiple
                aria-label="Upload files"
                className="hidden"
                onChange={handleFileInput}
              />
            </div>
          ) : null}
        </div>
        <p className="text-[10.5px] text-mut">
          Files here are shared by every agent on the goal at{' '}
          <span className="font-mono text-fg/80">/goal</span>. A change appears
          to others when the file is closed.
        </p>
        {usage ? (
          <div className="flex flex-col gap-2 sm:flex-row sm:gap-4">
            <QuotaMeter
              label="Storage"
              used={usage.used_bytes}
              quota={usage.quota_bytes}
              formatValue={formatBytes}
            />
            <QuotaMeter
              label="Entries"
              used={usage.used_entries}
              quota={usage.quota_entries}
              formatValue={(value) => value.toLocaleString()}
            />
          </div>
        ) : null}
      </div>
      ) : null}

      {filePath === null && uploads.length > 0 ? (
        <div className="flex-none space-y-1.5 border-b border-line px-3 py-2">
          {uploads.map((item) => (
            <div key={item.id} className="space-y-1">
              {item.status === 'uploading' ? (
                <div>
                  <p className="font-mono text-[10.5px] text-mut">
                    Uploading {item.name}… {item.percent}%
                  </p>
                  <div
                    role="progressbar"
                    aria-label={`Uploading ${item.name}`}
                    aria-valuemin={0}
                    aria-valuemax={100}
                    aria-valuenow={item.percent}
                    className="mt-1 h-1 overflow-hidden rounded-full bg-line"
                  >
                    <div
                      className="h-full bg-acc transition-[width]"
                      style={{ width: `${item.percent}%` }}
                    />
                  </div>
                </div>
              ) : null}
              {item.status === 'done' ? (
                <p className="font-mono text-[10.5px] break-all text-ok">
                  Uploaded {item.name} · {formatBytes(item.size)}
                </p>
              ) : null}
              {item.status === 'error' ? (
                <p className="text-[11px] text-bad" role="alert">
                  <span className="font-mono break-all">{item.name}</span> —{' '}
                  {item.error}
                </p>
              ) : null}
            </div>
          ))}
        </div>
      ) : null}

      <div className="flex min-h-0 flex-1">
        {filePath === null ? (
        <div className="@container min-w-0 flex-1 overflow-y-auto">
          {filesQuery.isError ? (
            <div className="flex flex-wrap items-center gap-2 p-3 font-mono text-[10.5px] text-bad">
              <span role="alert">
                {errorMessage(filesQuery.error, 'Failed to load files.')}
              </span>
              <button
                type="button"
                onClick={() => void filesQuery.refetch()}
                className="text-mut underline-offset-2 outline-none hover:text-fg hover:underline focus-visible:ring-1 focus-visible:ring-acc"
              >
                Retry
              </button>
            </div>
          ) : null}
          {filesQuery.isPending ? (
            <div className="flex items-center gap-1.5 p-3 font-mono text-[10.5px] text-mut">
              <Spinner label="Loading files" />
              Loading files...
            </div>
          ) : null}
          {!filesQuery.isPending && entries.length === 0 && !filesQuery.isError ? (
            <p className="p-3 text-[12px] text-mut">
              {canWrite
                ? 'This folder is empty. Upload files or drag them here.'
                : 'This folder is empty.'}
            </p>
          ) : null}
          {entries.length > 0 ? (
            <div>
              <div
                className={cn(
                  ROW_GRID,
                  'hidden border-b border-line py-1 font-mono text-[9.5px] tracking-[0.09em] text-mut uppercase @xl:grid',
                )}
              >
                <span>Name</span>
                <span>Kind</span>
                <span>Size</span>
                <span>Changed</span>
                <span>By</span>
                <span />
              </div>
              <div role="list" aria-label="Goal files">
                {entries.map((entry) => {
                  const isDir = entry.kind === 'dir'
                  const sizeText = isDir ? '—' : formatBytes(entry.size)
                  const time = timeFormatter(entry.modified_at)
                  const active = filePath === entry.path
                  return (
                    <div
                      key={entry.path}
                      role="listitem"
                      data-file-path={entry.path}
                      className={cn(
                        ROW_GRID,
                        'group border-b border-line/60 py-1.5 hover:bg-panel2',
                        active && 'bg-panel2',
                      )}
                    >
                      <button
                        type="button"
                        title={entry.path}
                        aria-label={entry.name}
                        onClick={() =>
                          isDir ? navigateToDirectory(entry.path) : openFile(entry)
                        }
                        className={cn(
                          'min-w-0 rounded-[2px] text-left font-mono text-[11px] outline-none focus-visible:ring-1 focus-visible:ring-acc',
                          active ? 'text-fg underline decoration-line underline-offset-2' : 'text-fg/90 hover:text-fg',
                        )}
                      >
                        <span className="block truncate">{entry.name}</span>
                        <span className="mt-0.5 flex flex-wrap gap-x-2 font-mono text-[10px] text-mut @xl:hidden">
                          <span>{sizeText}</span>
                          <time dateTime={entry.modified_at} title={time.exact}>
                            {time.relative}
                          </time>
                        </span>
                      </button>
                      <span className="hidden truncate font-mono text-[10px] text-mut @xl:block">
                        {isDir ? 'Folder' : 'File'}
                      </span>
                      <span className="hidden truncate font-mono text-[10px] text-mut @xl:block">
                        {sizeText}
                      </span>
                      <span className="hidden truncate font-mono text-[10px] text-mut @xl:block">
                        <time dateTime={entry.modified_at} title={time.exact}>
                          {time.relative}
                        </time>
                      </span>
                      <span className="col-start-1 row-start-2 block min-w-0 truncate font-mono text-[10px] text-mut @xl:col-start-auto @xl:row-start-auto">
                        {renderAuthor(entry)}
                      </span>
                      <div className="col-start-2 row-start-1 flex items-center justify-end gap-0.5 @xl:col-start-auto @xl:row-start-auto">
                        {canWrite ? (
                          <>
                            <Button
                              type="button"
                              size="sm"
                              variant="ghost"
                              aria-label={`Rename ${entry.name}`}
                              className="h-6 px-1 text-[10px]"
                              onClick={() => {
                                setRenameTarget(entry)
                                setRenamePath(entry.path)
                                setRenameError(null)
                              }}
                            >
                              Rename
                            </Button>
                            <Button
                              type="button"
                              size="sm"
                              variant="ghost"
                              aria-label={`Delete ${entry.name}`}
                              className="h-6 px-1 text-[10px] text-mut hover:text-bad"
                              onClick={() => {
                                setDeleteError(null)
                                setDeleteTarget(entry)
                              }}
                            >
                              Delete
                            </Button>
                          </>
                        ) : null}
                      </div>
                    </div>
                  )
                })}
              </div>
              {filesQuery.hasNextPage ? (
                <div className="flex justify-center p-3">
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    disabled={filesQuery.isFetchingNextPage}
                    onClick={() => void filesQuery.fetchNextPage()}
                  >
                    {filesQuery.isFetchingNextPage ? 'Loading...' : 'Load more'}
                  </Button>
                </div>
              ) : null}
            </div>
          ) : null}
        </div>
        ) : null}

        {filePath !== null ? (
          <div className="fixed inset-0 z-50 flex min-h-0 flex-col bg-bg md:static md:z-auto md:min-w-0 md:flex-1">
            {selectedEntry ? (
              <FileViewer
                key={`${selectedEntry.path}:${selectedEntry.version}`}
                path={selectedEntry.path}
                entry={{
                  name: selectedEntry.name,
                  size: selectedEntry.size,
                  mode: selectedEntry.mode,
                  modified: selectedEntry.modified_at,
                }}
                source={viewerSource}
                preview={GOAL_FILE_PREVIEW_POLICY}
                revision={selectedEntry.version}
                onClose={closeFile}
              />
            ) : (
              <div className="flex h-full min-h-0 flex-col bg-bg">
                <div className="flex flex-none items-center gap-2 border-b border-line px-3 py-2">
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    className="md:hidden"
                    onClick={closeFile}
                  >
                    Back
                  </Button>
                  <span className="min-w-0 flex-1 truncate font-mono text-[11px] text-fg">
                    {filePath}
                  </span>
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    className="hidden md:inline-flex"
                    onClick={closeFile}
                  >
                    Close
                  </Button>
                </div>
                {filesQuery.isPending ? (
                  <div className="flex items-center gap-2 p-4 text-[11px] text-mut">
                    <Spinner label="Loading file" />
                    Loading file...
                  </div>
                ) : (
                  <p className="p-4 text-[12px] text-bad" role="alert">
                    {filesQuery.isError
                      ? errorMessage(filesQuery.error, 'Failed to load files.')
                      : 'File not found in this directory.'}
                  </p>
                )}
              </div>
            )}
          </div>
        ) : null}
      </div>

      {dragging && canWrite ? (
        <div className="pointer-events-none absolute inset-0 z-20 flex items-center justify-center border-2 border-dashed border-acc bg-bg/85 p-4 text-center">
          <p className="text-[12px] font-medium">
            Drop files to upload to{' '}
            <span className="font-mono">{dir}</span>
          </p>
        </div>
      ) : null}

      {newFolderOpen ? (
        <GoalFileTextDialog
          title="New folder"
          description={
            <>
              Create a folder in{' '}
              <span className="font-mono break-all text-fg">{dir}</span>.
            </>
          }
          label="Folder name"
          value={newFolderName}
          onValueChange={(value) => {
            setNewFolderName(value)
            setNewFolderError(null)
          }}
          error={newFolderError}
          pending={creatingFolder}
          submitLabel="Create folder"
          pendingLabel="Creating..."
          onCancel={() => {
            setNewFolderOpen(false)
            setNewFolderError(null)
          }}
          onSubmit={(event) => void handleCreateFolder(event)}
        />
      ) : null}

      {renameTarget ? (
        <GoalFileTextDialog
          title="Rename or move"
          description={
            <>
              Move or rename{' '}
              <span className="font-mono break-all text-fg">
                {renameTarget.path}
              </span>{' '}
              to a new absolute path.
            </>
          }
          label="New path"
          value={renamePath}
          onValueChange={(value) => {
            setRenamePath(value)
            setRenameError(null)
          }}
          error={renameError}
          pending={renaming}
          submitLabel="Save"
          pendingLabel="Saving..."
          onCancel={() => {
            setRenameTarget(null)
            setRenameError(null)
          }}
          onSubmit={(event) => void handleRename(event)}
        />
      ) : null}

      {deleteTarget ? (
        <ConfirmDialog
          title={
            deleteTarget.kind === 'dir' ? 'Delete directory?' : 'Delete file?'
          }
          description={
            <p>
              Delete{' '}
              <span className="font-mono break-all text-fg">
                {deleteTarget.path}
              </span>
              ?{' '}
              {deleteTarget.kind === 'dir'
                ? 'The directory must be empty. '
                : ''}
              This cannot be undone.
            </p>
          }
          confirmLabel="Delete"
          pendingLabel="Deleting..."
          pending={deleting}
          error={deleteError}
          onCancel={() => {
            setDeleteTarget(null)
            setDeleteError(null)
          }}
          onConfirm={() => void confirmDelete()}
        />
      ) : null}
    </div>
  )
}
