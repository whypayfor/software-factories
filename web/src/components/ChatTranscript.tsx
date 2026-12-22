import type { ReactNode } from 'react'
import type { Principal } from '../types'
import {
  groupTranscriptSteps,
  type ChatEntry,
} from '../lib/chatTranscript'
import type { ToolCallItem } from '../lib/transcript'
import { toolCallPath } from '../lib/changes'
import {
  describeMemoryToolCall,
  type MemoryToolDisplay,
} from '../lib/memories'
import { formatCost } from '../lib/money'
import { cn } from '../lib/utils'
import { DiffView } from './DiffView'
import { Dither } from './Dither'
import { MarkdownContent } from './MarkdownContent'
import { Badge } from './ui/badge'
import { Button } from './ui/button'

interface ChatTranscriptProps {
  entries: ChatEntry[]
  expandedGroups: Record<string, boolean>
  expandedCalls: Record<string, boolean>
  decidingApproval: string | null
  decidedApprovals: Record<string, boolean>
  onToggleGroup: (id: string) => void
  onToggleCall: (id: string) => void
  onOpenFile: (path: string) => void
  onDecide: (approvalId: string, allowed: boolean) => void
  compactToolLabel?: (call: ToolCallItem) => string | null
  projectSlug?: string
  renderScheduleRunLink?: (runNumber: number) => ReactNode
}

function principalLabel(principal: Principal): string {
  const kind = principal.kind === 'service_account' ? 'service account' : 'user'
  return `${kind} ${principal.id}`
}

function statusMark(status: ToolCallItem['status']): string {
  switch (status) {
    case 'completed':
      return '✓'
    case 'failed':
      return '✗'
    case 'pending':
    case 'in_progress':
      return '●'
  }
}

function statusClass(status: ToolCallItem['status']): string {
  switch (status) {
    case 'completed':
      return 'text-ok'
    case 'failed':
      return 'text-bad'
    case 'pending':
    case 'in_progress':
      return 'text-warn'
  }
}

function currentPathSlug(): string | null {
  if (typeof window === 'undefined') return null
  const match = /^\/p\/([^/]+)(?:\/|$)/.exec(window.location.pathname)
  return match?.[1] ?? null
}

function MemoryToolCallRow({
  call,
  display,
  expanded,
  onToggle,
  memoriesHref,
}: {
  call: ToolCallItem
  display: MemoryToolDisplay
  expanded: boolean
  onToggle: () => void
  memoriesHref: string
}) {
  const mark = (
    <span className={cn('shrink-0', statusClass(call.status))}>
      {statusMark(call.status)}
    </span>
  )
  if (display.kind === 'memory_save') {
    const body = display.error ?? display.preview
    return (
      <div data-tool-call-id={call.toolCallId} className="space-y-1">
        <div className="flex min-w-0 items-center gap-2 rounded-[4px] border border-line bg-panel px-2.5 py-1 font-mono text-[11px]">
          {mark}
          <span className="min-w-0 flex-1 truncate" title={display.title}>
            {display.title}
          </span>
          <a
            href={memoriesHref}
            className="shrink-0 font-sans text-[10px] text-mut underline-offset-2 outline-none hover:text-fg hover:underline focus-visible:ring-1 focus-visible:ring-acc"
          >
            Memories
          </a>
        </div>
        {body ? (
          <p
            className={cn(
              'pl-5 text-[12px] break-words whitespace-pre-wrap',
              display.error ? 'text-bad' : 'text-mut',
            )}
          >
            {body}
          </p>
        ) : null}
      </div>
    )
  }
  const hasEntries = display.entries.length > 0
  const titleRow = (
    <div className="flex min-w-0 items-center gap-2 rounded-[4px] border border-line bg-panel px-2.5 py-1 font-mono text-[11px]">
      {mark}
      <span className="min-w-0 flex-1 truncate" title={display.title}>
        {display.title}
      </span>
      {hasEntries ? (
        <span aria-hidden="true" className="shrink-0 text-[10px] text-mut">
          {expanded ? '▾' : '▸'}
        </span>
      ) : null}
    </div>
  )
  const body = display.error ?? display.summary
  return (
    <div data-tool-call-id={call.toolCallId} className="space-y-1">
      {hasEntries ? (
        <button
          type="button"
          aria-expanded={expanded}
          onClick={onToggle}
          className="block w-full text-left outline-none focus-visible:ring-1 focus-visible:ring-acc"
        >
          {titleRow}
        </button>
      ) : (
        titleRow
      )}
      {body ? (
        <p
          className={cn(
            'pl-5 text-[12px] break-words whitespace-pre-wrap',
            display.error ? 'text-bad' : 'text-mut',
          )}
        >
          {body}
        </p>
      ) : null}
      {hasEntries && expanded ? (
        <ul className="ml-1.5 space-y-1 border-l border-line pl-3">
          {display.entries.map((entry, index) => (
            <li
              key={`${call.toolCallId}-${index}`}
              className="text-[12px] break-words whitespace-pre-wrap"
            >
              <span className="mr-2 font-mono text-[10px] text-mut">
                {entry.label}
              </span>
              <span>{entry.text}</span>
            </li>
          ))}
        </ul>
      ) : null}
    </div>
  )
}

function ToolCallRow({
  call,
  expanded,
  onToggle,
  onOpenFile,
  memoriesHref,
}: {
  call: ToolCallItem
  expanded: boolean
  onToggle: () => void
  onOpenFile: (path: string) => void
  memoriesHref: string
}) {
  const memory = describeMemoryToolCall({
    name: call.name ?? call.title,
    title: call.title,
    status: call.status,
    input: call.input,
    output: call.output,
  })
  if (memory) {
    return (
      <MemoryToolCallRow
        call={call}
        display={memory}
        expanded={expanded}
        onToggle={onToggle}
        memoriesHref={memoriesHref}
      />
    )
  }

  const hasOutput = Boolean(call.output || call.outputBlob)
  const path = toolCallPath(call)
  const title = call.title || call.toolKind
  const row = (
    <div className="flex min-w-0 items-center gap-2 rounded-[4px] border border-line bg-panel px-2.5 py-1 font-mono text-[11px]">
      <span className={cn('shrink-0', statusClass(call.status))}>
        {statusMark(call.status)}
      </span>
      {path ? (
        <button
          type="button"
          title={title}
          onClick={() => onOpenFile(path)}
          className="min-w-0 flex-1 truncate text-left outline-none hover:text-fg focus-visible:ring-1 focus-visible:ring-acc"
        >
          {title}
        </button>
      ) : (
        <span className="min-w-0 flex-1 truncate" title={call.title}>
          {title}
        </span>
      )}
      {call.status !== 'completed' ? (
        <span className="shrink-0 text-[10px] text-mut">
          {call.status.replace(/_/g, ' ')}
        </span>
      ) : null}
      {hasOutput && !path ? (
        <span aria-hidden="true" className="shrink-0 text-[10px] text-mut">
          {expanded ? '▾' : '▸'}
        </span>
      ) : null}
    </div>
  )

  if (!hasOutput) return <div data-tool-call-id={call.toolCallId}>{row}</div>

  if (path) {
    return (
      <div data-tool-call-id={call.toolCallId}>
        <div className="flex items-stretch gap-1">
          <div className="min-w-0 flex-1">{row}</div>
          <button
            type="button"
            aria-label={expanded ? 'Hide output' : 'Show output'}
            aria-expanded={expanded}
            onClick={onToggle}
            className="shrink-0 rounded-[4px] border border-line bg-panel px-2 font-mono text-[10px] text-mut outline-none hover:text-fg focus-visible:ring-1 focus-visible:ring-acc"
          >
            {expanded ? 'Hide' : 'Output'}
          </button>
        </div>
        {expanded ? (
          <div className="mt-1">
            {call.output ? (
              <pre className="max-h-64 overflow-auto rounded-[4px] border border-line bg-bg p-2 font-mono text-[11px] whitespace-pre-wrap break-words text-mut">
                {call.output}
              </pre>
            ) : null}
            {call.outputBlob ? (
              <p className="mt-1 font-mono text-[10px] text-mut">
                Full output: {call.outputBlob}
              </p>
            ) : null}
          </div>
        ) : null}
      </div>
    )
  }

  return (
    <div data-tool-call-id={call.toolCallId}>
      <button
        type="button"
        aria-expanded={expanded}
        onClick={onToggle}
        className="block w-full text-left outline-none focus-visible:ring-1 focus-visible:ring-acc"
      >
        {row}
      </button>
      {expanded ? (
        <div className="mt-1">
          {call.output ? (
            <pre className="max-h-64 overflow-auto rounded-[4px] border border-line bg-bg p-2 font-mono text-[11px] whitespace-pre-wrap break-words text-mut">
              {call.output}
            </pre>
          ) : null}
          {call.outputBlob ? (
            <p className="mt-1 font-mono text-[10px] text-mut">
              Full output: {call.outputBlob}
            </p>
          ) : null}
        </div>
      ) : null}
    </div>
  )
}

export function ChatTranscript({
  entries,
  expandedGroups,
  expandedCalls,
  decidingApproval,
  decidedApprovals,
  onToggleGroup,
  onToggleCall,
  onOpenFile,
  onDecide,
  compactToolLabel,
  projectSlug,
  renderScheduleRunLink,
}: ChatTranscriptProps) {
  const memoriesHref = `/p/${projectSlug ?? currentPathSlug() ?? 'default'}/settings/memories`
  if (entries.length === 0) {
    return (
      <p className="py-8 text-center text-[12px] text-mut">
        No messages yet.
      </p>
    )
  }

  const renderEntry = (entry: ChatEntry) => {
    switch (entry.kind) {
      case 'message':
        if (entry.role === 'user') {
          return (
            <div key={entry.id} className="flex flex-col items-end gap-1">
              {entry.author ? (
                <span className="font-mono text-[10px] text-mut">
                  {entry.author}
                </span>
              ) : null}
              <div className="max-w-[85%] rounded-[6px] bg-panel2 px-3 py-2 text-[13px] break-words">
                <MarkdownContent text={entry.text} />
              </div>
            </div>
          )
        }
        return (
          <div key={entry.id} className="max-w-full text-[13px]">
            <MarkdownContent text={entry.text} />
          </div>
        )
      case 'thinking':
        return (
          <div
            key={entry.id}
            className="border-l-2 border-line pl-3 text-[12px] text-mut italic whitespace-pre-wrap break-words"
          >
            {entry.text}
          </div>
        )
      case 'tool_group': {
        if (compactToolLabel) {
          const labels = entry.calls.map((call) => compactToolLabel(call))
          if (labels.some((label) => label !== null)) {
            return (
              <div key={entry.id} data-group-id={entry.id} className="space-y-1">
                {entry.calls.map((call, index) => {
                  const label = labels[index]
                  if (label === null || label === undefined) {
                    return (
                      <ToolCallRow
                        key={call.toolCallId}
                        call={call}
                        expanded={expandedCalls[call.toolCallId] === true}
                        onToggle={() => onToggleCall(call.toolCallId)}
                        onOpenFile={onOpenFile}
                        memoriesHref={memoriesHref}
                      />
                    )
                  }
                  return (
                    <div
                      key={call.toolCallId}
                      data-tool-call-id={call.toolCallId}
                      className="flex min-w-0 items-center gap-2 rounded-[4px] border border-line bg-panel px-2.5 py-1 font-mono text-[11px]"
                    >
                      <span className={cn('shrink-0', statusClass(call.status))}>
                        {statusMark(call.status)}
                      </span>
                      <span className="min-w-0 flex-1 truncate">{label}</span>
                    </div>
                  )
                })}
              </div>
            )
          }
        }
        const expanded = expandedGroups[entry.id] === true
        return (
          <div key={entry.id} data-group-id={entry.id} className="space-y-1">
            <button
              type="button"
              aria-expanded={expanded}
              onClick={() => onToggleGroup(entry.id)}
              className="flex w-full items-center gap-2 text-left font-mono text-[11px] text-mut transition-colors outline-none hover:text-fg focus-visible:ring-1 focus-visible:ring-acc"
            >
              <span aria-hidden="true" className="w-3 shrink-0 text-[10px]">
                {expanded ? '▾' : '▸'}
              </span>
              {entry.running ? (
                <Dither
                  kind="dot"
                  value={0.65}
                  className="size-2.5 shrink-0 rounded-full"
                />
              ) : null}
              <span className="min-w-0 flex-1 break-words">{entry.label}</span>
            </button>
            {expanded ? (
              <div className="ml-1.5 space-y-1 border-l border-line pl-3">
                {entry.calls.map((call) => (
                  <ToolCallRow
                    key={call.toolCallId}
                    call={call}
                    expanded={expandedCalls[call.toolCallId] === true}
                    onToggle={() => onToggleCall(call.toolCallId)}
                    onOpenFile={onOpenFile}
                    memoriesHref={memoriesHref}
                  />
                ))}
              </div>
            ) : null}
          </div>
        )
      }
      case 'edit':
        return (
          <div key={entry.id} data-tool-call-id={entry.toolCallId}>
            <DiffView
              diff={entry.diff}
              path={entry.path ?? entry.title}
              onOpenPath={
                entry.path ? () => onOpenFile(entry.path as string) : undefined
              }
            />
          </div>
        )
      case 'plan':
        return (
          <div
            key={entry.id}
            className="rounded-[4px] border border-line bg-panel p-3"
          >
            <div className="label-mono mb-2">Plan</div>
            <ul className="space-y-1 text-[12px]">
              {entry.entries.map((planEntry, index) => (
                <li
                  key={`${entry.id}-${index}`}
                  className="flex items-start gap-2"
                >
                  <Badge
                    variant={
                      planEntry.status === 'completed'
                        ? 'success'
                        : planEntry.status === 'in_progress'
                          ? 'warning'
                          : 'outline'
                    }
                  >
                    {planEntry.status.replace(/_/g, ' ')}
                  </Badge>
                  <span
                    className={cn(
                      planEntry.status === 'completed' &&
                        'text-mut line-through',
                    )}
                  >
                    {planEntry.content}
                  </span>
                </li>
              ))}
            </ul>
          </div>
        )
      case 'approval': {
        const decided = decidedApprovals[entry.approvalId]
        if (entry.resolved) {
          return (
            <div
              key={entry.id}
              className="flex items-center gap-2 text-[11px] text-mut"
            >
              <span className={entry.resolved.allowed ? 'text-ok' : 'text-bad'}>
                {entry.resolved.allowed ? 'Approved' : 'Denied'}
              </span>
              <span>by {principalLabel(entry.resolved.decidedBy)}</span>
            </div>
          )
        }
        if (decided !== undefined) {
          return (
            <p key={entry.id} className="text-[11px] text-mut">
              {decided ? 'Approved' : 'Denied'} · waiting for the agent
            </p>
          )
        }
        return (
          <div
            key={entry.id}
            className="space-y-2 rounded-[4px] border border-line bg-panel p-3"
          >
            <div className="label-mono">Approval requested</div>
            <p className="text-[13px] font-medium break-words">
              {entry.summary}
            </p>
            <div className="flex flex-wrap gap-2">
              <Button
                size="sm"
                disabled={decidingApproval === entry.approvalId}
                onClick={() => onDecide(entry.approvalId, true)}
              >
                Approve
              </Button>
              <Button
                size="sm"
                variant="outline"
                disabled={decidingApproval === entry.approvalId}
                onClick={() => onDecide(entry.approvalId, false)}
              >
                Deny
              </Button>
            </div>
          </div>
        )
      }
      case 'notice':
        return (
          <div
            key={entry.id}
            role={entry.tone === 'error' ? 'alert' : 'status'}
            className={cn(
              'rounded-[4px] border px-3 py-2 text-[12px]',
              entry.tone === 'error' && 'border-bad/30 bg-bad/10 text-bad',
              entry.tone === 'warning' &&
                'border-warn/30 bg-warn/10 text-warn',
              entry.tone === 'info' && 'border-line bg-panel2/40 text-mut',
            )}
          >
            <MarkdownContent text={entry.text} />
          </div>
        )
      case 'schedule':
        return (
          <div key={entry.id} role="status" className="space-y-1">
            <div className="flex flex-wrap items-center gap-2 font-mono text-[10px] text-mut">
              <span>{`Scheduled · ${entry.title}`}</span>
              {entry.runNumber !== null ? (
                <>
                  <span aria-hidden="true">·</span>
                  {renderScheduleRunLink ? (
                    renderScheduleRunLink(entry.runNumber)
                  ) : (
                    <span>#{entry.runNumber}</span>
                  )}
                </>
              ) : null}
            </div>
            <div className="rounded-[4px] border border-line bg-panel2/40 px-3 py-2 text-[12px] text-mut">
              <MarkdownContent text={entry.text} />
            </div>
          </div>
        )
      case 'usage':
        return (
          <p key={entry.id} className="font-mono text-[10.5px] text-mut">
            {`Model ${entry.model} · ${entry.usage.input_tokens} in (${entry.usage.cached_input_tokens} cached) / ${entry.usage.output_tokens} out · ${formatCost(entry.usage.cost_micros)}`}
          </p>
        )
    }
  }

  const rows = groupTranscriptSteps(entries)

  return (
    <div className="space-y-3">
      {rows.map((row) => {
        if (row.kind !== 'step_group') return renderEntry(row)
        const hasStoredState = Object.prototype.hasOwnProperty.call(
          expandedGroups,
          row.id,
        )
        const innerOpen = row.steps.some(
          (step) => expandedGroups[step.id] === true,
        )
        const expanded = hasStoredState
          ? expandedGroups[row.id] === true
          : innerOpen
        return (
          <div key={row.id} data-step-group-id={row.id} className="space-y-1">
            <button
              type="button"
              aria-expanded={expanded}
              onClick={() => {
                if (!hasStoredState && innerOpen) {
                  onToggleGroup(row.id)
                  onToggleGroup(row.id)
                } else {
                  onToggleGroup(row.id)
                }
              }}
              className="flex w-full items-center gap-2 text-left font-mono text-[11px] text-mut transition-colors outline-none hover:text-fg focus-visible:ring-1 focus-visible:ring-acc"
            >
              <span aria-hidden="true" className="w-3 shrink-0 text-[10px]">
                {expanded ? '▾' : '▸'}
              </span>
              {row.running ? (
                <Dither
                  kind="dot"
                  value={0.65}
                  className="size-2.5 shrink-0 rounded-full"
                />
              ) : null}
              {row.failed ? (
                <span
                  className="shrink-0 text-bad"
                  title="A step failed"
                  aria-label="A step failed"
                >
                  ✗
                </span>
              ) : null}
              {row.needsApproval ? (
                <span
                  className="shrink-0 text-warn"
                  title="A step needs approval"
                  aria-label="A step needs approval"
                >
                  ●
                </span>
              ) : null}
              <span className="min-w-0 flex-1 break-words">{row.label}</span>
            </button>
            {expanded ? (
              <div className="ml-1.5 space-y-1 border-l border-line pl-3">
                {row.members.map((member) => renderEntry(member))}
              </div>
            ) : null}
          </div>
        )
      })}
    </div>
  )
}
