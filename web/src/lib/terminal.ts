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

export function terminalTheme(dark: boolean): ITheme {
  if (dark) {
    return {
      background: '#171717',
      foreground: '#fafafa',
      cursor: '#fafafa',
      cursorAccent: '#171717',
      selectionBackground: '#52525280',
    }
  }
  return {
    background: '#ffffff',
    foreground: '#171717',
    cursor: '#171717',
    cursorAccent: '#ffffff',
    selectionBackground: '#d4d4d480',
  }
}
