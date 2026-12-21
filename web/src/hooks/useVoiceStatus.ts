import { useQuery } from '@tanstack/react-query'
import { getVoice } from '../api'
import { useAuth } from '../auth'

/** Returns the query key for voice status shared across the page. */
export function voiceQueryKey(apiKey: string | null): ['voice', string | null] {
  return ['voice', apiKey]
}

/** Loads the instance voice dictation status once per page load. */
export function useVoiceStatus() {
  const { apiKey } = useAuth()
  return useQuery({
    queryKey: voiceQueryKey(apiKey),
    queryFn: () => getVoice(apiKey ?? ''),
    enabled: apiKey !== null,
    staleTime: Infinity,
    gcTime: Infinity,
  })
}
