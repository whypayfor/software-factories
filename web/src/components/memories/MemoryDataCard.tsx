import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useId, useState } from 'react'
import {
  deleteAllOrganisationMemories,
  deleteAllPersonalMemories,
  exportOrganisationMemories,
  exportPersonalMemories,
} from '../../api'
import { useAuth } from '../../auth'
import {
  MEMORY_DELETE_ALL_CONFIRMATION,
  MEMORY_DELETE_ALL_CONFIRM_TEXT,
  MEMORY_EXPORT_FILENAMES,
  canConfirmMemoryDeleteAll,
  memoryDeleteAllCountSentence,
  memoryDeletedAllSentence,
  memoryErrorMessage,
  memoryListPrefix,
  type MemoryView,
} from '../../lib/memories'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Input } from '../ui/input'
import { Label } from '../ui/label'

function saveBlob(blob: Blob, filename: string) {
  const url = URL.createObjectURL(blob)
  const link = document.createElement('a')
  link.href = url
  link.download = filename
  document.body.appendChild(link)
  link.click()
  link.remove()
  window.setTimeout(() => URL.revokeObjectURL(url), 1000)
}

interface MemoryDataActionsProps {
  view: MemoryView
  canManage: boolean
  count: number | null
  showExport: boolean
}

function MemoryDataActions({
  view,
  canManage,
  count,
  showExport,
}: MemoryDataActionsProps) {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const titleId = useId()
  const confirmInputId = useId()
  const [confirmOpen, setConfirmOpen] = useState(false)
  const [confirmText, setConfirmText] = useState('')
  const [deletedCount, setDeletedCount] = useState<number | null>(null)
  const [exportError, setExportError] = useState<string | null>(null)
  const [deleteError, setDeleteError] = useState<string | null>(null)

  const exportMutation = useMutation({
    mutationFn: () =>
      view === 'personal'
        ? exportPersonalMemories(apiKey ?? '')
        : exportOrganisationMemories(apiKey ?? ''),
    onSuccess: (blob) => {
      setExportError(null)
      saveBlob(blob, MEMORY_EXPORT_FILENAMES[view])
    },
    onError: (cause) => {
      setExportError(memoryErrorMessage(cause, 'Could not export memories.'))
    },
  })

  const deleteMutation = useMutation({
    mutationFn: () =>
      view === 'personal'
        ? deleteAllPersonalMemories(apiKey ?? '')
        : deleteAllOrganisationMemories(apiKey ?? ''),
    onSuccess: (result) => {
      setDeletedCount(result.deleted)
      setDeleteError(null)
      setConfirmOpen(false)
      setConfirmText('')
      void queryClient.invalidateQueries({
        queryKey: memoryListPrefix(apiKey, view),
      })
    },
    onError: (cause) => {
      setDeleteError(memoryErrorMessage(cause, 'Could not delete memories.'))
    },
  })

  function openConfirmation() {
    setConfirmText('')
    setDeleteError(null)
    setConfirmOpen(true)
  }

  function closeConfirmation() {
    setConfirmOpen(false)
    setConfirmText('')
    setDeleteError(null)
  }

  const canConfirm = canConfirmMemoryDeleteAll(confirmText)

  return (
    <>
      {showExport || canManage ? (
        <div className="flex flex-wrap gap-2">
          {showExport ? (
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={apiKey === null || exportMutation.isPending}
              onClick={() => exportMutation.mutate()}
            >
              {exportMutation.isPending ? 'Exporting...' : 'Export'}
            </Button>
          ) : null}
          {canManage ? (
            <Button
              type="button"
              size="sm"
              variant="destructive"
              onClick={openConfirmation}
            >
              Delete all
            </Button>
          ) : null}
        </div>
      ) : null}
      {exportError ? (
        <p className="text-[12px] text-bad" role="alert">
          {exportError}
        </p>
      ) : null}
      {deletedCount !== null ? (
        <p className="text-[12px] text-mut" role="status">
          {memoryDeletedAllSentence(deletedCount)}
        </p>
      ) : null}
      {confirmOpen ? (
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
              Delete all memories?
            </h2>
            <div className="mt-2 space-y-2 text-[12px] text-mut">
              <p>{memoryDeleteAllCountSentence(count)}</p>
              <p>{MEMORY_DELETE_ALL_CONFIRMATION}</p>
              <div className="space-y-1">
                <Label htmlFor={confirmInputId}>
                  Type {MEMORY_DELETE_ALL_CONFIRM_TEXT} to confirm
                </Label>
                <Input
                  id={confirmInputId}
                  type="text"
                  value={confirmText}
                  autoComplete="off"
                  disabled={deleteMutation.isPending}
                  onChange={(event) => setConfirmText(event.target.value)}
                />
              </div>
              {deleteError ? (
                <p className="text-[11px] text-bad" role="alert">
                  {deleteError}
                </p>
              ) : null}
            </div>
            <div className="mt-4 flex justify-end gap-2">
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={deleteMutation.isPending}
                onClick={closeConfirmation}
              >
                Cancel
              </Button>
              <Button
                type="button"
                size="sm"
                variant="destructive"
                disabled={deleteMutation.isPending || !canConfirm}
                onClick={() => deleteMutation.mutate()}
              >
                {deleteMutation.isPending ? 'Deleting...' : 'Delete all'}
              </Button>
            </div>
          </div>
        </div>
      ) : null}
    </>
  )
}

interface MemoryDataCardProps {
  view: MemoryView
  canManage: boolean
  count: number | null
}

export function MemoryDataCard({
  view,
  canManage,
  count,
}: MemoryDataCardProps) {
  return (
    <Card>
      <CardContent className="space-y-3 p-4">
        <div className="label-mono">Your data</div>
        <MemoryDataActions
          view={view}
          canManage={canManage}
          count={count}
          showExport
        />
      </CardContent>
    </Card>
  )
}

interface MemoryDisabledCardProps {
  view: MemoryView
  canManage: boolean
  message: string
}

export function MemoryDisabledCard({
  view,
  canManage,
  message,
}: MemoryDisabledCardProps) {
  return (
    <Card>
      <CardContent className="space-y-3 p-4">
        <p className="text-[12px] text-mut">{message}</p>
        {canManage ? (
          <MemoryDataActions
            view={view}
            canManage
            count={null}
            showExport={false}
          />
        ) : null}
      </CardContent>
    </Card>
  )
}
