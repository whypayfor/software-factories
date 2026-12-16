import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import {
  createServiceAccount,
  createServiceAccountKey,
  deleteServiceAccount,
  listServiceAccountKeys,
  renameServiceAccount,
  revokeServiceAccountKey,
} from '../../api'
import { useAuth } from '../../auth'
import { formatRelativeTime } from '../../lib/format'
import type { ApiKeyRecord, ServiceAccount } from '../../types'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Input } from '../ui/input'
import { Label } from '../ui/label'
import { ConfirmDialog, CopyButton, Drawer } from './peopleUi'

interface ServiceAccountsTabProps {
  accounts: ServiceAccount[]
  pending: boolean
  error: unknown
  canManage: boolean
  canManageKeys: boolean
}

export function ServiceAccountsTab({
  accounts,
  pending,
  error,
  canManage,
  canManageKeys,
}: ServiceAccountsTabProps) {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const [newOpen, setNewOpen] = useState(false)
  const [newName, setNewName] = useState('')
  const [createError, setCreateError] = useState<string | null>(null)
  const [renameId, setRenameId] = useState<string | null>(null)
  const [renameName, setRenameName] = useState('')
  const [renameError, setRenameError] = useState<string | null>(null)
  const [deleteTarget, setDeleteTarget] = useState<ServiceAccount | null>(null)
  const [deleteError, setDeleteError] = useState<string | null>(null)
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [keyName, setKeyName] = useState('')
  const [keyError, setKeyError] = useState<string | null>(null)
  const [createdKey, setCreatedKey] = useState<ApiKeyRecord | null>(null)
  const [rowErrors, setRowErrors] = useState<Record<string, string>>({})

  const selected =
    accounts.find((account) => account.id === selectedId) ?? null

  const keysQuery = useQuery({
    queryKey: ['service-account-keys', apiKey, selectedId],
    queryFn: () => listServiceAccountKeys(apiKey ?? '', selectedId ?? ''),
    enabled:
      apiKey !== null && selectedId !== null && canManage && canManageKeys,
  })

  const createMutation = useMutation({
    mutationFn: (name: string) => createServiceAccount(apiKey ?? '', name),
    onSuccess: () => {
      setNewName('')
      setNewOpen(false)
      setCreateError(null)
      void queryClient.invalidateQueries({
        queryKey: ['service-accounts', apiKey],
      })
    },
    onError: (cause) => {
      setCreateError(
        cause instanceof Error
          ? cause.message
          : 'Could not create the service account.',
      )
    },
  })

  const renameMutation = useMutation({
    mutationFn: (variables: { accountId: string; name: string }) =>
      renameServiceAccount(apiKey ?? '', variables.accountId, variables.name),
    onSuccess: () => {
      setRenameId(null)
      setRenameName('')
      setRenameError(null)
      void queryClient.invalidateQueries({
        queryKey: ['service-accounts', apiKey],
      })
    },
    onError: (cause) => {
      setRenameError(
        cause instanceof Error
          ? cause.message
          : 'Could not rename the service account.',
      )
    },
  })

  const deleteMutation = useMutation({
    mutationFn: (accountId: string) =>
      deleteServiceAccount(apiKey ?? '', accountId),
    onSuccess: () => {
      setDeleteTarget(null)
      setDeleteError(null)
      setSelectedId(null)
      setCreatedKey(null)
      void queryClient.invalidateQueries({
        queryKey: ['service-accounts', apiKey],
      })
    },
    onError: (cause) => {
      setDeleteError(
        cause instanceof Error
          ? cause.message
          : 'Could not delete the service account.',
      )
    },
  })

  const createKeyMutation = useMutation({
    mutationFn: (variables: { accountId: string; name: string }) =>
      createServiceAccountKey(apiKey ?? '', variables.accountId, {
        name: variables.name,
      }),
    onSuccess: (result, variables) => {
      setCreatedKey(result)
      setKeyName('')
      setKeyError(null)
      void queryClient.invalidateQueries({
        queryKey: ['service-account-keys', apiKey, variables.accountId],
      })
    },
    onError: (cause) => {
      setKeyError(
        cause instanceof Error ? cause.message : 'Could not create the key.',
      )
    },
  })

  const revokeKeyMutation = useMutation({
    mutationFn: (variables: { accountId: string; keyId: string }) =>
      revokeServiceAccountKey(
        apiKey ?? '',
        variables.accountId,
        variables.keyId,
      ),
    onSuccess: (_result, variables) => {
      setRowErrors((current) => {
        const next = { ...current }
        delete next[variables.keyId]
        return next
      })
      setCreatedKey((current) =>
        current?.id === variables.keyId ? null : current,
      )
      void queryClient.invalidateQueries({
        queryKey: ['service-account-keys', apiKey, variables.accountId],
      })
    },
    onError: (cause, variables) => {
      setRowErrors((current) => ({
        ...current,
        [variables.keyId]:
          cause instanceof Error ? cause.message : 'Could not revoke the key.',
      }))
    },
  })

  if (!canManage) {
    return (
      <Card>
        <CardContent className="space-y-2 p-5">
          <h2 className="text-[15px] font-medium tracking-[-0.03em]">
            You do not have access
          </h2>
          <p className="text-[12px] text-mut">
            Your account cannot manage service accounts.
          </p>
        </CardContent>
      </Card>
    )
  }

  function handleCreateAccount(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const name = newName.trim()
    if (name === '') {
      setCreateError('Enter a service account name.')
      return
    }
    createMutation.mutate(name)
  }

  function handleRename(event: FormEvent<HTMLFormElement>, account: ServiceAccount) {
    event.preventDefault()
    const name = renameName.trim()
    if (name === '') {
      setRenameError('Enter a service account name.')
      return
    }
    renameMutation.mutate({ accountId: account.id, name })
  }

  function handleCreateKey(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (!selected) return
    const name = keyName.trim()
    if (name === '') {
      setKeyError('Enter a key name.')
      return
    }
    setKeyError(null)
    createKeyMutation.mutate({ accountId: selected.id, name })
  }

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <p className="text-[12px] text-mut">
          Non-human accounts owned by the organisation, with their own API
          keys.
        </p>
        {!newOpen ? (
          <Button
            type="button"
            size="sm"
            onClick={() => {
              setNewOpen(true)
              setCreateError(null)
            }}
          >
            New service account
          </Button>
        ) : null}
      </div>

      {newOpen ? (
        <Card>
          <CardContent className="p-4">
            <form onSubmit={handleCreateAccount} className="space-y-3">
              <div className="space-y-1.5">
                <Label htmlFor="new-service-account-name">
                  Service account name
                </Label>
                <Input
                  id="new-service-account-name"
                  value={newName}
                  onChange={(event) => setNewName(event.target.value)}
                  placeholder="deploy-bot"
                  autoFocus
                />
              </div>
              {createError ? (
                <p className="text-[11px] text-bad" role="alert">
                  {createError}
                </p>
              ) : null}
              <div className="flex gap-2">
                <Button
                  type="submit"
                  size="sm"
                  disabled={createMutation.isPending}
                >
                  {createMutation.isPending ? 'Creating...' : 'Create account'}
                </Button>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  onClick={() => {
                    setNewOpen(false)
                    setNewName('')
                    setCreateError(null)
                  }}
                >
                  Cancel
                </Button>
              </div>
            </form>
          </CardContent>
        </Card>
      ) : null}

      {pending ? (
        <p className="text-[12px] text-mut">Loading service accounts...</p>
      ) : null}
      {error ? (
        <p className="text-[12px] text-bad" role="alert">
          {error instanceof Error
            ? error.message
            : 'Failed to load service accounts.'}
        </p>
      ) : null}
      {!pending && !error && accounts.length === 0 ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            No service accounts yet.
          </CardContent>
        </Card>
      ) : null}

      {accounts.map((account) => {
        const editing = renameId === account.id
        return (
          <Card
            key={account.id}
            role="group"
            aria-label={`Service account ${account.name}`}
          >
            <CardContent className="space-y-3 p-4">
              <div className="flex flex-wrap items-start justify-between gap-2">
                <div className="min-w-0">
                  <h2 className="text-[13px] font-medium tracking-[-0.02em]">
                    {account.name}
                  </h2>
                  <p className="mt-0.5 font-mono text-[10px] text-mut">
                    {account.id}
                  </p>
                </div>
                {!editing ? (
                  <div className="flex flex-wrap gap-1.5">
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => {
                        setSelectedId(account.id)
                        setCreatedKey(null)
                        setKeyError(null)
                        setKeyName('')
                      }}
                    >
                      API keys
                    </Button>
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => {
                        setRenameId(account.id)
                        setRenameName(account.name)
                        setRenameError(null)
                      }}
                    >
                      Rename
                    </Button>
                    <Button
                      type="button"
                      variant="destructive"
                      size="sm"
                      onClick={() => {
                        setDeleteError(null)
                        setDeleteTarget(account)
                      }}
                    >
                      Delete
                    </Button>
                  </div>
                ) : null}
              </div>
              {editing ? (
                <form
                  onSubmit={(event) => handleRename(event, account)}
                  className="space-y-2 rounded-[4px] border border-line bg-bg p-3"
                >
                  <div className="space-y-1.5">
                    <Label htmlFor={`rename-account-${account.id}`}>
                      Rename service account
                    </Label>
                    <Input
                      id={`rename-account-${account.id}`}
                      value={renameName}
                      onChange={(event) => setRenameName(event.target.value)}
                      autoFocus
                    />
                  </div>
                  {renameError ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {renameError}
                    </p>
                  ) : null}
                  <div className="flex gap-2">
                    <Button
                      type="submit"
                      size="sm"
                      disabled={renameMutation.isPending}
                    >
                      {renameMutation.isPending ? 'Saving...' : 'Save name'}
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      onClick={() => {
                        setRenameId(null)
                        setRenameError(null)
                      }}
                    >
                      Cancel
                    </Button>
                  </div>
                </form>
              ) : null}
            </CardContent>
          </Card>
        )
      })}

      {selected ? (
        <Drawer
          title={selected.name}
          onClose={() => {
            setSelectedId(null)
            setCreatedKey(null)
            setKeyError(null)
          }}
        >
          <div className="space-y-4">
            <div className="space-y-1">
              <div className="label-mono">Service account</div>
              <div className="font-mono text-[10.5px] break-all text-mut">
                {selected.id}
              </div>
            </div>

            {!canManageKeys ? (
              <Card>
                <CardContent className="p-4 text-[12px] text-mut">
                  You do not have permission to manage API keys for service
                  accounts.
                </CardContent>
              </Card>
            ) : (
              <>
                <div className="space-y-1.5">
                  <div className="label-mono">API keys</div>
                  {keysQuery.isPending ? (
                    <p className="text-[11px] text-mut">Loading keys...</p>
                  ) : null}
                  {keysQuery.isError ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {keysQuery.error instanceof Error
                        ? keysQuery.error.message
                        : 'Failed to load keys.'}
                    </p>
                  ) : null}
                  {keysQuery.data && keysQuery.data.length === 0 ? (
                    <p className="text-[11px] text-mut">No active keys.</p>
                  ) : null}
                  {keysQuery.data && keysQuery.data.length > 0 ? (
                    <ul className="divide-y divide-line border-y border-line">
                      {keysQuery.data.map((key) => (
                        <li key={key.id} className="space-y-1 py-2">
                          <div className="flex items-center justify-between gap-2">
                            <div className="min-w-0">
                              <div className="truncate text-[12px]">
                                {key.name}
                              </div>
                              <div className="font-mono text-[10px] text-mut">
                                {key.prefix}…
                                {key.last_used_at
                                  ? ` · used ${formatRelativeTime(key.last_used_at)}`
                                  : ' · never used'}
                              </div>
                            </div>
                            <Button
                              type="button"
                              variant="outline"
                              size="sm"
                              disabled={
                                revokeKeyMutation.isPending &&
                                revokeKeyMutation.variables?.keyId === key.id
                              }
                              onClick={() => {
                                if (!selected) return
                                revokeKeyMutation.mutate({
                                  accountId: selected.id,
                                  keyId: key.id,
                                })
                              }}
                            >
                              Revoke
                            </Button>
                          </div>
                          {rowErrors[key.id] ? (
                            <p className="text-[10.5px] text-bad" role="alert">
                              {rowErrors[key.id]}
                            </p>
                          ) : null}
                        </li>
                      ))}
                    </ul>
                  ) : null}
                </div>

                {createdKey?.key ? (
                  <Card>
                    <CardContent className="space-y-2 p-3">
                      <div className="text-[12px] font-medium">
                        New API key for {createdKey.name}
                      </div>
                      <p className="text-[11px] text-mut">
                        This key is shown once. Copy it now; it cannot be viewed
                        again.
                      </p>
                      <div className="flex flex-wrap gap-2">
                        <Input
                          readOnly
                          aria-label="New API key"
                          value={createdKey.key}
                          className="min-w-0 flex-1 font-mono text-[11px]"
                          onFocus={(event) => event.target.select()}
                        />
                        <CopyButton value={createdKey.key} label="Copy key" />
                      </div>
                    </CardContent>
                  </Card>
                ) : null}

                <form
                  onSubmit={handleCreateKey}
                  className="space-y-2 border-t border-line pt-3"
                >
                  <div className="space-y-1.5">
                    <Label htmlFor="new-key-name">Key name</Label>
                    <Input
                      id="new-key-name"
                      value={keyName}
                      onChange={(event) => setKeyName(event.target.value)}
                      placeholder="ci"
                    />
                  </div>
                  {keyError ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {keyError}
                    </p>
                  ) : null}
                  <Button
                    type="submit"
                    size="sm"
                    disabled={createKeyMutation.isPending}
                  >
                    {createKeyMutation.isPending ? 'Creating...' : 'Create key'}
                  </Button>
                </form>
              </>
            )}
          </div>
        </Drawer>
      ) : null}

      {deleteTarget ? (
        <ConfirmDialog
          title="Delete service account?"
          description={
            <p>
              Delete{' '}
              <span className="font-medium text-fg">{deleteTarget.name}</span>?
              Its API keys will stop working.
            </p>
          }
          confirmLabel="Delete service account"
          pendingLabel="Deleting..."
          pending={deleteMutation.isPending}
          error={deleteError}
          onCancel={() => {
            setDeleteTarget(null)
            setDeleteError(null)
          }}
          onConfirm={() => deleteMutation.mutate(deleteTarget.id)}
        />
      ) : null}
    </div>
  )
}
