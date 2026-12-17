import { useMutation } from '@tanstack/react-query'
import { useState } from 'react'
import { grantMinionAccess, revokeMinionAccess } from '../../api'
import type { Member, MinionRecord, Team } from '../../types'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Label } from '../ui/label'
import { errorMessage, useMinionCache } from './minionQueries'

interface MinionAccessSectionProps {
  minion: MinionRecord
  members: Member[]
  teams: Team[]
  canViewMembers: boolean
}

function subjectValue(kind: 'user' | 'team', id: string): string {
  return `${kind}:${id}`
}

function parseSubject(value: string): {
  kind: 'user' | 'team'
  id: string
} | null {
  const separator = value.indexOf(':')
  if (separator === -1) return null
  const kind = value.slice(0, separator)
  const id = value.slice(separator + 1)
  if ((kind !== 'user' && kind !== 'team') || id === '') return null
  return { kind, id }
}

export function MinionAccessSection({
  minion,
  members,
  teams,
  canViewMembers,
}: MinionAccessSectionProps) {
  const cache = useMinionCache(minion.id)
  const [choice, setChoice] = useState('')
  const [accessError, setAccessError] = useState<string | null>(null)
  const canEdit = minion.can_edit

  const grantMutation = useMutation({
    mutationFn: (subject: { kind: 'user' | 'team'; id: string }) =>
      grantMinionAccess(
        cache.apiKey ?? '',
        minion.id,
        subject.kind,
        subject.id,
      ),
    onSuccess: () => {
      setChoice('')
      setAccessError(null)
      cache.refresh()
    },
    onError: (cause) => {
      setAccessError(errorMessage(cause, 'Could not grant access.'))
    },
  })

  const revokeMutation = useMutation({
    mutationFn: (subject: { kind: 'user' | 'team'; id: string }) =>
      revokeMinionAccess(
        cache.apiKey ?? '',
        minion.id,
        subject.kind,
        subject.id,
      ),
    onSuccess: () => {
      setAccessError(null)
      cache.refresh()
    },
    onError: (cause) => {
      setAccessError(errorMessage(cause, 'Could not revoke access.'))
    },
  })

  if (minion.is_default) {
    return (
      <Card>
        <CardContent className="space-y-2 p-4">
          <h2 className="text-[14px] font-medium tracking-[-0.03em]">Access</h2>
          <p className="text-[12px] text-fg">everyone</p>
          <p className="text-[11px] text-mut">
            Everyone in the organisation may run work as the Default minion.
          </p>
        </CardContent>
      </Card>
    )
  }

  const existingKeys = new Set(
    minion.access.map((entry) =>
      subjectValue(entry.subject_kind, entry.subject_id),
    ),
  )
  const availableMembers = members.filter(
    (member) => !existingKeys.has(subjectValue('user', member.user)),
  )
  const availableTeams = teams.filter(
    (team) => !existingKeys.has(subjectValue('team', team.id)),
  )
  const hasOptions =
    availableMembers.length > 0 || availableTeams.length > 0

  return (
    <Card>
      <CardContent className="space-y-4 p-4">
        <div>
          <h2 className="text-[14px] font-medium tracking-[-0.03em]">Access</h2>
          <p className="mt-0.5 text-[11px] text-mut">
            Who may run work as this minion. Owners, editors and managers can
            always change its settings.
          </p>
        </div>

        {minion.access.length === 0 ? (
          <p className="text-[12px] text-mut">No one may use this minion yet.</p>
        ) : (
          <ul className="divide-y divide-line border-y border-line">
            {minion.access.map((entry) => (
              <li
                key={`${entry.subject_kind}:${entry.subject_id}`}
                className="flex flex-wrap items-center justify-between gap-2 py-2"
              >
                <div className="flex min-w-0 flex-wrap items-center gap-2">
                  <Badge variant="outline">
                    {entry.subject_kind === 'user' ? 'person' : 'team'}
                  </Badge>
                  <span className="text-[12px] break-words">
                    {entry.display_name}
                  </span>
                </div>
                {canEdit ? (
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    aria-label={`Remove access for ${entry.display_name}`}
                    disabled={revokeMutation.isPending}
                    onClick={() =>
                      revokeMutation.mutate({
                        kind: entry.subject_kind,
                        id: entry.subject_id,
                      })
                    }
                  >
                    Remove
                  </Button>
                ) : null}
              </li>
            ))}
          </ul>
        )}

        {canEdit && canViewMembers ? (
          <div className="space-y-2">
            <Label htmlFor="minion-access-subject">Add person or team</Label>
            <div className="flex flex-wrap items-center gap-2">
              <select
                id="minion-access-subject"
                value={choice}
                disabled={!hasOptions || grantMutation.isPending}
                onChange={(event) => setChoice(event.target.value)}
                className="h-7 min-w-0 max-w-full rounded-[3px] border border-line bg-panel px-1.5 font-mono text-[10.5px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:cursor-not-allowed disabled:opacity-60"
              >
                <option value="">
                  {hasOptions ? 'Choose...' : 'No one left to add'}
                </option>
                {availableMembers.length > 0 ? (
                  <optgroup label="People">
                    {availableMembers.map((member) => (
                      <option
                        key={member.user}
                        value={subjectValue('user', member.user)}
                      >
                        {member.display_name || member.email}
                      </option>
                    ))}
                  </optgroup>
                ) : null}
                {availableTeams.length > 0 ? (
                  <optgroup label="Teams">
                    {availableTeams.map((team) => (
                      <option
                        key={team.id}
                        value={subjectValue('team', team.id)}
                      >
                        {team.name}
                      </option>
                    ))}
                  </optgroup>
                ) : null}
              </select>
              <Button
                type="button"
                size="sm"
                disabled={!parseSubject(choice) || grantMutation.isPending}
                onClick={() => {
                  const subject = parseSubject(choice)
                  if (subject) grantMutation.mutate(subject)
                }}
              >
                Add access
              </Button>
            </div>
          </div>
        ) : null}

        {canEdit && !canViewMembers ? (
          <p className="text-[11px] text-mut">
            Listing people and teams requires members.view.
          </p>
        ) : null}

        {accessError ? (
          <p className="text-[11px] text-bad" role="alert">
            {accessError}
          </p>
        ) : null}
      </CardContent>
    </Card>
  )
}
