import {
  isValidElement,
  useEffect,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import ReactMarkdown from 'react-markdown'
import remarkGfm from 'remark-gfm'
import { Button } from './ui/button'

function nodeText(node: ReactNode): string {
  if (typeof node === 'string' || typeof node === 'number') {
    return String(node)
  }
  if (Array.isArray(node)) {
    return node.map(nodeText).join('')
  }
  if (isValidElement<{ children?: ReactNode }>(node)) {
    return nodeText(node.props.children)
  }
  return ''
}

function copyWithTextarea(text: string): void {
  const area = document.createElement('textarea')
  area.value = text
  area.style.position = 'fixed'
  area.style.opacity = '0'
  document.body.appendChild(area)
  area.select()
  document.execCommand('copy')
  area.remove()
}

async function copyText(text: string): Promise<void> {
  try {
    if (navigator.clipboard) {
      await navigator.clipboard.writeText(text)
      return
    }
  } catch {
    copyWithTextarea(text)
    return
  }
  copyWithTextarea(text)
}

function CodeBlock({ children }: { children?: ReactNode }) {
  const text = nodeText(children)
  const [copied, setCopied] = useState(false)
  const timeoutRef = useRef<number | undefined>(undefined)

  useEffect(
    () => () => {
      if (timeoutRef.current !== undefined) {
        window.clearTimeout(timeoutRef.current)
      }
    },
    [],
  )

  const handleCopy = () => {
    void copyText(text).then(() => {
      setCopied(true)
      if (timeoutRef.current !== undefined) {
        window.clearTimeout(timeoutRef.current)
      }
      timeoutRef.current = window.setTimeout(() => setCopied(false), 1500)
    })
  }

  return (
    <div className="relative">
      <Button
        type="button"
        variant="outline"
        size="sm"
        aria-label="Copy code"
        onClick={handleCopy}
        className="absolute top-2 right-2 h-6 bg-panel px-2 text-[10px]"
      >
        {copied ? 'Copied' : 'Copy'}
      </Button>
      <pre className="pr-16 font-mono">{children}</pre>
    </div>
  )
}

function safeLinkHref(href: string | undefined): string | null {
  if (!href) return null
  let url: URL
  try {
    url = new URL(href)
  } catch {
    return null
  }
  switch (url.protocol) {
    case 'http:':
    case 'https:':
    case 'mailto:':
      return href
    default:
      return null
  }
}

export function MarkdownContent({ text }: { text: string }) {
  return (
    <div className="markdown">
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        components={{
          pre: ({ children }) => <CodeBlock>{children}</CodeBlock>,
          a: ({ href, children }) => {
            const safe = safeLinkHref(href)
            if (!safe) return <span>{children}</span>
            return (
              <a
                href={safe}
                target="_blank"
                rel="noopener noreferrer"
                className="break-words"
              >
                {children}
              </a>
            )
          },
        }}
      >
        {text}
      </ReactMarkdown>
    </div>
  )
}
