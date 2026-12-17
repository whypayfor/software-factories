import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useId, useState, type FormEvent, type ReactNode } from 'react'
import { createSecret, deleteSecret, updateSecret } from '../../api'
import { useAuth } from '../../auth'
import {
  describeSecretInjection,
  describeSecretLastUsed,
  injectionFormValues,
  mapSecretApiError,
  validateSecretForm,
  type SecretFormErrors,
  type SecretFormMode,
  type SecretFormValues,
  type SecretInjectionKind,
} from '../../lib/secrets'
import type { SecretOwner, SecretRecord, UpdateSecretRequest } from '../../types'
import { ConfirmDialog } from '../people/peopleUi'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Chip } from '../ui/chip'
import { Input } from '../ui/input'
import { Label } from '../ui/label'
import { SegmentedControl } from '../ui/segmented'
import { Textarea } from '../ui/textarea'

interface SecretFormState extends SecretFormValues {
  mode: SecretFormMode
  editingId: string | null
}

interface SecretManagerProps {
  owner: SecretOwner
  secrets: SecretRecord[]
  pending: boolean
  error: unknown
  canManage: boolean
  description: string
  emptyText: string
  scopeLabel: string
  permissionMessage?: string
  badgeFor?: (secret: SecretRecord) => ReactNode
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

function SecretCard({
  secret,
  badge,
  editing,
  canManage,
  onEdit,
  onDelete,
}: {
  secret: SecretRecord
  badge?: ReactNode
  editing: boolean
  canManage: boolean
  onEdit: () => void
  onDelete: () => void
}) {
  return (
    <Card role="group" aria-label={`Secret ${secret.name}`}>
      <CardContent className="space-y-3 p-4">
        <div className="flex flex-wrap items-start justify-between gap-2">
          <div className="min-w-0 space-y-1">
            <div className="flex flex-wrap items-center gap-2">
              <h2 className="font-mono text-[12px] font-medium break-all">
                {secret.name}
              </h2>
              {badge}
            </div>
          </div>
          {canManage ? (
            <div className="flex flex-wrap gap-1.5">
              {editing ? null : (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={onEdit}
                >
                  Edit
                </Button>
              )}
              <Button
                type="button"
                variant="destructive"
                size="sm"
                onClick={onDelete}
              >
                Delete
              </Button>
            </div>
          ) : null}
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
}

export function SecretManager({
  owner,
  secrets,
  pending,
  error,
  canManage,
  description,
  emptyText,
  scopeLabel,
  permissionMessage = 'You do not have permission to manage these secrets.',
  badgeFor,
}: SecretManagerProps) {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const idPrefix = useId()
  const [form, setForm] = useState<SecretFormState | null>(null)
  const [fieldErrors, setFieldErrors] = useState<SecretFormErrors>({})
  const [formError, setFormError] = useState<string | null>(null)
  const [deleteTarget, setDeleteTarget] = useState<SecretRecord | null>(null)
  const [deleteError, setDeleteError] = useState<string | null>(null)

  const saveMutation = useMutation({
    mutationFn: async () => {
      if (!form) throw new Error('No secret form is open.')
      const result = validateSecretForm(formValues(form), form.mode)
      if (!result.ok) throw new Error('Fix the highlighted fields.')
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

  function openCreate() {
    setFieldErrors({})
    setFormError(null)
    setForm({
      mode: 'create',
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

  function openEdit(secret: SecretRecord) {
    setFieldErrors({})
    setFormError(null)
    setForm({
      mode: 'edit',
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

  if (!canManage) {
    return (
      <div className="space-y-3">
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            {permissionMessage}
          </CardContent>
        </Card>
        {secrets.map((secret) => (
          <SecretCard
            key={secret.id}
            secret={secret}
            badge={badgeFor ? badgeFor(secret) : undefined}
            editing={false}
            canManage={false}
            onEdit={() => undefined}
            onDelete={() => undefined}
          />
        ))}
      </div>
    )
  }

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <p className="text-[12px] text-mut">{description}</p>
        {!form ? (
          <Button type="button" size="sm" onClick={openCreate}>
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
              <p className="mt-0.5 text-[11px] text-mut">{scopeLabel}</p>
            </div>
            <form onSubmit={handleSubmit} className="space-y-4">
              <div className="grid gap-4 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label htmlFor={`${idPrefix}-name`}>Name</Label>
                  <Input
                    id={`${idPrefix}-name`}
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
                      Uppercase letters, digits and underscores, matching{' '}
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
                  <Label htmlFor={`${idPrefix}-value`}>Value</Label>
                  <Input
                    id={`${idPrefix}-value`}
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
                <Label htmlFor={`${idPrefix}-hosts`}>Hosts</Label>
                <Textarea
                  id={`${idPrefix}-hosts`}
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
                      <Label htmlFor={`${idPrefix}-header`}>Header name</Label>
                      <Input
                        id={`${idPrefix}-header`}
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
                      <Label htmlFor={`${idPrefix}-prefix`}>
                        Prefix (optional)
                      </Label>
                      <Input
                        id={`${idPrefix}-prefix`}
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
                    <Label htmlFor={`${idPrefix}-username`}>Username</Label>
                    <Input
                      id={`${idPrefix}-username`}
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

      {pending ? (
        <p className="text-[12px] text-mut">Loading secrets...</p>
      ) : null}
      {error ? (
        <p className="text-[12px] text-bad" role="alert">
          {apiMessage(error, 'Failed to load secrets.')}
        </p>
      ) : null}
      {!pending && !error && secrets.length === 0 ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            {emptyText}
          </CardContent>
        </Card>
      ) : null}

      {secrets.map((secret) => (
        <SecretCard
          key={secret.id}
          secret={secret}
          badge={badgeFor ? badgeFor(secret) : undefined}
          editing={form?.editingId === secret.id}
          canManage
          onEdit={() => openEdit(secret)}
          onDelete={() => {
            setDeleteError(null)
            setDeleteTarget(secret)
          }}
        />
      ))}

      {deleteTarget ? (
        <ConfirmDialog
          title="Delete secret?"
          description={
            <p>
              Delete{' '}
              <span className="font-medium text-fg">
                {deleteTarget.name}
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
          onConfirm={() => deleteMutation.mutate({ secret: deleteTarget })}
        />
      ) : null}
    </div>
  )
}
