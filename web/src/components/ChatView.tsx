import { useEffect, useRef, useState } from 'react'
import type { ChatSessionController } from '../hooks/useChatSession'
import { followReducer, initialFollowState } from '../lib/follow'
import { ChatTranscript } from './ChatTranscript'
import { DictationButton } from './DictationButton'
import { Button } from './ui/button'
import { Textarea } from './ui/textarea'

interface ChatViewProps {
  chat: ChatSessionController
  onOpenFile?: (path: string) => void
}

export function ChatView({ chat, onOpenFile }: ChatViewProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null)
  const promptRef = useRef<HTMLTextAreaElement | null>(null)
  const followRef = useRef(initialFollowState())
  const [atBottom, setAtBottom] = useState(true)
  const [dictationError, setDictationError] = useState<string | null>(null)

  useEffect(() => {
    const fromInbox =
      typeof window !== 'undefined' && window.location.hash === '#end'
    if (fromInbox) {
      followRef.current = followReducer(followRef.current, {
        type: 'jump',
      }).state
      const element = scrollRef.current
      if (element) element.scrollTop = element.scrollHeight
      return
    }
    const result = followReducer(followRef.current, { type: 'content' })
    followRef.current = result.state
    if (!result.scroll) return
    const element = scrollRef.current
    if (!element) return
    element.scrollTop = element.scrollHeight
  }, [chat.entries])

  useEffect(() => {
    const release = (event: PointerEvent) => {
      const result = followReducer(followRef.current, {
        type: event.type === 'pointercancel' ? 'pointer-cancel' : 'pointer-up',
      })
      followRef.current = result.state
      if (!result.scroll) return
      const element = scrollRef.current
      if (!element) return
      element.scrollTop = element.scrollHeight
      setAtBottom(true)
    }
    window.addEventListener('pointerup', release)
    window.addEventListener('pointercancel', release)
    return () => {
      window.removeEventListener('pointerup', release)
      window.removeEventListener('pointercancel', release)
    }
  }, [])

  function applyFollow(
    event: Parameters<typeof followReducer>[1],
  ) {
    const result = followReducer(followRef.current, event)
    followRef.current = result.state
    if (!result.scroll) return
    const element = scrollRef.current
    if (!element) return
    element.scrollTop = element.scrollHeight
    setAtBottom(true)
  }

  function markExpansion() {
    applyFollow({ type: 'expansion' })
  }

  function handleScroll() {
    const element = scrollRef.current
    if (!element) return
    const nearBottom =
      element.scrollHeight - element.scrollTop - element.clientHeight < 32
    followRef.current = followReducer(followRef.current, {
      type: 'scroll',
      nearBottom,
    }).state
    setAtBottom(nearBottom)
  }

  function jumpToLatest() {
    applyFollow({ type: 'jump' })
  }

  const revealRequest = chat.revealRequest
  const expandedGroups = chat.expandedGroups
  const clearReveal = chat.clearReveal

  useEffect(() => {
    if (!revealRequest) return
    followRef.current = followReducer(followRef.current, {
      type: 'expansion',
    }).state
    const frame = window.requestAnimationFrame(() => {
      const container = scrollRef.current
      if (container) {
        const target = Array.from(
          container.querySelectorAll<HTMLElement>('[data-tool-call-id]'),
        ).find(
          (element) =>
            element.dataset.toolCallId === revealRequest.toolCallId,
        )
        if (target) {
          const containerRect = container.getBoundingClientRect()
          const targetRect = target.getBoundingClientRect()
          const offset =
            targetRect.top -
            containerRect.top +
            container.scrollTop -
            container.clientHeight / 2 +
            targetRect.height / 2
          container.scrollTop = Math.max(0, offset)
        }
      }
      clearReveal()
    })
    return () => window.cancelAnimationFrame(frame)
  }, [revealRequest, expandedGroups, clearReveal])

  return (
    <section
      aria-label="Conversation"
      className="flex min-h-0 min-w-0 flex-1 flex-col"
    >
      <div className="relative flex min-h-0 flex-1 flex-col">
        <div
          ref={scrollRef}
          onScroll={handleScroll}
          className="min-h-0 flex-1 overflow-y-auto"
        >
          <div
            className="mx-auto w-full max-w-[720px] px-4 py-5 sm:px-6"
            onPointerDown={() => applyFollow({ type: 'pointer-down' })}
          >
            <ChatTranscript
              entries={chat.entries}
              expandedGroups={chat.expandedGroups}
              expandedCalls={chat.expandedCalls}
              decidingApproval={chat.decidingApproval}
              decidedApprovals={chat.decidedApprovals}
              onToggleGroup={(id) => {
                markExpansion()
                chat.toggleGroup(id)
              }}
              onToggleCall={(id) => {
                markExpansion()
                chat.toggleCall(id)
              }}
              onOpenFile={(path) => onOpenFile?.(path)}
              onDecide={(approvalId, allowed) => {
                chat.handleDecide(approvalId, allowed)
              }}
            />
          </div>
        </div>
        {!atBottom && chat.entries.length > 0 ? (
          <div className="pointer-events-none absolute inset-x-0 bottom-3 flex justify-center px-4">
            <Button
              size="sm"
              variant="outline"
              className="pointer-events-auto bg-bg"
              onClick={jumpToLatest}
            >
              Jump to latest
            </Button>
          </div>
        ) : null}
      </div>

      <form
        onSubmit={chat.handlePromptSubmit}
        className="flex-none border-t border-line bg-bg px-4 py-3 sm:px-6"
      >
        <div className="mx-auto w-full max-w-[720px] space-y-2">
          <Textarea
            ref={promptRef}
            value={chat.promptText}
            onChange={(event) => chat.setPromptText(event.target.value)}
            onKeyDown={chat.handlePromptKeyDown}
            disabled={!chat.canPrompt || chat.promptPending}
            rows={2}
            placeholder={chat.promptPlaceholder}
            aria-label="Prompt"
            className="min-h-[60px] resize-none bg-panel"
          />
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="min-w-0 text-[11px] text-mut">
              {chat.actionError ?? dictationError ? (
                <span className="text-bad" role="alert">
                  {chat.actionError ?? dictationError}
                </span>
              ) : chat.active ? (
                'The agent is working. Cancel it or wait for it to finish.'
              ) : chat.terminal ? (
                'This chat has ended.'
              ) : (
                'Enter sends · Shift+Enter adds a new line'
              )}
            </div>
            <div className="flex items-center gap-2">
              <DictationButton
                value={chat.promptText}
                onChange={chat.setPromptText}
                textareaRef={promptRef}
                disabled={!chat.canPrompt || chat.promptPending}
                onError={setDictationError}
              />
              {chat.active ? (
                <Button
                  variant="destructive"
                  size="sm"
                  disabled={chat.cancelPending}
                  onClick={chat.cancel}
                >
                  {chat.cancelPending ? 'Cancelling...' : 'Cancel'}
                </Button>
              ) : (
                <Button
                  type="submit"
                  size="sm"
                  disabled={
                    !chat.canPrompt ||
                    !chat.promptText.trim() ||
                    chat.promptPending
                  }
                >
                  {chat.promptPending ? 'Sending...' : 'Send'}
                </Button>
              )}
            </div>
          </div>
        </div>
      </form>
    </section>
  )
}
