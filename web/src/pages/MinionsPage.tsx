import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link, useNavigate, useParams } from '@tanstack/react-router'
import { useMemo, useState, type FormEvent } from 'react'
import { createMinion, listMinions, listModels } from '../api'
import { useAuth } from '../auth'
import { ModelPicker } from '../components/ModelPicker'
import { Badge } from '../components/ui/badge'
import { Button } from '../components/ui/button'
import { Card, CardContent } from '../components/ui/card'
import { Input } from '../components/ui/input'
import { Label } from '../components/ui/label'
import { Textarea } from '../components/ui/textarea'
import { useWhoami } from '../hooks/useWhoami'
import {
  describeMinionAccess,
  validateMinionGeneralForm,
  type MinionGeneralFormErrors,
} from '../lib/minions'
import { modelOptionsFromModels } from '../lib/model'
import {
  SETTINGS_PERMISSIONS,
  hasPermission,
} from '../lib/settings'

export function MinionsPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const whoamiQuery = useWhoami()
  const canManage = hasPermission(
    whoamiQuery.data,
    SETTINGS_PERMISSIONS.serviceAccountsManage,
  )
  const [formOpen, setFormOpen] = useState(false)
  const [name, setName] = useState('')
  const [description, setDescription] = useState('')
  const [defaultModel, setDefaultModel] = useState('')
  const [fieldErrors, setFieldErrors] = useState<MinionGeneralFormErrors>({})
  const [formError, setFormError] = useState<string | null>(null)

  const minionsQuery = useQuery({
    queryKey: ['minions', apiKey],
    queryFn: () => listMinions(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const modelsQuery = useQuery({
    queryKey: ['models', apiKey],
    queryFn: () => listModels(apiKey ?? ''),
    enabled: apiKey !== null && formOpen,
  })

  const modelOptions = useMemo(
    () => modelOptionsFromModels(modelsQuery.data ?? []),
    [modelsQuery.data],
  )

  const createMutation = useMutation({
    mutationFn: () =>
      createMinion(apiKey ?? '', {
        name: name.trim(),
        description,
        default_model: defaultModel.trim() === '' ? null : defaultModel.trim(),
      }),
    onSuccess: (created) => {
      setFormOpen(false)
      setName('')
      setDescription('')
      setDefaultModel('')
      setFieldErrors({})
      setFormError(null)
      void queryClient.invalidateQueries({ queryKey: ['minions', apiKey] })
      void navigate({
        to: '/p/$slug/settings/minions/$minionId',
        params: { slug, minionId: created.id },
      })
    },
    onError: (cause) => {
      setFormError(
        cause instanceof Error ? cause.message : 'Could not create the minion.',
      )
    },
  })

  function openForm() {
    setFormOpen(true)
    setName('')
    setDescription('')
    setDefaultModel('')
    setFieldErrors({})
    setFormError(null)
  }

  function closeForm() {
    setFormOpen(false)
    setFieldErrors({})
    setFormError(null)
  }

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const errors = validateMinionGeneralForm({
      name,
      description,
      defaultModel,
      instructions: '',
    })
    if (Object.keys(errors).length > 0) {
      setFieldErrors(errors)
      return
    }
    setFieldErrors({})
    setFormError(null)
    createMutation.mutate()
  }

  const minions = minionsQuery.data ?? []

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          <div className="label-mono">Organisation</div>
          <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
            Minions
          </h1>
          <p className="mt-1 max-w-3xl text-[12px] text-mut">
            Non-human identities that shared work runs as, with their own
            credentials, secrets, computers and standing instructions.
          </p>
        </div>
        {canManage && !formOpen ? (
          <Button type="button" size="sm" onClick={openForm}>
            New minion
          </Button>
        ) : null}
      </div>

      {formOpen ? (
        <Card>
          <CardContent className="space-y-4 p-4">
            <div>
              <h2 className="text-[14px] font-medium tracking-[-0.03em]">
                New minion
              </h2>
              <p className="mt-0.5 text-[11px] text-mut">
                You will be able to use it and edit the rest of its settings
                after creating it.
              </p>
            </div>
            <form onSubmit={handleSubmit} className="space-y-4">
              <div className="grid gap-4 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label htmlFor="new-minion-name">Name</Label>
                  <Input
                    id="new-minion-name"
                    value={name}
                    onChange={(event) => setName(event.target.value)}
                    placeholder="release"
                    autoComplete="off"
                  />
                  {fieldErrors.name ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {fieldErrors.name}
                    </p>
                  ) : null}
                </div>
                <div className="space-y-1.5">
                  <Label>Default model</Label>
                  <div>
                    <ModelPicker
                      models={modelOptions}
                      model={defaultModel}
                      onChange={setDefaultModel}
                      pending={modelsQuery.isPending}
                      allowNone
                      ariaLabel="Default model"
                      placement="down"
                    />
                  </div>
                  {fieldErrors.default_model ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {fieldErrors.default_model}
                    </p>
                  ) : null}
                </div>
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="new-minion-description">Description</Label>
                <Textarea
                  id="new-minion-description"
                  rows={2}
                  value={description}
                  onChange={(event) => setDescription(event.target.value)}
                  placeholder="What this minion is for"
                />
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
                  {createMutation.isPending ? 'Creating...' : 'Create minion'}
                </Button>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  disabled={createMutation.isPending}
                  onClick={closeForm}
                >
                  Cancel
                </Button>
              </div>
            </form>
          </CardContent>
        </Card>
      ) : null}

      {minionsQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading minions...</p>
      ) : null}
      {minionsQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {minionsQuery.error instanceof Error
            ? minionsQuery.error.message
            : 'Failed to load minions.'}
        </p>
      ) : null}
      {minionsQuery.isSuccess && minions.length === 0 ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            No minions you can use yet.
          </CardContent>
        </Card>
      ) : null}

      <div className="space-y-2">
        {minions.map((minion) => (
          <Card key={minion.id} role="group" aria-label={`Minion ${minion.name}`}>
            <Link
              to="/p/$slug/settings/minions/$minionId"
              params={{ slug, minionId: minion.id }}
              className="block space-y-2 rounded-[6px] p-4 outline-none transition-colors hover:bg-panel2 focus-visible:ring-1 focus-visible:ring-acc"
            >
              <div className="flex flex-wrap items-center gap-2">
                <h2 className="text-[13px] font-medium tracking-[-0.02em]">
                  {minion.name}
                </h2>
                {minion.is_default ? <Badge>Default</Badge> : null}
                {minion.locked ? (
                  <Badge variant="warning" aria-label="Locked">
                    locked
                  </Badge>
                ) : null}
              </div>
              <p className="text-[12px] text-mut">
                {minion.description || 'No description.'}
              </p>
              <div className="flex flex-wrap gap-x-4 gap-y-1 font-mono text-[10.5px] text-mut">
                <span>
                  model: {minion.default_model ?? 'none'}
                </span>
                <span>who can use: {describeMinionAccess(minion)}</span>
              </div>
            </Link>
          </Card>
        ))}
      </div>
    </div>
  )
}
