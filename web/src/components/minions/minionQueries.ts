import { useQueryClient } from '@tanstack/react-query'
import { useAuth } from '../../auth'
import type { MinionRecord } from '../../types'

export function useMinionCache(minionId: string) {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()

  return {
    apiKey,
    storeSaved(saved: MinionRecord) {
      queryClient.setQueryData(['minion', apiKey, minionId], saved)
      void queryClient.invalidateQueries({ queryKey: ['minions', apiKey] })
    },
    refresh() {
      void queryClient.invalidateQueries({
        queryKey: ['minion', apiKey, minionId],
      })
      void queryClient.invalidateQueries({ queryKey: ['minions', apiKey] })
    },
  }
}

export function errorMessage(error: unknown, fallback: string): string {
  return error instanceof Error && error.message ? error.message : fallback
}
