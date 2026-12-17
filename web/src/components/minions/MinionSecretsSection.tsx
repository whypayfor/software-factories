import { useQuery } from '@tanstack/react-query'
import { listSecrets } from '../../api'
import { useAuth } from '../../auth'
import { useWhoami } from '../../hooks/useWhoami'
import {
  SETTINGS_PERMISSIONS,
  hasPermission,
} from '../../lib/settings'
import type { MinionRecord, SecretOwner } from '../../types'
import { SecretManager } from '../secrets/SecretManager'
import { Badge } from '../ui/badge'
import { Card, CardContent } from '../ui/card'

export function MinionSecretsSection({ minion }: { minion: MinionRecord }) {
  const { apiKey } = useAuth()
  const whoamiQuery = useWhoami()
  const canManageSecrets = hasPermission(
    whoamiQuery.data,
    SETTINGS_PERMISSIONS.secretsManage,
  )
  const owner = `service_account:${minion.service_account_id}` as SecretOwner

  const minionSecretsQuery = useQuery({
    queryKey: ['secrets', apiKey, 'service_account', minion.service_account_id],
    queryFn: () => listSecrets(apiKey ?? '', owner),
    enabled: apiKey !== null && canManageSecrets,
  })

  const orgSecretsQuery = useQuery({
    queryKey: ['secrets', apiKey, 'org'],
    queryFn: () => listSecrets(apiKey ?? '', 'org'),
    enabled: apiKey !== null && canManageSecrets,
  })

  const minionSecrets = minionSecretsQuery.data ?? []
  const orgSecrets = orgSecretsQuery.data ?? []
  const minionNames = new Set(minionSecrets.map((secret) => secret.name))
  const orgNames = new Set(orgSecrets.map((secret) => secret.name))
  const overriddenOrgSecrets = orgSecrets.filter((secret) =>
    minionNames.has(secret.name),
  )

  const permissionMessage = !canManageSecrets
    ? 'Managing minion secrets requires secrets.manage.'
    : 'You can use this minion but not change its secrets.'

  return (
    <div className="space-y-3">
      <div>
        <h2 className="text-[14px] font-medium tracking-[-0.03em]">Secrets</h2>
        <p className="mt-0.5 text-[11px] text-mut">
          Secrets used by work that runs as this minion. A minion secret
          overrides an organisation secret with the same name.
        </p>
      </div>
      <SecretManager
        owner={owner}
        secrets={minionSecrets}
        pending={minionSecretsQuery.isPending}
        error={minionSecretsQuery.error}
        canManage={minion.can_edit && canManageSecrets}
        description="Secrets are added by the node to requests for their hosts."
        emptyText="No secrets for this minion yet."
        scopeLabel="Minion secret"
        permissionMessage={permissionMessage}
        badgeFor={(secret) =>
          orgNames.has(secret.name) ? (
            <Badge variant="warning">overrides organisation secret</Badge>
          ) : null
        }
      />
      {overriddenOrgSecrets.length > 0 ? (
        <Card>
          <CardContent className="space-y-2 p-3">
            <div className="label-mono">Organisation secrets overridden</div>
            <ul className="space-y-1">
              {overriddenOrgSecrets.map((secret) => (
                <li
                  key={secret.id}
                  className="flex flex-wrap items-center justify-between gap-2"
                >
                  <span className="font-mono text-[11px] break-all">
                    {secret.name}
                  </span>
                  <Badge variant="warning">
                    overridden by this minion's secret
                  </Badge>
                </li>
              ))}
            </ul>
          </CardContent>
        </Card>
      ) : null}
    </div>
  )
}
