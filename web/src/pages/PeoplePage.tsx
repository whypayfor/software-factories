import { useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import {
  listInvites,
  listMembers,
  listServiceAccounts,
  listTeams,
} from '../api'
import { useAuth } from '../auth'
import { InvitesTab } from '../components/people/InvitesTab'
import { MembersTab } from '../components/people/MembersTab'
import { ServiceAccountsTab } from '../components/people/ServiceAccountsTab'
import { TeamsTab } from '../components/people/TeamsTab'
import { Button } from '../components/ui/button'
import { Tabs, type TabItem } from '../components/ui/tabs'
import { useWhoami } from '../hooks/useWhoami'
import {
  callerOrgRole,
  canManageApiKeysAll,
  canManageMembers,
  canManageServiceAccounts,
} from '../lib/people'

type PeopleTab = 'members' | 'teams' | 'invites' | 'service-accounts'

export function PeoplePage() {
  const { apiKey } = useAuth()
  const whoamiQuery = useWhoami()
  const whoami = whoamiQuery.data
  const [tab, setTab] = useState<PeopleTab>('members')
  const [openInviteToken, setOpenInviteToken] = useState(0)
  const canManage = canManageMembers(whoami)
  const canServiceAccounts = canManageServiceAccounts(whoami)
  const canManageKeys = canManageApiKeysAll(whoami)

  const membersQuery = useQuery({
    queryKey: ['members', apiKey],
    queryFn: () => listMembers(apiKey ?? ''),
    enabled: apiKey !== null,
    refetchInterval: 4000,
  })
  const teamsQuery = useQuery({
    queryKey: ['teams', apiKey],
    queryFn: () => listTeams(apiKey ?? ''),
    enabled: apiKey !== null,
    refetchInterval: 4000,
  })
  const invitesQuery = useQuery({
    queryKey: ['invites', apiKey],
    queryFn: () => listInvites(apiKey ?? ''),
    enabled: apiKey !== null,
    refetchInterval: 4000,
  })
  const serviceAccountsQuery = useQuery({
    queryKey: ['service-accounts', apiKey],
    queryFn: () => listServiceAccounts(apiKey ?? ''),
    enabled: apiKey !== null && canServiceAccounts,
  })

  const members = membersQuery.data ?? []
  const teams = teamsQuery.data ?? []
  const invites = invitesQuery.data ?? []
  const accounts = serviceAccountsQuery.data ?? []
  const callerRole = callerOrgRole(members, whoami)

  function changeTab(next: PeopleTab) {
    setTab(next)
    void membersQuery.refetch()
    void teamsQuery.refetch()
    void invitesQuery.refetch()
    if (canServiceAccounts) void serviceAccountsQuery.refetch()
  }

  const items: TabItem<PeopleTab>[] = [
    {
      value: 'members',
      label: 'Members',
      count: membersQuery.data?.length,
      quietCount: true,
    },
    {
      value: 'teams',
      label: 'Teams',
      count: teamsQuery.data?.length,
      quietCount: true,
    },
    {
      value: 'invites',
      label: 'Invites',
      count: invitesQuery.data?.length,
      quietCount: true,
    },
    {
      value: 'service-accounts',
      label: 'Service accounts',
      count: serviceAccountsQuery.data?.length,
      quietCount: true,
    },
  ]

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          <div className="label-mono">Organisation</div>
          <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
            People
          </h1>
        </div>
        {canManage ? (
          <Button
            type="button"
            size="sm"
            onClick={() => {
              setTab('invites')
              setOpenInviteToken((value) => value + 1)
            }}
          >
            Invite
          </Button>
        ) : null}
      </div>

      <Tabs
        items={items}
        value={tab}
        onChange={changeTab}
        ariaLabel="People sections"
      />

      {tab === 'members' ? (
        <MembersTab
          members={members}
          pending={membersQuery.isPending}
          error={membersQuery.error}
          whoami={whoami}
          callerRole={callerRole}
          canManage={canManage}
        />
      ) : null}
      {tab === 'teams' ? (
        <TeamsTab
          teams={teams}
          members={members}
          whoami={whoami}
          callerRole={callerRole}
          canManage={canManage}
          pending={teamsQuery.isPending || membersQuery.isPending}
          error={teamsQuery.error ?? membersQuery.error}
        />
      ) : null}
      {tab === 'invites' ? (
        <InvitesTab
          key={openInviteToken}
          invites={invites}
          teams={teams}
          callerRole={callerRole}
          canManage={canManage}
          pending={invitesQuery.isPending || teamsQuery.isPending}
          error={invitesQuery.error ?? teamsQuery.error}
          openFormToken={openInviteToken}
        />
      ) : null}
      {tab === 'service-accounts' ? (
        <ServiceAccountsTab
          accounts={accounts}
          pending={serviceAccountsQuery.isPending}
          error={serviceAccountsQuery.error}
          canManage={canServiceAccounts}
          canManageKeys={canManageKeys}
        />
      ) : null}
    </div>
  )
}
