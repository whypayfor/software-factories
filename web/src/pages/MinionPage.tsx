import { useQuery } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import { getMinion, listMembers, listTeams } from '../api'
import { useAuth } from '../auth'
import { ActivitySection } from '../components/ActivitySection'
import { MinionAccessSection } from '../components/minions/MinionAccessSection'
import { MinionComputersSection } from '../components/minions/MinionComputersSection'
import { MinionDangerSection } from '../components/minions/MinionDangerSection'
import { MinionEditorsSection } from '../components/minions/MinionEditorsSection'
import { MinionGeneralSection } from '../components/minions/MinionGeneralSection'
import { MinionSecretsSection } from '../components/minions/MinionSecretsSection'
import { Badge } from '../components/ui/badge'
import { Card, CardContent } from '../components/ui/card'
import { useWhoami } from '../hooks/useWhoami'
import { SETTINGS_PERMISSIONS, hasPermission } from '../lib/settings'

export function MinionPage() {
  const params = useParams({ strict: false }) as {
    slug?: string
    minionId?: string
  }
  const slug = params.slug ?? ''
  const minionId = params.minionId ?? ''
  const { apiKey } = useAuth()
  const whoamiQuery = useWhoami()
  const canViewMembers = hasPermission(
    whoamiQuery.data,
    SETTINGS_PERMISSIONS.membersView,
  )

  const minionQuery = useQuery({
    queryKey: ['minion', apiKey, minionId],
    queryFn: () => getMinion(apiKey ?? '', minionId),
    enabled: apiKey !== null && minionId !== '',
  })

  const minion = minionQuery.data
  const canListSubjects = Boolean(minion?.can_edit) && canViewMembers

  const membersQuery = useQuery({
    queryKey: ['members', apiKey],
    queryFn: () => listMembers(apiKey ?? ''),
    enabled: apiKey !== null && canListSubjects,
  })

  const teamsQuery = useQuery({
    queryKey: ['teams', apiKey],
    queryFn: () => listTeams(apiKey ?? ''),
    enabled: apiKey !== null && canListSubjects,
  })

  const backLink = (
    <Link
      to="/p/$slug/settings/minions"
      params={{ slug }}
      className="inline-block text-[11px] text-mut underline-offset-2 hover:text-fg hover:underline"
    >
      ← Minions
    </Link>
  )

  if (minionQuery.isPending) {
    return (
      <div className="space-y-3">
        {backLink}
        <p className="text-[12px] text-mut">Loading minion...</p>
      </div>
    )
  }

  if (minionQuery.isError || !minion) {
    return (
      <div className="space-y-3">
        {backLink}
        <Card>
          <CardContent className="p-4 text-[12px] text-bad" role="alert">
            {minionQuery.error instanceof Error
              ? minionQuery.error.message
              : 'Failed to load the minion.'}
          </CardContent>
        </Card>
      </div>
    )
  }

  const members = membersQuery.data ?? []
  const teams = teamsQuery.data ?? []

  return (
    <div className="space-y-5">
      <div className="space-y-2">
        {backLink}
        <div className="flex flex-wrap items-center gap-2">
          <div className="min-w-0">
            <div className="label-mono">Identity</div>
            <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em] break-words">
              {minion.name}
            </h1>
          </div>
          {minion.is_default ? <Badge>Default</Badge> : null}
          {minion.locked ? (
            <Badge variant="warning" aria-label="Locked">
              locked
            </Badge>
          ) : null}
        </div>
        {minion.description ? (
          <p className="max-w-3xl text-[12px] text-mut">
            {minion.description}
          </p>
        ) : null}
      </div>

      {!minion.can_edit ? (
        <p
          role="status"
          className="rounded-[4px] border border-line bg-panel px-3 py-2 text-[12px] text-mut"
        >
          You can use this minion but not change it.
        </p>
      ) : null}

      <MinionGeneralSection key={`general-${minion.id}`} minion={minion} />
      <MinionAccessSection
        minion={minion}
        members={members}
        teams={teams}
        canViewMembers={canViewMembers}
      />
      <MinionComputersSection key={`computers-${minion.id}`} minion={minion} />
      <MinionSecretsSection minion={minion} />
      <MinionEditorsSection
        minion={minion}
        members={members}
        canViewMembers={canViewMembers}
      />
      <ActivitySection
        target={{ kind: 'minion', id: minion.id, canEdit: minion.can_edit }}
        whoami={whoamiQuery.data}
      />
      <MinionDangerSection slug={slug} minion={minion} />
    </div>
  )
}
