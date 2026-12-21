import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
import { getMemorySettings, setInstanceMemoriesEnabled } from '../api'
import { useAuth } from '../auth'
import { Card, CardContent } from '../components/ui/card'
import {
  memoryErrorMessage,
  memorySettingsQueryKey,
} from '../lib/memories'
import type { MemorySettings } from '../types'

export function InstanceMemoriesPage() {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const [error, setError] = useState<string | null>(null)
  const queryKey = memorySettingsQueryKey(apiKey)
  const settingsQuery = useQuery({
    queryKey,
    queryFn: () => getMemorySettings(apiKey ?? ''),
    enabled: apiKey !== null,
  })
  const settings = settingsQuery.data

  const toggleMutation = useMutation({
    mutationFn: (enabled: boolean) =>
      setInstanceMemoriesEnabled(apiKey ?? '', enabled),
    onMutate: async (enabled) => {
      await queryClient.cancelQueries({ queryKey })
      const previous = queryClient.getQueryData<MemorySettings>(queryKey)
      if (previous) {
        queryClient.setQueryData<MemorySettings>(queryKey, {
          ...previous,
          instance_enabled: enabled,
          enabled: enabled && previous.organisation_enabled,
        })
      }
      return { previous }
    },
    onSuccess: (data) => {
      queryClient.setQueryData(queryKey, data)
      setError(null)
    },
    onError: (cause, _enabled, context) => {
      if (context?.previous) {
        queryClient.setQueryData(queryKey, context.previous)
      }
      setError(
        memoryErrorMessage(cause, 'Could not change memories settings.'),
      )
    },
  })

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Instance</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Memories
        </h1>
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
        <Card>
          <CardContent className="space-y-3 p-4">
            <label className="flex items-start gap-3">
              <input
                type="checkbox"
                role="switch"
                aria-label="Memories"
                checked={settings.instance_enabled}
                disabled={toggleMutation.isPending}
                onChange={(event) => {
                  setError(null)
                  toggleMutation.mutate(event.target.checked)
                }}
                className="mt-0.5 size-3.5 accent-[var(--acc)]"
              />
              <span className="min-w-0">
                <span className="block text-[13px] font-medium">
                  Memories
                </span>
                <span className="block text-[11px] text-mut">
                  Lets people and agents save and look up memories. Each
                  organisation can also turn this off for itself.
                </span>
              </span>
            </label>
            {error ? (
              <p className="text-[12px] text-bad" role="alert">
                {error}
              </p>
            ) : null}
          </CardContent>
        </Card>
      ) : null}
    </div>
  )
}
