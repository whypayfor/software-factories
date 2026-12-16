import {
  resolveSelectedPath,
  type ChangeBadge,
  type ChangedFile,
} from '../lib/changes'
import { cn } from '../lib/utils'
import { DiffView } from './DiffView'
import { Badge } from './ui/badge'

interface ChangesTabProps {
  files: ChangedFile[]
  selectedPath: string | null
  onSelectPath: (path: string) => void
  onShowInChat: (toolCallId: string) => void
}

function badgeVariant(badge: ChangeBadge) {
  switch (badge) {
    case 'created':
      return 'success' as const
    case 'written':
      return 'warning' as const
    case 'edited':
      return 'outline' as const
  }
}

function badgeLabel(badge: ChangeBadge): string {
  switch (badge) {
    case 'created':
      return 'created'
    case 'written':
      return 'written'
    case 'edited':
      return 'edited'
  }
}

function ShowInChat({
  toolCallId,
  onShowInChat,
}: {
  toolCallId: string
  onShowInChat: (toolCallId: string) => void
}) {
  return (
    <button
      type="button"
      onClick={() => onShowInChat(toolCallId)}
      className="shrink-0 text-[10px] text-mut underline-offset-2 outline-none hover:text-fg hover:underline focus-visible:ring-1 focus-visible:ring-acc"
    >
      Show in chat
    </button>
  )
}

function WrittenContent({ content }: { content: string }) {
  const lines = content.replace(/\r\n/g, '\n').replace(/\n$/, '').split('\n')
  return (
    <div className="overflow-x-auto rounded-[4px] border border-line bg-panel py-1 font-mono text-[11px]">
      {lines.map((line, index) => (
        <div key={`${index}-${line}`} className="flex whitespace-pre">
          <span className="w-9 shrink-0 pr-2 text-right text-mut select-none">
            {index + 1}
          </span>
          <span className="min-w-0 flex-1 pr-2.5">{line}</span>
        </div>
      ))}
    </div>
  )
}

export function ChangesTab({
  files,
  selectedPath,
  onSelectPath,
  onShowInChat,
}: ChangesTabProps) {
  if (files.length === 0) {
    return (
      <div className="h-full overflow-y-auto p-4">
        <p className="text-[12px] text-mut">No file changes yet.</p>
      </div>
    )
  }

  const selected = resolveSelectedPath(files, selectedPath)
  const file = files.find((entry) => entry.path === selected) ?? files[0]
  if (!file) return null
  const diffCount = file.changes.filter((change) => change.diff !== null).length

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex-none border-b border-line p-3 md:hidden">
        <select
          aria-label="Changed file"
          value={file.path}
          onChange={(event) => onSelectPath(event.target.value)}
          className="h-8 w-full min-w-0 rounded-[4px] border border-line bg-panel px-2 font-mono text-[11px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc"
        >
          {files.map((entry) => (
            <option key={entry.path} value={entry.path}>
              {entry.path}
            </option>
          ))}
        </select>
      </div>

      <div className="hidden max-h-[40%] flex-none overflow-y-auto border-b border-line p-2 md:block">
        {files.map((entry) => {
          const active = entry.path === file.path
          return (
            <button
              key={entry.path}
              type="button"
              aria-pressed={active}
              title={entry.path}
              onClick={() => onSelectPath(entry.path)}
              className={cn(
                'flex w-full min-w-0 items-center gap-2 rounded-[4px] px-2 py-1.5 text-left font-mono text-[11px] outline-none transition-colors focus-visible:ring-1 focus-visible:ring-acc',
                active
                  ? 'bg-panel2 text-fg'
                  : 'text-mut hover:bg-panel2 hover:text-fg',
              )}
            >
              <span className="min-w-0 flex-1 truncate">{entry.path}</span>
              <Badge
                variant={badgeVariant(entry.badge)}
                className="shrink-0"
              >
                {badgeLabel(entry.badge)}
              </Badge>
              <span className="shrink-0 text-ok">+{entry.additions}</span>
              <span className="shrink-0 text-bad">−{entry.deletions}</span>
            </button>
          )
        })}
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto p-3 sm:p-4">
        <div className="mb-3 flex min-w-0 flex-wrap items-center gap-2">
          <span className="min-w-0 flex-1 font-mono text-[11px] break-all text-fg">
            {file.path}
          </span>
          <Badge variant={badgeVariant(file.badge)}>
            {badgeLabel(file.badge)}
          </Badge>
          <span className="shrink-0 font-mono text-[11px] text-ok">
            +{file.additions}
          </span>
          <span className="shrink-0 font-mono text-[11px] text-bad">
            −{file.deletions}
          </span>
        </div>

        <div className="space-y-3">
          {file.changes.map((change, index) => {
            if (change.diff) {
              const current = file.changes
                .slice(0, index + 1)
                .filter((entry) => entry.diff !== null).length
              return (
                <div
                  key={`${change.toolCallId}-${index}`}
                  className="space-y-1"
                >
                  {diffCount > 1 ? (
                    <div className="label-mono">
                      Edit {current} of {diffCount}
                    </div>
                  ) : null}
                  <DiffView
                    diff={change.diff}
                    action={
                      <ShowInChat
                        toolCallId={change.toolCallId}
                        onShowInChat={onShowInChat}
                      />
                    }
                  />
                </div>
              )
            }
            return (
              <div
                key={`${change.toolCallId}-${index}`}
                className="space-y-1"
              >
                <div className="flex items-center justify-between gap-2">
                  <p className="font-mono text-[11px] text-mut">
                    {change.badge === 'written'
                      ? 'Written (no diff available)'
                      : 'Edit (no diff available)'}
                  </p>
                  <ShowInChat
                    toolCallId={change.toolCallId}
                    onShowInChat={onShowInChat}
                  />
                </div>
                {change.content ? (
                  <WrittenContent content={change.content} />
                ) : null}
              </div>
            )
          })}
        </div>
      </div>
    </div>
  )
}
