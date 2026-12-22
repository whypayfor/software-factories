import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { useEffect, useMemo, useRef, useState } from 'react'
import {
  getOrganisationDigest,
  listModels,
  runOrganisationDigest,
  setOrganisationDigest,
} from '../../api'
import { useAuth } from '../../auth'
import {
  digestSettingsQueryKey,
  formatMemoryDateTime,
  memoryDigestMemoriesWrittenText,
  memoryDigestNotice,
  memoryDigestReadOnlyLine,
  memoryDigestStatusText,
  memoryErrorMessage,
  memoryListPrefix,
} from '../../lib/memories'
import { modelOptionsFromModels } from '../../lib/model'
import type {
  MemoryDigestSettings,
  MemoryDigestStatus,
} from '../../types'
import { ModelPicker } from '../ModelPicker'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'

interface OrganisationDigestCardProps {
  slug: string
  organisationName: string
  canManage: boolean
}

export function OrganisationDigestCard({
  slug,
  organisationName,
  canManage,
}: OrganisationDigestCardProps) {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const queryKey = digestSettingsQueryKey(apiKey)
  const [modelDraft, setModelDraft] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [runError, setRunError] = useState<string | null>(null)
  const previousStatus = useRef<MemoryDigestStatus | null>(null)

  const digestQuery = useQuery({
    queryKey,
    queryFn: () => getOrganisationDigest(apiKey ?? ''),
    enabled: apiKey !== null,
    refetchInterval: (query) =>
      query.state.data?.last_run?.status === 'running' ? 3000 : false,
  })
  const settings = digestQuery.data
  const savedModel = settings?.model ?? ''
  const model = modelDraft ?? savedModel

  const modelsQuery = useQuery({
    queryKey: ['models', apiKey],
    queryFn: () => listModels(apiKey ?? ''),
    enabled: apiKey !== null && canManage,
  })
  const modelOptions = useMemo(
    () => modelOptionsFromModels(modelsQuery.data ?? []),
    [modelsQuery.data],
  )

  const saveMutation = useMutation({
    mutationFn: (input: { enabled: boolean; model: string | null }) =>
      setOrganisationDigest(apiKey ?? '', input.enabled, input.model),
    onSuccess: (data) => {
      queryClient.setQueryData(queryKey, data)
      setModelDraft(null)
      setError(null)
    },
    onError: (cause) => {
      setModelDraft(null)
      setError(
        memoryErrorMessage(cause, 'Could not save the digest setting.'),
      )
    },
  })

  const runMutation = useMutation({
    mutationFn: () => runOrganisationDigest(apiKey ?? ''),
    onSuccess: (run) => {
      queryClient.setQueryData<MemoryDigestSettings>(queryKey, (current) =>
        current ? { ...current, last_run: run } : current,
      )
      setRunError(null)
      if (run.status !== 'running') {
        void queryClient.invalidateQueries({
          queryKey: memoryListPrefix(apiKey, 'organisation'),
        })
      }
    },
    onError: (cause) => {
      setRunError(memoryErrorMessage(cause, 'Could not start a digest run.'))
    },
  })

  const lastRunStatus = settings?.last_run?.status ?? null

  useEffect(() => {
    const previous = previousStatus.current
    if (
      previous === 'running' &&
      lastRunStatus !== null &&
      lastRunStatus !== 'running'
    ) {
      void queryClient.invalidateQueries({
        queryKey: memoryListPrefix(apiKey, 'organisation'),
      })
    }
    previousStatus.current = lastRunStatus
  }, [apiKey, lastRunStatus, queryClient])

  function handleToggle(enabled: boolean) {
    setError(null)
    const chosen = model.trim()
    if (enabled && chosen === '') return
    saveMutation.mutate({ enabled, model: chosen === '' ? null : chosen })
  }

  function handleModelChange(value: string) {
    setModelDraft(value)
    setError(null)
    const chosen = value.trim()
    if (settings?.enabled && chosen !== '') {
      saveMutation.mutate({ enabled: true, model: chosen })
    }
  }

  const enabled = settings?.enabled ?? false
  const runInProgress =
    lastRunStatus === 'running' || runMutation.isPending
  const canRun = enabled && !runInProgress && !saveMutation.isPending

  return (
    <Card>
      <CardContent className="space-y-3 p-4">
        {digestQuery.isPending ? (
          <p className="text-[12px] text-mut">Loading...</p>
        ) : null}
        {digestQuery.isError ? (
          <p className="text-[12px] text-bad" role="alert">
            {memoryErrorMessage(
              digestQuery.error,
              'Could not load digest settings.',
            )}
          </p>
        ) : null}
        {settings ? (
          canManage ? (
            <>
              <div className="space-y-2">
                <label className="flex items-start gap-3">
                  <input
                    type="checkbox"
                    role="switch"
                    aria-label="Digest of shared work"
                    checked={settings.enabled}
                    disabled={model.trim() === '' || saveMutation.isPending}
                    onChange={(event) => handleToggle(event.target.checked)}
                    className="mt-0.5 size-3.5 accent-[var(--acc)]"
                  />
                  <span className="min-w-0">
                    <span className="block text-[13px] font-medium">
                      Digest of shared work
                    </span>
                    <span className="block text-[11px] text-mut">
                      {memoryDigestNotice(organisationName)}
                    </span>
                  </span>
                </label>
                {model.trim() === '' ? (
                  <p className="text-[11px] text-mut">
                    Choose a model first.
                  </p>
                ) : null}
              </div>
              <div className="space-y-1">
                <span className="block text-[11px] text-mut">Model</span>
                <ModelPicker
                  models={modelOptions}
                  model={model}
                  onChange={handleModelChange}
                  pending={modelsQuery.isPending || saveMutation.isPending}
                  disabled={saveMutation.isPending}
                  ariaLabel="Digest model"
                  placement="down"
                />
              </div>
              {error ? (
                <p className="text-[12px] text-bad" role="alert">
                  {error}
                </p>
              ) : null}
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  type="button"
                  size="sm"
                  disabled={!canRun}
                  onClick={() => {
                    setRunError(null)
                    runMutation.mutate()
                  }}
                >
                  {runMutation.isPending ? 'Starting...' : 'Run now'}
                </Button>
              </div>
              {runError ? (
                <p className="text-[12px] text-bad" role="alert">
                  {runError}
                </p>
              ) : null}
              <div className="space-y-1 text-[11px] text-mut">
                {settings.last_run ? (
                  <>
                    <p>
                      Last run:{' '}
                      {memoryDigestStatusText(settings.last_run.status)} ·{' '}
                      {formatMemoryDateTime(settings.last_run.started_at)}
                    </p>
                    {settings.last_run.status === 'completed' ? (
                      <p>
                        {memoryDigestMemoriesWrittenText(
                          settings.last_run.memories_written,
                        )}
                      </p>
                    ) : null}
                    {settings.last_run.status === 'failed' &&
                    settings.last_run.detail ? (
                      <p className="text-bad">{settings.last_run.detail}</p>
                    ) : null}
                    {settings.last_run.session_id ? (
                      <Link
                        to="/p/$slug/sessions/$sessionId"
                        params={{
                          slug,
                          sessionId: settings.last_run.session_id,
                        }}
                        className="inline-block underline underline-offset-2 hover:text-fg"
                      >
                        View session
                      </Link>
                    ) : null}
                  </>
                ) : (
                  <p>Last run: never.</p>
                )}
              </div>
            </>
          ) : (
            <p className="text-[12px] text-mut">
              {memoryDigestReadOnlyLine(settings)}
            </p>
          )
        ) : null}
      </CardContent>
    </Card>
  )
}
