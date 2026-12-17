import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useNavigate } from '@tanstack/react-router'
import { useState } from 'react'
import { deleteMinion } from '../../api'
import { useWhoami } from '../../hooks/useWhoami'
import { canDeleteMinion, isMinionEditor, isOwner } from '../../lib/minions'
import { SETTINGS_PERMISSIONS, hasPermission } from '../../lib/settings'
import type { MinionRecord } from '../../types'
import { ConfirmDialog } from '../people/peopleUi'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { errorMessage, useMinionCache } from './minionQueries'

interface MinionDangerSectionProps {
  slug: string
  minion: MinionRecord
}

export function MinionDangerSection({
  slug,
  minion,
}: MinionDangerSectionProps) {
  const cache = useMinionCache(minion.id)
  const whoamiQuery = useWhoami()
  const queryClient = useQueryClient()
  const navigate = useNavigate()
  const [confirmOpen, setConfirmOpen] = useState(false)
  const [deleteError, setDeleteError] = useState<string | null>(null)
  const whoami = whoamiQuery.data
  const canManage = hasPermission(
    whoami,
    SETTINGS_PERMISSIONS.serviceAccountsManage,
  )
  const canDelete = canDeleteMinion(minion, whoami)

  const deleteMutation = useMutation({
    mutationFn: () => deleteMinion(cache.apiKey ?? '', minion.id),
    onSuccess: () => {
      setConfirmOpen(false)
      setDeleteError(null)
      void queryClient.removeQueries({
        queryKey: ['minion', cache.apiKey, minion.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['minions', cache.apiKey],
      })
      void navigate({
        to: '/p/$slug/settings/minions',
        params: { slug },
      })
    },
    onError: (cause) => {
      setDeleteError(errorMessage(cause, 'Could not delete the minion.'))
    },
  })

  if (minion.is_default) return null

  const reason = !canDelete
    ? !canManage
      ? 'Deleting a minion requires service_accounts.manage.'
      : minion.locked &&
          !(isOwner(whoami) || isMinionEditor(minion, whoami))
        ? 'Only editors and Owners may delete a locked minion.'
        : 'You cannot delete this minion.'
    : null

  return (
    <Card>
      <CardContent className="space-y-3 p-4">
        <div>
          <h2 className="text-[14px] font-medium tracking-[-0.03em]">Danger</h2>
          <p className="mt-0.5 text-[11px] text-mut">
            Deleting a minion revokes its API keys and removes its service
            account. Chats running as it must finish first.
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Button
            type="button"
            size="sm"
            variant="destructive"
            disabled={!canDelete}
            onClick={() => {
              setDeleteError(null)
              setConfirmOpen(true)
            }}
          >
            Delete minion
          </Button>
        </div>
        {reason ? <p className="text-[11px] text-mut">{reason}</p> : null}
      </CardContent>
      {confirmOpen ? (
        <ConfirmDialog
          title="Delete minion?"
          description={
            <p>
              Delete{' '}
              <span className="font-medium text-fg">{minion.name}</span>? Its
              keys and service account will be removed. This cannot be undone.
            </p>
          }
          confirmLabel="Delete minion"
          pendingLabel="Deleting..."
          pending={deleteMutation.isPending}
          error={deleteError}
          onCancel={() => {
            setConfirmOpen(false)
            setDeleteError(null)
          }}
          onConfirm={() => deleteMutation.mutate()}
        />
      ) : null}
    </Card>
  )
}
