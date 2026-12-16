export interface SseMessage {
  id?: string
  event?: string
  data: string
}

/**
 * Incremental Server-Sent Events parser.
 * Feed decoded text chunks as they arrive; complete messages are returned
 * once their terminating blank line has been seen.
 */
export class SseParser {
  private buffer = ''
  private blockId: string | undefined
  private eventName: string | undefined
  private dataLines: string[] = []

  feed(chunk: string): SseMessage[] {
    this.buffer += chunk
    const messages: SseMessage[] = []
    let cursor = 0

    while (cursor < this.buffer.length) {
      const lf = this.buffer.indexOf('\n', cursor)
      const cr = this.buffer.indexOf('\r', cursor)
      let lineEnd: number
      let skip: number

      if (lf !== -1 && (cr === -1 || lf < cr)) {
        lineEnd = lf
        skip = 1
      } else if (cr !== -1) {
        if (cr === this.buffer.length - 1) {
          break
        }
        lineEnd = cr
        skip = this.buffer[cr + 1] === '\n' ? 2 : 1
      } else {
        break
      }

      const line = this.buffer.slice(cursor, lineEnd)
      cursor = lineEnd + skip
      this.processLine(line, messages)
    }

    this.buffer = this.buffer.slice(cursor)
    return messages
  }

  private processLine(line: string, messages: SseMessage[]): void {
    if (line === '') {
      this.dispatch(messages)
      return
    }
    if (line.startsWith(':')) {
      return
    }

    const colon = line.indexOf(':')
    const field = colon === -1 ? line : line.slice(0, colon)
    let value = colon === -1 ? '' : line.slice(colon + 1)
    if (value.startsWith(' ')) value = value.slice(1)

    switch (field) {
      case 'id':
        if (!value.includes('\0')) this.blockId = value
        break
      case 'event':
        this.eventName = value
        break
      case 'data':
        this.dataLines.push(value)
        break
      default:
        break
    }
  }

  private dispatch(messages: SseMessage[]): void {
    const id = this.blockId
    const event = this.eventName
    const data = this.dataLines.length > 0 ? this.dataLines.join('\n') : undefined
    this.blockId = undefined
    this.eventName = undefined
    this.dataLines = []

    if (data === undefined) return
    const message: SseMessage = { data }
    if (id !== undefined) message.id = id
    if (event !== undefined) message.event = event
    messages.push(message)
  }
}
