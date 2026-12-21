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
  it('is unsupported without a transcriber', () => {
    expect(getTranscriber()).toBeNull()
    expect(dictationSupported()).toBe(false)
  })

  it('requires a secure context and browser recording APIs', () => {
    const transcriber = { transcribe: vi.fn(async () => 'hello') }
    vi.stubGlobal('window', {
      __SF_DICTATION__: transcriber,
      isSecureContext: false,
    })
    vi.stubGlobal('navigator', { mediaDevices: { getUserMedia: vi.fn() } })
    vi.stubGlobal('AudioContext', class {})
    vi.stubGlobal('Worker', class {})
    expect(getTranscriber()).toBe(transcriber)
    expect(dictationSupported()).toBe(false)
    vi.stubGlobal('window', {
      __SF_DICTATION__: transcriber,
      isSecureContext: true,
    })
    expect(dictationSupported()).toBe(true)
    vi.unstubAllGlobals()
  })
})
