import { useMutation, useQueryClient } from '@tanstack/react-query'
import {
  useCallback,
  useReducer,
  useState,
  type FormEvent,
  type KeyboardEvent as ReactKeyboardEvent,
} from 'react'
import { cancelSession, decideApproval, sendPrompt } from '../api'
import { chatReducer, initialChatState } from '../lib/chatTranscript'
import type { ChatEntry } from '../lib/chatTranscript'
import type { SessionEvent, SessionStatus } from '../types'
import { useSessionStream } from './useSessionStream'

const THINKING_STORAGE_KEY = 'sf.chat.showThinking'

function readStoredBoolean(key: string, fallback: boolean): boolean {
  try {
    const value = window.localStorage.getItem(key)
    if (value === 'true') return true
    if (value === 'false') return false
  } catch {
    return fallback
  }
  return fallback
}

function writeStoredBoolean(key: string, value: boolean): void {
  try {
    window.localStorage.setItem(key, value ? 'true' : 'false')
  } catch {
    return
  }
}

function isActiveStatus(status: SessionStatus | undefined): boolean {
  return (
    status === 'running' || status === 'starting' || status === 'awaiting_approval'
  )
}

function isTerminalStatus(status: SessionStatus | undefined): boolean {
  return status === 'completed' || status === 'cancelled' || status === 'failed'
}

interface UseChatSessionOptions {
  apiKey: string | null
  sessionId: string
  slug: string
  fallbackStatus?: SessionStatus
  onEvent?: (event: SessionEvent) => void
}

export interface RevealRequest {
  toolCallId: string
  token: number
}

export function useChatSession({
  apiKey,
  sessionId,
  slug,
  fallbackStatus,
  onEvent,
}: UseChatSessionOptions) {
  const queryClient = useQueryClient()
  const [chat, dispatch] = useReducer(chatReducer, null, () =>
    initialChatState(readStoredBoolean(THINKING_STORAGE_KEY, false)),
  )
  const [promptText, setPromptText] = useState('')
  const [actionError, setActionError] = useState<string | null>(null)
  const [decidingApproval, setDecidingApproval] = useState<string | null>(null)
  const [decidedApprovals, setDecidedApprovals] = useState<
    Record<string, boolean>
  >({})
  const [runRevision, setRunRevision] = useState(0)
  const [revealRequest, setRevealRequest] = useState<RevealRequest | null>(null)

  const handleEvent = useCallback(
    (event: SessionEvent) => {
      dispatch({ type: 'event', event })
      if (
        event.type === 'session.ended' ||
        event.type === 'run.completed' ||
        event.type === 'run.failed'
      ) {
        void queryClient.invalidateQueries({
          queryKey: ['session', apiKey, sessionId],
        })
        void queryClient.invalidateQueries({
          queryKey: ['sessions', apiKey, slug],
        })
      }
      if (event.type === 'run.completed' || event.type === 'run.failed') {
        setRunRevision((value) => value + 1)
      }
      onEvent?.(event)
    },
    [apiKey, onEvent, queryClient, sessionId, slug],
  )

  const stream = useSessionStream({
    apiKey,
    sessionId,
    onEvent: handleEvent,
  })

  const promptMutation = useMutation({
    mutationFn: (text: string) => sendPrompt(apiKey ?? '', sessionId, text),
    onSuccess: () => {
      setPromptText('')
      setActionError(null)
      void queryClient.invalidateQueries({
        queryKey: ['session', apiKey, sessionId],
      })
    },
    onError: (error) => {
      setActionError(error instanceof Error ? error.message : 'prompt failed')
    },
  })

  const cancelMutation = useMutation({
    mutationFn: () => cancelSession(apiKey ?? '', sessionId),
    onSuccess: () => {
      setActionError(null)
      void queryClient.invalidateQueries({
        queryKey: ['session', apiKey, sessionId],
      })
    },
    onError: (error) => {
      setActionError(error instanceof Error ? error.message : 'cancel failed')
    },
  })

  const status = chat.transcript.status ?? fallbackStatus
  const active = isActiveStatus(status)
  const terminal = isTerminalStatus(status)
  const canPrompt = status === 'idle' && !terminal && !active

  function toggleThinking() {
    const next = !chat.showThinking
    dispatch({ type: 'set-thinking', show: next })
    writeStoredBoolean(THINKING_STORAGE_KEY, next)
  }

  function submitPrompt() {
    const text = promptText.trim()
    if (!text || !canPrompt) return
    promptMutation.mutate(text)
  }

  function handlePromptSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    submitPrompt()
  }

  function handlePromptKeyDown(
    event: ReactKeyboardEvent<HTMLTextAreaElement>,
  ) {
    if (
      event.key === 'Enter' &&
      !event.shiftKey &&
      !event.nativeEvent.isComposing
    ) {
      event.preventDefault()
      submitPrompt()
    }
  }

  async function handleDecide(approvalId: string, allowed: boolean) {
    setDecidingApproval(approvalId)
    setActionError(null)
    try {
      await decideApproval(apiKey ?? '', sessionId, approvalId, allowed)
      setDecidedApprovals((previous) => ({
        ...previous,
        [approvalId]: allowed,
      }))
      void queryClient.invalidateQueries({
        queryKey: ['session', apiKey, sessionId],
      })
    } catch (error) {
      setActionError(error instanceof Error ? error.message : 'decision failed')
    } finally {
      setDecidingApproval(null)
    }
  }

  function toggleGroup(id: string) {
    dispatch({ type: 'toggle-group', id })
  }

  function toggleCall(id: string) {
    dispatch({ type: 'toggle-call', id })
  }

  function requestReveal(toolCallId: string) {
    const group = chat.entries.find(
      (entry: ChatEntry) =>
        entry.kind === 'tool_group' &&
        entry.calls.some((call) => call.toolCallId === toolCallId),
    )
    if (group) dispatch({ type: 'expand-group', id: group.id })
    setRevealRequest({ toolCallId, token: Date.now() })
  }

  function clearReveal() {
    setRevealRequest(null)
  }

  const promptPlaceholder = active
    ? 'The agent is working...'
    : terminal
      ? 'Chat ended'
      : 'Message the agent...'

  return {
    entries: chat.entries,
    transcriptItems: chat.transcript.items,
    expandedGroups: chat.expandedGroups,
    expandedCalls: chat.expandedCalls,
    showThinking: chat.showThinking,
    toggleThinking,
    status,
    active,
    terminal,
    canPrompt,
    totalCostMicros: chat.transcript.totalCostMicros,
    stream,
    promptText,
    setPromptText,
    promptPlaceholder,
    promptPending: promptMutation.isPending,
    submitPrompt,
    handlePromptSubmit,
    handlePromptKeyDown,
    actionError,
    cancelPending: cancelMutation.isPending,
    cancel: () => cancelMutation.mutate(),
    decidingApproval,
    decidedApprovals,
    handleDecide: (approvalId: string, allowed: boolean) => {
      void handleDecide(approvalId, allowed)
    },
    toggleGroup,
    toggleCall,
    revealRequest,
    requestReveal,
    clearReveal,
    runRevision,
  }
}

export type ChatSessionController = ReturnType<typeof useChatSession>
