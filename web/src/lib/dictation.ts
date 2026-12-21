import type { VoiceStatus } from '../types'

const TARGET_SAMPLE_RATE = 16000

/** Transcribes mono 16 kHz audio into text. */
export interface Transcriber {
  transcribe(
    samples: Float32Array,
    sampleRate: 16000,
  ): Promise<string>
}

/** Returns the configured dictation transcriber, when one exists. */
export function getTranscriber(): Transcriber | null {
  if (typeof window === 'undefined') return null
  return window.__SF_DICTATION__ ?? null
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
  if (getTranscriber() === null) return false
  if (typeof window === 'undefined' || window.isSecureContext !== true) {
    return false
  }
  if (typeof navigator === 'undefined') return false
  if (typeof navigator.mediaDevices?.getUserMedia !== 'function') return false
  if (typeof AudioContext === 'undefined') return false
  if (typeof Worker === 'undefined') return false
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
