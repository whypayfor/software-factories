import { useQuery } from '@tanstack/react-query'
import { whoami } from '../api'
import { useAuth } from '../auth'

export function useWhoami() {
  const { apiKey } = useAuth()
  return useQuery({
    queryKey: ['whoami', apiKey],
    queryFn: () => whoami(apiKey ?? ''),
    enabled: apiKey !== null,
    staleTime: 30_000,
  })
}
