import { describe, expect, it, vi } from 'vitest'
import {
  dictationSupported,
  dictationVisible,
  formatModelSize,
  getTranscriber,
  insertAtSelection,
  resampleTo16kMono,
} from './dictation'

describe('resampleTo16kMono', () => {
  it('downsamples a 48 kHz stereo ramp to the expected length and values', () => {
    const frames = 4800
    const left = new Float32Array(frames)
    const right = new Float32Array(frames)
    for (let index = 0; index < frames; index += 1) {
      left[index] = index
      right[index] = index + 2
    }
    const samples = resampleTo16kMono([left, right], 48000)
    expect(samples.length).toBe(1600)
    expect(samples[0]).toBe(1)
    expect(samples[1]).toBe(4)
    expect(samples[2]).toBe(7)
    expect(samples[1599]).toBe(4798)
  })

  it('interpolates between input samples when upsampling', () => {
    const samples = resampleTo16kMono([new Float32Array([0, 10, 20])], 8000)
    expect(samples.length).toBe(6)
    expect(Array.from(samples)).toEqual([0, 5, 10, 15, 20, 20])
  })

  it('returns an empty buffer for missing channels or audio', () => {
    expect(resampleTo16kMono([], 48000).length).toBe(0)
    expect(resampleTo16kMono([new Float32Array(0)], 48000).length).toBe(0)
  })
})

describe('insertAtSelection', () => {
  it('inserts into empty text without spaces', () => {
    expect(insertAtSelection('', 'hello there', 0, 0)).toEqual({
      text: 'hello there',
      cursor: 11,
    })
  })

  it('adds spaces when inserting inside a word boundary', () => {
    expect(insertAtSelection('helloworld', 'there', 5, 5)).toEqual({
      text: 'hello there world',
      cursor: 11,
    })
  })

  it('replaces the selected range', () => {
    expect(insertAtSelection('hello world', 'there', 6, 11)).toEqual({
      text: 'hello there',
      cursor: 11,
    })
  })

  it('does not add a space before following punctuation', () => {
    expect(insertAtSelection('Hello.', 'world', 5, 5)).toEqual({
      text: 'Hello world.',
      cursor: 11,
    })
  })

  it('keeps existing whitespace at the insertion point', () => {
    expect(insertAtSelection('hello world', 'big', 6, 6)).toEqual({
      text: 'hello big world',
      cursor: 9,
    })
  })

  it('adds a space before text after a word and at the end', () => {
    expect(insertAtSelection('hello', 'world', 5, 5)).toEqual({
      text: 'hello world',
      cursor: 11,
    })
  })
})

describe('dictation visibility', () => {
  it('shows only when supported, enabled and installed', () => {
    const cases = [
      [false, false, false, false],
      [false, false, true, false],
      [false, true, false, false],
      [false, true, true, false],
      [true, false, false, false],
      [true, false, true, false],
      [true, true, false, false],
      [true, true, true, true],
    ] as const
    for (const [supported, enabled, installed, expected] of cases) {
      expect(
        dictationVisible(supported, { enabled, installed }),
      ).toBe(expected)
    }
  })

  it('stays hidden before the server responds and when the request fails', () => {
    expect(dictationVisible(true, undefined)).toBe(false)
    expect(dictationVisible(true, null)).toBe(false)
  })
})

describe('formatModelSize', () => {
  it('formats bytes as rounded decimal megabytes', () => {
    expect(formatModelSize(660024212)).toBe('660 MB')
    expect(formatModelSize(636386400)).toBe('636 MB')
    expect(formatModelSize(0)).toBe('0 MB')
  })
})

describe('dictation support', () => {
  it('is unsupported outside the browser', () => {
    expect(getTranscriber()).toBeNull()
    expect(dictationSupported()).toBe(false)
  })

  it('is true only when every browser capability exists', () => {
    const transcriber = { transcribe: vi.fn(async () => 'hello') }
    const baseline = {
      window: { __SF_DICTATION__: transcriber, isSecureContext: true },
      navigator: { mediaDevices: { getUserMedia: vi.fn() } },
      AudioContext: class {},
      Worker: class {},
      caches: {},
      WebAssembly: {},
    }
    function stubAll(overrides: Record<string, unknown> = {}): void {
      for (const [key, value] of Object.entries({ ...baseline, ...overrides })) {
        vi.stubGlobal(key, value)
      }
    }
    stubAll()
    expect(getTranscriber()).toBe(transcriber)
    expect(dictationSupported()).toBe(true)
    const missingCases: Array<[string, Record<string, unknown>]> = [
      ['insecure context', { window: { ...baseline.window, isSecureContext: false } }],
      ['no window', { window: undefined }],
      ['no navigator', { navigator: undefined }],
      ['no mediaDevices', { navigator: {} }],
      ['no getUserMedia', { navigator: { mediaDevices: {} } }],
      ['no AudioContext', { AudioContext: undefined }],
      ['no Worker', { Worker: undefined }],
      ['no caches', { caches: undefined }],
      ['no WebAssembly', { WebAssembly: undefined }],
    ]
    for (const [label, overrides] of missingCases) {
      stubAll(overrides)
      expect(dictationSupported(), label).toBe(false)
    }
    vi.unstubAllGlobals()
  })

  it('proxies transcription through the dictation worker without the test stub', async () => {
    const posted: Array<{ message: unknown; transfer: Transferable[] }> = []
    class FakeWorker {
      onmessage: ((event: MessageEvent) => void) | null = null
      onerror: ((event: ErrorEvent) => void) | null = null
      terminated = false
      constructor(
        readonly url: URL,
        readonly options: WorkerOptions,
      ) {}
      postMessage(message: { type: string; id: number }, transfer: Transferable[]) {
        posted.push({ message, transfer })
        if (message.type === 'transcribe') {
          queueMicrotask(() => {
            this.onmessage?.(
              new MessageEvent('message', {
                data: { type: 'result', id: message.id, text: ' worker text ' },
              }),
            )
          })
        }
      }
      terminate() {
        this.terminated = true
      }
    }
    vi.stubGlobal('window', { isSecureContext: true })
    vi.stubGlobal('Worker', FakeWorker)
    const transcriber = getTranscriber()
    expect(transcriber).not.toBeNull()
    const model = {
      id: 'parakeet-tdt-0.6b-v3-int8',
      name: 'Parakeet TDT 0.6B v3',
      revision: 'rev',
      license: 'CC-BY-4.0',
      attribution: 'attribution',
      total_bytes: 10,
      files: [],
    }
    await expect(transcriber!.transcribe(new Float32Array([1, 2]), 16000)).rejects.toThrow(
      'speech model is not available',
    )
    await expect(
      transcriber!.transcribe(new Float32Array([1, 2]), 16000, model),
    ).resolves.toBe(' worker text ')
    expect(posted).toHaveLength(1)
    expect(posted[0]?.message).toMatchObject({
      type: 'transcribe',
      samples: new Float32Array([1, 2]),
      sampleRate: 16000,
      model,
    })
    expect(posted[0]?.transfer).toHaveLength(1)
    vi.unstubAllGlobals()
  })
})
