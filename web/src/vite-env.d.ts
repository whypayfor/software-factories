import type { DesktopInfo } from './lib/desktop'
import type { Transcriber } from './lib/dictation'

declare global {
  interface Window {
    __SF_DESKTOP__?: DesktopInfo
    __SF_DICTATION__?: Transcriber
  }
}

export {}
