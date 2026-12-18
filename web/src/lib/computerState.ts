import type { ComputerResponse, ComputerState } from '../types'
import { computerStateLabel } from './format'

export const COMPUTER_GONE_TITLE =
  "This chat's computer was removed when the chat ended"
export const COMPUTER_GONE_DETAIL =
  'Start a new chat with Options → Keep the computer after the run to keep its files and terminal'

export type ComputerGoneCause = 'missing' | 'destroyed'

export type ComputerAvailability =
  | { kind: 'checking' }
  | { kind: 'error'; message: string }
  | {
      kind: 'gone'
      cause: ComputerGoneCause
      title: string
      detail: string
    }
  | {
      kind: 'stopped'
      computer: ComputerResponse
      title: string
      detail: string
      canStart: true
    }
  | {
      kind: 'not-running'
      computer: ComputerResponse
      title: string
      detail: string
      canStart: boolean
    }
  | { kind: 'running'; computer: ComputerResponse }

export interface ComputerAvailabilityInput {
  computerId: string | null
  isPending: boolean
  error: unknown
  computer: ComputerResponse | null | undefined
}

function errorStatus(error: unknown): number | null {
  if (typeof error === 'object' && error !== null && 'status' in error) {
    const status = (error as { status?: unknown }).status
    if (typeof status === 'number') return status
  }
  return null
}

function errorMessage(error: unknown): string {
  if (error instanceof Error && error.message.trim().length > 0) {
    return error.message
  }
  return 'failed to load the computer'
}

function startable(state: ComputerState): boolean {
  return ['stopped', 'suspended', 'paused', 'failed'].includes(state)
}

function gone(cause: ComputerGoneCause): ComputerAvailability {
  return {
    kind: 'gone',
    cause,
    title: COMPUTER_GONE_TITLE,
    detail: COMPUTER_GONE_DETAIL,
  }
}

export function resolveComputerAvailability(
  input: ComputerAvailabilityInput,
): ComputerAvailability {
  if (input.computerId === null) return gone('missing')
  if (input.isPending) return { kind: 'checking' }
  if (input.error) {
    if (errorStatus(input.error) === 404) return gone('missing')
    return { kind: 'error', message: errorMessage(input.error) }
  }
  const computer = input.computer
  if (!computer) return gone('missing')
  if (computer.state === 'running') return { kind: 'running', computer }
  if (computer.state === 'destroyed') return gone('destroyed')
  if (computer.state === 'stopped') {
    return {
      kind: 'stopped',
      computer,
      title: "This chat's computer is stopped",
      detail: 'Start it to use its files and terminal.',
      canStart: true,
    }
  }
  const label = computerStateLabel(computer.state)
  const detail = computer.reason
    ? `${label}: ${computer.reason}`
    : `State: ${label}`
  return {
    kind: 'not-running',
    computer,
    title: "This chat's computer is not running",
    detail,
    canStart: startable(computer.state),
  }
}
