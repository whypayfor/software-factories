import type { GoalThreadSession } from '../types'
import type { ToolCallItem } from './transcript'

export const GOAL_THREAD_EXAMPLES: readonly string[] = [
  'Ship billing on v2 across the API and web app',
  'Fix the flaky retry tests and get CI green',
  'Add EU invoice support with a migration plan',
]

export type OrchestratorState = 'working' | 'idle' | 'not_started'

export function orchestratorState(
  sessions: readonly GoalThreadSession[],
): OrchestratorState {
  const latest = sessions[sessions.length - 1]
  if (!latest) return 'not_started'
  if (
    latest.status === 'starting' ||
    latest.status === 'running' ||
    latest.status === 'awaiting_approval'
  ) {
    return 'working'
  }
  if (latest.status === 'idle') return 'idle'
  return 'not_started'
}

export function orchestratorStatusLabel(state: OrchestratorState): string {
  switch (state) {
    case 'working':
      return 'Orchestrator working'
    case 'idle':
      return 'Orchestrator idle'
    case 'not_started':
      return 'Orchestrator not started'
  }
}

const BOARD_TOOLS = [
  'board_read',
  'task_create',
  'task_update',
  'agent_start',
  'agent_message',
  'agent_stop',
  'run_finish',
] as const

type BoardTool = (typeof BOARD_TOOLS)[number]

function matchBoardTool(
  title: string,
  output: string,
): BoardTool | null {
  const lowerTitle = title.toLowerCase()
  for (const name of BOARD_TOOLS) {
    if (lowerTitle.includes(name)) return name
  }
  const lowerOutput = output.toLowerCase()
  if (lowerOutput.startsWith('created t-')) return 'task_create'
  if (lowerOutput.startsWith('updated t-')) return 'task_update'
  if (lowerOutput.startsWith('stopped agent')) return 'agent_stop'
  if (lowerOutput.startsWith('message queued for')) return 'agent_message'
  return null
}

function taskNumberIn(text: string): string | null {
  const match = /T-\d+/.exec(text)
  return match ? match[0] : null
}

function agentIdIn(text: string): string | null {
  const match = /ses_[A-Za-z0-9]+/.exec(text)
  return match ? match[0] : null
}

function createdTaskLabel(output: string, title: string): string {
  const text = `${output} ${title}`.trim()
  const number = taskNumberIn(text)
  const titleMatch = /"([^"]+)"/.exec(text)
  if (number && titleMatch) {
    return `Created ${number} "${titleMatch[1]}"`
  }
  if (number) return `Created ${number}`
  return output.trim() === '' ? 'Creating a task' : 'Created a task'
}

export function describeBoardToolCall(
  call: Pick<ToolCallItem, 'title' | 'output'>,
): string | null {
  const output = call.output ?? ''
  const tool = matchBoardTool(call.title, output)
  if (!tool) return null
  switch (tool) {
    case 'board_read':
      return output === '' ? 'Reading the board' : 'Read the board'
    case 'task_create':
      return createdTaskLabel(output, call.title)
    case 'task_update': {
      const number = taskNumberIn(output) ?? taskNumberIn(call.title)
      if (number) return `Updated ${number}`
      return output === '' ? 'Updating a task' : 'Updated a task'
    }
    case 'agent_start': {
      const combined = `${call.title} ${output}`
      const task = taskNumberIn(combined)
      if (task) return `Started agent on ${task}`
      const agent = agentIdIn(output)
      if (agent) return `Started agent ${agent}`
      return output === '' ? 'Starting an agent' : 'Started an agent'
    }
    case 'agent_message': {
      const agent = agentIdIn(output)
      return agent ? `Messaged agent ${agent}` : 'Messaged an agent'
    }
    case 'agent_stop': {
      const agent = agentIdIn(output)
      return agent ? `Stopped agent ${agent}` : 'Stopped an agent'
    }
    case 'run_finish': {
      const run = /\brun (\d+)\b/.exec(output)?.[1]
      if (run) return `Finished run #${run}`
      return output === '' ? 'Finishing the run' : 'Finished the run'
    }
  }
}
