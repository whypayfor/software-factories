import { useEffect, useMemo, useState } from 'react'
import type { FileContentResult } from '../api'
import {
  DEFAULT_FILE_PREVIEW_POLICY,
  formatBytes,
  formatMode,
  initialTextRange,
  MAX_IMAGE_BYTES,
  nextTextRange,
  parseContentRange,
  rangeHeader,
  type FilePreviewPolicy,
} from '../lib/files'
import { formatDateTime } from '../lib/format'
import { Button } from './ui/button'

type ViewerState =
  | { status: 'loading' }
  | { status: 'error'; message: string }
  | { status: 'binary' }
  | { status: 'image'; url: string }
  | {
      status: 'text'
      bytes: Uint8Array
      totalSize: number
      loadingMore: boolean
      loadMoreError: string | null
    }

export interface FileViewerEntry {
  name: string
  size: number
  mode: number
  modified: string
}

export interface FileViewerSource {
  fetchBytes: (path: string, range?: string) => Promise<FileContentResult>
  fetchBlob: (path: string) => Promise<Blob>
}

interface FileViewerProps {
  path: string
  entry: FileViewerEntry
  source: FileViewerSource
  preview?: FilePreviewPolicy
  changed?: boolean
  revision?: number
  onClose: () => void
  onShowChanges?: () => void
}

export function FileViewer({
  path,
  entry,
  source,
  preview = DEFAULT_FILE_PREVIEW_POLICY,
  changed = false,
  revision = 0,
  onClose,
  onShowChanges,
}: FileViewerProps) {
  const [state, setState] = useState<ViewerState>({ status: 'loading' })
  const [downloadError, setDownloadError] = useState<string | null>(null)

  useEffect(() => {
    let cancelled = false
    let objectUrl: string | null = null

    const load = async () => {
      const imageMime = preview.imageMimeType(entry.name)
      if (imageMime !== null && entry.size >= MAX_IMAGE_BYTES) {
        if (!cancelled) setState({ status: 'binary' })
        return
      }
      if (imageMime !== null && entry.size < MAX_IMAGE_BYTES) {
        try {
          const result = await source.fetchBytes(path)
          if (cancelled) return
          const blob = new Blob([new Uint8Array(result.bytes)], {
            type: imageMime,
          })
          objectUrl = URL.createObjectURL(blob)
          setState({ status: 'image', url: objectUrl })
        } catch (error) {
          if (!cancelled) {
            setState({
              status: 'error',
              message:
                error instanceof Error ? error.message : 'failed to load file',
            })
          }
        }
        return
      }
      try {
        const range = initialTextRange(entry.size)
        const result = await source.fetchBytes(
          path,
          range ? rangeHeader(range) : undefined,
        )
        if (cancelled) return
        const totalSize =
          parseContentRange(result.contentRange)?.total ?? entry.size
        const kind = preview.classify(entry.name, totalSize, result.bytes)
        if (kind === 'binary') {
          setState({ status: 'binary' })
          return
        }
        setState({
          status: 'text',
          bytes: result.bytes,
          totalSize,
          loadingMore: false,
          loadMoreError: null,
        })
      } catch (error) {
        if (!cancelled) {
          setState({
            status: 'error',
            message:
              error instanceof Error ? error.message : 'failed to load file',
          })
        }
      }
    }

    void load()
    return () => {
      cancelled = true
      if (objectUrl) URL.revokeObjectURL(objectUrl)
    }
  }, [path, entry.name, entry.size, revision, preview, source])

  const textLines = useMemo(() => {
    if (state.status !== 'text') return []
    const text = new TextDecoder().decode(state.bytes)
    if (text.length === 0) return []
    return text
      .replace(/\r\n/g, '\n')
      .replace(/\n$/, '')
      .split('\n')
  }, [state])

  async function loadMore() {
    if (state.status !== 'text' || state.loadingMore) return
    const range = nextTextRange(state.bytes.length, state.totalSize)
    if (!range) return
    const previous = state
    setState({ ...state, loadingMore: true, loadMoreError: null })
    try {
      const result = await source.fetchBytes(path, rangeHeader(range))
      const totalSize =
        parseContentRange(result.contentRange)?.total ?? previous.totalSize
      const merged = new Uint8Array(previous.bytes.length + result.bytes.length)
      merged.set(previous.bytes)
      merged.set(result.bytes, previous.bytes.length)
      setState({
        status: 'text',
        bytes: merged,
        totalSize,
        loadingMore: false,
        loadMoreError: null,
      })
    } catch (error) {
      setState({
        ...previous,
        loadingMore: false,
        loadMoreError:
          error instanceof Error ? error.message : 'failed to load more',
      })
    }
  }

  async function handleDownload() {
    setDownloadError(null)
    try {
      const blob = await source.fetchBlob(path)
      const url = URL.createObjectURL(blob)
      const link = document.createElement('a')
      link.href = url
      link.download = entry.name
      document.body.appendChild(link)
      link.click()
      link.remove()
      window.setTimeout(() => URL.revokeObjectURL(url), 1000)
    } catch (error) {
      setDownloadError(
        error instanceof Error ? error.message : 'failed to download file',
      )
    }
  }

  return (
    <div className="flex h-full min-h-0 flex-col bg-bg">
      <div className="flex flex-none flex-col gap-2 border-b border-line px-3 py-2">
        <div className="flex min-w-0 items-center gap-2">
          <Button
            size="sm"
            variant="outline"
            className="md:hidden"
            onClick={onClose}
          >
            Back
          </Button>
          <div className="flex min-w-0 flex-1 items-center gap-1.5">
            {changed ? (
              <span
                aria-label="Changed in this chat"
                className="size-1.5 shrink-0 rounded-full bg-acc"
              />
            ) : null}
            <span
              title={path}
              className="min-w-0 truncate font-mono text-[11px] text-fg"
            >
              {entry.name}
            </span>
          </div>
          <Button
            size="sm"
            variant="ghost"
            className="hidden md:inline-flex"
            onClick={onClose}
          >
            Close
          </Button>
        </div>
        <div className="flex min-w-0 flex-wrap gap-x-2 gap-y-0.5 font-mono text-[10px] text-mut">
          <span>{formatMode(entry.mode)}</span>
          <span>{formatBytes(entry.size)}</span>
          <span>{formatDateTime(entry.modified)}</span>
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          {changed && onShowChanges ? (
            <Button size="sm" variant="ghost" onClick={onShowChanges}>
              Show changes
            </Button>
          ) : null}
          <Button
            size="sm"
            variant="outline"
            onClick={() => void handleDownload()}
          >
            Download
          </Button>
        </div>
      </div>
      {downloadError ? (
        <p className="flex-none border-b border-line px-3 py-1.5 text-[11px] text-bad" role="alert">
          {downloadError}
        </p>
      ) : null}
      <div className="min-h-0 flex-1 overflow-auto">
        {state.status === 'loading' ? (
          <div className="flex items-center gap-2 p-4 text-[11px] text-mut">
            <span
              aria-label="Loading file"
              className="inline-block size-3 animate-spin rounded-full border border-line border-t-acc"
            />
            Loading file...
          </div>
        ) : null}
        {state.status === 'error' ? (
          <p className="p-4 text-[12px] text-bad" role="alert">
            {state.message}
          </p>
        ) : null}
        {state.status === 'binary' ? (
          <div className="space-y-4 p-4">
            <p className="text-[12px] text-fg">Binary file</p>
            <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 font-mono text-[11px]">
              <dt className="text-mut">Size</dt>
              <dd>
                {formatBytes(entry.size)} ({entry.size} bytes)
              </dd>
              <dt className="text-mut">Mode</dt>
              <dd>{formatMode(entry.mode)}</dd>
              <dt className="text-mut">Modified</dt>
              <dd>{formatDateTime(entry.modified)}</dd>
            </dl>
            <p className="text-[11px] text-mut">
              Download the file to open it.
            </p>
          </div>
        ) : null}
        {state.status === 'image' ? (
          <div className="flex min-h-full items-center justify-center p-4">
            <img
              src={state.url}
              alt={entry.name}
              className="max-h-full max-w-full rounded-[4px] border border-line object-contain"
            />
          </div>
        ) : null}
        {state.status === 'text' ? (
          <div className="font-mono text-[11px]">
            {state.bytes.length < state.totalSize ? (
              <div className="flex flex-wrap items-center gap-2 border-b border-line px-3 py-2 text-[11px] text-mut">
                <span>
                  Showing first {formatBytes(state.bytes.length)} of{' '}
                  {formatBytes(state.totalSize)}
                </span>
                <Button
                  size="sm"
                  variant="outline"
                  disabled={state.loadingMore}
                  onClick={() => void loadMore()}
                >
                  {state.loadingMore ? 'Loading...' : 'Load more'}
                </Button>
                {state.loadMoreError ? (
                  <span className="text-bad" role="alert">
                    {state.loadMoreError}
                  </span>
                ) : null}
              </div>
            ) : null}
            {textLines.length === 0 ? (
              <p className="p-4 text-mut">Empty file</p>
            ) : (
              <div className="min-w-max py-2">
                {textLines.map((line, index) => (
                  <div key={`${index}-${line}`} className="flex whitespace-pre">
                    <span className="w-12 shrink-0 pr-3 text-right text-mut select-none">
                      {index + 1}
                    </span>
                    <span className="min-w-0 flex-1 pr-3">{line}</span>
                  </div>
                ))}
              </div>
            )}
          </div>
        ) : null}
      </div>
    </div>
  )
}
