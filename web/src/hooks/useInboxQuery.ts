import { useQuery } from '@tanstack/react-query'
import { getInbox } from '../api'
import { inboxQueryKey } from '../lib/inbox'

export function useInboxQuery(apiKey: string | null, slug: string) {
  return useQuery({
    queryKey: inboxQueryKey(apiKey, slug),
    queryFn: () => getInbox(apiKey ?? '', slug),
    enabled: apiKey !== null && slug !== '',
    refetchInterval: 5000,
  })
}
