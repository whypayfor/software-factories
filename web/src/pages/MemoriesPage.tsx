import { useQuery } from '@tanstack/react-query'
import { useParams } from '@tanstack/react-router'
import { getMemorySettings } from '../api'
import { useAuth } from '../auth'
import { MemoriesManager } from '../components/memories/MemoriesManager'
import { MemoryDisabledCard } from '../components/memories/MemoryDataCard'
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

export function MemoriesPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()
  const whoamiQuery = useWhoami()
  const canManage = hasPermission(
    whoamiQuery.data,
    SETTINGS_PERMISSIONS.memoriesManageOwn,
  )
  const settingsQuery = useQuery({
    queryKey: memorySettingsQueryKey(apiKey),
    queryFn: () => getMemorySettings(apiKey ?? ''),
    enabled: apiKey !== null,
  })
  const settings = settingsQuery.data

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">You</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Your memories
        </h1>
        <p className="mt-1 max-w-3xl text-[12px] text-mut">
          Things you asked to be remembered. Only you and the chats you start
          can see them.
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
      {settingsQuery.isSuccess && settings && !settings.enabled ? (
        <MemoryDisabledCard
          view="personal"
          canManage={canManage}
          message={memoryDisabledMessage(settings)}
        />
      ) : null}
      {settingsQuery.isSuccess && settings && settings.enabled ? (
        <MemoriesManager
          slug={slug}
          view="personal"
          canManage={canManage}
        />
      ) : null}
    </div>
  )
}
