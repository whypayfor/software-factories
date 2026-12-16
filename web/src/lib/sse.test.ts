import { describe, expect, it } from 'vitest'
import { SseParser } from './sse'

describe('SseParser', () => {
  it('parses events split across arbitrary chunk boundaries', () => {
    const stream =
      'id: 1\nevent: message.completed\ndata: {"seq":1}\n\nid: 2\ndata: {"seq":2}\n\n'
    for (let split = 0; split <= stream.length; split += 1) {
      const parser = new SseParser()
      const messages = [
        ...parser.feed(stream.slice(0, split)),
        ...parser.feed(stream.slice(split)),
      ]
      expect(messages).toEqual([
        { id: '1', event: 'message.completed', data: '{"seq":1}' },
        { id: '2', data: '{"seq":2}' },
      ])
    }
  })

  it('joins multiple data lines with newlines', () => {
    const parser = new SseParser()
    const messages = parser.feed(
      'id: 7\ndata: {"a":\ndata: 1}\n\n',
    )
    expect(messages).toEqual([{ id: '7', data: '{"a":\n1}' }])
  })

  it('ignores keepalive comments and comments between fields', () => {
    const parser = new SseParser()
    const messages = parser.feed(
      ': keepalive\n\n: another\nid: 3\ndata: hello\n\n',
    )
    expect(messages).toEqual([{ id: '3', data: 'hello' }])
  })

  it('handles crlf line endings and one character at a time', () => {
    const parser = new SseParser()
    const stream = 'id: 4\r\nevent: run.started\r\ndata: {}\r\n\r\n'
    const messages = []
    for (const char of stream) {
      messages.push(...parser.feed(char))
    }
    expect(messages).toEqual([{ id: '4', event: 'run.started', data: '{}' }])
  })

  it('does not emit an event without a data line', () => {
    const parser = new SseParser()
    expect(parser.feed('id: 5\n\n')).toEqual([])
  })
})
