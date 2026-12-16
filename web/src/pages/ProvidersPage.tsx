import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import { useRef, useState, type FormEvent } from 'react'
import {
  createProvider,
  deleteProvider,
  getSetup,
  listProviders,
  testProvider,
  updateProvider,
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
import {
  validateProviderForm,
  type ProviderFormErrors,
  type ProviderModelFormRow,
} from '../lib/providerForm'
import type {
  CreatableProviderKind,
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

export function ProvidersPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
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

  const setupQuery = useQuery({
    queryKey: ['setup', apiKey],
    queryFn: () => getSetup(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const canManage = setupQuery.data?.can_manage === true

  const providersQuery = useQuery({
    queryKey: ['providers', apiKey],
    queryFn: () => listProviders(apiKey ?? ''),
    enabled: apiKey !== null && canManage,
  })

  const createMutation = useMutation({
    mutationFn: createProvider.bind(null, apiKey ?? ''),
    onSuccess: () => {
      setShowForm(false)
      setName('')
      setKind('openai-compatible')
      setBaseUrl('')
      setApiKeyInput('')
      setRows([emptyRow(nextRowId.current++)])
      setFieldErrors({})
      setFormError(null)
      void queryClient.invalidateQueries({ queryKey: ['providers', apiKey] })
      void queryClient.invalidateQueries({ queryKey: ['setup', apiKey] })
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
      await queryClient.invalidateQueries({ queryKey: ['providers', apiKey] })
      await queryClient.invalidateQueries({ queryKey: ['setup', apiKey] })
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
      const result = await testProvider(apiKey ?? '', id)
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
        <Link
          to="/p/$slug/settings"
          params={{ slug }}
          className="text-[11px] text-mut underline-offset-2 hover:underline"
        >
          Settings
        </Link>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Model providers
        </h1>
      </div>

      {setupQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading...</p>
      ) : null}
      {setupQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {setupQuery.error instanceof Error
            ? setupQuery.error.message
            : 'failed to load setup'}
        </p>
      ) : null}
      {setupQuery.isSuccess && !canManage ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            You do not have permission to manage model providers.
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
                <Card key={provider.id}>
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
                            updateProvider(apiKey ?? '', provider.id, {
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
                            deleteProvider(apiKey ?? '', provider.id),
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
