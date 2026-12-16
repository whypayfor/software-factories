import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import {
  createSecret,
  deleteSecret,
  listSecrets,
  updateSecret,
} from '../api'
import { useAuth } from '../auth'
import { ConfirmDialog } from '../components/people/peopleUi'
import { Badge } from '../components/ui/badge'
import { Button } from '../components/ui/button'
import { Card, CardContent } from '../components/ui/card'
import { Chip } from '../components/ui/chip'
import { Input } from '../components/ui/input'
import { Label } from '../components/ui/label'
import { SegmentedControl } from '../components/ui/segmented'
import { Tabs, type TabItem } from '../components/ui/tabs'
import { Textarea } from '../components/ui/textarea'
import { useWhoami } from '../hooks/useWhoami'
import {
  SETTINGS_PERMISSIONS,
  hasPermission,
} from '../lib/settings'
import {
  describeSecretInjection,
  describeSecretLastUsed,
  injectionFormValues,
  mapSecretApiError,
  overriddenOrgSecretIds,
  validateSecretForm,
  type SecretFormErrors,
  type SecretFormMode,
  type SecretFormValues,
  type SecretInjectionKind,
} from '../lib/secrets'
import type { SecretRecord, UpdateSecretRequest } from '../types'

type SecretScope = 'personal' | 'org'

interface SecretFormState extends SecretFormValues {
  mode: SecretFormMode
  scope: SecretScope
  editingId: string | null
}

function formValues(form: SecretFormState): SecretFormValues {
  return {
    name: form.name,
    value: form.value,
    hosts: form.hosts,
    injectionKind: form.injectionKind,
    header: form.header,
    prefix: form.prefix,
    username: form.username,
  }
}

function apiMessage(error: unknown, fallback: string): string {
  return error instanceof Error && error.message ? error.message : fallback
}

export function SecretsPage() {
  const { apiKey } = useAuth()
  const whoamiQuery = useWhoami()
  const queryClient = useQueryClient()
  const canManageOrg = hasPermission(
    whoamiQuery.data,
    SETTINGS_PERMISSIONS.secretsManage,
  )
  const [scope, setScope] = useState<SecretScope>('personal')
  const [form, setForm] = useState<SecretFormState | null>(null)
  const [fieldErrors, setFieldErrors] = useState<SecretFormErrors>({})
  const [formError, setFormError] = useState<string | null>(null)
  const [deleteTarget, setDeleteTarget] = useState<{
    secret: SecretRecord
    scope: SecretScope
  } | null>(null)
  const [deleteError, setDeleteError] = useState<string | null>(null)

  const personalQuery = useQuery({
    queryKey: ['secrets', apiKey, 'me'],
    queryFn: () => listSecrets(apiKey ?? '', 'me'),
    enabled: apiKey !== null,
  })

  const orgQuery = useQuery({
    queryKey: ['secrets', apiKey, 'org'],
    queryFn: () => listSecrets(apiKey ?? '', 'org'),
    enabled: apiKey !== null && canManageOrg,
  })

  const personalSecrets = personalQuery.data ?? []
  const orgSecrets = orgQuery.data ?? []
  const overriddenOrgIds = overriddenOrgSecretIds(orgSecrets, personalSecrets)
  const activeScope: SecretScope = scope === 'org' && canManageOrg ? 'org' : 'personal'
  const activeSecrets = activeScope === 'org' ? orgSecrets : personalSecrets
  const activeQuery = activeScope === 'org' ? orgQuery : personalQuery

  const saveMutation = useMutation({
    mutationFn: async () => {
      if (!form) throw new Error('No secret form is open.')
      const result = validateSecretForm(formValues(form), form.mode)
      if (!result.ok) throw new Error('Fix the highlighted fields.')
      const owner = form.scope === 'org' ? 'org' : 'me'
      if (form.mode === 'create') {
        return createSecret(apiKey ?? '', owner, {
          name: result.payload.name,
          value: result.payload.value,
          hosts: result.payload.hosts,
          injection: result.payload.injection,
        })
      }
      const request: UpdateSecretRequest = {
        hosts: result.payload.hosts,
        injection: result.payload.injection,
      }
      if (result.payload.value !== '') request.value = result.payload.value
      return updateSecret(apiKey ?? '', form.editingId ?? '', request)
    },
    onSuccess: () => {
      setForm(null)
      setFieldErrors({})
      setFormError(null)
      void queryClient.invalidateQueries({ queryKey: ['secrets', apiKey] })
    },
    onError: (cause) => {
      const mapping = mapSecretApiError(cause)
      setFieldErrors(mapping.errors)
      setFormError(mapping.formError)
    },
    onSettled: () => {
      setForm((current) => (current ? { ...current, value: '' } : current))
    },
  })

  const deleteMutation = useMutation({
    mutationFn: (variables: { secret: SecretRecord }) =>
      deleteSecret(apiKey ?? '', variables.secret.id),
    onSuccess: (_result, variables) => {
      setDeleteTarget(null)
      setDeleteError(null)
      setForm((current) =>
        current?.editingId === variables.secret.id ? null : current,
      )
      void queryClient.invalidateQueries({ queryKey: ['secrets', apiKey] })
    },
    onError: (cause) => {
      setDeleteError(apiMessage(cause, 'Could not delete the secret.'))
    },
  })

  function openCreate(nextScope: SecretScope) {
    setFieldErrors({})
    setFormError(null)
    setForm({
      mode: 'create',
      scope: nextScope,
      editingId: null,
      name: '',
      value: '',
      hosts: '',
      injectionKind: 'bearer',
      header: 'x-api-key',
      prefix: '',
      username: '',
    })
  }

  function openEdit(secret: SecretRecord, secretScope: SecretScope) {
    setFieldErrors({})
    setFormError(null)
    setForm({
      mode: 'edit',
      scope: secretScope,
      editingId: secret.id,
      name: secret.name,
      value: '',
      hosts: secret.hosts.join('\n'),
      ...injectionFormValues(secret.injection),
    })
  }

  function closeForm() {
    setForm(null)
    setFieldErrors({})
    setFormError(null)
  }

  function changeScope(next: SecretScope) {
    setScope(next)
    closeForm()
  }

  function updateForm(patch: Partial<SecretFormState>) {
    setForm((current) => (current ? { ...current, ...patch } : current))
  }

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (!form) return
    const result = validateSecretForm(formValues(form), form.mode)
    if (!result.ok) {
      setFieldErrors(result.errors)
      setFormError('Fix the highlighted fields.')
      return
    }
    setFieldErrors({})
    setFormError(null)
    saveMutation.mutate()
  }

  const items: TabItem<SecretScope>[] = [
    {
      value: 'personal',
      label: 'Personal',
      count: personalQuery.data?.length,
      quietCount: true,
    },
  ]
  if (canManageOrg) {
    items.push({
      value: 'org',
      label: 'Organisation',
      count: orgQuery.data?.length,
      quietCount: true,
    })
  }

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Identity</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Secrets
        </h1>
        <p className="mt-1 max-w-3xl text-[12px] text-mut">
          Secrets never enter a computer. They are added by the node to
          requests for the hosts listed. A host that echoes request headers
          back would reveal the secret, so bind secrets only to hosts you
          trust.
        </p>
      </div>

      <Card>
        <CardContent className="space-y-2 p-3">
          <div className="label-mono">How it works</div>
          <p className="text-[12px] text-mut">
            Values are write-only: once saved they cannot be viewed again.
            Personal secrets apply only to you; organisation secrets apply to
            everyone in the organisation until overridden by a personal secret
            of the same name.
          </p>
        </CardContent>
      </Card>

      <div className="space-y-3">
        <Tabs
          items={items}
          value={activeScope}
          onChange={changeScope}
          ariaLabel="Secret scopes"
        />

        <div className="flex flex-wrap items-center justify-between gap-2">
          <p className="text-[12px] text-mut">
            {activeScope === 'personal'
              ? 'Only you can see and use these secrets.'
              : 'Shared by everyone in this organisation unless they override the name personally.'}
          </p>
          {!form ? (
            <Button
              type="button"
              size="sm"
              onClick={() => openCreate(activeScope)}
            >
              New secret
            </Button>
          ) : null}
        </div>

        {form ? (
          <Card>
            <CardContent className="space-y-4 p-4">
              <div>
                <h2 className="text-[14px] font-medium tracking-[-0.03em]">
                  {form.mode === 'create' ? 'Add secret' : 'Edit secret'}
                </h2>
                <p className="mt-0.5 text-[11px] text-mut">
                  {form.scope === 'org'
                    ? 'Organisation secret'
                    : 'Personal secret'}
                </p>
              </div>
              <form onSubmit={handleSubmit} className="space-y-4">
                <div className="grid gap-4 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label htmlFor="secret-name">Name</Label>
                    <Input
                      id="secret-name"
                      value={form.name}
                      disabled={form.mode === 'edit'}
                      onChange={(event) =>
                        updateForm({ name: event.target.value })
                      }
                      placeholder="GITHUB_TOKEN"
                      autoComplete="off"
                      spellCheck={false}
                    />
                    {form.mode === 'edit' ? (
                      <p className="text-[10.5px] text-mut">
                        Names cannot be changed after creation.
                      </p>
                    ) : (
                      <p className="text-[10.5px] text-mut">
                        Uppercase letters, digits and underscores, matching
                        {' '}
                        {'^[A-Z_][A-Z0-9_]{0,127}$'}.
                      </p>
                    )}
                    {fieldErrors.name ? (
                      <p className="text-[11px] text-bad" role="alert">
                        {fieldErrors.name}
                      </p>
                    ) : null}
                  </div>
                  <div className="space-y-1.5">
                    <Label htmlFor="secret-value">Value</Label>
                    <Input
                      id="secret-value"
                      type="password"
                      autoComplete="off"
                      value={form.value}
                      onChange={(event) =>
                        updateForm({ value: event.target.value })
                      }
                      placeholder={
                        form.mode === 'edit'
                          ? 'Leave empty to keep the current value'
                          : 'Paste the secret value'
                      }
                    />
                    <p className="text-[10.5px] text-mut">
                      {form.mode === 'edit'
                        ? 'Leave empty to keep the current value.'
                        : 'Never shown again after saving.'}
                    </p>
                    {fieldErrors.value ? (
                      <p className="text-[11px] text-bad" role="alert">
                        {fieldErrors.value}
                      </p>
                    ) : null}
                  </div>
                </div>

                <div className="space-y-1.5">
                  <Label htmlFor="secret-hosts">Hosts</Label>
                  <Textarea
                    id="secret-hosts"
                    rows={3}
                    value={form.hosts}
                    onChange={(event) =>
                      updateForm({ hosts: event.target.value })
                    }
                    placeholder={'api.github.com\n*.githubusercontent.com'}
                    spellCheck={false}
                  />
                  <p className="text-[10.5px] text-mut">
                    One per line. Exact host names or *. wildcards.
                  </p>
                  {fieldErrors.hosts ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {fieldErrors.hosts}
                    </p>
                  ) : null}
                </div>

                <div className="space-y-3">
                  <div className="label-mono">Injection</div>
                  <SegmentedControl
                    ariaLabel="Injection kind"
                    value={form.injectionKind}
                    onChange={(next: SecretInjectionKind) =>
                      updateForm({ injectionKind: next })
                    }
                    options={[
                      { value: 'bearer', label: 'Bearer' },
                      { value: 'header', label: 'Header' },
                      { value: 'basic_auth', label: 'Basic auth' },
                    ]}
                  />
                  {form.injectionKind === 'bearer' ? (
                    <p className="text-[11px] text-mut">
                      Sends Authorization: Bearer followed by the value.
                    </p>
                  ) : null}
                  {form.injectionKind === 'header' ? (
                    <div className="grid gap-4 sm:grid-cols-2">
                      <div className="space-y-1.5">
                        <Label htmlFor="secret-header">Header name</Label>
                        <Input
                          id="secret-header"
                          value={form.header}
                          onChange={(event) =>
                            updateForm({ header: event.target.value })
                          }
                          placeholder="x-api-key"
                          autoComplete="off"
                          spellCheck={false}
                        />
                        {fieldErrors.header ? (
                          <p className="text-[11px] text-bad" role="alert">
                            {fieldErrors.header}
                          </p>
                        ) : null}
                      </div>
                      <div className="space-y-1.5">
                        <Label htmlFor="secret-prefix">
                          Prefix (optional)
                        </Label>
                        <Input
                          id="secret-prefix"
                          value={form.prefix}
                          onChange={(event) =>
                            updateForm({ prefix: event.target.value })
                          }
                          placeholder="Token "
                          autoComplete="off"
                        />
                        {fieldErrors.prefix ? (
                          <p className="text-[11px] text-bad" role="alert">
                            {fieldErrors.prefix}
                          </p>
                        ) : null}
                      </div>
                    </div>
                  ) : null}
                  {form.injectionKind === 'basic_auth' ? (
                    <div className="space-y-1.5 sm:max-w-sm">
                      <Label htmlFor="secret-username">Username</Label>
                      <Input
                        id="secret-username"
                        value={form.username}
                        onChange={(event) =>
                          updateForm({ username: event.target.value })
                        }
                        placeholder="git"
                        autoComplete="off"
                        spellCheck={false}
                      />
                      {fieldErrors.username ? (
                        <p className="text-[11px] text-bad" role="alert">
                          {fieldErrors.username}
                        </p>
                      ) : null}
                    </div>
                  ) : null}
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
                    disabled={saveMutation.isPending}
                  >
                    {saveMutation.isPending
                      ? 'Saving...'
                      : form.mode === 'create'
                        ? 'Create secret'
                        : 'Save changes'}
                  </Button>
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    disabled={saveMutation.isPending}
                    onClick={closeForm}
                  >
                    Cancel
                  </Button>
                </div>
              </form>
            </CardContent>
          </Card>
        ) : null}

        {activeQuery.isPending ? (
          <p className="text-[12px] text-mut">Loading secrets...</p>
        ) : null}
        {activeQuery.isError ? (
          <p className="text-[12px] text-bad" role="alert">
            {apiMessage(activeQuery.error, 'Failed to load secrets.')}
          </p>
        ) : null}
        {activeQuery.isSuccess && activeSecrets.length === 0 ? (
          <Card>
            <CardContent className="p-4 text-[12px] text-mut">
              {activeScope === 'personal'
                ? 'No personal secrets yet.'
                : 'No organisation secrets yet.'}
            </CardContent>
          </Card>
        ) : null}

        {activeSecrets.map((secret) => {
          const overridden =
            activeScope === 'org' && overriddenOrgIds.has(secret.id)
          return (
            <Card
              key={secret.id}
              role="group"
              aria-label={`Secret ${secret.name}`}
            >
              <CardContent className="space-y-3 p-4">
                <div className="flex flex-wrap items-start justify-between gap-2">
                  <div className="min-w-0 space-y-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <h2 className="font-mono text-[12px] font-medium break-all">
                        {secret.name}
                      </h2>
                      {overridden ? (
                        <Badge variant="warning">
                          overridden by your personal secret
                        </Badge>
                      ) : null}
                    </div>
                  </div>
                  <div className="flex flex-wrap gap-1.5">
                    {form?.editingId === secret.id ? null : (
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        onClick={() => openEdit(secret, activeScope)}
                      >
                        Edit
                      </Button>
                    )}
                    <Button
                      type="button"
                      variant="destructive"
                      size="sm"
                      onClick={() => {
                        setDeleteError(null)
                        setDeleteTarget({ secret, scope: activeScope })
                      }}
                    >
                      Delete
                    </Button>
                  </div>
                </div>
                <div className="grid gap-3 sm:grid-cols-3">
                  <div className="space-y-1">
                    <div className="label-mono">Hosts</div>
                    <div className="flex flex-wrap gap-1">
                      {secret.hosts.map((host) => (
                        <Chip key={host}>{host}</Chip>
                      ))}
                    </div>
                  </div>
                  <div className="space-y-1">
                    <div className="label-mono">Attached</div>
                    <div className="text-[11.5px] text-fg break-words">
                      {describeSecretInjection(secret.injection)}
                    </div>
                  </div>
                  <div className="space-y-1">
                    <div className="label-mono">Last used</div>
                    <div className="font-mono text-[10.5px] text-mut">
                      {describeSecretLastUsed(secret.last_used_at)}
                    </div>
                  </div>
                </div>
              </CardContent>
            </Card>
          )
        })}
      </div>

      {deleteTarget ? (
        <ConfirmDialog
          title="Delete secret?"
          description={
            <p>
              Delete{' '}
              <span className="font-medium text-fg">
                {deleteTarget.secret.name}
              </span>
              ? Requests to its bound hosts will no longer include it.
            </p>
          }
          confirmLabel="Delete secret"
          pendingLabel="Deleting..."
          pending={deleteMutation.isPending}
          error={deleteError}
          onCancel={() => {
            setDeleteTarget(null)
            setDeleteError(null)
          }}
          onConfirm={() => deleteMutation.mutate({ secret: deleteTarget.secret })}
        />
      ) : null}
    </div>
  )
}
