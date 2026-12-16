import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import {
  createOwnApiKey,
  listOwnApiKeys,
  revokeOwnApiKey,
} from '../api'
import { useAuth } from '../auth'
import { ConfirmDialog, CopyButton } from '../components/people/peopleUi'
import { Badge } from '../components/ui/badge'
import { Button } from '../components/ui/button'
import { Card, CardContent } from '../components/ui/card'
import { Input } from '../components/ui/input'
import { Label } from '../components/ui/label'
import { useWhoami } from '../hooks/useWhoami'
import { formatDateTime, formatRelativeTime } from '../lib/format'
import {
  SETTINGS_PERMISSIONS,
  hasPermission,
} from '../lib/settings'
import type { CreateOwnApiKeyRequest, OwnApiKey } from '../types'

interface ApiKeyFormErrors {
  name?: string
  expiry?: string
}

function apiMessage(error: unknown, fallback: string): string {
  return error instanceof Error && error.message ? error.message : fallback
}

function expiryToIso(date: string): string | undefined | null {
  if (date === '') return undefined
  const parsed = Date.parse(`${date}T23:59:59Z`)
  if (Number.isNaN(parsed)) return null
  return new Date(parsed).toISOString()
}

export function ApiKeysPage() {
  const { apiKey } = useAuth()
  const whoamiQuery = useWhoami()
  const queryClient = useQueryClient()
  const canManage = hasPermission(
    whoamiQuery.data,
    SETTINGS_PERMISSIONS.apiKeysManageOwn,
  )
  const [showForm, setShowForm] = useState(false)
  const [name, setName] = useState('')
  const [expiryDate, setExpiryDate] = useState('')
  const [fieldErrors, setFieldErrors] = useState<ApiKeyFormErrors>({})
  const [formError, setFormError] = useState<string | null>(null)
  const [createdKey, setCreatedKey] = useState<OwnApiKey | null>(null)
  const [revokeTarget, setRevokeTarget] = useState<OwnApiKey | null>(null)
  const [revokeError, setRevokeError] = useState<string | null>(null)

  const keysQuery = useQuery({
    queryKey: ['own-api-keys', apiKey],
    queryFn: () => listOwnApiKeys(apiKey ?? ''),
    enabled: apiKey !== null && canManage,
  })

  const createMutation = useMutation({
    mutationFn: (request: CreateOwnApiKeyRequest) =>
      createOwnApiKey(apiKey ?? '', request),
    onSuccess: (result) => {
      setCreatedKey(result)
      setShowForm(false)
      setName('')
      setExpiryDate('')
      setFieldErrors({})
      setFormError(null)
      void queryClient.invalidateQueries({
        queryKey: ['own-api-keys', apiKey],
      })
    },
    onError: (cause) => {
      setFormError(apiMessage(cause, 'Could not create the API key.'))
    },
  })

  const revokeMutation = useMutation({
    mutationFn: (key: OwnApiKey) => revokeOwnApiKey(apiKey ?? '', key.id),
    onSuccess: (_result, key) => {
      setRevokeTarget(null)
      setRevokeError(null)
      setCreatedKey((current) => (current?.id === key.id ? null : current))
      void queryClient.invalidateQueries({
        queryKey: ['own-api-keys', apiKey],
      })
    },
    onError: (cause) => {
      setRevokeError(apiMessage(cause, 'Could not revoke the API key.'))
    },
  })

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const trimmed = name.trim()
    const errors: ApiKeyFormErrors = {}
    if (trimmed === '') {
      errors.name = 'Enter a key name.'
    } else if (trimmed.length > 200) {
      errors.name = 'Key name is too long.'
    }
    const expiresAt = expiryToIso(expiryDate)
    if (expiresAt === null) {
      errors.expiry = 'Enter a valid date.'
    }
    if (Object.keys(errors).length > 0) {
      setFieldErrors(errors)
      setFormError('Fix the highlighted fields.')
      return
    }
    setFieldErrors({})
    setFormError(null)
    const request: CreateOwnApiKeyRequest = { name: trimmed }
    if (expiresAt) request.expires_at = expiresAt
    createMutation.mutate(request)
  }

  const keys = keysQuery.data ?? []

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Settings</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          API keys
        </h1>
        <p className="mt-1 max-w-2xl text-[12px] text-mut">
          Personal keys act as you when calling the API. A key is shown once
          when created; only its name, prefix and activity are listed here.
        </p>
      </div>

      {whoamiQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading...</p>
      ) : null}
      {whoamiQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {apiMessage(whoamiQuery.error, 'Could not load your permissions.')}
        </p>
      ) : null}
      {whoamiQuery.isSuccess && !canManage ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            You do not have permission to manage your API keys.
          </CardContent>
        </Card>
      ) : null}

      {canManage ? (
        <>
          <div className="flex flex-wrap items-center justify-between gap-2">
            <p className="text-[12px] text-mut">
              Revoke keys you no longer use. Revocation takes effect
              immediately.
            </p>
            {!showForm ? (
              <Button
                type="button"
                size="sm"
                onClick={() => {
                  setShowForm(true)
                  setFieldErrors({})
                  setFormError(null)
                }}
              >
                New API key
              </Button>
            ) : null}
          </div>

          {showForm ? (
            <Card>
              <CardContent className="p-4">
                <form onSubmit={handleSubmit} className="space-y-4">
                  <div className="grid gap-4 sm:grid-cols-2">
                    <div className="space-y-1.5">
                      <Label htmlFor="api-key-name">Key name</Label>
                      <Input
                        id="api-key-name"
                        value={name}
                        onChange={(event) => setName(event.target.value)}
                        placeholder="ci"
                        autoFocus
                      />
                      {fieldErrors.name ? (
                        <p className="text-[11px] text-bad" role="alert">
                          {fieldErrors.name}
                        </p>
                      ) : null}
                    </div>
                    <div className="space-y-1.5">
                      <Label htmlFor="api-key-expiry">
                        Expiry (optional)
                      </Label>
                      <Input
                        id="api-key-expiry"
                        type="date"
                        value={expiryDate}
                        onChange={(event) =>
                          setExpiryDate(event.target.value)
                        }
                      />
                      <p className="text-[10.5px] text-mut">
                        Stops working at the end of this day (UTC). Leave
                        empty for no expiry.
                      </p>
                      {fieldErrors.expiry ? (
                        <p className="text-[11px] text-bad" role="alert">
                          {fieldErrors.expiry}
                        </p>
                      ) : null}
                    </div>
                  </div>
                  {formError ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {formError}
                    </p>
                  ) : null}
                  <div className="flex flex-wrap gap-2">
                    <Button
                      type="submit"
                      size="sm"
                      disabled={createMutation.isPending}
                    >
                      {createMutation.isPending ? 'Creating...' : 'Create key'}
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      disabled={createMutation.isPending}
                      onClick={() => {
                        setShowForm(false)
                        setName('')
                        setExpiryDate('')
                        setFieldErrors({})
                        setFormError(null)
                      }}
                    >
                      Cancel
                    </Button>
                  </div>
                </form>
              </CardContent>
            </Card>
          ) : null}

          {createdKey?.key ? (
            <Card>
              <CardContent className="space-y-2 p-3">
                <div className="flex flex-wrap items-start justify-between gap-2">
                  <div className="text-[12px] font-medium">
                    New API key: {createdKey.name}
                  </div>
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    onClick={() => setCreatedKey(null)}
                  >
                    Done
                  </Button>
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

          {keysQuery.isPending ? (
            <p className="text-[12px] text-mut">Loading API keys...</p>
          ) : null}
          {keysQuery.isError ? (
            <p className="text-[12px] text-bad" role="alert">
              {apiMessage(keysQuery.error, 'Failed to load API keys.')}
            </p>
          ) : null}
          {keysQuery.isSuccess && keys.length === 0 ? (
            <Card>
              <CardContent className="p-4 text-[12px] text-mut">
                No API keys yet.
              </CardContent>
            </Card>
          ) : null}

          {keys.map((key) => (
            <Card key={key.id} role="group" aria-label={`API key ${key.name}`}>
              <CardContent className="space-y-3 p-4">
                <div className="flex flex-wrap items-start justify-between gap-2">
                  <div className="min-w-0 space-y-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <h2 className="text-[13px] font-medium tracking-[-0.02em] break-all">
                        {key.name}
                      </h2>
                      {key.current ? (
                        <Badge variant="outline">this session</Badge>
                      ) : null}
                    </div>
                    <div className="font-mono text-[10.5px] text-mut">
                      {key.prefix}…
                    </div>
                  </div>
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    onClick={() => {
                      setRevokeError(null)
                      setRevokeTarget(key)
                    }}
                  >
                    Revoke
                  </Button>
                </div>
                <div className="grid gap-3 sm:grid-cols-3">
                  <div className="space-y-1">
                    <div className="label-mono">Created</div>
                    <div className="font-mono text-[10.5px] text-mut">
                      {formatDateTime(key.created_at)}
                    </div>
                  </div>
                  <div className="space-y-1">
                    <div className="label-mono">Last used</div>
                    <div className="font-mono text-[10.5px] text-mut">
                      {key.last_used_at
                        ? formatRelativeTime(key.last_used_at)
                        : 'never'}
                    </div>
                  </div>
                  <div className="space-y-1">
                    <div className="label-mono">Expires</div>
                    <div className="font-mono text-[10.5px] text-mut">
                      {key.expires_at
                        ? formatDateTime(key.expires_at)
                        : 'Never'}
                    </div>
                  </div>
                </div>
              </CardContent>
            </Card>
          ))}
        </>
      ) : null}

      {revokeTarget ? (
        <ConfirmDialog
          title="Revoke API key?"
          description={
            <div className="space-y-1.5">
              <p>
                Revoke{' '}
                <span className="font-medium text-fg">{revokeTarget.name}</span>
                ? Requests using it will stop working immediately.
              </p>
              {revokeTarget.current ? (
                <p>
                  This is the key this browser session is using, so revoking
                  it will sign you out.
                </p>
              ) : null}
            </div>
          }
          confirmLabel="Revoke key"
          pendingLabel="Revoking..."
          pending={revokeMutation.isPending}
          error={revokeError}
          onCancel={() => {
            setRevokeTarget(null)
            setRevokeError(null)
          }}
          onConfirm={() => revokeMutation.mutate(revokeTarget)}
        />
      ) : null}
    </div>
  )
}
