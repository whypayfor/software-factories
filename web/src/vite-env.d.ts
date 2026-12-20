import type { Transcriber } from './lib/dictation'

declare global {
  interface Window {
    __SF_DICTATION__?: Transcriber
  }
}

export {}
