import { describe, expect, it } from 'vitest'
import {
  closeCodeMessage,
  encodeAuthMessage,
  encodeResizeMessage,
  encodeStartMessage,
  parseServerMessage,
  shouldReturnToSignIn,
  terminalSocketUrl,
  terminalTheme,
} from './terminal'

describe('terminalSocketUrl', () => {
  it('uses ws for http and wss for https', () => {
    expect(
      terminalSocketUrl(
        { protocol: 'http:', host: 'localhost:5173' },
        'cmp_123',
      ),
    ).toBe('ws://localhost:5173/v1/computers/cmp_123/exec')
    expect(
      terminalSocketUrl(
        { protocol: 'https:', host: 'sf.example.com' },
        'cmp_123',
      ),
    ).toBe('wss://sf.example.com/v1/computers/cmp_123/exec')
  })

  it('encodes the computer id in the path', () => {
    expect(
      terminalSocketUrl(
        { protocol: 'https:', host: 'sf.example.com' },
        'cmp/with space',
      ),
    ).toBe('wss://sf.example.com/v1/computers/cmp%2Fwith%20space/exec')
  })
})

describe('terminal close codes', () => {
  it('maps close codes to messages', () => {
    expect(closeCodeMessage(4401)).toBe('You are not signed in.')
    expect(closeCodeMessage(4403)).toBe(
      'You do not have access to this computer.',
    )
    expect(closeCodeMessage(4404)).toBe('Computer not found.')
    expect(closeCodeMessage(4409)).toBe('The computer is not running.')
    expect(closeCodeMessage(1000)).toBeNull()
  })

  it('returns to sign-in only on 4401', () => {
    expect(shouldReturnToSignIn(4401)).toBe(true)
    expect(shouldReturnToSignIn(4403)).toBe(false)
  })
})

describe('terminal client message encoding', () => {
  it('encodes auth messages', () => {
    expect(JSON.parse(encodeAuthMessage('sf_secret'))).toEqual({
      type: 'auth',
      token: 'sf_secret',
    })
  })

  it('encodes start messages with the initial tty size', () => {
    expect(JSON.parse(encodeStartMessage(['bash', '-l'], { cols: 120, rows: 40 }))).toEqual({
      type: 'start',
      argv: ['bash', '-l'],
      tty: { cols: 120, rows: 40 },
    })
  })

  it('encodes resize messages', () => {
    expect(JSON.parse(encodeResizeMessage(100, 30))).toEqual({
      type: 'resize',
      cols: 100,
      rows: 30,
    })
  })
})

describe('terminal theme', () => {
  it('follows the mode and uses the accent for the cursor and selection', () => {
    const dark = terminalTheme(true, '#6c9bd1', '#06121f')
    const light = terminalTheme(false, '#6c9bd1', '#06121f')
    expect(dark.background).toBe('#0d0b0a')
    expect(dark.foreground).toBe('#f3efec')
    expect(light.background).toBe('#fdfcfb')
    expect(light.foreground).toBe('#1d1a18')
    expect(dark.cursor).toBe('#6c9bd1')
    expect(light.cursor).toBe('#6c9bd1')
    expect(dark.cursorAccent).toBe('#06121f')
    expect(dark.selectionBackground).toBe('#6c9bd159')
    expect(light.green).toBe('#3f7d4a')
  })
})

describe('terminal server messages', () => {
  it('parses exit and error messages', () => {
    expect(parseServerMessage('{"type":"exit","code":7}')).toEqual({
      type: 'exit',
      code: 7,
    })
    expect(parseServerMessage('{"type":"error","message":"boom"}')).toEqual({
      type: 'error',
      message: 'boom',
    })
  })

  it('ignores invalid messages', () => {
    expect(parseServerMessage('not json')).toBeNull()
    expect(parseServerMessage('{"type":"other"}')).toBeNull()
  })
})
