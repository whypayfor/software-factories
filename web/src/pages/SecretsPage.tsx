import { useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import { listSecrets } from '../api'
import { useAuth } from '../auth'
import { SecretManager } from '../components/secrets/SecretManager'
import { Badge } from '../components/ui/badge'
import { Card, CardContent } from '../components/ui/card'
import { Tabs, type TabItem } from '../components/ui/tabs'
import { useWhoami } from '../hooks/useWhoami'
import {
  SETTINGS_PERMISSIONS,
  hasPermission,
} from '../lib/settings'
import { overriddenOrgSecretIds } from '../lib/secrets'

type SecretScope = 'personal' | 'org'

export function SecretsPage() {
  const { apiKey } = useAuth()
  const whoamiQuery = useWhoami()
  const canManageOrg = hasPermission(
    whoamiQuery.data,
    SETTINGS_PERMISSIONS.secretsManage,
  )
  const [scope, setScope] = useState<SecretScope>('personal')

  const personalQuery = useQuery({
    queryKey: ['secrets', apiKey, 'me'],
    queryFn: () => listSecrets(apiKey ?? '', 'me'),
    enabled: apiKey !== null,
  })

  const orgQuery = useQuery({
    queryKey: ['secrets', apiKey, 'org'],
    queryFn: () => listSecrets(apiKey ?? '', 'org'),
    enabled: apiKey !== null && canManageOrg,
  })

  const personalSecrets = personalQuery.data ?? []
  const orgSecrets = orgQuery.data ?? []
  const overriddenOrgIds = overriddenOrgSecretIds(orgSecrets, personalSecrets)
  const activeScope: SecretScope = scope === 'org' && canManageOrg ? 'org' : 'personal'
  const activeSecrets = activeScope === 'org' ? orgSecrets : personalSecrets
  const activeQuery = activeScope === 'org' ? orgQuery : personalQuery

  const items: TabItem<SecretScope>[] = [
    {
      value: 'personal',
      label: 'Personal',
      count: personalQuery.data?.length,
      quietCount: true,
    },
  ]
  if (canManageOrg) {
    items.push({
      value: 'org',
      label: 'Organisation',
      count: orgQuery.data?.length,
      quietCount: true,
    })
  }

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Organisation</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Secrets
        </h1>
        <p className="mt-1 max-w-3xl text-[12px] text-mut">
          Secrets never enter a computer. They are added by the node to
          requests for the hosts listed. A host that echoes request headers
          back would reveal the secret, so bind secrets only to hosts you
          trust.
        </p>
      </div>

      <Card>
        <CardContent className="space-y-2 p-3">
          <div className="label-mono">How it works</div>
          <p className="text-[12px] text-mut">
            Values are write-only: once saved they cannot be viewed again.
            Personal secrets apply only to you; organisation secrets apply to
            everyone in the organisation until overridden by a personal secret
            of the same name.
          </p>
        </CardContent>
      </Card>

      <div className="space-y-3">
        <Tabs
          items={items}
          value={activeScope}
          onChange={setScope}
          ariaLabel="Secret scopes"
        />
        <SecretManager
          key={activeScope}
          owner={activeScope === 'org' ? 'org' : 'me'}
          secrets={activeSecrets}
          pending={activeQuery.isPending}
          error={activeQuery.error}
          canManage
          description={
            activeScope === 'personal'
              ? 'Only you can see and use these secrets.'
              : 'Shared by everyone in this organisation unless they override the name personally.'
          }
          emptyText={
            activeScope === 'personal'
              ? 'No personal secrets yet.'
              : 'No organisation secrets yet.'
          }
          scopeLabel={
            activeScope === 'org' ? 'Organisation secret' : 'Personal secret'
          }
          badgeFor={(secret) =>
            activeScope === 'org' && overriddenOrgIds.has(secret.id) ? (
              <Badge variant="warning">
                overridden by your personal secret
              </Badge>
            ) : null
          }
        />
      </div>
    </div>
  )
}
