import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useParams } from '@tanstack/react-router'
import { useState } from 'react'
import {
  getMemorySettings,
  setOrganisationMemoriesEnabled,
} from '../api'
import { useAuth } from '../auth'
import { OrganisationDigestCard } from '../components/memories/DigestCard'
import { MemoriesManager } from '../components/memories/MemoriesManager'
import { MemoryDisabledCard } from '../components/memories/MemoryDataCard'
import { Card, CardContent } from '../components/ui/card'
import { useWhoami } from '../hooks/useWhoami'
import {
  memoryDisabledMessage,
  memoryErrorMessage,
  memorySettingsQueryKey,
} from '../lib/memories'
import {
  SETTINGS_PERMISSIONS,
  hasPermission,
} from '../lib/settings'
import type { MemorySettings } from '../types'

export function OrganisationMemoriesPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey, orgName } = useAuth()
  const whoamiQuery = useWhoami()
  const queryClient = useQueryClient()
  const [switchError, setSwitchError] = useState<string | null>(null)
  const canManage = hasPermission(
    whoamiQuery.data,
    SETTINGS_PERMISSIONS.memoriesManageAll,
  )
  const organisationName =
    whoamiQuery.data?.org_name ?? orgName ?? slug
  const queryKey = memorySettingsQueryKey(apiKey)
  const settingsQuery = useQuery({
    queryKey,
    queryFn: () => getMemorySettings(apiKey ?? ''),
    enabled: apiKey !== null,
  })
  const settings = settingsQuery.data

  const toggleMutation = useMutation({
    mutationFn: (enabled: boolean) =>
      setOrganisationMemoriesEnabled(apiKey ?? '', enabled),
    onMutate: async (enabled) => {
      await queryClient.cancelQueries({ queryKey })
      const previous = queryClient.getQueryData<MemorySettings>(queryKey)
      if (previous) {
        queryClient.setQueryData<MemorySettings>(queryKey, {
          ...previous,
          organisation_enabled: enabled,
          enabled: previous.instance_enabled && enabled,
        })
      }
      return { previous }
    },
    onSuccess: (data) => {
      queryClient.setQueryData(queryKey, data)
      setSwitchError(null)
    },
    onError: (cause, _enabled, context) => {
      if (context?.previous) {
        queryClient.setQueryData(queryKey, context.previous)
      }
      setSwitchError(
        memoryErrorMessage(
          cause,
          'Could not change memories for this organisation.',
        ),
      )
    },
  })

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Organisation</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Organisation memories
        </h1>
        <p className="mt-1 max-w-3xl text-[12px] text-mut">
          Shared facts and conventions. Everyone in {organisationName} and
          their agents can read these.
        </p>
      </div>

      {settingsQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading...</p>
      ) : null}
      {settingsQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {memoryErrorMessage(
            settingsQuery.error,
            'Could not load memories settings.',
          )}
        </p>
      ) : null}

      {settingsQuery.isSuccess && settings ? (
        <>
          {canManage ? (
            <Card>
              <CardContent className="space-y-3 p-4">
                <label className="flex items-start gap-3">
                  <input
                    type="checkbox"
                    role="switch"
                    aria-label="Memories for this organisation"
                    checked={settings.organisation_enabled}
                    disabled={toggleMutation.isPending}
                    onChange={(event) => {
                      setSwitchError(null)
                      toggleMutation.mutate(event.target.checked)
                    }}
                    className="mt-0.5 size-3.5 accent-[var(--acc)]"
                  />
                  <span className="min-w-0">
                    <span className="block text-[13px] font-medium">
                      Memories for this organisation
                    </span>
                    <span className="block text-[11px] text-mut">
                      When off, agents and people in this organisation cannot
                      read or save memories. Nothing is deleted.
                    </span>
                  </span>
                </label>
                {switchError ? (
                  <p className="text-[12px] text-bad" role="alert">
                    {switchError}
                  </p>
                ) : null}
              </CardContent>
            </Card>
          ) : null}

          {!settings.enabled ? (
            <MemoryDisabledCard
              view="organisation"
              canManage={canManage}
              message={memoryDisabledMessage(settings)}
            />
          ) : (
            <>
              {!canManage ? (
                <Card>
                  <CardContent className="p-4 text-[12px] text-mut">
                    Owners and admins manage these.
                  </CardContent>
                </Card>
              ) : null}
              <OrganisationDigestCard
                slug={slug}
                organisationName={organisationName}
                canManage={canManage}
              />
              <MemoriesManager
                slug={slug}
                view="organisation"
                canManage={canManage}
              />
            </>
          )}
        </>
      ) : null}
    </div>
  )
}
