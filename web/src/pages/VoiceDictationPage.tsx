import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
import { setVoiceEnabled } from '../api'
import { useAuth } from '../auth'
import { Badge } from '../components/ui/badge'
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
} from '../components/ui/card'
import { useVoiceStatus, voiceQueryKey } from '../hooks/useVoiceStatus'
import { formatModelSize } from '../lib/dictation'
import type { VoiceStatus } from '../types'

function voiceErrorMessage(cause: unknown): string {
  return cause instanceof Error && cause.message
    ? cause.message
    : 'Could not change voice dictation.'
}

export function VoiceDictationPage() {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const voiceQuery = useVoiceStatus()
  const [error, setError] = useState<string | null>(null)
  const queryKey = voiceQueryKey(apiKey)

  const toggleMutation = useMutation({
    mutationFn: (enabled: boolean) => setVoiceEnabled(apiKey ?? '', enabled),
    onMutate: async (enabled) => {
      await queryClient.cancelQueries({ queryKey })
      const previous = queryClient.getQueryData<VoiceStatus>(queryKey)
      if (previous) {
        queryClient.setQueryData<VoiceStatus>(queryKey, {
          ...previous,
          enabled,
        })
      }
      return { previous }
    },
    onSuccess: (data) => {
      queryClient.setQueryData<VoiceStatus>(queryKey, data)
      setError(null)
    },
    onError: (cause, _enabled, context) => {
      if (context?.previous) {
        queryClient.setQueryData<VoiceStatus>(queryKey, context.previous)
      }
      setError(voiceErrorMessage(cause))
    },
  })

  const voice = voiceQuery.data

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Instance</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Voice dictation
        </h1>
      </div>

      {voiceQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading...</p>
      ) : null}
      {voiceQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {voiceQuery.error instanceof Error
            ? voiceQuery.error.message
            : 'Could not load voice dictation settings.'}
        </p>
      ) : null}

      {voiceQuery.isSuccess && voice ? (
        <>
          <Card>
            <CardContent className="space-y-3 p-4">
              <label className="flex items-start gap-3">
                <input
                  type="checkbox"
                  role="switch"
                  aria-label="Voice dictation"
                  checked={voice.enabled}
                  disabled={toggleMutation.isPending}
                  onChange={(event) => {
                    setError(null)
                    toggleMutation.mutate(event.target.checked)
                  }}
                  className="mt-0.5 size-3.5 accent-[var(--acc)]"
                />
                <span className="min-w-0">
                  <span className="block text-[13px] font-medium">
                    Voice dictation
                  </span>
                  <span className="block text-[11px] text-mut">
                    People can dictate messages with the microphone. Speech is
                    turned into text in their browser; no audio is sent to this
                    server.
                  </span>
                </span>
              </label>
              {!voice.enabled ? (
                <p className="text-[12px] text-mut">
                  The microphone is hidden for everyone.
                </p>
              ) : null}
              {error ? (
                <p className="text-[12px] text-bad" role="alert">
                  {error}
                </p>
              ) : null}
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <div className="flex flex-wrap items-center gap-2">
                <CardTitle className="text-[13px]">Speech model</CardTitle>
                <Badge variant={voice.installed ? 'success' : 'secondary'}>
                  {voice.installed ? 'Installed' : 'Not installed'}
                </Badge>
              </div>
            </CardHeader>
            <CardContent className="space-y-2 text-[12px]">
              <div className="flex flex-wrap gap-x-2">
                <span className="text-mut">Model</span>
                <span>{voice.model.name}</span>
              </div>
              <div className="flex flex-wrap gap-x-2">
                <span className="text-mut">Download size</span>
                <span className="font-mono text-[11px]">
                  {formatModelSize(voice.model.total_bytes)}
                </span>
              </div>
              <div className="flex flex-wrap gap-x-2">
                <span className="text-mut">Licence</span>
                <span>{voice.model.license}</span>
              </div>
              <p className="text-[11px] text-mut">{voice.model.attribution}</p>
              {!voice.installed ? (
                <p className="text-[12px] text-mut">
                  The speech model is not on this server yet. Until it is, the
                  microphone stays hidden.
                </p>
              ) : null}
            </CardContent>
          </Card>
        </>
      ) : null}
    </div>
  )
}
