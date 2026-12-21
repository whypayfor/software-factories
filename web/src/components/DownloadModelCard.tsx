import { useEffect, useRef, useState } from 'react'
import { formatModelSize } from '../lib/dictation'
import { downloadModel } from '../lib/voiceModel'
import type { VoiceModel } from '../types'
import { Button } from './ui/button'

interface DownloadModelCardProps {
  model: VoiceModel
  apiKey: string
  onCancel: () => void
  onDownloaded: () => void
}

type CardPhase = 'confirm' | 'downloading' | 'error'

function totalFileBytes(model: VoiceModel): number {
  return model.files.reduce((sum, file) => sum + file.bytes, 0)
}

/** Returns the consent message shown before downloading the speech model. */
export function downloadConsentText(model: VoiceModel): string {
  return `Dictation runs in your browser. This downloads ${model.name} (${formatModelSize(model.total_bytes)}) once and keeps it on this device. No audio is sent anywhere.`
}

/** Formats download progress as decimal megabytes. */
export function downloadProgressText(
  loadedBytes: number,
  totalBytes: number,
): string {
  const done = Math.round(loadedBytes / 1_000_000)
  const total = Math.round(totalBytes / 1_000_000)
  return `${done} of ${total} MB`
}

/** Asks for consent and downloads the speech model for first use. */
export function DownloadModelCard({
  model,
  apiKey,
  onCancel,
  onDownloaded,
}: DownloadModelCardProps) {
  const [phase, setPhase] = useState<CardPhase>('confirm')
  const [progress, setProgress] = useState({
    loadedBytes: 0,
    totalBytes: totalFileBytes(model),
  })
  const [error, setError] = useState<string | null>(null)
  const abortRef = useRef<AbortController | null>(null)

  useEffect(() => {
    return () => {
      abortRef.current?.abort()
    }
  }, [])

  async function startDownload(): Promise<void> {
    const controller = new AbortController()
    abortRef.current = controller
    setError(null)
    setProgress({
      loadedBytes: 0,
      totalBytes: totalFileBytes(model),
    })
    setPhase('downloading')
    try {
      await downloadModel(model, apiKey, {
        signal: controller.signal,
        onProgress: (next) => {
          if (!controller.signal.aborted) setProgress(next)
        },
      })
      if (controller.signal.aborted) return
      abortRef.current = null
      onDownloaded()
    } catch (cause) {
      if (controller.signal.aborted) return
      abortRef.current = null
      setError(
        cause instanceof Error && cause.message
          ? cause.message
          : 'Could not download the speech model',
      )
      setPhase('error')
    }
  }

  function cancel(): void {
    abortRef.current?.abort()
    abortRef.current = null
    onCancel()
  }

  const percent =
    progress.totalBytes > 0
      ? Math.min(
          100,
          Math.round((progress.loadedBytes / progress.totalBytes) * 100),
        )
      : 100

  return (
    <div className="w-80 max-w-[calc(100vw-2rem)] rounded-[6px] border border-line bg-card p-3 text-card-foreground">
      <h3 className="text-[13px] font-medium">Download the speech model?</h3>
      {phase === 'confirm' ? (
        <>
          <p className="mt-1 text-[12px] text-mut">
            {downloadConsentText(model)}
          </p>
          <p className="mt-1 text-[11px] text-mut">{model.attribution}</p>
          <div className="mt-3 flex justify-end gap-2">
            <Button type="button" variant="ghost" size="sm" onClick={cancel}>
              Cancel
            </Button>
            <Button
              type="button"
              size="sm"
              onClick={() => {
                void startDownload()
              }}
            >
              Download
            </Button>
          </div>
        </>
      ) : null}
      {phase === 'downloading' ? (
        <>
          <div
            role="progressbar"
            aria-label="Speech model download progress"
            aria-valuemin={0}
            aria-valuemax={progress.totalBytes}
            aria-valuenow={progress.loadedBytes}
            className="mt-3 h-1.5 overflow-hidden rounded-[1px] bg-panel2"
          >
            <div
              className="h-full bg-acc"
              style={{ width: `${percent}%` }}
            />
          </div>
          <div className="mt-2 flex items-center justify-between gap-2">
            <span className="font-mono text-[11px] text-mut">
              {downloadProgressText(
                progress.loadedBytes,
                progress.totalBytes,
              )}
            </span>
            <Button type="button" variant="ghost" size="sm" onClick={cancel}>
              Cancel
            </Button>
          </div>
        </>
      ) : null}
      {phase === 'error' ? (
        <>
          <p className="mt-2 text-[12px] text-bad" role="alert">
            {error}
          </p>
          <div className="mt-3 flex justify-end gap-2">
            <Button type="button" variant="ghost" size="sm" onClick={cancel}>
              Cancel
            </Button>
            <Button
              type="button"
              size="sm"
              onClick={() => {
                void startDownload()
              }}
            >
              Try again
            </Button>
          </div>
        </>
      ) : null}
    </div>
  )
}
