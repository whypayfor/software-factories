import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { MarkdownContent } from './MarkdownContent'

function renderMarkdown(text: string): string {
  return renderToStaticMarkup(createElement(MarkdownContent, { text }))
}

describe('MarkdownContent links', () => {
  it('renders a bare URL as an external link', () => {
    const html = renderMarkdown('See https://github.com/whypayfor/software-factories')
    expect(html).toContain(
      '<a href="https://github.com/whypayfor/software-factories" target="_blank" rel="noopener noreferrer" class="break-words">',
    )
    expect(html).toContain('https://github.com/whypayfor/software-factories</a>')
  })

  it('renders a markdown link as an external link', () => {
    const html = renderMarkdown('[the docs](https://example.com/docs?expand=1)')
    expect(html).toContain(
      '<a href="https://example.com/docs?expand=1" target="_blank" rel="noopener noreferrer" class="break-words">the docs</a>',
    )
  })

  it('renders a javascript link as text', () => {
    const html = renderMarkdown('[click](javascript:alert(1))')
    expect(html).not.toContain('<a')
    expect(html).not.toContain('javascript:')
    expect(html).toContain('click')
  })

  it('renders other schemes as text', () => {
    const html = renderMarkdown('[file](ftp://example.com/archive)')
    expect(html).not.toContain('<a')
    expect(html).toContain('file')
  })

  it('wraps long URLs with the break class', () => {
    const longUrl = `https://example.com/${'segment-'.repeat(40)}end`
    const html = renderMarkdown(longUrl)
    expect(html).toContain(`href="${longUrl}"`)
    expect(html).toContain('class="break-words"')
  })
})
