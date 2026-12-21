import {
  useInfiniteQuery,
  useMutation,
  useQueryClient,
} from '@tanstack/react-query'
import { useEffect, useId, useState, type FormEvent } from 'react'
import {
  createOrganisationMemory,
  createPersonalMemory,
  deleteOrganisationMemory,
  deletePersonalMemory,
  listOrganisationMemories,
  listPersonalMemories,
} from '../../api'
import { useAuth } from '../../auth'
import {
  MEMORY_DELETE_CONFIRMATION,
  MEMORY_EMPTY_PERSONAL,
  MEMORY_MAX_LENGTH,
  MEMORY_PAGE_SIZE,
  memoryCounterText,
  memoryErrorMessage,
  memoryListPrefix,
  memoryListQueryKey,
  type MemoryView,
} from '../../lib/memories'
import type { MemoryRecord } from '../../types'
import { ConfirmDialog } from '../people/peopleUi'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Input } from '../ui/input'
import { Label } from '../ui/label'
import { Textarea } from '../ui/textarea'
import { MemoryDataCard } from './MemoryDataCard'
import { MemoryRow } from './MemoryRow'

interface MemoriesManagerProps {
  slug: string
  view: MemoryView
  canManage: boolean
}

export function MemoriesManager({
  slug,
  view,
  canManage,
}: MemoriesManagerProps) {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const idPrefix = useId()
  const [search, setSearch] = useState('')
  const [debouncedSearch, setDebouncedSearch] = useState('')
  const [newText, setNewText] = useState('')
  const [formError, setFormError] = useState<string | null>(null)
  const [deleteTarget, setDeleteTarget] = useState<MemoryRecord | null>(null)
  const [deleteError, setDeleteError] = useState<string | null>(null)

  useEffect(() => {
    const timer = window.setTimeout(() => {
      setDebouncedSearch(search.trim())
    }, 300)
    return () => window.clearTimeout(timer)
  }, [search])

  const memoriesQuery = useInfiniteQuery({
    queryKey: memoryListQueryKey(apiKey, view, debouncedSearch),
    queryFn: ({ pageParam }) =>
      view === 'personal'
        ? listPersonalMemories(apiKey ?? '', {
            q: debouncedSearch || undefined,
            limit: MEMORY_PAGE_SIZE,
            before: pageParam,
          })
        : listOrganisationMemories(apiKey ?? '', {
            q: debouncedSearch || undefined,
            limit: MEMORY_PAGE_SIZE,
            before: pageParam,
          }),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (lastPage) => {
      const last = lastPage[lastPage.length - 1]
      return lastPage.length === MEMORY_PAGE_SIZE && last
        ? last.created_at
        : undefined
    },
    enabled: apiKey !== null,
  })

  const createMutation = useMutation({
    mutationFn: (text: string) =>
      view === 'personal'
        ? createPersonalMemory(apiKey ?? '', text)
        : createOrganisationMemory(apiKey ?? '', text),
    onSuccess: () => {
      setNewText('')
      setFormError(null)
      void queryClient.invalidateQueries({
        queryKey: memoryListPrefix(apiKey, view),
      })
    },
    onError: (cause) => {
      setFormError(memoryErrorMessage(cause, 'Could not save the memory.'))
    },
  })

  const deleteMutation = useMutation({
    mutationFn: (memory: MemoryRecord) =>
      view === 'personal'
        ? deletePersonalMemory(apiKey ?? '', memory.id)
        : deleteOrganisationMemory(apiKey ?? '', memory.id),
    onSuccess: () => {
      setDeleteTarget(null)
      setDeleteError(null)
      void queryClient.invalidateQueries({
        queryKey: memoryListPrefix(apiKey, view),
      })
    },
    onError: (cause) => {
      setDeleteError(memoryErrorMessage(cause, 'Could not delete the memory.'))
    },
  })

  const memories = memoriesQuery.data?.pages.flat() ?? []

  function handleCreate(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    setFormError(null)
    createMutation.mutate(newText)
  }

  const counter = memoryCounterText(newText.length)
  const emptyText =
    debouncedSearch !== ''
      ? 'No memories match your search.'
      : view === 'personal'
        ? MEMORY_EMPTY_PERSONAL
        : 'No organisation memories yet.'

  return (
    <div className="space-y-3">
      {canManage ? (
        <Card>
          <CardContent className="space-y-2 p-4">
            <form onSubmit={handleCreate} className="space-y-2">
              <Label htmlFor={`${idPrefix}-new-memory`}>New memory</Label>
              <Textarea
                id={`${idPrefix}-new-memory`}
                value={newText}
                maxLength={MEMORY_MAX_LENGTH}
                rows={3}
                disabled={createMutation.isPending}
                onChange={(event) => setNewText(event.target.value)}
              />
              <div className="flex flex-wrap items-center justify-between gap-2">
                <p className="font-mono text-[10.5px] text-mut">
                  {counter ?? ''}
                </p>
                <Button
                  type="submit"
                  size="sm"
                  disabled={
                    createMutation.isPending || newText.trim() === ''
                  }
                >
                  {createMutation.isPending ? 'Adding...' : 'Add'}
                </Button>
              </div>
            </form>
            {formError ? (
              <p className="text-[12px] text-bad" role="alert">
                {formError}
              </p>
            ) : null}
          </CardContent>
        </Card>
      ) : null}

      <Input
        type="search"
        aria-label="Search memories"
        placeholder="Search memories"
        value={search}
        onChange={(event) => setSearch(event.target.value)}
      />

      {memoriesQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading memories...</p>
      ) : null}
      {memoriesQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {memoryErrorMessage(
            memoriesQuery.error,
            'Failed to load memories.',
          )}
        </p>
      ) : null}
      {memoriesQuery.isSuccess && memories.length === 0 ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            {emptyText}
          </CardContent>
        </Card>
      ) : null}

      {memories.map((memory) => (
        <MemoryRow
          key={memory.id}
          memory={memory}
          view={view}
          slug={slug}
          canManage={canManage}
          onDelete={(target) => {
            setDeleteError(null)
            setDeleteTarget(target)
          }}
        />
      ))}

      {memoriesQuery.hasNextPage ? (
        <div>
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={memoriesQuery.isFetchingNextPage}
            onClick={() => {
              void memoriesQuery.fetchNextPage()
            }}
          >
            {memoriesQuery.isFetchingNextPage ? 'Loading...' : 'Load more'}
          </Button>
        </div>
      ) : null}

      {view === 'personal' || canManage ? (
        <MemoryDataCard
          view={view}
          canManage={canManage}
          count={memories.length}
        />
      ) : null}

      {deleteTarget ? (
        <ConfirmDialog
          title="Delete memory?"
          description={<p>{MEMORY_DELETE_CONFIRMATION}</p>}
          confirmLabel="Delete memory"
          pendingLabel="Deleting..."
          pending={deleteMutation.isPending}
          error={deleteError}
          onCancel={() => {
            setDeleteTarget(null)
            setDeleteError(null)
          }}
          onConfirm={() => deleteMutation.mutate(deleteTarget)}
        />
      ) : null}
    </div>
  )
}
