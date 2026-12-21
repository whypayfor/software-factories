import { useCallback, useEffect, useRef, useState } from 'react'
import {
  getTranscriber,
  resampleTo16kMono,
} from '../lib/dictation'
import type { VoiceModel } from '../types'

const MAX_RECORDING_MS = 5 * 60 * 1000
const PROCESSOR_BUFFER_SIZE = 4096

/** The lifecycle state of a dictation recording. */
export type DictationState = 'idle' | 'recording' | 'transcribing' | 'error'

export interface DictationController {
  state: DictationState
  error: string | null
  elapsedSeconds: number
  start: () => Promise<void>
  stop: () => Promise<string | null>
  cancel: () => void
}

function isPermissionDenied(cause: unknown): boolean {
  if (typeof cause !== 'object' || cause === null) return false
  const name = 'name' in cause ? String(cause.name) : ''
  return (
    name === 'NotAllowedError' ||
    name === 'PermissionDeniedError' ||
    name === 'SecurityError'
  )
}

function stopStream(stream: MediaStream): void {
  for (const track of stream.getTracks()) track.stop()
}

function concatChunks(chunks: Float32Array[]): Float32Array {
  const total = chunks.reduce((sum, chunk) => sum + chunk.length, 0)
  const samples = new Float32Array(total)
  let offset = 0
  for (const chunk of chunks) {
    samples.set(chunk, offset)
    offset += chunk.length
  }
  return samples
}

/** Records microphone audio in memory and transcribes it on stop. */
export function useDictation(
  model?: VoiceModel | null,
): DictationController {
  const [state, setState] = useState<DictationState>('idle')
  const [error, setError] = useState<string | null>(null)
  const [elapsedSeconds, setElapsedSeconds] = useState(0)
  const stateRef = useRef<DictationState>('idle')
  const streamRef = useRef<MediaStream | null>(null)
  const contextRef = useRef<AudioContext | null>(null)
  const sourceRef = useRef<MediaStreamAudioSourceNode | null>(null)
  const processorRef = useRef<ScriptProcessorNode | null>(null)
  const chunksRef = useRef<Float32Array[]>([])
  const sampleRateRef = useRef(16000)
  const startedAtRef = useRef(0)
  const intervalRef = useRef<number | null>(null)
  const limitRef = useRef<number | null>(null)
  const generationRef = useRef(0)
  const startingRef = useRef(false)

  const setDictationState = useCallback((next: DictationState) => {
    stateRef.current = next
    setState(next)
  }, [])

  const clearTimers = useCallback(() => {
    if (intervalRef.current !== null) {
      window.clearInterval(intervalRef.current)
      intervalRef.current = null
    }
    if (limitRef.current !== null) {
      window.clearTimeout(limitRef.current)
      limitRef.current = null
    }
  }, [])

  const releaseMedia = useCallback(() => {
    const stream = streamRef.current
    if (stream) stopStream(stream)
    streamRef.current = null
    const processor = processorRef.current
    if (processor) {
      processor.onaudioprocess = null
      processor.disconnect()
    }
    processorRef.current = null
    const source = sourceRef.current
    if (source) source.disconnect()
    sourceRef.current = null
    const context = contextRef.current
    if (context && context.state !== 'closed') {
      void context.close().catch(() => undefined)
    }
    contextRef.current = null
  }, [])

  const stop = useCallback(async (): Promise<string | null> => {
    if (stateRef.current !== 'recording') return null
    const generation = generationRef.current
    clearTimers()
    const chunks = chunksRef.current
    chunksRef.current = []
    const sampleRate = sampleRateRef.current
    releaseMedia()
    setError(null)
    setDictationState('transcribing')
    try {
      const transcriber = getTranscriber()
      if (transcriber === null) throw new Error('transcriber unavailable')
      const samples = concatChunks(chunks)
      const resampled = resampleTo16kMono([samples], sampleRate)
      const text = await transcriber.transcribe(
        resampled,
        16000,
        model ?? undefined,
      )
      if (generation !== generationRef.current) return null
      setDictationState('idle')
      return text
    } catch {
      if (generation !== generationRef.current) return null
      setError('Could not transcribe the recording.')
      setDictationState('error')
      return null
    }
  }, [clearTimers, model, releaseMedia, setDictationState])

  const start = useCallback(async () => {
    if (
      startingRef.current ||
      stateRef.current === 'recording' ||
      stateRef.current === 'transcribing'
    ) {
      return
    }
    if (getTranscriber() === null) {
      setError('Could not transcribe the recording.')
      setDictationState('error')
      return
    }
    startingRef.current = true
    const generation = generationRef.current + 1
    generationRef.current = generation
    setError(null)
    setElapsedSeconds(0)
    try {
      const stream = await navigator.mediaDevices.getUserMedia({ audio: true })
      if (generation !== generationRef.current) {
        stopStream(stream)
        return
      }
      streamRef.current = stream
      const context = new AudioContext()
      contextRef.current = context
      const source = context.createMediaStreamSource(stream)
      sourceRef.current = source
      const processor = context.createScriptProcessor(
        PROCESSOR_BUFFER_SIZE,
        1,
        1,
      )
      processorRef.current = processor
      chunksRef.current = []
      sampleRateRef.current = context.sampleRate
      processor.onaudioprocess = (event) => {
        chunksRef.current.push(
          new Float32Array(event.inputBuffer.getChannelData(0)),
        )
      }
      source.connect(processor)
      processor.connect(context.destination)
      if (context.state === 'suspended') await context.resume()
      if (generation !== generationRef.current) {
        releaseMedia()
        return
      }
      startedAtRef.current = Date.now()
      setDictationState('recording')
      intervalRef.current = window.setInterval(() => {
        setElapsedSeconds(
          Math.floor((Date.now() - startedAtRef.current) / 1000),
        )
      }, 250)
      limitRef.current = window.setTimeout(() => {
        void stop()
      }, MAX_RECORDING_MS)
    } catch (cause) {
      if (generation !== generationRef.current) {
        releaseMedia()
        return
      }
      clearTimers()
      releaseMedia()
      setError(
        isPermissionDenied(cause)
          ? 'Microphone access was denied'
          : 'Could not access the microphone',
      )
      setDictationState('error')
    } finally {
      startingRef.current = false
    }
  }, [clearTimers, releaseMedia, setDictationState, stop])

  const cancel = useCallback(() => {
    generationRef.current += 1
    clearTimers()
    chunksRef.current = []
    releaseMedia()
    setError(null)
    setDictationState('idle')
  }, [clearTimers, releaseMedia, setDictationState])

  useEffect(
    () => () => {
      generationRef.current += 1
      clearTimers()
      chunksRef.current = []
      releaseMedia()
    },
    [clearTimers, releaseMedia],
  )

  return {
    state,
    error,
    elapsedSeconds,
    start,
    stop,
    cancel,
  }
}
