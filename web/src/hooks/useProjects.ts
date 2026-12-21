import { useQuery } from '@tanstack/react-query'
import { listProjects } from '../api'
import { useAuth } from '../auth'

/** Loads the projects the signed-in account can access. */
export function useProjects() {
  const { apiKey } = useAuth()
  return useQuery({
    queryKey: ['projects', apiKey],
    queryFn: () => listProjects(apiKey ?? ''),
    enabled: apiKey !== null,
    staleTime: 30_000,
  })
}
