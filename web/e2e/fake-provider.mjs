import http from 'node:http'
import { appendFileSync } from 'node:fs'

const port = Number(process.env.FAKE_PROVIDER_PORT ?? '0')
const logPath = process.env.FAKE_PROVIDER_LOG

function logDiagnostic(entry) {
  if (!logPath) return
  try {
    appendFileSync(logPath, `${JSON.stringify(entry)}\n`)
  } catch {
    return
  }
}

function textOfContent(content) {
  if (typeof content === 'string') return content
  if (!Array.isArray(content)) return ''
  return content
    .map((part) => {
      if (typeof part === 'string') return part
      if (part && typeof part === 'object' && typeof part.text === 'string') {
        return part.text
      }
      return ''
    })
    .join('')
}

function lastUserText(messages) {
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const message = messages[i]
    if (message && message.role === 'user') {
      return textOfContent(message.content)
    }
  }
  return ''
}

function hasToolResult(messages) {
  return messages.some(
    (message) =>
      message &&
      (message.role === 'tool' ||
        (Array.isArray(message.content) &&
          message.content.some(
            (part) => part && part.type === 'tool_result',
          ))),
  )
}

function hasToolResultFor(messages, callId) {
  return messages.some((message) => {
    if (!message) return false
    if (message.role === 'tool' && message.tool_call_id === callId) return true
    return (
      Array.isArray(message.content) &&
      message.content.some(
        (part) =>
          part &&
          part.type === 'tool_result' &&
          (part.tool_use_id === callId || part.tool_call_id === callId),
      )
    )
  })
}

function hasToolResultAfterLastUser(messages, callId) {
  let lastUser = -1
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    if (messages[i] && messages[i].role === 'user') {
      lastUser = i
      break
    }
  }
  return hasToolResultFor(messages.slice(lastUser + 1), callId)
}

function isTitleRequest(messages) {
  return messages.some(
    (message) =>
      message &&
      message.role === 'system' &&
      textOfContent(message.content).includes('You name conversations'),
  )
}

function toolNames(body) {
  const tools = Array.isArray(body.tools) ? body.tools : []
  return tools
    .map((tool) => {
      const fn = tool?.function ?? tool
      return typeof fn?.name === 'string' ? fn.name : ''
    })
    .filter(Boolean)
}

function pickNamedTool(body, names, fallback) {
  const available = toolNames(body)
  for (const name of names) {
    if (available.includes(name)) return name
  }
  for (const name of names) {
    const match = available.find((toolName) => toolName.includes(name))
    if (match) return match
  }
  return fallback
}

function pickShellTool(body) {
  const names = toolNames(body)
  for (const name of names) {
    if (name === 'bash' || name === 'shell' || name.includes('shell')) {
      return name
    }
  }
  return 'bash'
}

function shellCommandFor(prompt) {
  const match = /run-shell:\s*([^\n]+)/.exec(prompt)
  if (match && match[1]) return match[1].trim()
  return 'echo e2e-shell-42'
}

function sseChunk(res, payload) {
  res.write(`data: ${JSON.stringify(payload)}\n\n`)
}

function usageChunk() {
  return {
    id: 'chatcmpl-e2e',
    object: 'chat.completion.chunk',
    created: Math.floor(Date.now() / 1000),
    model: 'fake-model',
    choices: [],
    usage: {
      prompt_tokens: 100,
      completion_tokens: 50,
      total_tokens: 150,
      prompt_tokens_details: { cached_tokens: 0 },
    },
  }
}

function streamText(res, text, delayMs = 0) {
  const id = 'chatcmpl-e2e'
  const created = Math.floor(Date.now() / 1000)
  const pieces = text.match(/.{1,12}/gs) ?? [text]
  let timer = null
  res.on('close', () => {
    if (timer !== null) clearTimeout(timer)
  })
  const sendPiece = (index) => {
    if (res.destroyed || res.writableEnded) return
    if (index >= pieces.length) {
      sseChunk(res, {
        id,
        object: 'chat.completion.chunk',
        created,
        model: 'fake-model',
        choices: [{ index: 0, delta: {}, finish_reason: 'stop' }],
      })
      sseChunk(res, usageChunk())
      res.write('data: [DONE]\n\n')
      res.end()
      return
    }
    const piece = pieces[index]
    sseChunk(res, {
      id,
      object: 'chat.completion.chunk',
      created,
      model: 'fake-model',
      choices: [
        {
          index: 0,
          delta: index === 0 ? { role: 'assistant', content: piece } : { content: piece },
          finish_reason: null,
        },
      ],
    })
    if (delayMs > 0) {
      timer = setTimeout(() => sendPiece(index + 1), delayMs)
    } else {
      sendPiece(index + 1)
    }
  }
  sendPiece(0)
}

function streamToolCall(res, name, args, callId = 'call_e2e_shell') {
  const id = 'chatcmpl-e2e'
  const created = Math.floor(Date.now() / 1000)
  sseChunk(res, {
    id,
    object: 'chat.completion.chunk',
    created,
    model: 'fake-model',
    choices: [
      {
        index: 0,
        delta: {
          role: 'assistant',
          tool_calls: [
            {
              index: 0,
              id: callId,
              type: 'function',
              function: { name, arguments: JSON.stringify(args) },
            },
          ],
        },
        finish_reason: null,
      },
    ],
  })
  sseChunk(res, {
    id,
    object: 'chat.completion.chunk',
    created,
    model: 'fake-model',
    choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }],
  })
  sseChunk(res, usageChunk())
  res.write('data: [DONE]\n\n')
  res.end()
}

const server = http.createServer((req, res) => {
  if (req.method === 'GET' && req.url === '/healthz') {
    res.writeHead(200, { 'content-type': 'text/plain' })
    res.end('ok')
    return
  }
  if (req.method === 'GET' && req.url?.endsWith('/models')) {
    res.writeHead(200, { 'content-type': 'application/json' })
    res.end(
      JSON.stringify({
        object: 'list',
        data: [{ id: 'fake-model', object: 'model', owned_by: 'fake' }],
      }),
    )
    return
  }
  if (req.method !== 'POST') {
    res.writeHead(404, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ error: { message: 'not found' } }))
    return
  }
  let raw = ''
  req.setEncoding('utf8')
  req.on('data', (chunk) => {
    raw += chunk
  })
  req.on('end', () => {
    let body = {}
    try {
      body = JSON.parse(raw)
    } catch {
      res.writeHead(400, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ error: { message: 'invalid json' } }))
      return
    }
    logDiagnostic({ path: req.url, headers: req.headers, body })
    const messages = Array.isArray(body.messages) ? body.messages : []
    const prompt = lastUserText(messages)
    const titleRequest = isTitleRequest(messages)
    const wantsApproval = !titleRequest && prompt.includes('read-env')
    const wantsShell = !titleRequest && prompt.includes('run-shell')
    const wantsEdit =
      !titleRequest &&
      (prompt.includes('edit-file') || prompt.includes('make-edit'))
    const wantsSlow = !titleRequest && prompt.includes('slow-response')
    const wantsGoalPlan = !titleRequest && prompt.includes('plan-goal')
    const wantsGoalAgent =
      !titleRequest && prompt.includes('goal-agent')
    const wantsRunFinish =
      !titleRequest && prompt.includes('call-run-finish')
    const runFinishNeeds = prompt.includes('run-finish-needs')
    const runFinishSummary =
      /run-finish-summary:\s*([^\n]+)/.exec(prompt)?.[1]?.trim() ||
      'Run finished'
    const runFinishTask =
      /run-finish-task:\s*([^\n]+)/.exec(prompt)?.[1]?.trim() || ''
    const agentModel =
      process.env.FAKE_PROVIDER_AGENT_MODEL ?? 'fake/fake-model'
    const stream = body.stream !== false
    let replyText = titleRequest
      ? 'E2E test session'
      : wantsSlow
        ? 'Slow response from the fake provider. '.repeat(24)
        : 'Hello from the fake provider.'
    if (!titleRequest) {
      const replyMatch = /reply:\s*([^\n]+)/.exec(prompt)
      if (replyMatch && replyMatch[1]) replyText = replyMatch[1].trim()
    }
    let toolCall = null
    if (wantsApproval && !hasToolResult(messages)) {
      toolCall = {
        name: 'read',
        args: { path: '.env' },
        id: 'call_e2e_read_env',
      }
    } else if (wantsApproval) {
      replyText = 'The environment file is ready.'
    } else if (wantsEdit && !hasToolResultFor(messages, 'call_e2e_write')) {
      toolCall = {
        name: pickNamedTool(body, ['write'], 'write'),
        args: {
          path: 'notes.txt',
          content: 'alpha\nbeta\ngamma\n',
        },
        id: 'call_e2e_write',
      }
    } else if (wantsEdit && !hasToolResultFor(messages, 'call_e2e_edit')) {
      toolCall = {
        name: pickNamedTool(body, ['edit'], 'edit'),
        args: {
          path: 'notes.txt',
          oldString: 'beta',
          newString: 'BETA',
        },
        id: 'call_e2e_edit',
      }
    } else if (wantsEdit) {
      replyText = 'The file was edited.'
    } else if (wantsShell && !hasToolResult(messages)) {
      toolCall = {
        name: pickShellTool(body),
        args: {
          command: shellCommandFor(prompt),
          description: 'Run an end-to-end shell command',
        },
        id: 'call_e2e_shell',
      }
    } else if (wantsShell) {
      replyText = wantsSlow
        ? 'Slow response from the fake provider. '.repeat(24)
        : 'The shell command finished.'
    } else if (
      wantsRunFinish &&
      runFinishTask !== '' &&
      !hasToolResultAfterLastUser(messages, 'call_goal_run_task')
    ) {
      toolCall = {
        name: pickNamedTool(
          body,
          ['task_create', 'goal_task_create'],
          'task_create',
        ),
        args: {
          title: runFinishTask,
          description: 'Created by a scheduled run',
        },
        id: 'call_goal_run_task',
      }
    } else if (
      wantsRunFinish &&
      !hasToolResultAfterLastUser(messages, 'call_goal_run_finish')
    ) {
      toolCall = {
        name: pickNamedTool(body, ['run_finish'], 'run_finish'),
        args: {
          summary: runFinishSummary,
          report: '## Run report\n\nThe **scheduled** check finished.',
          needs_person: runFinishNeeds,
        },
        id: 'call_goal_run_finish',
      }
    } else if (wantsRunFinish) {
      replyText = 'Finished the run.'
    } else if (wantsGoalPlan && !hasToolResultFor(messages, 'call_goal_task_create')) {
      toolCall = {
        name: pickNamedTool(body, ['task_create', 'goal_task_create'], 'task_create'),
        args: {
          title: 'Add retry to uploader',
          description: 'Retry uploads with backoff',
        },
        id: 'call_goal_task_create',
      }
    } else if (wantsGoalPlan && !hasToolResultFor(messages, 'call_goal_agent_start')) {
      toolCall = {
        name: pickNamedTool(body, ['agent_start', 'goal_agent_start'], 'agent_start'),
        args: {
          task: 1,
          prompt: 'goal-agent: Add retry to uploader with backoff',
          placement: 'shared',
          model: agentModel,
        },
        id: 'call_goal_agent_start',
      }
    } else if (wantsGoalPlan) {
      replyText = 'I created T-1 "Add retry to uploader" and started an agent on it.'
    } else if (
      wantsGoalAgent &&
      !hasToolResultFor(messages, 'call_goal_task_report')
    ) {
      toolCall = {
        name: pickNamedTool(
          body,
          ['task_report', 'goal_task_report'],
          'task_report',
        ),
        args: {
          status: 'in_review',
          result: 'Added retry with backoff to the uploader.',
        },
        id: 'call_goal_task_report',
      }
    } else if (wantsGoalAgent) {
      replyText = 'Reported the task as in review.'
    }

    if (!stream) {
      const message = toolCall
        ? {
            role: 'assistant',
            content: null,
            tool_calls: [
              {
                id: toolCall.id ?? 'call_e2e_shell',
                type: 'function',
                function: {
                  name: toolCall.name,
                  arguments: JSON.stringify(toolCall.args),
                },
              },
            ],
          }
        : { role: 'assistant', content: replyText }
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          id: 'chatcmpl-e2e',
          object: 'chat.completion',
          created: Math.floor(Date.now() / 1000),
          model: 'fake-model',
          choices: [
            {
              index: 0,
              message,
              finish_reason: toolCall ? 'tool_calls' : 'stop',
            },
          ],
          usage: usageChunk().usage,
        }),
      )
      return
    }

    res.writeHead(200, {
      'content-type': 'text/event-stream',
      'cache-control': 'no-cache',
      connection: 'keep-alive',
    })
    if (toolCall) {
      streamToolCall(res, toolCall.name, toolCall.args, toolCall.id)
    } else if (wantsSlow) {
      streamText(res, replyText, 200)
    } else {
      streamText(res, replyText)
    }
  })
})

server.listen(port, '127.0.0.1', () => {
  const address = server.address()
  const actualPort = typeof address === 'object' && address ? address.port : port
  console.log(`fake provider listening on http://127.0.0.1:${actualPort}`)
})

function shutdown() {
  server.close(() => process.exit(0))
  setTimeout(() => process.exit(0), 1000).unref()
}
process.on('SIGTERM', shutdown)
process.on('SIGINT', shutdown)
