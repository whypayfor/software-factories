import type { Principal } from '../types'
import type { ChatEntry } from '../lib/chatTranscript'
import type { ToolCallItem } from '../lib/transcript'
import { formatCost } from '../lib/money'
import { cn } from '../lib/utils'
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
  onDecide: (approvalId: string, allowed: boolean) => void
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

function ToolCallRow({
  call,
  expanded,
  onToggle,
}: {
  call: ToolCallItem
  expanded: boolean
  onToggle: () => void
}) {
  const hasOutput = Boolean(call.output || call.outputBlob)
  const row = (
    <div className="flex min-w-0 items-center gap-2 rounded-[4px] border border-line bg-panel px-2.5 py-1 font-mono text-[11px]">
      <span className={cn('shrink-0', statusClass(call.status))}>
        {statusMark(call.status)}
      </span>
      <span className="min-w-0 flex-1 truncate" title={call.title}>
        {call.title || call.toolKind}
      </span>
      {call.status !== 'completed' ? (
        <span className="shrink-0 text-[10px] text-mut">
          {call.status.replace(/_/g, ' ')}
        </span>
      ) : null}
      {hasOutput ? (
        <span aria-hidden="true" className="shrink-0 text-[10px] text-mut">
          {expanded ? '▾' : '▸'}
        </span>
      ) : null}
    </div>
  )

  if (!hasOutput) return row

  return (
    <div>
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

function EditDiffView({
  entry,
}: {
  entry: Extract<ChatEntry, { kind: 'edit' }>
}) {
  return (
    <div className="overflow-hidden rounded-[4px] border border-line bg-panel font-mono text-[11px]">
      <div className="flex items-center gap-2 bg-panel2 px-2.5 py-1">
        <span className="min-w-0 flex-1 truncate">
          {entry.path ?? entry.title}
        </span>
        <span className="shrink-0 text-ok">+{entry.diff.additions}</span>
        <span className="shrink-0 text-bad">−{entry.diff.deletions}</span>
      </div>
      <div className="overflow-x-auto py-1">
        {entry.diff.lines.map((line, index) => (
          <div
            key={`${entry.id}-${index}`}
            className={cn(
              'whitespace-pre px-2.5',
              line.kind === 'add' && 'bg-ok/10 text-ok',
              line.kind === 'delete' && 'bg-bad/10 text-bad',
              line.kind === 'context' && 'text-mut',
              line.kind === 'hunk' && 'text-mut',
            )}
          >
            {line.kind === 'add'
              ? `+${line.text}`
              : line.kind === 'delete'
                ? `-${line.text}`
                : line.kind === 'context'
                  ? ` ${line.text}`
                  : line.text}
          </div>
        ))}
      </div>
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
  onDecide,
}: ChatTranscriptProps) {
  if (entries.length === 0) {
    return (
      <p className="py-8 text-center text-[12px] text-mut">
        No messages yet.
      </p>
    )
  }

  return (
    <div className="space-y-3">
      {entries.map((entry) => {
        switch (entry.kind) {
          case 'message':
            if (entry.role === 'user') {
              return (
                <div key={entry.id} className="flex justify-end">
                  <div className="max-w-[85%] rounded-[6px] bg-panel2 px-3 py-2 text-[13px] whitespace-pre-wrap break-words">
                    {entry.text}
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
            const expanded = expandedGroups[entry.id] === true
            return (
              <div key={entry.id} className="space-y-1">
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
                  <span className="min-w-0 flex-1 break-words">
                    {entry.label}
                  </span>
                </button>
                {expanded ? (
                  <div className="ml-1.5 space-y-1 border-l border-line pl-3">
                    {entry.calls.map((call) => (
                      <ToolCallRow
                        key={call.toolCallId}
                        call={call}
                        expanded={expandedCalls[call.toolCallId] === true}
                        onToggle={() => onToggleCall(call.toolCallId)}
                      />
                    ))}
                  </div>
                ) : null}
              </div>
            )
          }
          case 'edit':
            return <EditDiffView key={entry.id} entry={entry} />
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
                  <span
                    className={
                      entry.resolved.allowed ? 'text-ok' : 'text-bad'
                    }
                  >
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
                  entry.tone === 'error' &&
                    'border-bad/30 bg-bad/10 text-bad',
                  entry.tone === 'warning' &&
                    'border-warn/30 bg-warn/10 text-warn',
                  entry.tone === 'info' &&
                    'border-line bg-panel2/40 text-mut',
                )}
              >
                {entry.text}
              </div>
            )
          case 'usage':
            return (
              <p key={entry.id} className="font-mono text-[10.5px] text-mut">
                {`Model ${entry.model} · ${entry.usage.input_tokens} in (${entry.usage.cached_input_tokens} cached) / ${entry.usage.output_tokens} out · ${formatCost(entry.usage.cost_micros)}`}
              </p>
            )
        }
      })}
    </div>
  )
}
