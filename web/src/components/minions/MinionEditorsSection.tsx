import { useMutation } from '@tanstack/react-query'
import { useState } from 'react'
import {
  addMinionEditor,
  removeMinionEditor,
  updateMinion,
} from '../../api'
import { useWhoami } from '../../hooks/useWhoami'
import { canLockMinion } from '../../lib/minions'
import type { Member, MinionRecord } from '../../types'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Label } from '../ui/label'
import { cn } from '../../lib/utils'
import { errorMessage, useMinionCache } from './minionQueries'

interface MinionEditorsSectionProps {
  minion: MinionRecord
  members: Member[]
  canViewMembers: boolean
}

export function MinionEditorsSection({
  minion,
  members,
  canViewMembers,
}: MinionEditorsSectionProps) {
  const cache = useMinionCache(minion.id)
  const whoamiQuery = useWhoami()
  const [choice, setChoice] = useState('')
  const [sectionError, setSectionError] = useState<string | null>(null)
  const canEdit = minion.can_edit
  const canLock = canLockMinion(minion, whoamiQuery.data)

  const lockMutation = useMutation({
    mutationFn: (locked: boolean) =>
      updateMinion(cache.apiKey ?? '', minion.id, { locked }),
    onSuccess: (saved) => {
      cache.storeSaved(saved)
      setSectionError(null)
    },
    onError: (cause) => {
      setSectionError(errorMessage(cause, 'Could not change the lock.'))
    },
  })

  const addMutation = useMutation({
    mutationFn: (userId: string) =>
      addMinionEditor(cache.apiKey ?? '', minion.id, userId),
    onSuccess: () => {
      setChoice('')
      setSectionError(null)
      cache.refresh()
    },
    onError: (cause) => {
      setSectionError(errorMessage(cause, 'Could not add the editor.'))
    },
  })

  const removeMutation = useMutation({
    mutationFn: (userId: string) =>
      removeMinionEditor(cache.apiKey ?? '', minion.id, userId),
    onSuccess: () => {
      setSectionError(null)
      cache.refresh()
    },
    onError: (cause) => {
      setSectionError(errorMessage(cause, 'Could not remove the editor.'))
    },
  })

  const editorIds = new Set(minion.editors.map((editor) => editor.user))
  const availableMembers = members.filter(
    (member) => !editorIds.has(member.user),
  )

  const lockReason = !canEdit
    ? 'You can use this minion but not change it.'
    : !canLock
      ? 'Only editors and Owners may lock or unlock a minion.'
      : null

  return (
    <Card>
      <CardContent className="space-y-4 p-4">
        <div>
          <h2 className="text-[14px] font-medium tracking-[-0.03em]">
            Editors and lock
          </h2>
          <p className="mt-0.5 text-[11px] text-mut">
            Editors may change this minion even when it is locked.
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-3 rounded-[4px] border border-line bg-bg p-3">
          <button
            type="button"
            role="switch"
            aria-checked={minion.locked}
            aria-label="Lock minion"
            disabled={!canLock || lockMutation.isPending}
            onClick={() => lockMutation.mutate(!minion.locked)}
            className={cn(
              'inline-flex h-5 w-9 shrink-0 items-center rounded-full border p-0.5 transition-colors outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:cursor-not-allowed disabled:opacity-50',
              minion.locked
                ? 'border-acc bg-acc'
                : 'border-line bg-panel2',
            )}
          >
            <span
              aria-hidden="true"
              className={cn(
                'size-3.5 rounded-full bg-panel transition-transform',
                minion.locked ? 'translate-x-4' : 'translate-x-0',
              )}
            />
          </button>
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-2 text-[12px]">
              <span>{minion.locked ? 'Locked' : 'Unlocked'}</span>
              {minion.locked ? (
                <Badge variant="warning">locked</Badge>
              ) : null}
            </div>
            <p className="mt-0.5 text-[11px] text-mut">
              When locked, only editors and Owners may change this minion.
            </p>
            {lockReason ? (
              <p className="mt-0.5 text-[10.5px] text-mut">{lockReason}</p>
            ) : null}
          </div>
        </div>

        <div className="space-y-2">
          <div className="label-mono">Editors</div>
          {minion.editors.length === 0 ? (
            <p className="text-[12px] text-mut">No editors yet.</p>
          ) : (
            <ul className="divide-y divide-line border-y border-line">
              {minion.editors.map((editor) => (
                <li
                  key={editor.user}
                  className="flex flex-wrap items-center justify-between gap-2 py-2"
                >
                  <span className="text-[12px] break-words">
                    {editor.display_name}
                  </span>
                  {canEdit ? (
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      aria-label={`Remove editor ${editor.display_name}`}
                      disabled={removeMutation.isPending}
                      onClick={() => removeMutation.mutate(editor.user)}
                    >
                      Remove
                    </Button>
                  ) : null}
                </li>
              ))}
            </ul>
          )}

          {canEdit && canViewMembers ? (
            <div className="flex flex-wrap items-end gap-2 pt-1">
              <div className="min-w-0 space-y-1.5">
                <Label htmlFor="minion-editor-user">Add editor</Label>
                <select
                  id="minion-editor-user"
                  value={choice}
                  disabled={
                    availableMembers.length === 0 || addMutation.isPending
                  }
                  onChange={(event) => setChoice(event.target.value)}
                  className="block h-7 min-w-0 max-w-full rounded-[3px] border border-line bg-panel px-1.5 font-mono text-[10.5px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:cursor-not-allowed disabled:opacity-60"
                >
                  <option value="">
                    {availableMembers.length === 0
                      ? 'No members left to add'
                      : 'Choose a member...'}
                  </option>
                  {availableMembers.map((member) => (
                    <option key={member.user} value={member.user}>
                      {member.display_name || member.email}
                    </option>
                  ))}
                </select>
              </div>
              <Button
                type="button"
                size="sm"
                disabled={choice === '' || addMutation.isPending}
                onClick={() => {
                  if (choice !== '') addMutation.mutate(choice)
                }}
              >
                Add editor
              </Button>
            </div>
          ) : null}

          {canEdit && !canViewMembers ? (
            <p className="text-[11px] text-mut">
              Listing people requires members.view.
            </p>
          ) : null}
        </div>

        {sectionError ? (
          <p className="text-[11px] text-bad" role="alert">
            {sectionError}
          </p>
        ) : null}
      </CardContent>
    </Card>
  )
}
