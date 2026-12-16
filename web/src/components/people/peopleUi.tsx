import { useEffect, useId, useState, type ReactNode } from 'react'
import { Button } from '../ui/button'
import { Chip } from '../ui/chip'

interface CopyButtonProps {
  value: string
  label?: string
  copiedLabel?: string
}

export function CopyButton({
  value,
  label = 'Copy',
  copiedLabel = 'Copied',
}: CopyButtonProps) {
  const [copied, setCopied] = useState(false)

  useEffect(() => {
    if (!copied) return
    const timer = window.setTimeout(() => setCopied(false), 1400)
    return () => window.clearTimeout(timer)
  }, [copied])

  async function handleCopy() {
    try {
      await navigator.clipboard.writeText(value)
      setCopied(true)
    } catch {
      setCopied(false)
    }
  }

  return (
    <Button
      type="button"
      variant="outline"
      size="sm"
      onClick={() => {
        void handleCopy()
      }}
    >
      {copied ? copiedLabel : label}
    </Button>
  )
}

interface DrawerProps {
  title: string
  onClose: () => void
  children: ReactNode
}

export function Drawer({ title, onClose, children }: DrawerProps) {
  const titleId = useId()

  useEffect(() => {
    const handleKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') onClose()
    }
    window.addEventListener('keydown', handleKey)
    return () => window.removeEventListener('keydown', handleKey)
  }, [onClose])

  return (
    <>
      <div
        className="fixed inset-0 z-30 bg-bg/70"
        aria-hidden="true"
        onClick={onClose}
      />
      <aside
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        className="fixed inset-y-0 right-0 z-40 flex w-full max-w-md flex-col border-l border-line bg-panel"
      >
        <div className="flex items-center justify-between gap-2 border-b border-line px-4 py-3">
          <h2
            id={titleId}
            className="min-w-0 truncate text-[14px] font-medium tracking-[-0.03em]"
          >
            {title}
          </h2>
          <Button
            type="button"
            variant="ghost"
            size="sm"
            onClick={onClose}
            aria-label="Close"
          >
            Close
          </Button>
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto p-4">{children}</div>
      </aside>
    </>
  )
}

interface ConfirmDialogProps {
  title: string
  description: ReactNode
  confirmLabel: string
  pendingLabel?: string
  pending?: boolean
  error?: string | null
  onCancel: () => void
  onConfirm: () => void
}

export function ConfirmDialog({
  title,
  description,
  confirmLabel,
  pendingLabel = 'Working...',
  pending = false,
  error,
  onCancel,
  onConfirm,
}: ConfirmDialogProps) {
  const titleId = useId()
  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-bg/80 p-4">
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        className="w-full max-w-sm rounded-[6px] border border-line bg-panel p-4"
      >
        <h2
          id={titleId}
          className="text-[15px] font-semibold tracking-[-0.03em]"
        >
          {title}
        </h2>
        <div className="mt-2 text-[12px] text-mut">{description}</div>
        {error ? (
          <p className="mt-2 text-[11px] text-bad" role="alert">
            {error}
          </p>
        ) : null}
        <div className="mt-4 flex justify-end gap-2">
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={pending}
            onClick={onCancel}
          >
            Cancel
          </Button>
          <Button
            type="button"
            size="sm"
            variant="destructive"
            disabled={pending}
            onClick={onConfirm}
          >
            {pending ? pendingLabel : confirmLabel}
          </Button>
        </div>
      </div>
    </div>
  )
}

export function TeamTags({ names }: { names: readonly string[] }) {
  if (names.length === 0) {
    return <span className="text-mut">—</span>
  }
  return (
    <span className="flex flex-wrap gap-1">
      {names.map((name) => (
        <Chip key={name}>{name}</Chip>
      ))}
    </span>
  )
}
