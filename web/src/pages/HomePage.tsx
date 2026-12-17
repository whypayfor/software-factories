import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link, useNavigate, useParams } from '@tanstack/react-router'
import {
  useMemo,
  useState,
  type FormEvent,
  type KeyboardEvent,
} from 'react'
import {
  createSession,
  getSetup,
  listMinions,
  listModels,
  listTeams,
} from '../api'
import { useAuth } from '../auth'
import { Dither } from '../components/Dither'
import { ModelPicker } from '../components/ModelPicker'
import { Button, buttonVariants } from '../components/ui/button'
import { Input } from '../components/ui/input'
import { Label } from '../components/ui/label'
import { SegmentedControl } from '../components/ui/segmented'
import { useWhoami } from '../hooks/useWhoami'
import { looksBigRequest } from '../lib/home'
import { minionsForCaller } from '../lib/minions'
import {
  modelOptionsFromModels,
  readStoredModel,
  resolveModelChoice,
  writeStoredModel,
  type ModelStorage,
} from '../lib/model'
import { parseDollarsToMicros } from '../lib/money'
import {
  NODE_SETUP_COMMANDS,
  setupChecklistState,
  type SetupChecklistState,
} from '../lib/setup'
import {
  SETTINGS_PERMISSIONS,
  hasPermission,
} from '../lib/settings'
import { cn } from '../lib/utils'
import type { CreateSessionRequest, SetupStatus } from '../types'

function browserStorage(): ModelStorage | null {
  try {
    return window.localStorage
  } catch {
    return null
  }
}

function SetupChecklist({
  slug,
  state,
  setup,
}: {
  slug: string
  state: SetupChecklistState
  setup: SetupStatus
}) {
  const [showCommands, setShowCommands] = useState(false)
  const [copied, setCopied] = useState(false)

  async function copyCommands() {
    try {
      await navigator.clipboard.writeText(NODE_SETUP_COMMANDS)
      setCopied(true)
    } catch {
      setCopied(false)
    }
  }

  return (
    <div className="rounded-[6px] border border-line bg-panel/95 p-3 backdrop-blur-[2px]">
      <div className="label-mono mb-1">
        Finish setting up · {state.doneCount} of 2
      </div>
      <div className="space-y-1">
        <div className="flex flex-wrap items-center gap-2 py-1">
          <span
            aria-hidden="true"
            className={cn(
              'grid size-3.5 shrink-0 place-items-center rounded-full border text-[9px] leading-none',
              setup.provider_configured
                ? 'border-ok bg-ok text-bg'
                : 'border-line',
            )}
          >
            {setup.provider_configured ? '✓' : null}
          </span>
          <span
            className={cn(
              'min-w-0 flex-1 text-[12px]',
              setup.provider_configured ? 'text-mut' : 'text-fg',
            )}
          >
            Connect a model provider
          </span>
          {!setup.provider_configured ? (
            <Link
              to="/p/$slug/settings/providers"
              params={{ slug }}
              className={cn(buttonVariants({ size: 'sm' }))}
            >
              Connect
            </Link>
          ) : null}
        </div>
        <div className="flex flex-wrap items-center gap-2 py-1">
          <span
            aria-hidden="true"
            className={cn(
              'grid size-3.5 shrink-0 place-items-center rounded-full border text-[9px] leading-none',
              setup.node_online ? 'border-ok bg-ok text-bg' : 'border-line',
            )}
          >
            {setup.node_online ? '✓' : null}
          </span>
          <span
            className={cn(
              'min-w-0 flex-1 text-[12px]',
              setup.node_online ? 'text-mut' : 'text-fg',
            )}
          >
            Attach a node
          </span>
          {!setup.node_online ? (
            <Button
              type="button"
              variant="outline"
              size="sm"
              aria-expanded={showCommands}
              onClick={() => setShowCommands((open) => !open)}
            >
              {showCommands ? 'Hide command' : 'Show command'}
            </Button>
          ) : null}
        </div>
      </div>
      {showCommands && !setup.node_online ? (
        <div className="mt-2 space-y-2 border-t border-line pt-2">
          <div className="flex items-center justify-between gap-2">
            <span className="text-[11px] text-mut">
              Run these from the repository root.
            </span>
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => {
                void copyCommands()
              }}
            >
              {copied ? 'Copied' : 'Copy'}
            </Button>
          </div>
          <pre className="overflow-x-auto rounded-[4px] border border-line bg-bg p-2 font-mono text-[10.5px] leading-relaxed text-mut">
            {NODE_SETUP_COMMANDS}
          </pre>
        </div>
      ) : null}
    </div>
  )
}

export function HomePage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()
  const navigate = useNavigate()
  const queryClient = useQueryClient()

  const whoamiQuery = useWhoami()
  const [prompt, setPrompt] = useState('')
  const [modelInput, setModelInput] = useState(() =>
    readStoredModel(browserStorage()),
  )
  const [runAsMinionId, setRunAsMinionId] = useState('')
  const [minionModelInput, setMinionModelInput] = useState('')
  const [optionsOpen, setOptionsOpen] = useState(false)
  const [spendCap, setSpendCap] = useState('')
  const [keepComputer, setKeepComputer] = useState(false)
  const [formError, setFormError] = useState<string | null>(null)
  const [bigHintDismissed, setBigHintDismissed] = useState(false)

  const setupQuery = useQuery({
    queryKey: ['setup', apiKey],
    queryFn: () => getSetup(apiKey ?? ''),
    enabled: apiKey !== null,
    refetchInterval: (query) => {
      const data = query.state.data
      if (
        data &&
        data.can_manage &&
        (!data.provider_configured || !data.node_online)
      ) {
        return 5000
      }
      return false
    },
  })

  const modelsQuery = useQuery({
    queryKey: ['models', apiKey],
    queryFn: () => listModels(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const modelOptions = useMemo(
    () => modelOptionsFromModels(modelsQuery.data ?? []),
    [modelsQuery.data],
  )

  const minionsQuery = useQuery({
    queryKey: ['minions', apiKey],
    queryFn: () => listMinions(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const canManageMinions =
    hasPermission(
      whoamiQuery.data,
      SETTINGS_PERMISSIONS.serviceAccountsManage,
    ) && whoamiQuery.data?.principal.kind === 'user'
  const teamsQuery = useQuery({
    queryKey: ['teams', apiKey],
    queryFn: () => listTeams(apiKey ?? ''),
    enabled:
      apiKey !== null &&
      canManageMinions &&
      (optionsOpen || runAsMinionId !== ''),
  })

  const usableMinions = useMemo(
    () =>
      minionsForCaller(
        minionsQuery.data ?? [],
        whoamiQuery.data,
        teamsQuery.data ?? [],
      ),
    [minionsQuery.data, whoamiQuery.data, teamsQuery.data],
  )

  const selectedMinion =
    usableMinions.find((minion) => minion.id === runAsMinionId) ?? null
  const userModel = modelsQuery.isSuccess
    ? resolveModelChoice(modelOptions, modelInput)
    : modelInput
  const chatModel = selectedMinion
    ? selectedMinion.can_edit
      ? minionModelInput
      : (selectedMinion.default_model ?? '')
    : userModel
  const checklist = setupChecklistState(setupQuery.data)
  const showBigHint = looksBigRequest(prompt) && !bigHintDismissed

  const createMutation = useMutation({
    mutationFn: (body: CreateSessionRequest) =>
      createSession(apiKey ?? '', slug, body),
    onSuccess: (session) => {
      void queryClient.invalidateQueries({
        queryKey: ['sessions', apiKey, slug],
      })
      void navigate({
        to: '/p/$slug/sessions/$sessionId',
        params: { slug, sessionId: session.id },
      })
    },
  })

  function chooseModel(value: string) {
    if (selectedMinion) {
      setMinionModelInput(value)
    } else {
      setModelInput(value)
      writeStoredModel(browserStorage(), value)
    }
    setFormError(null)
  }

  function chooseRunAs(value: string) {
    setRunAsMinionId(value)
    const next = usableMinions.find((minion) => minion.id === value)
    setMinionModelInput(next?.default_model ?? '')
    setFormError(null)
  }

  function submitComposer() {
    if (checklist.composerDisabled || createMutation.isPending) return
    const trimmedPrompt = prompt.trim()
    if (!trimmedPrompt) return
    const trimmedModel = chatModel.trim()
    if (!trimmedModel) {
      setFormError(
        selectedMinion
          ? 'choose a model for this minion'
          : 'model is required',
      )
      return
    }
    let maxCostMicros: number | undefined
    try {
      maxCostMicros = parseDollarsToMicros(spendCap) ?? undefined
    } catch (error) {
      setFormError(error instanceof Error ? error.message : 'invalid spend cap')
      return
    }
    setFormError(null)
    if (!selectedMinion) writeStoredModel(browserStorage(), trimmedModel)
    const body: CreateSessionRequest = {
      model: trimmedModel,
      prompt: trimmedPrompt,
      end_when_idle: !keepComputer,
    }
    if (selectedMinion) body.minion = selectedMinion.id
    if (maxCostMicros !== undefined) body.max_cost_micros = maxCostMicros
    createMutation.mutate(body)
  }

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    submitComposer()
  }

  function handleKeyDown(event: KeyboardEvent<HTMLTextAreaElement>) {
    if (
      event.key === 'Enter' &&
      !event.shiftKey &&
      !event.nativeEvent.isComposing
    ) {
      event.preventDefault()
      submitComposer()
    }
  }

  const createError =
    formError ??
    (createMutation.isError
      ? createMutation.error instanceof Error
        ? createMutation.error.message
        : 'failed to create chat'
      : null)

  return (
    <div className="space-y-4">
      <section className="relative overflow-hidden rounded-[6px] border border-line bg-panel">
        <Dither
          kind="hero"
          className="pointer-events-none absolute inset-0 h-full w-full"
        />
        <div className="relative flex min-h-[360px] flex-col justify-end gap-4 p-4 sm:min-h-[420px] sm:p-6">
          <div className="relative w-fit max-w-full">
            <div
              aria-hidden="true"
              className="pointer-events-none absolute -inset-x-6 -inset-y-4 bg-panel shadow-[0_0_28px_20px_var(--panel)]"
            />
            <div className="relative">
              <div className="label-mono">{slug}</div>
              <h1 className="mt-1 text-2xl font-medium tracking-[-0.045em] sm:text-[26px]">
                What should we work on?
              </h1>
            </div>
          </div>

          {checklist.showChecklist && setupQuery.data ? (
            <SetupChecklist
              slug={slug}
              state={checklist}
              setup={setupQuery.data}
            />
          ) : null}

          {checklist.composerDisabled && checklist.disabledMessage ? (
            <p
              role="status"
              className="rounded-[4px] border border-line bg-panel/95 px-3 py-2 text-[12px] text-mut backdrop-blur-[2px]"
            >
              {checklist.disabledMessage}
            </p>
          ) : null}

          <form
            onSubmit={handleSubmit}
            className="rounded-[6px] border border-line bg-panel/95 p-3 backdrop-blur-[2px]"
          >
            <textarea
              aria-label="Prompt"
              value={prompt}
              onChange={(event) => setPrompt(event.target.value)}
              onKeyDown={handleKeyDown}
              disabled={checklist.composerDisabled || createMutation.isPending}
              rows={2}
              placeholder="What should we work on?"
              className="min-h-14 w-full resize-none border-0 bg-transparent p-0 text-[13px] text-fg outline-none placeholder:text-mut disabled:cursor-not-allowed disabled:opacity-60"
            />
            {createError ? (
              <p className="mt-1 text-[12px] text-bad" role="alert">
                {createError}
              </p>
            ) : null}
            <div className="mt-2 flex flex-wrap items-center gap-2">
              <div className="flex min-w-0 flex-1 flex-wrap items-center gap-2">
                <ModelPicker
                  models={modelOptions}
                  model={chatModel}
                  onChange={chooseModel}
                  pending={modelsQuery.isPending}
                  disabled={Boolean(selectedMinion && !selectedMinion.can_edit)}
                  allowNone={selectedMinion !== null}
                  ariaLabel="Model"
                  placement="up"
                />

                <button
                  type="button"
                  aria-expanded={optionsOpen}
                  onClick={() => setOptionsOpen((open) => !open)}
                  className={cn(
                    'inline-flex h-7 items-center gap-1 rounded-[3px] border border-line bg-panel px-2 font-mono text-[10.5px] transition-colors outline-none hover:bg-panel2 focus-visible:ring-1 focus-visible:ring-acc',
                    optionsOpen ? 'text-fg' : 'text-mut',
                  )}
                >
                  Options {optionsOpen ? '▴' : '▾'}
                </button>
              </div>

              <div className="ml-auto flex items-center gap-2">
                <SegmentedControl
                  ariaLabel="Mode"
                  value="chat"
                  onChange={() => undefined}
                  options={[
                    { value: 'chat', label: 'Chat' },
                    {
                      value: 'goal',
                      label: 'Goal',
                      disabled: true,
                      title: 'coming soon',
                    },
                  ]}
                />

                <button
                  type="submit"
                  aria-label="Send"
                  disabled={
                    checklist.composerDisabled ||
                    createMutation.isPending ||
                    prompt.trim() === '' ||
                    chatModel.trim() === ''
                  }
                  className="grid size-[22px] shrink-0 place-items-center rounded-[3px] bg-acc text-[12px] font-semibold text-acc-fg transition-opacity outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:cursor-not-allowed disabled:opacity-40"
                >
                  ↑
                </button>
              </div>
            </div>

            {optionsOpen ? (
              <div className="mt-3 grid gap-3 border-t border-line pt-3 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label htmlFor="composer-run-as">Run as</Label>
                  <select
                    id="composer-run-as"
                    value={runAsMinionId}
                    onChange={(event) => chooseRunAs(event.target.value)}
                    disabled={checklist.composerDisabled}
                    className="h-8 w-full min-w-0 rounded-[4px] border border-line bg-panel px-2 font-mono text-[11px] text-fg outline-none focus-visible:border-acc focus-visible:ring-1 focus-visible:ring-acc disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    <option value="">You</option>
                    {usableMinions.map((minion) => (
                      <option key={minion.id} value={minion.id}>
                        {minion.name}
                      </option>
                    ))}
                  </select>
                  <p className="text-[10.5px] text-mut">
                    {selectedMinion
                      ? `This chat runs as ${selectedMinion.name}.`
                      : 'Private chat runs as you.'}
                  </p>
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="composer-spend-cap">
                    Spend cap in dollars (optional)
                  </Label>
                  <Input
                    id="composer-spend-cap"
                    inputMode="decimal"
                    value={spendCap}
                    onChange={(event) => setSpendCap(event.target.value)}
                    placeholder="e.g. 5.00"
                    disabled={checklist.composerDisabled}
                  />
                </div>
                <div className="flex items-end pb-1">
                  <label className="inline-flex items-center gap-2 text-[12px] text-fg">
                    <input
                      type="checkbox"
                      checked={keepComputer}
                      onChange={(event) =>
                        setKeepComputer(event.target.checked)
                      }
                      disabled={checklist.composerDisabled}
                      className="size-3.5 accent-[var(--acc)]"
                    />
                    Keep the computer after the run
                  </label>
                </div>
              </div>
            ) : null}
          </form>

          {showBigHint ? (
            <div className="flex flex-wrap items-center gap-2 rounded-[4px] border border-dashed border-line bg-panel/95 px-3 py-2 text-[12px] text-mut backdrop-blur-[2px]">
              <span className="min-w-0 flex-1">
                This looks big. Goals with an orchestrator and several agents
                are coming soon.
              </span>
              <Button
                type="button"
                variant="ghost"
                size="sm"
                onClick={() => setBigHintDismissed(true)}
              >
                Dismiss
              </Button>
            </div>
          ) : null}
        </div>
      </section>
    </div>
  )
}
