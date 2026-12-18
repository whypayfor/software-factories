import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useRef, useState, type FormEvent } from 'react'
import {
  createInstanceProvider,
  deleteInstanceProvider,
  getProviderAccess,
  listInstanceProviders,
  setProviderAccess,
  testInstanceProvider,
  updateInstanceProvider,
} from '../api'
import { useAuth } from '../auth'
import { Badge } from '../components/ui/badge'
import { Button } from '../components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '../components/ui/card'
import { Input } from '../components/ui/input'
import { Label } from '../components/ui/label'
import { useWhoami } from '../hooks/useWhoami'
import {
  validateProviderForm,
  type ProviderFormErrors,
  type ProviderModelFormRow,
} from '../lib/providerForm'
import type {
  CreatableProviderKind,
  Provider,
  ProviderAccess,
  SetProviderAccessRequest,
  TestProviderResponse,
} from '../types'

interface FormRow extends ProviderModelFormRow {
  id: number
}

function formatPrice(value: number): string {
  if (Number.isInteger(value)) return value.toFixed(2)
  return value.toFixed(6).replace(/0+$/, '').replace(/\.$/, '')
}

function emptyRow(id: number): FormRow {
  return { id, model: '', input: '', cachedInput: '', output: '' }
}

interface OrgAccessDraft {
  orgId: string
  name: string
  slug: string
  enabled: boolean
  allModels: boolean
  models: string[]
}

function orgAccessDrafts(
  data: ProviderAccess,
  provider: Provider,
): OrgAccessDraft[] {
  const existing = new Map(data.orgs.map((row) => [row.org_id, row]))
  const providerModels = new Set(provider.models.map((model) => model.model))
  return data.available_orgs.map((org) => {
    const access = existing.get(org.id)
    return {
      orgId: org.id,
      name: org.name,
      slug: org.slug,
      enabled: access !== undefined,
      allModels: access ? access.models === null : true,
      models: (access?.models ?? []).filter((model) =>
        providerModels.has(model),
      ),
    }
  })
}

function ProviderAccessForm({
  apiKey,
  provider,
  initial,
}: {
  apiKey: string
  provider: Provider
  initial: ProviderAccess
}) {
  const queryClient = useQueryClient()
  const [allOrgs, setAllOrgs] = useState(initial.all_orgs)
  const [orgs, setOrgs] = useState<OrgAccessDraft[]>(() =>
    orgAccessDrafts(initial, provider),
  )
  const [error, setError] = useState<string | null>(null)

  const saveMutation = useMutation({
    mutationFn: (body: SetProviderAccessRequest) =>
      setProviderAccess(apiKey, provider.id, body),
    onSuccess: (data) => {
      setError(null)
      queryClient.setQueryData(
        ['provider-access', apiKey, provider.id],
        data,
      )
      void queryClient.invalidateQueries({
        queryKey: ['provider-access', apiKey, provider.id],
      })
    },
    onError: (cause) => {
      setError(cause instanceof Error ? cause.message : 'failed to save access')
    },
  })

  function updateOrg(orgId: string, patch: Partial<OrgAccessDraft>) {
    setOrgs((current) =>
      current.map((org) =>
        org.orgId === orgId ? { ...org, ...patch } : org,
      ),
    )
  }

  function toggleModel(orgId: string, model: string) {
    setOrgs((current) =>
      current.map((org) => {
        if (org.orgId !== orgId) return org
        const selected = org.models.includes(model)
          ? org.models.filter((item) => item !== model)
          : [...org.models, model]
        return { ...org, models: selected }
      }),
    )
  }

  function save() {
    const providerModels = new Set(
      provider.models.map((model) => model.model),
    )
    const body: SetProviderAccessRequest = {
      all_orgs: allOrgs,
      orgs: allOrgs
        ? []
        : orgs
            .filter((org) => org.enabled)
            .map((org) => ({
              org_id: org.orgId,
              models: org.allModels
                ? null
                : org.models.filter((model) => providerModels.has(model)),
            })),
    }
    saveMutation.mutate(body)
  }

  return (
    <div className="space-y-2">
      <label className="flex items-center gap-2 text-[12px] text-fg">
        <input
          type="checkbox"
          role="switch"
          aria-label="Every organisation"
          checked={allOrgs}
          onChange={(event) => setAllOrgs(event.target.checked)}
        />
        <span>Every organisation</span>
      </label>
      {allOrgs ? (
        <p className="text-[11px] text-mut">
          Usage of a provider shared with every organisation is charged to each
          organisation's prepaid credit, and an organisation with no credit is
          refused. Grant credit with sf server grant-credit, or give access to
          named organisations instead.
        </p>
      ) : null}
      {!allOrgs ? (
        <div className="space-y-2">
          {orgs.map((org) => (
            <div
              key={org.orgId}
              className="space-y-1.5 rounded-[4px] border border-line bg-bg p-2"
            >
              <label className="flex items-center gap-2 text-[12px] text-fg">
                <input
                  type="checkbox"
                  aria-label={`Allow ${org.name}`}
                  checked={org.enabled}
                  onChange={(event) =>
                    updateOrg(org.orgId, {
                      enabled: event.target.checked,
                    })
                  }
                />
                <span className="min-w-0 flex-1 break-all">{org.name}</span>
                <span className="font-mono text-[10px] text-mut">
                  {org.slug}
                </span>
              </label>
              {org.enabled ? (
                <div className="space-y-1.5 pl-5">
                  <label className="flex items-center gap-2 text-[11px] text-mut">
                    <input
                      type="checkbox"
                      aria-label={`All models for ${org.name}`}
                      checked={org.allModels}
                      onChange={(event) =>
                        updateOrg(org.orgId, {
                          allModels: event.target.checked,
                        })
                      }
                    />
                    <span>All models</span>
                  </label>
                  {!org.allModels ? (
                    <div className="flex flex-wrap gap-x-3 gap-y-1">
                      {provider.models.length === 0 ? (
                        <span className="text-[11px] text-mut">
                          No models configured.
                        </span>
                      ) : (
                        provider.models.map((model) => (
                          <label
                            key={model.model}
                            className="flex items-center gap-1.5 font-mono text-[10.5px] text-fg"
                          >
                            <input
                              type="checkbox"
                              aria-label={`${model.model} for ${org.name}`}
                              checked={org.models.includes(model.model)}
                              onChange={() =>
                                toggleModel(org.orgId, model.model)
                              }
                            />
                            <span>{model.model}</span>
                          </label>
                        ))
                      )}
                    </div>
                  ) : null}
                </div>
              ) : null}
            </div>
          ))}
        </div>
      ) : null}
      <div className="flex flex-wrap items-center gap-2">
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={saveMutation.isPending}
          onClick={save}
        >
          {saveMutation.isPending ? 'Saving...' : 'Save access'}
        </Button>
        {error ? (
          <p className="text-[11px] text-bad" role="alert">
            {error}
          </p>
        ) : null}
      </div>
    </div>
  )
}

function ProviderAccessSection({
  apiKey,
  provider,
}: {
  apiKey: string
  provider: Provider
}) {
  const accessQuery = useQuery({
    queryKey: ['provider-access', apiKey, provider.id],
    queryFn: () => getProviderAccess(apiKey, provider.id),
    enabled: apiKey !== '',
  })

  return (
    <div className="space-y-2 border-t border-line pt-3">
      <div className="label-mono">Access</div>
      {accessQuery.isPending ? (
        <p className="text-[11px] text-mut">Loading access...</p>
      ) : null}
      {accessQuery.isError ? (
        <p className="text-[11px] text-bad" role="alert">
          {accessQuery.error instanceof Error
            ? accessQuery.error.message
            : 'failed to load access'}
        </p>
      ) : null}
      {accessQuery.isSuccess ? (
        <ProviderAccessForm
          key={accessQuery.dataUpdatedAt}
          apiKey={apiKey}
          provider={provider}
          initial={accessQuery.data}
        />
      ) : null}
    </div>
  )
}

export function ProvidersPage() {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()

  const [showForm, setShowForm] = useState(false)
  const [name, setName] = useState('')
  const [kind, setKind] = useState<CreatableProviderKind>('openai-compatible')
  const [baseUrl, setBaseUrl] = useState('')
  const [apiKeyInput, setApiKeyInput] = useState('')
  const [rows, setRows] = useState<FormRow[]>([emptyRow(0)])
  const nextRowId = useRef(1)
  const [fieldErrors, setFieldErrors] = useState<ProviderFormErrors>({})
  const [formError, setFormError] = useState<string | null>(null)
  const [actionError, setActionError] = useState<string | null>(null)
  const [busyId, setBusyId] = useState<string | null>(null)
  const [testingId, setTestingId] = useState<string | null>(null)
  const [testResults, setTestResults] = useState<
    Record<string, TestProviderResponse>
  >({})

  const whoamiQuery = useWhoami()
  const canManage = whoamiQuery.data?.instance_admin === true
  const whoamiLoading = whoamiQuery.isPending

  const providersQuery = useQuery({
    queryKey: ['instance-providers', apiKey],
    queryFn: () => listInstanceProviders(apiKey ?? ''),
    enabled: apiKey !== null && canManage,
  })

  const createMutation = useMutation({
    mutationFn: createInstanceProvider.bind(null, apiKey ?? ''),
    onSuccess: () => {
      setShowForm(false)
      setName('')
      setKind('openai-compatible')
      setBaseUrl('')
      setApiKeyInput('')
      setRows([emptyRow(nextRowId.current++)])
      setFieldErrors({})
      setFormError(null)
      void queryClient.invalidateQueries({
        queryKey: ['instance-providers', apiKey],
      })
    },
  })

  function updateRow(id: number, field: keyof ProviderModelFormRow, value: string) {
    setRows((current) =>
      current.map((row) => (row.id === id ? { ...row, [field]: value } : row)),
    )
  }

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const result = validateProviderForm({
      name,
      kind,
      baseUrl,
      apiKey: apiKeyInput,
      models: rows.map((row) => ({
        model: row.model,
        input: row.input,
        cachedInput: row.cachedInput,
        output: row.output,
      })),
    })
    if (!result.ok) {
      setFieldErrors(result.errors)
      setFormError('Fix the highlighted fields.')
      return
    }
    setFieldErrors({})
    setFormError(null)
    createMutation.mutate(result.request)
  }

  async function runAction(id: string, action: () => Promise<unknown>) {
    setBusyId(id)
    setActionError(null)
    try {
      await action()
      await queryClient.invalidateQueries({
        queryKey: ['instance-providers', apiKey],
      })
    } catch (error) {
      setActionError(error instanceof Error ? error.message : 'action failed')
    } finally {
      setBusyId(null)
    }
  }

  async function handleTest(id: string) {
    setTestingId(id)
    setActionError(null)
    try {
      const result = await testInstanceProvider(apiKey ?? '', id)
      setTestResults((current) => ({ ...current, [id]: result }))
    } catch (error) {
      setTestResults((current) => ({
        ...current,
        [id]: {
          ok: false,
          message: error instanceof Error ? error.message : 'test failed',
        },
      }))
    } finally {
      setTestingId(null)
    }
  }

  const createError =
    formError ??
    (createMutation.isError
      ? createMutation.error instanceof Error
        ? createMutation.error.message
        : 'failed to create provider'
      : null)

  const providers = providersQuery.data ?? []

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Settings</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Model providers
        </h1>
      </div>

      {whoamiLoading ? (
        <p className="text-[12px] text-mut">Loading...</p>
      ) : null}
      {whoamiQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {whoamiQuery.error instanceof Error
            ? whoamiQuery.error.message
            : 'failed to load permissions'}
        </p>
      ) : null}
      {whoamiQuery.isSuccess && !canManage ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            Model providers are managed by an instance admin.
          </CardContent>
        </Card>
      ) : null}

      {canManage ? (
        <>
          <div className="flex flex-wrap items-center justify-between gap-2">
            <p className="text-[12px] text-mut">
              Connect a provider, set its model prices and test the connection.
            </p>
            {!showForm ? (
              <Button
                type="button"
                size="sm"
                onClick={() => setShowForm(true)}
              >
                Add provider
              </Button>
            ) : null}
          </div>

          {showForm ? (
            <Card>
              <CardHeader>
                <CardTitle className="text-[13px]">Add provider</CardTitle>
                <CardDescription>
                  The API key is stored encrypted and never shown again.
                </CardDescription>
              </CardHeader>
              <CardContent>
                <form onSubmit={handleSubmit} className="space-y-4">
                  <div className="grid gap-4 sm:grid-cols-2">
                    <div className="space-y-1.5">
                      <Label htmlFor="provider-name">Name</Label>
                      <Input
                        id="provider-name"
                        value={name}
                        onChange={(event) => setName(event.target.value)}
                        placeholder="openrouter"
                      />
                      {fieldErrors.name ? (
                        <p className="text-[11px] text-bad">{fieldErrors.name}</p>
                      ) : null}
                    </div>
                    <div className="space-y-1.5">
                      <Label htmlFor="provider-kind">Kind</Label>
                      <select
                        id="provider-kind"
                        value={kind}
                        onChange={(event) => {
                          const next = event.target
                            .value as CreatableProviderKind
                          setKind(next)
                          if (next !== 'openai-compatible') setBaseUrl('')
                        }}
                        className="h-8 w-full min-w-0 rounded-[4px] border border-line bg-panel px-2 text-[13px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc"
                      >
                        <option value="anthropic">Anthropic</option>
                        <option value="openai">OpenAI</option>
                        <option value="openai-compatible">
                          OpenAI-compatible
                        </option>
                      </select>
                    </div>
                  </div>

                  {kind === 'openai-compatible' ? (
                    <div className="space-y-1.5">
                      <Label htmlFor="provider-base-url">Base URL</Label>
                      <Input
                        id="provider-base-url"
                        value={baseUrl}
                        onChange={(event) => setBaseUrl(event.target.value)}
                        placeholder="https://openrouter.ai/api/v1"
                      />
                      {fieldErrors.baseUrl ? (
                        <p className="text-[11px] text-bad">
                          {fieldErrors.baseUrl}
                        </p>
                      ) : null}
                    </div>
                  ) : null}

                  <div className="space-y-1.5">
                    <Label htmlFor="provider-api-key">API key</Label>
                    <Input
                      id="provider-api-key"
                      type="password"
                      autoComplete="off"
                      value={apiKeyInput}
                      onChange={(event) => setApiKeyInput(event.target.value)}
                      placeholder="sk-..."
                    />
                    {fieldErrors.apiKey ? (
                      <p className="text-[11px] text-bad">
                        {fieldErrors.apiKey}
                      </p>
                    ) : null}
                  </div>

                  <div className="space-y-2">
                    <div className="flex items-center justify-between gap-2">
                      <div>
                        <div className="label-mono">Models</div>
                        <p className="text-[11px] text-mut">
                          Prices are in USD per million tokens.
                        </p>
                      </div>
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        onClick={() => {
                          const id = nextRowId.current++
                          setRows((current) => [...current, emptyRow(id)])
                        }}
                      >
                        Add model
                      </Button>
                    </div>
                    {fieldErrors.models ? (
                      <p className="text-[11px] text-bad">
                        {fieldErrors.models}
                      </p>
                    ) : null}
                    <div className="space-y-2">
                      {rows.map((row, index) => (
                        <div
                          key={row.id}
                          className="rounded-[4px] border border-line bg-bg p-2"
                        >
                          <div className="grid gap-2 sm:grid-cols-[minmax(0,1.5fr)_repeat(3,minmax(0,1fr))_auto] sm:items-end">
                            <div className="space-y-1">
                              <Label htmlFor={`provider-model-${row.id}-model`}>
                                Model
                              </Label>
                              <Input
                                id={`provider-model-${row.id}-model`}
                                value={row.model}
                                onChange={(event) =>
                                  updateRow(row.id, 'model', event.target.value)
                                }
                                placeholder="model-name"
                              />
                              {fieldErrors[`models.${index}.model`] ? (
                                <p className="text-[11px] text-bad">
                                  {fieldErrors[`models.${index}.model`]}
                                </p>
                              ) : null}
                            </div>
                            <div className="space-y-1">
                              <Label htmlFor={`provider-model-${row.id}-input`}>
                                Input price
                              </Label>
                              <Input
                                id={`provider-model-${row.id}-input`}
                                inputMode="decimal"
                                value={row.input}
                                onChange={(event) =>
                                  updateRow(row.id, 'input', event.target.value)
                                }
                                placeholder="1.00"
                              />
                              {fieldErrors[`models.${index}.input`] ? (
                                <p className="text-[11px] text-bad">
                                  {fieldErrors[`models.${index}.input`]}
                                </p>
                              ) : null}
                            </div>
                            <div className="space-y-1">
                              <Label htmlFor={`provider-model-${row.id}-cached`}>
                                Cached input price
                              </Label>
                              <Input
                                id={`provider-model-${row.id}-cached`}
                                inputMode="decimal"
                                value={row.cachedInput}
                                onChange={(event) =>
                                  updateRow(
                                    row.id,
                                    'cachedInput',
                                    event.target.value,
                                  )
                                }
                                placeholder="0.00"
                              />
                              {fieldErrors[`models.${index}.cachedInput`] ? (
                                <p className="text-[11px] text-bad">
                                  {fieldErrors[`models.${index}.cachedInput`]}
                                </p>
                              ) : null}
                            </div>
                            <div className="space-y-1">
                              <Label htmlFor={`provider-model-${row.id}-output`}>
                                Output price
                              </Label>
                              <Input
                                id={`provider-model-${row.id}-output`}
                                inputMode="decimal"
                                value={row.output}
                                onChange={(event) =>
                                  updateRow(row.id, 'output', event.target.value)
                                }
                                placeholder="2.00"
                              />
                              {fieldErrors[`models.${index}.output`] ? (
                                <p className="text-[11px] text-bad">
                                  {fieldErrors[`models.${index}.output`]}
                                </p>
                              ) : null}
                            </div>
                            <Button
                              type="button"
                              variant="ghost"
                              size="sm"
                              aria-label="Remove model"
                              disabled={rows.length === 1}
                              onClick={() =>
                                setRows((current) =>
                                  current.filter((item) => item.id !== row.id),
                                )
                              }
                            >
                              Remove
                            </Button>
                          </div>
                        </div>
                      ))}
                    </div>
                  </div>

                  {createError ? (
                    <p className="text-[12px] text-bad" role="alert">
                      {createError}
                    </p>
                  ) : null}

                  <div className="flex flex-wrap gap-2">
                    <Button
                      type="submit"
                      size="sm"
                      disabled={createMutation.isPending}
                    >
                      {createMutation.isPending
                        ? 'Saving...'
                        : 'Save provider'}
                    </Button>
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => {
                        setShowForm(false)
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

          {actionError ? (
            <p className="text-[12px] text-bad" role="alert">
              {actionError}
            </p>
          ) : null}

          {providersQuery.isPending ? (
            <p className="text-[12px] text-mut">Loading providers...</p>
          ) : null}
          {providersQuery.isError ? (
            <p className="text-[12px] text-bad" role="alert">
              {providersQuery.error instanceof Error
                ? providersQuery.error.message
                : 'failed to load providers'}
            </p>
          ) : null}
          {providersQuery.isSuccess && providers.length === 0 ? (
            <Card>
              <CardContent className="p-4 text-[12px] text-mut">
                No model providers yet.
              </CardContent>
            </Card>
          ) : null}

          <div className="space-y-3">
            {providers.map((provider) => {
              const busy = busyId === provider.id
              const testing = testingId === provider.id
              const testResult = testResults[provider.id]
              return (
                <Card
                  key={provider.id}
                  role="group"
                  aria-label={`Provider ${provider.name}`}
                >
                  <CardContent className="space-y-3 p-4">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="min-w-0 flex-1 break-all text-[13px] font-medium">
                        {provider.name}
                      </span>
                      <Badge variant="outline">{provider.kind}</Badge>
                      <Badge
                        variant={provider.enabled ? 'success' : 'secondary'}
                      >
                        {provider.enabled ? 'enabled' : 'disabled'}
                      </Badge>
                    </div>
                    {provider.base_url ? (
                      <p className="break-all font-mono text-[11px] text-mut">
                        {provider.base_url}
                      </p>
                    ) : null}
                    <div className="space-y-1">
                      {provider.models.length === 0 ? (
                        <p className="text-[11px] text-mut">
                          No models configured.
                        </p>
                      ) : (
                        provider.models.map((model) => (
                          <div
                            key={model.model}
                            className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-0.5 rounded-[3px] bg-panel2 px-2 py-1 font-mono text-[10.5px]"
                          >
                            <span className="break-all">{model.model}</span>
                            <span className="text-mut">
                              in ${formatPrice(model.input)} · cached $
                              {formatPrice(model.cached_input)} · out $
                              {formatPrice(model.output)} /M
                            </span>
                          </div>
                        ))
                      )}
                    </div>
                    <ProviderAccessSection
                      apiKey={apiKey ?? ''}
                      provider={provider}
                    />
                    <div className="flex flex-wrap gap-2">
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        disabled={testing}
                        onClick={() => {
                          void handleTest(provider.id)
                        }}
                      >
                        {testing ? 'Testing...' : 'Test connection'}
                      </Button>
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        disabled={busy}
                        onClick={() => {
                          void runAction(provider.id, () =>
                            updateInstanceProvider(apiKey ?? '', provider.id, {
                              enabled: !provider.enabled,
                            }),
                          )
                        }}
                      >
                        {provider.enabled ? 'Disable' : 'Enable'}
                      </Button>
                      <Button
                        type="button"
                        variant="destructive"
                        size="sm"
                        disabled={busy}
                        onClick={() => {
                          if (
                            !window.confirm(
                              `Delete provider ${provider.name}? This cannot be undone.`,
                            )
                          ) {
                            return
                          }
                          void runAction(provider.id, () =>
                            deleteInstanceProvider(apiKey ?? '', provider.id),
                          )
                        }}
                      >
                        Delete
                      </Button>
                    </div>
                    {testResult ? (
                      <p
                        role="status"
                        className={
                          testResult.ok
                            ? 'text-[12px] text-ok'
                            : 'text-[12px] text-bad'
                        }
                      >
                        {testResult.message}
                      </p>
                    ) : null}
                  </CardContent>
                </Card>
              )
            })}
          </div>
        </>
      ) : null}
    </div>
  )
}
