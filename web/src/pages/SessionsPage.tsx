import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link, useNavigate, useParams } from '@tanstack/react-router'
import { useMemo, useState, type FormEvent } from 'react'
import { createSession, listSessions } from '../api'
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
import { Textarea } from '../components/ui/textarea'
import {
  formatDateTime,
  sessionStatusLabel,
  sessionStatusVariant,
} from '../lib/format'
import { parseDollarsToMicros } from '../lib/money'
import type { CreateSessionRequest } from '../types'

const MODEL_STORAGE_KEY = 'sf.model'

function readStoredModel(): string {
  try {
    return window.localStorage.getItem(MODEL_STORAGE_KEY) ?? ''
  } catch {
    return ''
  }
}

function tryPersistModelPreference(model: string): void {
  try {
    window.localStorage.setItem(MODEL_STORAGE_KEY, model)
  } catch {
    return
  }
}

export function SessionsPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()
  const navigate = useNavigate()
  const queryClient = useQueryClient()

  const [model, setModel] = useState(readStoredModel)
  const [prompt, setPrompt] = useState('')
  const [spendCap, setSpendCap] = useState('')
  const [formError, setFormError] = useState<string | null>(null)

  const sessionsQuery = useQuery({
    queryKey: ['sessions', apiKey, slug],
    queryFn: () => listSessions(apiKey ?? '', slug),
    enabled: apiKey !== null && slug !== '',
    refetchInterval: 3000,
  })

  const sessions = useMemo(() => {
    const list = sessionsQuery.data ?? []
    return [...list].sort(
      (a, b) => new Date(b.created_at).getTime() - new Date(a.created_at).getTime(),
    )
  }, [sessionsQuery.data])

  const createMutation = useMutation({
    mutationFn: (body: CreateSessionRequest) =>
      createSession(apiKey ?? '', slug, body),
    onSuccess: (session) => {
      void queryClient.invalidateQueries({ queryKey: ['sessions', apiKey, slug] })
      void navigate({
        to: '/p/$slug/sessions/$sessionId',
        params: { slug, sessionId: session.id },
      })
    },
  })

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const trimmedModel = model.trim()
    if (!trimmedModel) {
      setFormError('model is required')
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
    tryPersistModelPreference(trimmedModel)
    const body: CreateSessionRequest = { model: trimmedModel }
    const trimmedPrompt = prompt.trim()
    if (trimmedPrompt) body.prompt = trimmedPrompt
    if (maxCostMicros !== undefined) body.max_cost_micros = maxCostMicros
    createMutation.mutate(body)
  }

  return (
    <div className="space-y-6">
      <Card>
        <CardHeader>
          <CardTitle>New session</CardTitle>
          <CardDescription>
            Start an agent session in this project.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <form onSubmit={handleSubmit} className="space-y-4">
            <div className="grid gap-4 sm:grid-cols-2">
              <div className="space-y-2">
                <Label htmlFor="new-session-model">Model</Label>
                <Input
                  id="new-session-model"
                  value={model}
                  onChange={(event) => setModel(event.target.value)}
                  placeholder="provider/model"
                />
              </div>
              <div className="space-y-2">
                <Label htmlFor="new-session-spend-cap">
                  Spend cap in dollars (optional)
                </Label>
                <Input
                  id="new-session-spend-cap"
                  inputMode="decimal"
                  value={spendCap}
                  onChange={(event) => setSpendCap(event.target.value)}
                  placeholder="e.g. 5.00"
                />
              </div>
            </div>
            <div className="space-y-2">
              <Label htmlFor="new-session-prompt">Prompt</Label>
              <Textarea
                id="new-session-prompt"
                value={prompt}
                onChange={(event) => setPrompt(event.target.value)}
                rows={3}
                placeholder="What should the agent do?"
              />
            </div>
            {formError || createMutation.isError ? (
              <p className="text-sm text-destructive" role="alert">
                {formError ??
                  (createMutation.error instanceof Error
                    ? createMutation.error.message
                    : 'failed to create session')}
              </p>
            ) : null}
            <Button type="submit" disabled={createMutation.isPending}>
              {createMutation.isPending ? 'Creating...' : 'New session'}
            </Button>
          </form>
        </CardContent>
      </Card>

      <section className="space-y-3">
        <h2 className="text-lg font-semibold">Sessions</h2>
        {sessionsQuery.isPending ? (
          <p className="text-sm text-muted-foreground">Loading sessions...</p>
        ) : null}
        {sessionsQuery.isError ? (
          <p className="text-sm text-destructive" role="alert">
            {sessionsQuery.error instanceof Error
              ? sessionsQuery.error.message
              : 'failed to load sessions'}
          </p>
        ) : null}
        {sessionsQuery.isSuccess && sessions.length === 0 ? (
          <p className="text-sm text-muted-foreground">No sessions yet.</p>
        ) : null}
        <div className="space-y-2">
          {sessions.map((session) => (
            <Link
              key={session.id}
              to="/p/$slug/sessions/$sessionId"
              params={{ slug, sessionId: session.id }}
              className="block rounded-lg border bg-card p-3 transition-colors hover:bg-accent/50"
            >
              <div className="flex flex-wrap items-center gap-2">
                <span className="min-w-0 flex-1 truncate font-medium">
                  {session.title || 'Untitled session'}
                </span>
                <Badge variant={sessionStatusVariant(session.status)}>
                  {sessionStatusLabel(session.status)}
                </Badge>
              </div>
              <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
                <span className="break-all">{session.model}</span>
                <span>{formatDateTime(session.created_at)}</span>
              </div>
            </Link>
          ))}
        </div>
      </section>
    </div>
  )
}
