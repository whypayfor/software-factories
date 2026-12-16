import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import { createInvite, revokeInvite } from '../../api'
import { useAuth } from '../../auth'
import { useMediaQuery } from '../../hooks/useMediaQuery'
import { formatDateTime } from '../../lib/format'
import {
  grantableOrgRoles,
  inviteErrorMessage,
  roleLabel,
  validateInviteForm,
  type InviteFormErrors,
} from '../../lib/people'
import type { CreatedInvite, Invite, OrgRole, Team } from '../../types'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '../ui/card'
import { Input } from '../ui/input'
import { Label } from '../ui/label'
import { CopyButton, TeamTags } from './peopleUi'

interface InvitesTabProps {
  invites: Invite[]
  teams: Team[]
  callerRole: OrgRole | null
  canManage: boolean
  pending: boolean
  error: unknown
  openFormToken: number
}

export function InvitesTab({
  invites,
  teams,
  callerRole,
  canManage,
  pending,
  error,
  openFormToken,
}: InvitesTabProps) {
  const { apiKey } = useAuth()
  const isMobile = useMediaQuery('(max-width: 767px)')
  const queryClient = useQueryClient()
  const grantable = grantableOrgRoles(callerRole)
  const defaultRole: OrgRole = grantable.includes('member')
    ? 'member'
    : grantable[0] ?? 'member'
  const [showForm, setShowForm] = useState(openFormToken > 0)
  const [email, setEmail] = useState('')
  const [role, setRole] = useState<OrgRole>(defaultRole)
  const roleValue = grantable.includes(role) ? role : defaultRole
  const [selectedTeams, setSelectedTeams] = useState<string[]>([])
  const [errors, setErrors] = useState<InviteFormErrors>({})
  const [formError, setFormError] = useState<string | null>(null)
  const [created, setCreated] = useState<CreatedInvite | null>(null)
  const [rowErrors, setRowErrors] = useState<Record<string, string>>({})

  const createMutation = useMutation({
    mutationFn: (request: {
      email: string
      role: OrgRole
      teams: string[]
    }) => createInvite(apiKey ?? '', request),
    onSuccess: (result) => {
      setCreated(result)
      setShowForm(false)
      setEmail('')
      setSelectedTeams([])
      setErrors({})
      setFormError(null)
      void queryClient.invalidateQueries({ queryKey: ['invites', apiKey] })
    },
    onError: (cause, variables) => {
      setFormError(inviteErrorMessage(cause, variables.role))
    },
  })

  const revokeMutation = useMutation({
    mutationFn: (invite: Invite) => revokeInvite(apiKey ?? '', invite.id),
    onSuccess: (_result, invite) => {
      setRowErrors((current) => {
        const next = { ...current }
        delete next[invite.id]
        return next
      })
      void queryClient.invalidateQueries({ queryKey: ['invites', apiKey] })
    },
    onError: (cause, invite) => {
      setRowErrors((current) => ({
        ...current,
        [invite.id]:
          cause instanceof Error
            ? cause.message
            : 'Could not revoke this invite.',
      }))
    },
  })

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const result = validateInviteForm({ email, role: roleValue, teams: selectedTeams })
    if (!result.ok) {
      setErrors(result.errors)
      setFormError('Fix the highlighted fields.')
      return
    }
    setErrors({})
    setFormError(null)
    createMutation.mutate(result.request)
  }

  function toggleTeam(teamId: string, checked: boolean) {
    setSelectedTeams((current) =>
      checked
        ? [...new Set([...current, teamId])]
        : current.filter((id) => id !== teamId),
    )
  }

  const pendingRevokeId = revokeMutation.isPending
    ? revokeMutation.variables?.id
    : null

  return (
    <div className="space-y-3">
      {created ? (
        <Card>
          <CardHeader>
            <CardTitle className="text-[13px]">
              Invite created for {created.email}
            </CardTitle>
            <CardDescription>
              No email is sent. Copy this accept link and share it with the
              person. The link is shown once and expires on{' '}
              {formatDateTime(created.expires_at)}.
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-3">
            <div className="flex flex-wrap gap-2">
              <Input
                readOnly
                aria-label="Accept link"
                value={created.accept_url}
                className="min-w-0 flex-1 font-mono text-[11px]"
                onFocus={(event) => event.target.select()}
              />
              <CopyButton value={created.accept_url} label="Copy link" />
            </div>
            <div className="flex flex-wrap items-center gap-2">
              <Badge variant="outline">{roleLabel(created.role)}</Badge>
              <TeamTags names={created.teams.map((team) => team.name)} />
              <Button
                type="button"
                variant="ghost"
                size="sm"
                onClick={() => setCreated(null)}
              >
                Done
              </Button>
            </div>
          </CardContent>
        </Card>
      ) : null}

      {canManage && showForm ? (
        <Card>
          <CardHeader>
            <CardTitle className="text-[13px]">Invite someone</CardTitle>
            <CardDescription>
              Creates a single-use link valid for seven days. No email is sent.
            </CardDescription>
          </CardHeader>
          <CardContent>
            <form onSubmit={handleSubmit} noValidate className="space-y-4">
              <div className="grid gap-4 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label htmlFor="invite-email">Email</Label>
                  <Input
                    id="invite-email"
                    type="email"
                    value={email}
                    onChange={(event) => setEmail(event.target.value)}
                    placeholder="person@example.com"
                  />
                  {errors.email ? (
                    <p className="text-[11px] text-bad">{errors.email}</p>
                  ) : null}
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="invite-role">Role</Label>
                  <select
                    id="invite-role"
                    value={roleValue}
                    onChange={(event) =>
                      setRole(event.target.value as OrgRole)
                    }
                    className="h-8 w-full min-w-0 rounded-[4px] border border-line bg-panel px-2 text-[13px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc"
                  >
                    {grantable.map((value) => (
                      <option key={value} value={value}>
                        {roleLabel(value)}
                      </option>
                    ))}
                  </select>
                  {errors.role ? (
                    <p className="text-[11px] text-bad">{errors.role}</p>
                  ) : null}
                </div>
              </div>

              <div className="space-y-1.5">
                <div className="label-mono">Teams</div>
                {teams.length === 0 ? (
                  <p className="text-[11px] text-mut">No teams yet.</p>
                ) : (
                  <div className="flex flex-wrap gap-2">
                    {teams.map((team) => (
                      <label
                        key={team.id}
                        className="inline-flex items-center gap-1.5 rounded-[3px] border border-line bg-panel px-2 py-1 text-[11.5px]"
                      >
                        <input
                          type="checkbox"
                          checked={selectedTeams.includes(team.id)}
                          onChange={(event) =>
                            toggleTeam(team.id, event.target.checked)
                          }
                        />
                        {team.name}
                      </label>
                    ))}
                  </div>
                )}
              </div>

              {formError ? (
                <p className="text-[12px] text-bad" role="alert">
                  {formError}
                </p>
              ) : null}

              <div className="flex flex-wrap gap-2">
                <Button
                  type="submit"
                  size="sm"
                  disabled={createMutation.isPending}
                >
                  {createMutation.isPending ? 'Creating...' : 'Create invite'}
                </Button>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  onClick={() => {
                    setShowForm(false)
                    setErrors({})
                    setFormError(null)
                  }}
                >
                  Cancel
                </Button>
              </div>
            </form>
          </CardContent>
        </Card>
      ) : null}

      {!canManage ? (
        <p className="text-[11px] text-mut">
          You can view pending invites but not create or revoke them.
        </p>
      ) : null}

      {pending ? <p className="text-[12px] text-mut">Loading invites...</p> : null}
      {error ? (
        <p className="text-[12px] text-bad" role="alert">
          {error instanceof Error ? error.message : 'Failed to load invites.'}
        </p>
      ) : null}
      {!pending && !error && invites.length === 0 ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            No pending invites.
          </CardContent>
        </Card>
      ) : null}

      {!isMobile && invites.length > 0 ? (
        <div className="overflow-x-auto rounded-[6px] border border-line bg-panel">
          <table className="w-full min-w-[560px] border-collapse text-left">
            <thead>
              <tr className="border-b border-line">
                {['Email', 'Role', 'Teams', 'Expires', ''].map((label) => (
                  <th
                    key={label}
                    className="px-3 py-2 font-mono text-[9.5px] font-medium tracking-[0.08em] text-mut uppercase"
                  >
                    {label}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {invites.map((invite) => (
                <tr
                  key={invite.id}
                  className="border-b border-line last:border-b-0"
                >
                  <td className="px-3 py-2 font-mono text-[11px] break-all">
                    {invite.email}
                  </td>
                  <td className="px-3 py-2">
                    <Badge variant="outline">{roleLabel(invite.role)}</Badge>
                  </td>
                  <td className="px-3 py-2">
                    <TeamTags names={invite.teams.map((team) => team.name)} />
                  </td>
                  <td className="px-3 py-2 font-mono text-[10.5px] text-mut">
                    {formatDateTime(invite.expires_at)}
                  </td>
                  <td className="px-3 py-2 text-right">
                    {canManage ? (
                      <div className="flex flex-col items-end gap-1">
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          disabled={pendingRevokeId === invite.id}
                          onClick={() => revokeMutation.mutate(invite)}
                        >
                          Revoke
                        </Button>
                        {rowErrors[invite.id] ? (
                          <p
                            className="max-w-[12rem] text-right text-[10.5px] text-bad"
                            role="alert"
                          >
                            {rowErrors[invite.id]}
                          </p>
                        ) : null}
                      </div>
                    ) : null}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : null}

      {isMobile && invites.length > 0 ? (
        <div className="space-y-2">
          {invites.map((invite) => (
            <Card key={invite.id}>
              <CardContent className="space-y-2 p-3">
                <div className="min-w-0 font-mono text-[11px] break-all">
                  {invite.email}
                </div>
                <div className="flex flex-wrap items-center gap-1.5">
                  <Badge variant="outline">{roleLabel(invite.role)}</Badge>
                  <TeamTags names={invite.teams.map((team) => team.name)} />
                </div>
                <div className="text-[10.5px] text-mut">
                  Expires {formatDateTime(invite.expires_at)}
                </div>
                {canManage ? (
                  <div className="flex flex-col gap-1">
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      className="self-start"
                      disabled={pendingRevokeId === invite.id}
                      onClick={() => revokeMutation.mutate(invite)}
                    >
                      Revoke
                    </Button>
                    {rowErrors[invite.id] ? (
                      <p className="text-[10.5px] text-bad" role="alert">
                        {rowErrors[invite.id]}
                      </p>
                    ) : null}
                  </div>
                ) : null}
              </CardContent>
            </Card>
          ))}
        </div>
      ) : null}

    </div>
  )
}
