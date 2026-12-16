import type { ReactNode } from 'react'
import type { EditDiff } from '../lib/diff'
import { cn } from '../lib/utils'

interface DiffViewProps {
  diff: EditDiff
  path?: string | null
  onOpenPath?: () => void
  headerStart?: ReactNode
  action?: ReactNode
}

export function DiffView({
  diff,
  path,
  onOpenPath,
  headerStart,
  action,
}: DiffViewProps) {
  return (
    <div className="overflow-hidden rounded-[4px] border border-line bg-panel font-mono text-[11px]">
      <div className="flex min-w-0 items-center gap-2 bg-panel2 px-2.5 py-1">
        {headerStart}
        {path ? (
          onOpenPath ? (
            <button
              type="button"
              title={path}
              onClick={onOpenPath}
              className="min-w-0 flex-1 truncate text-left text-fg underline-offset-2 outline-none hover:underline focus-visible:ring-1 focus-visible:ring-acc"
            >
              {path}
            </button>
          ) : (
            <span className="min-w-0 flex-1 truncate" title={path}>
              {path}
            </span>
          )
        ) : (
          <span className="min-w-0 flex-1" />
        )}
        <span className="shrink-0 text-ok">+{diff.additions}</span>
        <span className="shrink-0 text-bad">−{diff.deletions}</span>
        {action}
      </div>
      <div className="overflow-x-auto py-1">
        {diff.lines.map((line, index) => (
          <div
            key={`${line.kind}-${index}-${line.text}`}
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
