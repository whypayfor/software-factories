import type { ITheme } from '@xterm/xterm'

export interface TerminalLocation {
  protocol: string
  host: string
}

export interface TerminalSize {
  cols: number
  rows: number
}

export type TerminalServerMessage =
  | { type: 'exit'; code: number | null }
  | { type: 'error'; message: string }

export function terminalSocketUrl(
  location: TerminalLocation,
  computerId: string,
): string {
  const scheme = location.protocol === 'https:' ? 'wss:' : 'ws:'
  return `${scheme}//${location.host}/v1/computers/${encodeURIComponent(computerId)}/exec`
}

export function encodeAuthMessage(token: string): string {
  return JSON.stringify({ type: 'auth', token })
}

export function encodeStartMessage(
  argv: string[],
  size: TerminalSize,
): string {
  return JSON.stringify({
    type: 'start',
    argv,
    tty: { cols: size.cols, rows: size.rows },
  })
}

export function encodeResizeMessage(cols: number, rows: number): string {
  return JSON.stringify({ type: 'resize', cols, rows })
}

export function closeCodeMessage(code: number): string | null {
  switch (code) {
    case 4401:
      return 'You are not signed in.'
    case 4403:
      return 'You do not have access to this computer.'
    case 4404:
      return 'Computer not found.'
    case 4409:
      return 'The computer is not running.'
    default:
      return null
  }
}

export function shouldReturnToSignIn(code: number): boolean {
  return code === 4401
}

export function parseServerMessage(raw: string): TerminalServerMessage | null {
  try {
    const value: unknown = JSON.parse(raw)
    if (typeof value !== 'object' || value === null) return null
    const record = value as Record<string, unknown>
    if (record.type === 'exit') {
      return {
        type: 'exit',
        code: typeof record.code === 'number' ? record.code : null,
      }
    }
    if (record.type === 'error' && typeof record.message === 'string') {
      return { type: 'error', message: record.message }
    }
    return null
  } catch {
    return null
  }
}

function withAlpha(hex: string, alpha: number): string {
  const normalized = hex.replace('#', '')
  if (!/^[0-9a-fA-F]{6}$/.test(normalized)) return hex
  const value = Math.round(Math.max(0, Math.min(1, alpha)) * 255)
  return `#${normalized}${value.toString(16).padStart(2, '0')}`
}

/** Builds an xterm theme from the active mode and accent tone. */
export function terminalTheme(
  dark: boolean,
  accent: string,
  accentForeground: string,
): ITheme {
  const palette = dark
    ? {
        background: '#0d0b0a',
        foreground: '#f3efec',
        muted: '#8a8380',
        ok: '#6fab78',
        bad: '#e5645f',
        warn: '#e2a336',
      }
    : {
        background: '#fdfcfb',
        foreground: '#1d1a18',
        muted: '#6b615c',
        ok: '#3f7d4a',
        bad: '#b3262b',
        warn: '#9a6700',
      }
  return {
    background: palette.background,
    foreground: palette.foreground,
    cursor: accent,
    cursorAccent: accentForeground,
    selectionBackground: withAlpha(accent, 0.35),
    black: palette.background,
    red: palette.bad,
    green: palette.ok,
    yellow: palette.warn,
    blue: accent,
    magenta: accent,
    cyan: palette.muted,
    white: palette.foreground,
    brightBlack: palette.muted,
    brightRed: palette.bad,
    brightGreen: palette.ok,
    brightYellow: palette.warn,
    brightBlue: accent,
    brightMagenta: accent,
    brightCyan: palette.muted,
    brightWhite: palette.foreground,
  }
}
