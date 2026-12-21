import type { VoiceModel, VoiceStatus } from '../types'
import { setDictationWorkerReset } from './voiceModel'

const TARGET_SAMPLE_RATE = 16000

/** Transcribes mono 16 kHz audio into text. */
export interface Transcriber {
  transcribe(
    samples: Float32Array,
    sampleRate: 16000,
    model?: VoiceModel,
  ): Promise<string>
}

type WorkerResponse =
  | { type: 'result'; id: number; text: string }
  | { type: 'error'; id: number; message: string }

function createWorkerTranscriber(): Transcriber {
  let worker: Worker | null = null
  let nextId = 1
  const pending = new Map<
    number,
    { resolve: (text: string) => void; reject: (cause: Error) => void }
  >()

  function failPending(message: string): void {
    const error = new Error(message)
    for (const entry of pending.values()) entry.reject(error)
    pending.clear()
  }

  function ensureWorker(): Worker {
    if (worker) return worker
    const created = new Worker(
      new URL('../workers/dictation.worker.ts', import.meta.url),
      { type: 'module' },
    )
    created.onmessage = (event: MessageEvent<WorkerResponse>) => {
      const data = event.data
      const entry = pending.get(data.id)
      if (!entry) return
      pending.delete(data.id)
      if (data.type === 'result') entry.resolve(data.text)
      else entry.reject(new Error(data.message))
    }
    created.onerror = (event) => {
      failPending(event.message || 'dictation worker failed')
      created.terminate()
      if (worker === created) worker = null
      setDictationWorkerReset(null)
    }
    worker = created
    setDictationWorkerReset(() => {
      created.postMessage({ type: 'reset' })
    })
    return created
  }

  return {
    transcribe(samples, sampleRate, model) {
      return new Promise((resolve, reject) => {
        if (!model) {
          reject(new Error('speech model is not available'))
          return
        }
        let target: Worker
        try {
          target = ensureWorker()
        } catch (cause) {
          reject(cause instanceof Error ? cause : new Error(String(cause)))
          return
        }
        const id = nextId
        nextId += 1
        pending.set(id, { resolve, reject })
        const copy = samples.slice()
        target.postMessage(
          { type: 'transcribe', id, samples: copy, sampleRate, model },
          [copy.buffer],
        )
      })
    },
  }
}

let workerTranscriber: Transcriber | null = null

/** Returns the configured dictation transcriber, using the test stub when present. */
export function getTranscriber(): Transcriber | null {
  if (typeof window === 'undefined') return null
  if (window.__SF_DICTATION__) return window.__SF_DICTATION__
  workerTranscriber ??= createWorkerTranscriber()
  return workerTranscriber
}

/** Reports whether the browser test stub transcriber is active. */
export function hasDictationStub(): boolean {
  return typeof window !== 'undefined' && window.__SF_DICTATION__ !== undefined
}

/** Reports whether a speech model is listed as installed and enabled. */
export function dictationVisible(
  supported: boolean,
  status: Pick<VoiceStatus, 'enabled' | 'installed'> | null | undefined,
): boolean {
  return supported && status?.enabled === true && status.installed === true
}

/** Formats a model byte count as decimal megabytes. */
export function formatModelSize(totalBytes: number): string {
  return `${Math.round(totalBytes / 1_000_000)} MB`
}

/** Reports whether the browser and page can record and transcribe dictation. */
export function dictationSupported(): boolean {
  if (typeof window === 'undefined' || window.isSecureContext !== true) {
    return false
  }
  if (typeof navigator === 'undefined') return false
  if (typeof navigator.mediaDevices?.getUserMedia !== 'function') return false
  if (typeof AudioContext === 'undefined') return false
  if (typeof Worker === 'undefined') return false
  if (typeof caches === 'undefined') return false
  if (typeof WebAssembly === 'undefined') return false
  return true
}

/** Resamples and mixes audio channels to 16 kHz mono with linear interpolation. */
export function resampleTo16kMono(
  channels: Float32Array[],
  sampleRate: number,
): Float32Array {
  const frameCount = channels[0]?.length ?? 0
  if (channels.length === 0 || frameCount === 0 || sampleRate <= 0) {
    return new Float32Array(0)
  }
  const outputLength = Math.round((frameCount * TARGET_SAMPLE_RATE) / sampleRate)
  if (outputLength === 0) return new Float32Array(0)
  const output = new Float32Array(outputLength)
  const ratio = sampleRate / TARGET_SAMPLE_RATE
  for (let index = 0; index < outputLength; index += 1) {
    const position = index * ratio
    const base = Math.floor(position)
    const lowerIndex = Math.min(base, frameCount - 1)
    const upperIndex = Math.min(base + 1, frameCount - 1)
    const fraction = position - base
    let lowerSum = 0
    let upperSum = 0
    for (const channel of channels) {
      lowerSum += channel[lowerIndex] ?? 0
      upperSum += channel[upperIndex] ?? 0
    }
    const lower = lowerSum / channels.length
    const upper = upperSum / channels.length
    output[index] = lower + (upper - lower) * fraction
  }
  return output
}

/** Inserts text over the selected range and returns the next draft and cursor. */
export function insertAtSelection(
  text: string,
  insert: string,
  start: number,
  end: number,
): { text: string; cursor: number } {
  const safeStart = Math.min(Math.max(start, 0), text.length)
  const safeEnd = Math.min(Math.max(end, safeStart), text.length)
  const prefix = text.slice(0, safeStart)
  const suffix = text.slice(safeEnd)
  if (insert === '') {
    return { text: `${prefix}${suffix}`, cursor: prefix.length }
  }
  const previous = prefix[prefix.length - 1] ?? ''
  const next = suffix[0] ?? ''
  const leadingSpace = prefix.length > 0 && !/\s/.test(previous)
  const trailingSpace = suffix.length > 0 && !/[\s\p{P}]/u.test(next)
  const inserted = `${leadingSpace ? ' ' : ''}${insert}${trailingSpace ? ' ' : ''}`
  return {
    text: `${prefix}${inserted}${suffix}`,
    cursor: prefix.length + (leadingSpace ? 1 : 0) + insert.length,
  }
}
