import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import {
  addTeamMember,
  createTeam,
  deleteTeam,
  listRoleBindings,
  removeRoleBinding,
  removeTeamMember,
  renameTeam,
  setRoleBinding,
} from '../../api'
import { useAuth } from '../../auth'
import { useProjects } from '../../hooks/useProjects'
import {
  guardRailErrorMessage,
  grantableOrgRoles,
  isSelf,
  roleLabel,
} from '../../lib/people'
import type { Member, OrgRole, RoleBinding, Team, Whoami } from '../../types'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Input } from '../ui/input'
import { Label } from '../ui/label'
import { ConfirmDialog } from './peopleUi'

interface TeamsTabProps {
  teams: Team[]
  members: Member[]
  whoami: Whoami | null | undefined
  callerRole: OrgRole | null
  canManage: boolean
  pending: boolean
  error: unknown
}

function projectRolesFor(teamId: string, bindings: RoleBinding[]): RoleBinding[] {
  return bindings.filter(
    (binding) =>
      binding.subject.kind === 'team' &&
      binding.subject.id === teamId &&
      binding.scope.kind === 'project',
  )
}

export function TeamsTab({
  teams,
  members,
  whoami,
  callerRole,
  canManage,
  pending,
  error,
}: TeamsTabProps) {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const [newTeamOpen, setNewTeamOpen] = useState(false)
  const [newTeamName, setNewTeamName] = useState('')
  const [createError, setCreateError] = useState<string | null>(null)
  const [editingId, setEditingId] = useState<string | null>(null)
  const [editName, setEditName] = useState('')
  const [editError, setEditError] = useState<string | null>(null)
  const [deleteTarget, setDeleteTarget] = useState<Team | null>(null)
  const [deleteError, setDeleteError] = useState<string | null>(null)
  const [memberErrors, setMemberErrors] = useState<Record<string, string>>({})
  const [roleErrors, setRoleErrors] = useState<Record<string, string>>({})
  const [addMemberChoice, setAddMemberChoice] = useState<Record<string, string>>({})
  const [addProjectChoice, setAddProjectChoice] = useState<Record<string, string>>({})
  const [addRoleChoice, setAddRoleChoice] = useState<Record<string, OrgRole>>({})

  const roleGrantable = grantableOrgRoles(callerRole)

  const projectsQuery = useProjects()

  const bindingsQuery = useQuery({
    queryKey: ['role-bindings', apiKey],
    queryFn: () => listRoleBindings(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const projects = projectsQuery.data ?? []
  const singleProject = projects.length === 1 ? projects[0] : null
  const bindings = bindingsQuery.data ?? []
  const projectName = (id: string) =>
    projects.find((project) => project.id === id)?.name ?? id

  const invalidateTeamData = () => {
    void queryClient.invalidateQueries({ queryKey: ['teams', apiKey] })
    void queryClient.invalidateQueries({ queryKey: ['members', apiKey] })
    void queryClient.invalidateQueries({ queryKey: ['role-bindings', apiKey] })
    void queryClient.invalidateQueries({
      queryKey: ['member-access', apiKey],
    })
  }

  const createMutation = useMutation({
    mutationFn: (name: string) => createTeam(apiKey ?? '', name),
    onSuccess: () => {
      setNewTeamName('')
      setNewTeamOpen(false)
      setCreateError(null)
      void queryClient.invalidateQueries({ queryKey: ['teams', apiKey] })
    },
    onError: (cause) => {
      setCreateError(
        cause instanceof Error ? cause.message : 'Could not create the team.',
      )
    },
  })

  const renameMutation = useMutation({
    mutationFn: (variables: { teamId: string; name: string }) =>
      renameTeam(apiKey ?? '', variables.teamId, variables.name),
    onSuccess: () => {
      setEditingId(null)
      setEditName('')
      setEditError(null)
      void queryClient.invalidateQueries({ queryKey: ['teams', apiKey] })
      void queryClient.invalidateQueries({ queryKey: ['members', apiKey] })
      void queryClient.invalidateQueries({ queryKey: ['invites', apiKey] })
    },
    onError: (cause, variables) => {
      setEditError(
        guardRailErrorMessage(
          cause,
          `Could not rename team ${variables.name}.`,
        ),
      )
    },
  })

  const deleteMutation = useMutation({
    mutationFn: (teamId: string) => deleteTeam(apiKey ?? '', teamId),
    onSuccess: () => {
      setDeleteTarget(null)
      setDeleteError(null)
      invalidateTeamData()
    },
    onError: (cause) => {
      setDeleteError(
        guardRailErrorMessage(cause, 'Could not delete this team.'),
      )
    },
  })

  const addMemberMutation = useMutation({
    mutationFn: (variables: { teamId: string; userId: string }) =>
      addTeamMember(apiKey ?? '', variables.teamId, variables.userId),
    onSuccess: (_result, variables) => {
      setAddMemberChoice((current) => ({ ...current, [variables.teamId]: '' }))
      setMemberErrors((current) => {
        const next = { ...current }
        delete next[variables.teamId]
        return next
      })
      invalidateTeamData()
    },
    onError: (cause, variables) => {
      const self = isSelf(whoami, variables.userId)
      setMemberErrors((current) => ({
        ...current,
        [variables.teamId]: guardRailErrorMessage(
          cause,
          self
            ? 'You cannot raise your own role.'
            : 'You cannot add this person to the team.',
        ),
      }))
    },
  })

  const removeMemberMutation = useMutation({
    mutationFn: (variables: { teamId: string; userId: string }) =>
      removeTeamMember(apiKey ?? '', variables.teamId, variables.userId),
    onSuccess: (_result, variables) => {
      setMemberErrors((current) => {
        const next = { ...current }
        delete next[variables.teamId]
        return next
      })
      invalidateTeamData()
    },
    onError: (cause, variables) => {
      setMemberErrors((current) => ({
        ...current,
        [variables.teamId]: guardRailErrorMessage(
          cause,
          'Could not remove this person from the team.',
        ),
      }))
    },
  })

  const setBindingMutation = useMutation({
    mutationFn: (variables: {
      team: Team
      projectId: string
      role: OrgRole
    }) =>
      setRoleBinding(apiKey ?? '', {
        subject: { kind: 'team', id: variables.team.id },
        scope: { kind: 'project', id: variables.projectId },
        role: variables.role,
      }),
    onSuccess: (_result, variables) => {
      setAddProjectChoice((current) => ({
        ...current,
        [variables.team.id]: '',
      }))
      setRoleErrors((current) => {
        const next = { ...current }
        delete next[variables.team.id]
        return next
      })
      invalidateTeamData()
    },
    onError: (cause, variables) => {
      const affectsSelf =
        whoami?.principal.kind === 'user' &&
        variables.team.members.includes(whoami.principal.id)
      const fallback =
        variables.role === 'owner' && callerRole !== 'owner'
          ? 'Only an Owner can grant the Owner role.'
          : affectsSelf
            ? 'You cannot raise your own role.'
            : singleProject
              ? 'Could not set this role.'
              : 'Could not set this project role.'
      setRoleErrors((current) => ({
        ...current,
        [variables.team.id]: guardRailErrorMessage(cause, fallback),
      }))
    },
  })

  const removeBindingMutation = useMutation({
    mutationFn: (variables: { teamId: string; binding: RoleBinding }) => {
      const projectId =
        variables.binding.scope.kind === 'project'
          ? variables.binding.scope.id
          : ''
      return removeRoleBinding(apiKey ?? '', {
        subject: { kind: 'team', id: variables.teamId },
        scope: { kind: 'project', id: projectId },
        role: variables.binding.role,
      })
    },
    onSuccess: (_result, variables) => {
      setRoleErrors((current) => {
        const next = { ...current }
        delete next[variables.teamId]
        return next
      })
      invalidateTeamData()
    },
    onError: (cause, variables) => {
      setRoleErrors((current) => ({
        ...current,
        [variables.teamId]: guardRailErrorMessage(
          cause,
          singleProject
            ? 'Could not remove this role.'
            : 'Could not remove this project role.',
        ),
      }))
    },
  })

  function handleCreate(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const name = newTeamName.trim()
    if (name === '') {
      setCreateError('Enter a team name.')
      return
    }
    createMutation.mutate(name)
  }

  function handleRename(event: FormEvent<HTMLFormElement>, team: Team) {
    event.preventDefault()
    const name = editName.trim()
    if (name === '') {
      setEditError('Enter a team name.')
      return
    }
    renameMutation.mutate({ teamId: team.id, name })
  }

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <p className="text-[12px] text-mut">
          {singleProject
            ? 'Group people so a role can be granted to a whole team.'
            : 'Group people so project roles can be granted to a whole team.'}
        </p>
        {canManage && !newTeamOpen ? (
          <Button
            type="button"
            size="sm"
            onClick={() => {
              setNewTeamOpen(true)
              setCreateError(null)
            }}
          >
            New team
          </Button>
        ) : null}
      </div>

      {newTeamOpen ? (
        <Card>
          <CardContent className="p-4">
            <form onSubmit={handleCreate} className="space-y-3">
              <div className="space-y-1.5">
                <Label htmlFor="new-team-name">Team name</Label>
                <Input
                  id="new-team-name"
                  value={newTeamName}
                  onChange={(event) => setNewTeamName(event.target.value)}
                  placeholder="platform"
                  autoFocus
                />
              </div>
              {createError ? (
                <p className="text-[11px] text-bad" role="alert">
                  {createError}
                </p>
              ) : null}
              <div className="flex gap-2">
                <Button
                  type="submit"
                  size="sm"
                  disabled={createMutation.isPending}
                >
                  {createMutation.isPending ? 'Creating...' : 'Create team'}
                </Button>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  onClick={() => {
                    setNewTeamOpen(false)
                    setNewTeamName('')
                    setCreateError(null)
                  }}
                >
                  Cancel
                </Button>
              </div>
            </form>
          </CardContent>
        </Card>
      ) : null}

      {pending ? <p className="text-[12px] text-mut">Loading teams...</p> : null}
      {error ? (
        <p className="text-[12px] text-bad" role="alert">
          {error instanceof Error ? error.message : 'Failed to load teams.'}
        </p>
      ) : null}
      {!pending && !error && teams.length === 0 ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            No teams yet.
          </CardContent>
        </Card>
      ) : null}

      {teams.map((team) => {
        const teamMembers = team.members
          .map((userId) => members.find((member) => member.user === userId))
          .filter((member): member is Member => member !== undefined)
        const candidates = members.filter(
          (member) => !team.members.includes(member.user),
        )
        const teamBindings = projectRolesFor(team.id, bindings)
        const memberChoice = addMemberChoice[team.id] ?? ''
        const projectChoice = addProjectChoice[team.id] ?? ''
        const roleChoice =
          addRoleChoice[team.id] ??
          (roleGrantable.includes('member') ? 'member' : roleGrantable[0] ?? 'member')
        const addingMember =
          addMemberMutation.isPending &&
          addMemberMutation.variables?.teamId === team.id
        const removingMember =
          removeMemberMutation.isPending &&
          removeMemberMutation.variables?.teamId === team.id
        const editing = editingId === team.id
        return (
          <Card
            key={team.id}
            role="group"
            aria-label={`Team ${team.name}`}
          >
            <CardContent className="space-y-4 p-4">
              <div className="flex flex-wrap items-start justify-between gap-2">
                <div className="min-w-0">
                  <h2 className="text-[13px] font-medium tracking-[-0.02em]">
                    {team.name}
                  </h2>
                  <p className="mt-0.5 text-[11px] text-mut">
                    {team.members.length}{' '}
                    {team.members.length === 1 ? 'member' : 'members'}
                  </p>
                </div>
                {canManage && !editing ? (
                  <div className="flex flex-wrap gap-1.5">
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => {
                        setEditingId(team.id)
                        setEditName(team.name)
                        setEditError(null)
                      }}
                    >
                      Rename
                    </Button>
                    <Button
                      type="button"
                      variant="destructive"
                      size="sm"
                      onClick={() => {
                        setDeleteError(null)
                        setDeleteTarget(team)
                      }}
                    >
                      Delete
                    </Button>
                  </div>
                ) : null}
              </div>

              {editing ? (
                <form
                  onSubmit={(event) => handleRename(event, team)}
                  className="space-y-2 rounded-[4px] border border-line bg-bg p-3"
                >
                  <div className="space-y-1.5">
                    <Label htmlFor={`rename-team-${team.id}`}>Rename team</Label>
                    <Input
                      id={`rename-team-${team.id}`}
                      value={editName}
                      onChange={(event) => setEditName(event.target.value)}
                      autoFocus
                    />
                  </div>
                  {editError ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {editError}
                    </p>
                  ) : null}
                  <div className="flex gap-2">
                    <Button
                      type="submit"
                      size="sm"
                      disabled={renameMutation.isPending}
                    >
                      {renameMutation.isPending ? 'Saving...' : 'Save name'}
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      onClick={() => {
                        setEditingId(null)
                        setEditError(null)
                      }}
                    >
                      Cancel
                    </Button>
                  </div>
                </form>
              ) : null}

              <div className="grid gap-4 md:grid-cols-2">
                <div className="min-w-0 space-y-2">
                  <div className="label-mono">Members</div>
                  {teamMembers.length === 0 ? (
                    <p className="text-[11px] text-mut">No people in this team.</p>
                  ) : (
                    <ul className="space-y-1">
                      {teamMembers.map((member) => (
                        <li
                          key={member.user}
                          className="flex items-center justify-between gap-2 rounded-[3px] bg-panel2 px-2 py-1"
                        >
                          <span className="min-w-0 truncate text-[11.5px]">
                            {member.email}
                          </span>
                          {canManage ? (
                            <Button
                              type="button"
                              variant="ghost"
                              size="sm"
                              className="h-6 px-1.5 text-[10px]"
                              aria-label={`Remove ${member.email} from ${team.name}`}
                              disabled={removingMember}
                              onClick={() =>
                                removeMemberMutation.mutate({
                                  teamId: team.id,
                                  userId: member.user,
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
                  {canManage ? (
                    <div className="space-y-1.5">
                      <div className="flex flex-col gap-1.5 sm:flex-row sm:flex-wrap">
                        <select
                          aria-label={`Add member to ${team.name}`}
                          value={memberChoice}
                          disabled={candidates.length === 0 || addingMember}
                          onChange={(event) =>
                            setAddMemberChoice((current) => ({
                              ...current,
                              [team.id]: event.target.value,
                            }))
                          }
                          className="h-7 w-full min-w-0 rounded-[3px] border border-line bg-panel px-1.5 font-mono text-[10.5px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:opacity-50 sm:flex-1"
                        >
                          <option value="">
                            {candidates.length === 0
                              ? 'Everyone is in this team'
                              : 'Choose a person'}
                          </option>
                          {candidates.map((member) => (
                            <option key={member.user} value={member.user}>
                              {member.email}
                            </option>
                          ))}
                        </select>
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          className="w-full sm:w-auto"
                          disabled={memberChoice === '' || addingMember}
                          onClick={() =>
                            addMemberMutation.mutate({
                              teamId: team.id,
                              userId: memberChoice,
                            })
                          }
                        >
                          Add member
                        </Button>
                      </div>
                      {memberErrors[team.id] ? (
                        <p className="text-[11px] text-bad" role="alert">
                          {memberErrors[team.id]}
                        </p>
                      ) : null}
                    </div>
                  ) : null}
                </div>

                <div className="min-w-0 space-y-2">
                  <div className="label-mono">
                    {singleProject ? 'Role' : 'Project roles'}
                  </div>
                  {bindingsQuery.isPending ? (
                    <p className="text-[11px] text-mut">
                      {singleProject
                        ? 'Loading role...'
                        : 'Loading project roles...'}
                    </p>
                  ) : null}
                  {bindingsQuery.isError ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {bindingsQuery.error instanceof Error
                        ? bindingsQuery.error.message
                        : singleProject
                          ? 'Failed to load role.'
                          : 'Failed to load project roles.'}
                    </p>
                  ) : null}
                  {teamBindings.length === 0 &&
                  bindingsQuery.isSuccess ? (
                    <p className="text-[11px] text-mut">
                      {singleProject
                        ? 'No role for this team.'
                        : 'No project roles for this team.'}
                    </p>
                  ) : null}
                  {teamBindings.length > 0 ? (
                    <ul className="space-y-1">
                      {teamBindings.map((binding) => {
                        const projectId =
                          binding.scope.kind === 'project'
                            ? binding.scope.id
                            : ''
                        const name = projectName(projectId)
                        return (
                          <li
                            key={binding.id}
                            className="flex items-center justify-between gap-2 rounded-[3px] bg-panel2 px-2 py-1"
                          >
                            <span className="flex min-w-0 items-center gap-1.5">
                              <span className="truncate text-[11.5px]">
                                {name}
                              </span>
                              <Badge variant="outline">
                                {roleLabel(binding.role)}
                              </Badge>
                            </span>
                            {canManage ? (
                              <Button
                                type="button"
                                variant="ghost"
                                size="sm"
                                className="h-6 px-1.5 text-[10px]"
                                aria-label={`Remove ${roleLabel(binding.role)} on ${name} from ${team.name}`}
                                disabled={
                                  removeBindingMutation.isPending &&
                                  removeBindingMutation.variables?.teamId ===
                                    team.id
                                }
                                onClick={() =>
                                  removeBindingMutation.mutate({
                                    teamId: team.id,
                                    binding,
                                  })
                                }
                              >
                                Remove
                              </Button>
                            ) : null}
                          </li>
                        )
                      })}
                    </ul>
                  ) : null}
                  {canManage ? (
                    <div className="space-y-1.5">
                      <div className="flex flex-col gap-1.5 sm:flex-row sm:flex-wrap">
                        {singleProject ? null : (
                          <select
                            aria-label={`Project for ${team.name}`}
                            value={projectChoice}
                            disabled={
                              projects.length === 0 ||
                              roleGrantable.length === 0 ||
                              setBindingMutation.isPending
                            }
                            onChange={(event) =>
                              setAddProjectChoice((current) => ({
                                ...current,
                                [team.id]: event.target.value,
                              }))
                            }
                            className="h-7 w-full min-w-0 rounded-[3px] border border-line bg-panel px-1.5 font-mono text-[10.5px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:opacity-50 sm:flex-1"
                          >
                            <option value="">
                              {projects.length === 0
                                ? 'No projects'
                                : 'Choose a project'}
                            </option>
                            {projects.map((project) => (
                              <option key={project.id} value={project.id}>
                                {project.name || project.slug}
                              </option>
                            ))}
                          </select>
                        )}
                        <select
                          aria-label={`Role for ${team.name}`}
                          value={roleChoice}
                          disabled={
                            roleGrantable.length === 0 ||
                            setBindingMutation.isPending
                          }
                          onChange={(event) =>
                            setAddRoleChoice((current) => ({
                              ...current,
                              [team.id]: event.target.value as OrgRole,
                            }))
                          }
                          className="h-7 w-full rounded-[3px] border border-line bg-panel px-1.5 font-mono text-[10.5px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:opacity-50 sm:w-auto"
                        >
                          {roleGrantable.map((role) => (
                            <option key={role} value={role}>
                              {roleLabel(role)}
                            </option>
                          ))}
                        </select>
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          className="w-full sm:w-auto"
                          disabled={
                            (!singleProject && projectChoice === '') ||
                            roleGrantable.length === 0 ||
                            setBindingMutation.isPending
                          }
                          onClick={() =>
                            setBindingMutation.mutate({
                              team,
                              projectId: singleProject
                                ? singleProject.id
                                : projectChoice,
                              role: roleChoice,
                            })
                          }
                        >
                          {singleProject ? 'Add role' : 'Add project role'}
                        </Button>
                      </div>
                      {roleErrors[team.id] ? (
                        <p className="text-[11px] text-bad" role="alert">
                          {roleErrors[team.id]}
                        </p>
                      ) : null}
                    </div>
                  ) : null}
                </div>
              </div>
            </CardContent>
          </Card>
        )
      })}

      {!canManage ? (
        <p className="text-[11px] text-mut">
          You can view teams but not change them. Ask an Owner or Admin for
          access.
        </p>
      ) : null}

      {deleteTarget ? (
        <ConfirmDialog
          title="Delete team?"
          description={
            <p>
              Delete{' '}
              <span className="font-medium text-fg">{deleteTarget.name}</span>?
              People in the team keep their other access.
            </p>
          }
          confirmLabel="Delete team"
          pendingLabel="Deleting..."
          pending={deleteMutation.isPending}
          error={deleteError}
          onCancel={() => {
            setDeleteTarget(null)
            setDeleteError(null)
          }}
          onConfirm={() => deleteMutation.mutate(deleteTarget.id)}
        />
      ) : null}
    </div>
  )
}
