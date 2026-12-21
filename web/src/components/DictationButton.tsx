import { useEffect, useRef, useState, type RefObject } from 'react'
import { useAuth } from '../auth'
import { useDictation } from '../hooks/useDictation'
import { useVoiceStatus } from '../hooks/useVoiceStatus'
import {
  dictationSupported,
  dictationVisible,
  hasDictationStub,
  insertAtSelection,
} from '../lib/dictation'
import { modelCached } from '../lib/voiceModel'
import { DownloadModelCard } from './DownloadModelCard'
import { Button } from './ui/button'

interface DictationButtonProps {
  value: string
  onChange: (value: string) => void
  textareaRef: RefObject<HTMLTextAreaElement | null>
  disabled?: boolean
  onError?: (message: string | null) => void
}

function formatElapsed(seconds: number): string {
  const total = Math.max(0, Math.floor(seconds))
  const minutes = Math.floor(total / 60)
  const remainder = total % 60
  return `${minutes}:${remainder.toString().padStart(2, '0')}`
}

function MicrophoneIcon() {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <rect x="9" y="3" width="6" height="11" rx="3" />
      <path d="M5 11a7 7 0 0 0 14 0" />
      <path d="M12 18v3" />
      <path d="M8 21h8" />
    </svg>
  )
}

function StopIcon() {
  return (
    <svg viewBox="0 0 24 24" aria-hidden="true">
      <rect x="7" y="7" width="10" height="10" rx="1.5" fill="currentColor" />
    </svg>
  )
}

/** Dictates speech into a composer textarea at the current selection. */
export function DictationButton({
  value,
  onChange,
  textareaRef,
  disabled = false,
  onError,
}: DictationButtonProps) {
  const { apiKey } = useAuth()
  const voiceQuery = useVoiceStatus()
  const dictation = useDictation(voiceQuery.data?.model ?? null)
  const [showDownload, setShowDownload] = useState(false)
  const checkingRef = useRef(false)
  const valueRef = useRef(value)
  const pendingCursorRef = useRef<number | null>(null)

  useEffect(() => {
    valueRef.current = value
    const cursor = pendingCursorRef.current
    if (cursor === null) return
    const textarea = textareaRef.current
    if (!textarea) return
    pendingCursorRef.current = null
    textarea.focus()
    textarea.setSelectionRange(cursor, cursor)
  }, [value, textareaRef])

  useEffect(() => {
    onError?.(dictation.error)
  }, [dictation.error, onError])

  if (!dictationVisible(dictationSupported(), voiceQuery.data)) return null

  async function handleStop() {
    const result = await dictation.stop()
    if (result === null || result === '') return
    const textarea = textareaRef.current
    const current = valueRef.current
    const start = textarea ? textarea.selectionStart : current.length
    const end = textarea ? textarea.selectionEnd : start
    const inserted = insertAtSelection(current, result, start, end)
    pendingCursorRef.current = inserted.cursor
    onChange(inserted.text)
  }

  if (dictation.state === 'recording') {
    return (
      <div className="flex items-center gap-1">
        <Button
          type="button"
          variant="outline"
          size="sm"
          aria-label="Stop dictation"
          title="Stop dictation"
          disabled={disabled}
          onClick={() => {
            void handleStop()
          }}
        >
          <StopIcon />
          <span className="font-mono tabular-nums">
            {formatElapsed(dictation.elapsedSeconds)}
          </span>
        </Button>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          disabled={disabled}
          onClick={dictation.cancel}
        >
          Cancel
        </Button>
      </div>
    )
  }

  if (dictation.state === 'transcribing') {
    return (
      <Button
        type="button"
        variant="outline"
        size="icon"
        aria-label="Transcribing…"
        title="Transcribing…"
        disabled
      >
        <span
          aria-hidden="true"
          className="inline-block size-3 shrink-0 animate-spin rounded-full border border-line border-t-acc"
        />
      </Button>
    )
  }

  if (showDownload && voiceQuery.data) {
    return (
      <DownloadModelCard
        model={voiceQuery.data.model}
        apiKey={apiKey ?? ''}
        onCancel={() => setShowDownload(false)}
        onDownloaded={() => {
          setShowDownload(false)
          void dictation.start()
        }}
      />
    )
  }

  async function handleStart() {
    if (checkingRef.current) return
    const model = voiceQuery.data?.model
    if (!model || hasDictationStub()) {
      void dictation.start()
      return
    }
    checkingRef.current = true
    try {
      if (await modelCached(model)) {
        void dictation.start()
      } else {
        setShowDownload(true)
      }
    } finally {
      checkingRef.current = false
    }
  }

  return (
    <Button
      type="button"
      variant="outline"
      size="icon"
      aria-label="Dictate"
      title="Dictate"
      disabled={disabled}
      onClick={() => {
        void handleStart()
      }}
    >
      <MicrophoneIcon />
    </Button>
  )
}
