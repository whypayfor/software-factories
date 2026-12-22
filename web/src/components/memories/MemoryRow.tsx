import { useMutation, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { useState, type FormEvent } from 'react'
import {
  updateOrganisationMemory,
  updatePersonalMemory,
} from '../../api'
import { useAuth } from '../../auth'
import {
  MEMORY_MAX_LENGTH,
  memoryCounterText,
  memoryErrorMessage,
  memoryListPrefix,
  memorySourceLabel,
  memoryDateText,
  type MemoryView,
} from '../../lib/memories'
import type { MemoryRecord } from '../../types'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Textarea } from '../ui/textarea'

interface MemoryRowProps {
  memory: MemoryRecord
  view: MemoryView
  slug: string
  canManage: boolean
  onDelete: (memory: MemoryRecord) => void
}

export function MemoryRow({
  memory,
  view,
  slug,
  canManage,
  onDelete,
}: MemoryRowProps) {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const [editing, setEditing] = useState(false)
  const [editText, setEditText] = useState(memory.text)
  const [editError, setEditError] = useState<string | null>(null)

  const updateMutation = useMutation({
    mutationFn: (text: string) =>
      view === 'personal'
        ? updatePersonalMemory(apiKey ?? '', memory.id, text)
        : updateOrganisationMemory(apiKey ?? '', memory.id, text),
    onSuccess: () => {
      setEditing(false)
      setEditError(null)
      void queryClient.invalidateQueries({
        queryKey: memoryListPrefix(apiKey, view),
      })
    },
    onError: (cause) => {
      setEditError(
        memoryErrorMessage(cause, 'Could not save the memory.'),
      )
    },
  })

  function startEdit() {
    setEditText(memory.text)
    setEditError(null)
    setEditing(true)
  }

  function cancelEdit() {
    setEditText(memory.text)
    setEditError(null)
    setEditing(false)
  }

  function handleSave(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    setEditError(null)
    updateMutation.mutate(editText)
  }

  return (
    <Card role="group" aria-label="Memory">
      <CardContent className="space-y-3 p-4">
        {editing ? (
          <form onSubmit={handleSave} className="space-y-2">
            <Textarea
              aria-label="Edit memory"
              value={editText}
              maxLength={MEMORY_MAX_LENGTH}
              rows={4}
              disabled={updateMutation.isPending}
              onChange={(event) => setEditText(event.target.value)}
            />
            {memoryCounterText(editText.length) ? (
              <p className="text-right font-mono text-[10.5px] text-mut">
                {memoryCounterText(editText.length)}
              </p>
            ) : null}
            {editError ? (
              <p className="text-[11px] text-bad" role="alert">
                {editError}
              </p>
            ) : null}
            <div className="flex flex-wrap gap-2">
              <Button
                type="submit"
                size="sm"
                disabled={updateMutation.isPending}
              >
                {updateMutation.isPending ? 'Saving...' : 'Save'}
              </Button>
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={updateMutation.isPending}
                onClick={cancelEdit}
              >
                Cancel
              </Button>
            </div>
          </form>
        ) : (
          <>
            <p className="text-[13px] break-words whitespace-pre-wrap">
              {memory.text}
            </p>
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-[11px] text-mut">
                {memory.kind === 'generated' ? (
                  <Badge variant="outline">Generated</Badge>
                ) : null}
                {memory.source_session_id ? (
                  <Link
                    to="/p/$slug/sessions/$sessionId"
                    params={{
                      slug,
                      sessionId: memory.source_session_id,
                    }}
                    className="underline underline-offset-2 hover:text-fg"
                  >
                    {memorySourceLabel(memory, view)}
                  </Link>
                ) : (
                  <span>{memorySourceLabel(memory, view)}</span>
                )}
                {view === 'organisation' &&
                memory.kind !== 'generated' &&
                memory.source_session_id &&
                memory.author ? (
                  <span>{memory.author.name}</span>
                ) : null}
                <span>{memoryDateText(memory)}</span>
              </div>
              {canManage ? (
                <div className="flex flex-wrap gap-1.5">
                  {memory.kind !== 'generated' ? (
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={startEdit}
                    >
                      Edit
                    </Button>
                  ) : null}
                  <Button
                    type="button"
                    variant="destructive"
                    size="sm"
                    onClick={() => onDelete(memory)}
                  >
                    Delete
                  </Button>
                </div>
              ) : null}
            </div>
          </>
        )}
      </CardContent>
    </Card>
  )
}
