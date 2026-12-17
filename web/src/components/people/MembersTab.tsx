import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
import {
  getMemberAccess,
  removeMember,
  updateMemberRole,
} from '../../api'
import { useAuth } from '../../auth'
import { useMediaQuery } from '../../hooks/useMediaQuery'
import { formatRelativeTime } from '../../lib/format'
import {
  canEditMemberRole,
  canRemoveMember,
  describeProjectAccess,
  isSelf,
  memberRoleErrorMessage,
  removeMemberErrorMessage,
  roleLabel,
  roleSelectOptions,
} from '../../lib/people'
import type { Member, OrgRole, Whoami } from '../../types'
import { ActivitySection } from '../ActivitySection'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import {
  ConfirmDialog,
  Drawer,
  TeamTags,
} from './peopleUi'

interface MembersTabProps {
  members: Member[]
  pending: boolean
  error: unknown
  whoami: Whoami | null | undefined
  callerRole: OrgRole | null
  canManage: boolean
}

function memberName(member: Member): string {
  return member.display_name || member.email
}

function selectClass(): string {
  return 'h-7 max-w-[9.5rem] rounded-[3px] border border-line bg-panel px-1.5 font-mono text-[10.5px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:cursor-not-allowed disabled:opacity-60'
}

export function MembersTab({
  members,
  pending,
  error,
  whoami,
  callerRole,
  canManage,
}: MembersTabProps) {
  const { apiKey } = useAuth()
  const isMobile = useMediaQuery('(max-width: 767px)')
  const queryClient = useQueryClient()
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [rowErrors, setRowErrors] = useState<Record<string, string>>({})
  const [confirmRemove, setConfirmRemove] = useState(false)
  const [removeError, setRemoveError] = useState<string | null>(null)

  const selected = members.find((member) => member.user === selectedId) ?? null

  const accessQuery = useQuery({
    queryKey: ['member-access', apiKey, selectedId],
    queryFn: () => getMemberAccess(apiKey ?? '', selectedId ?? ''),
    enabled: apiKey !== null && selectedId !== null,
  })

  const roleMutation = useMutation({
    mutationFn: (variables: { member: Member; role: OrgRole }) =>
      updateMemberRole(apiKey ?? '', variables.member.user, variables.role),
    onSuccess: (_result, variables) => {
      setRowErrors((current) => {
        const next = { ...current }
        delete next[variables.member.user]
        return next
      })
      void queryClient.invalidateQueries({ queryKey: ['members', apiKey] })
      void queryClient.invalidateQueries({
        queryKey: ['member-access', apiKey, variables.member.user],
      })
      void queryClient.invalidateQueries({ queryKey: ['whoami', apiKey] })
    },
    onError: (cause, variables) => {
      const message = memberRoleErrorMessage(cause, {
        callerRole,
        targetRole: variables.member.org_role,
        nextRole: variables.role,
        self: isSelf(whoami, variables.member.user),
      })
      setRowErrors((current) => ({
        ...current,
        [variables.member.user]: message,
      }))
    },
  })

  const removeMutation = useMutation({
    mutationFn: (member: Member) => removeMember(apiKey ?? '', member.user),
    onSuccess: () => {
      setConfirmRemove(false)
      setSelectedId(null)
      setRemoveError(null)
      void queryClient.invalidateQueries({ queryKey: ['members', apiKey] })
      void queryClient.invalidateQueries({ queryKey: ['teams', apiKey] })
      void queryClient.invalidateQueries({ queryKey: ['invites', apiKey] })
    },
    onError: (cause) => {
      setRemoveError(removeMemberErrorMessage(cause, selected?.org_role ?? null))
    },
  })

  const pendingRoleUserId = roleMutation.isPending
    ? roleMutation.variables?.member.user
    : null

  return (
    <div className="space-y-3">
      {pending ? <p className="text-[12px] text-mut">Loading members...</p> : null}
      {error ? (
        <p className="text-[12px] text-bad" role="alert">
          {error instanceof Error ? error.message : 'Failed to load members.'}
        </p>
      ) : null}
      {!pending && !error && members.length === 0 ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            No members yet.
          </CardContent>
        </Card>
      ) : null}

      {!isMobile && members.length > 0 ? (
        <div className="overflow-x-auto rounded-[6px] border border-line bg-panel">
          <table className="w-full min-w-[640px] border-collapse text-left">
            <thead>
              <tr className="border-b border-line">
                {['Person', 'Organisation role', 'Teams', 'Last active'].map(
                  (label) => (
                    <th
                      key={label}
                      className="px-3 py-2 font-mono text-[9.5px] font-medium tracking-[0.08em] text-mut uppercase"
                    >
                      {label}
                    </th>
                  ),
                )}
              </tr>
            </thead>
            <tbody>
              {members.map((member) => {
                const options = roleSelectOptions(callerRole, member.org_role)
                const editable =
                  canManage && canEditMemberRole(callerRole, member.org_role)
                const busy = pendingRoleUserId === member.user
                const rowError = rowErrors[member.user]
                return (
                  <tr
                    key={member.user}
                    onClick={() => setSelectedId(member.user)}
                    className="cursor-pointer border-b border-line last:border-b-0 hover:bg-panel2/60"
                  >
                    <td className="px-3 py-2 align-top">
                      <button
                        type="button"
                        onClick={(event) => {
                          event.stopPropagation()
                          setSelectedId(member.user)
                        }}
                        className="block max-w-[16rem] truncate text-left text-[12px] text-fg outline-none hover:underline focus-visible:ring-1 focus-visible:ring-acc"
                      >
                        {member.email}
                      </button>
                      <div className="mt-0.5 text-[10.5px] text-mut">
                        {member.display_name}
                        {isSelf(whoami, member.user) ? ' · you' : ''}
                      </div>
                    </td>
                    <td
                      className="px-3 py-2 align-top"
                      onClick={(event) => event.stopPropagation()}
                    >
                      <select
                        aria-label={`Organisation role for ${member.email}`}
                        value={member.org_role ?? ''}
                        disabled={!editable || busy}
                        onChange={(event) => {
                          const next = event.target.value as OrgRole
                          if (!next || next === member.org_role) return
                          roleMutation.mutate({ member, role: next })
                        }}
                        className={selectClass()}
                      >
                        {member.org_role === null ? (
                          <option value="">No org role</option>
                        ) : null}
                        {options.map((role) => (
                          <option key={role} value={role}>
                            {roleLabel(role)}
                          </option>
                        ))}
                      </select>
                      {!editable && canManage && member.org_role === 'owner' ? (
                        <div className="mt-1 text-[10px] text-mut">
                          Only an Owner can change an Owner
                        </div>
                      ) : null}
                      {rowError ? (
                        <p
                          className="mt-1 max-w-[15rem] text-[10.5px] text-bad"
                          role="alert"
                        >
                          {rowError}
                        </p>
                      ) : null}
                    </td>
                    <td className="px-3 py-2 align-top">
                      <TeamTags
                        names={member.teams.map((team) => team.name)}
                      />
                    </td>
                    <td className="px-3 py-2 align-top font-mono text-[10.5px] text-mut">
                      {member.last_active
                        ? formatRelativeTime(member.last_active)
                        : '—'}
                    </td>
                  </tr>
                )
              })}
            </tbody>
          </table>
        </div>
      ) : null}


      {isMobile && members.length > 0 ? (
        <div className="space-y-2">
          {members.map((member) => {
            const options = roleSelectOptions(callerRole, member.org_role)
            const editable =
              canManage && canEditMemberRole(callerRole, member.org_role)
            const busy = pendingRoleUserId === member.user
            const rowError = rowErrors[member.user]
            return (
              <Card key={member.user}>
                <CardContent className="space-y-2.5 p-3">
                  <div className="min-w-0">
                    <button
                      type="button"
                      onClick={() => setSelectedId(member.user)}
                      className="block max-w-full truncate text-left text-[12px] text-fg outline-none hover:underline focus-visible:ring-1 focus-visible:ring-acc"
                    >
                      {member.email}
                    </button>
                    <div className="mt-0.5 text-[10.5px] text-mut">
                      {member.display_name}
                      {isSelf(whoami, member.user) ? ' · you' : ''}
                    </div>
                  </div>
                  <div className="grid grid-cols-2 gap-2">
                    <div className="space-y-1">
                      <div className="label-mono">Organisation role</div>
                      <select
                        aria-label={`Organisation role for ${member.email}`}
                        value={member.org_role ?? ''}
                        disabled={!editable || busy}
                        onChange={(event) => {
                          const next = event.target.value as OrgRole
                          if (!next || next === member.org_role) return
                          roleMutation.mutate({ member, role: next })
                        }}
                        className={selectClass()}
                      >
                        {member.org_role === null ? (
                          <option value="">No org role</option>
                        ) : null}
                        {options.map((role) => (
                          <option key={role} value={role}>
                            {roleLabel(role)}
                          </option>
                        ))}
                      </select>
                    </div>
                    <div className="space-y-1">
                      <div className="label-mono">Last active</div>
                      <div className="font-mono text-[10.5px] text-mut">
                        {member.last_active
                          ? formatRelativeTime(member.last_active)
                          : '—'}
                      </div>
                    </div>
                  </div>
                  {!editable && canManage && member.org_role === 'owner' ? (
                    <div className="text-[10px] text-mut">
                      Only an Owner can change an Owner
                    </div>
                  ) : null}
                  {rowError ? (
                    <p className="text-[10.5px] text-bad" role="alert">
                      {rowError}
                    </p>
                  ) : null}
                  <div className="flex items-center gap-1.5">
                    <span className="label-mono">Teams</span>
                    <TeamTags names={member.teams.map((team) => team.name)} />
                  </div>
                </CardContent>
              </Card>
            )
          })}
        </div>
      ) : null}

      {selected ? (
        <Drawer
          title={memberName(selected)}
          onClose={() => {
            setSelectedId(null)
            setConfirmRemove(false)
            setRemoveError(null)
          }}
        >
          <div className="space-y-5">
            <div className="space-y-1">
              <div className="label-mono">Person</div>
              <div className="text-[13px] font-medium">
                {selected.display_name}
              </div>
              <div className="font-mono text-[11px] break-all text-mut">
                {selected.email}
              </div>
            </div>

            <div className="space-y-1.5">
              <div className="label-mono">Organisation role</div>
              <Badge variant="outline">{roleLabel(selected.org_role)}</Badge>
            </div>

            <div className="space-y-1.5">
              <div className="label-mono">Teams</div>
              <TeamTags names={selected.teams.map((team) => team.name)} />
            </div>

            <div className="space-y-1.5">
              <div className="label-mono">Projects</div>
              {accessQuery.isPending ? (
                <p className="text-[11px] text-mut">Loading access...</p>
              ) : null}
              {accessQuery.isError ? (
                <p className="text-[11px] text-bad" role="alert">
                  {accessQuery.error instanceof Error
                    ? accessQuery.error.message
                    : 'Failed to load access.'}
                </p>
              ) : null}
              {accessQuery.data ? (
                accessQuery.data.projects.length === 0 ? (
                  <p className="text-[11px] text-mut">No projects yet.</p>
                ) : (
                  <div className="divide-y divide-line border-y border-line">
                    {accessQuery.data.projects.map((project) => {
                      const display = describeProjectAccess(project)
                      return (
                        <div
                          key={project.project_id}
                          className="flex items-start justify-between gap-3 py-2"
                        >
                          <div className="min-w-0">
                            <div className="truncate text-[12px]">
                              {project.name}
                            </div>
                            <div className="font-mono text-[10px] text-mut">
                              {project.slug}
                            </div>
                          </div>
                          <div className="shrink-0 text-right">
                            <div className="font-mono text-[11px]">
                              {display.role}
                            </div>
                            <div className="text-[10px] text-mut">
                              {display.source}
                            </div>
                          </div>
                        </div>
                      )
                    })}
                  </div>
                )
              ) : null}
            </div>

            <ActivitySection
              target={{ kind: 'user', id: selected.user }}
              whoami={whoami}
            />

            {canManage ? (
              <div className="space-y-2 border-t border-line pt-4">
                {canRemoveMember(callerRole, selected.org_role) ? (
                  <>
                    <Button
                      type="button"
                      variant="destructive"
                      size="sm"
                      disabled={removeMutation.isPending}
                      onClick={() => {
                        setRemoveError(null)
                        setConfirmRemove(true)
                      }}
                    >
                      Remove from organisation
                    </Button>
                    {removeError && !confirmRemove ? (
                      <p className="text-[11px] text-bad" role="alert">
                        {removeError}
                      </p>
                    ) : null}
                  </>
                ) : (
                  <p className="text-[11px] text-mut">
                    Only an Owner can remove an Owner.
                  </p>
                )}
              </div>
            ) : null}
          </div>
        </Drawer>
      ) : null}

      {selected && confirmRemove ? (
        <ConfirmDialog
          title="Remove from organisation?"
          description={
            <p>
              Remove{' '}
              <span className="font-medium text-fg">
                {memberName(selected)}
              </span>{' '}
              ({selected.email}) from the organisation? Their keys and access
              will be revoked.
            </p>
          }
          confirmLabel="Remove"
          pendingLabel="Removing..."
          pending={removeMutation.isPending}
          error={removeError}
          onCancel={() => {
            setConfirmRemove(false)
            setRemoveError(null)
          }}
          onConfirm={() => {
            removeMutation.mutate(selected)
          }}
        />
      ) : null}
    </div>
  )
}
