import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import {
  createGithubAppManifest,
  getGithubStatus,
  listProjects,
  removeGithubApp,
} from '../api'
import { useAuth } from '../auth'
import { ConfirmDialog } from '../components/people/peopleUi'
import { SettingsShell } from '../components/SettingsShell'
import { Badge } from '../components/ui/badge'
import { Button, buttonVariants } from '../components/ui/button'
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
import { instanceOrigin } from '../lib/desktop'
import {
  buildGithubManifestForm,
  buildGithubManifestRequest,
  canCreateGithubApp,
  githubErrorMessage,
  validateGithubAppForm,
  type GithubAppFormErrors,
  type GithubAppFormValues,
  type GithubManifestForm,
} from '../lib/github'
import { cn } from '../lib/utils'
import type { GithubStatus } from '../types'

function submitManifestForm(submission: GithubManifestForm): void {
  const form = document.createElement('form')
  form.method = 'post'
  form.action = submission.action
  form.style.display = 'none'
  const input = document.createElement('input')
  input.type = 'hidden'
  input.name = 'manifest'
  input.value = submission.manifest
  form.appendChild(input)
  document.body.appendChild(form)
  form.submit()
}

export function GithubSettingsRootPage() {
  const { apiKey } = useAuth()
  const projectsQuery = useQuery({
    queryKey: ['projects', apiKey],
    queryFn: () => listProjects(apiKey ?? ''),
    enabled: apiKey !== null,
    staleTime: 30_000,
  })
  if (projectsQuery.isPending) {
    return (
      <div className="flex min-h-screen items-center justify-center bg-bg text-fg">
        <p className="text-[12px] text-mut">Loading...</p>
      </div>
    )
  }
  const slug = projectsQuery.data?.[0]?.slug ?? 'default'
  return (
    <SettingsShell slug={slug}>
      <GithubSettingsPage />
    </SettingsShell>
  )
}

function CreateAppForm({ apiKey }: { apiKey: string }) {
  const [name, setName] = useState('')
  const [githubOrg, setGithubOrg] = useState('')
  const [enterprise, setEnterprise] = useState(false)
  const [host, setHost] = useState('')
  const [publicOrgs, setPublicOrgs] = useState(false)
  const [fieldErrors, setFieldErrors] = useState<GithubAppFormErrors>({})
  const [formError, setFormError] = useState<string | null>(null)

  const manifestMutation = useMutation({
    mutationFn: (values: GithubAppFormValues) =>
      createGithubAppManifest(
        apiKey,
        buildGithubManifestRequest(values, instanceOrigin()),
      ),
    onSuccess: (response) => {
      const submission = buildGithubManifestForm(
        response.post_url,
        response.manifest,
        response.state,
      )
      submitManifestForm(submission)
    },
    onError: (cause) => {
      setFormError(
        githubErrorMessage(cause, 'Could not start creating the GitHub App.'),
      )
    },
  })

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const values: GithubAppFormValues = {
      name,
      githubOrg,
      enterprise,
      host,
      publicOrgs,
    }
    const errors = validateGithubAppForm(values)
    setFieldErrors(errors)
    if (Object.keys(errors).length > 0) {
      setFormError('Fix the highlighted fields.')
      return
    }
    setFormError(null)
    manifestMutation.mutate(values)
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle className="text-[13px]">Create a GitHub App</CardTitle>
        <CardDescription>
          GitHub asks you to confirm the App details, then returns here.
        </CardDescription>
      </CardHeader>
      <CardContent>
        <form onSubmit={handleSubmit} className="space-y-4">
          <div className="grid gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="github-app-name">App name</Label>
              <Input
                id="github-app-name"
                value={name}
                onChange={(event) => setName(event.target.value)}
                placeholder="Factories"
                autoComplete="off"
                maxLength={100}
              />
              {fieldErrors.name ? (
                <p className="text-[11px] text-bad" role="alert">
                  {fieldErrors.name}
                </p>
              ) : null}
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="github-app-org">
                GitHub organisation (optional)
              </Label>
              <Input
                id="github-app-org"
                value={githubOrg}
                onChange={(event) => setGithubOrg(event.target.value)}
                placeholder="acme"
                autoComplete="off"
              />
              <p className="text-[11px] text-mut">
                The organisation that will own the App. Leave empty for your
                personal account.
              </p>
            </div>
          </div>

          <div className="space-y-3">
            <label className="flex items-center gap-2 text-[12px] text-fg">
              <input
                type="checkbox"
                checked={enterprise}
                onChange={(event) => setEnterprise(event.target.checked)}
                className="size-3.5 accent-[var(--acc)]"
              />
              GitHub Enterprise Server
            </label>
            {enterprise ? (
              <div className="space-y-1.5">
                <Label htmlFor="github-app-host">Host</Label>
                <Input
                  id="github-app-host"
                  value={host}
                  onChange={(event) => setHost(event.target.value)}
                  placeholder="ghe.example.com"
                  autoComplete="off"
                />
                {fieldErrors.host ? (
                  <p className="text-[11px] text-bad" role="alert">
                    {fieldErrors.host}
                  </p>
                ) : null}
                <p className="text-[11px] text-mut">
                  The GitHub Enterprise Server host, for example
                  ghe.example.com.
                </p>
              </div>
            ) : null}
            <label className="flex items-start gap-2 text-[12px] text-fg">
              <input
                type="checkbox"
                checked={publicOrgs}
                onChange={(event) => setPublicOrgs(event.target.checked)}
                className="mt-0.5 size-3.5 accent-[var(--acc)]"
              />
              <span>
                Other GitHub organisations may install it
                <span className="block text-[11px] text-mut">
                  Leave off to let only the owning account install the App.
                </span>
              </span>
            </label>
          </div>

          {formError ? (
            <p className="text-[12px] text-bad" role="alert">
              {formError}
            </p>
          ) : null}
          <Button type="submit" disabled={manifestMutation.isPending}>
            {manifestMutation.isPending
              ? 'Opening GitHub...'
              : 'Create on GitHub'}
          </Button>
        </form>
      </CardContent>
    </Card>
  )
}

export function GithubSettingsPage() {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const whoamiQuery = useWhoami()
  const [confirmRemove, setConfirmRemove] = useState(false)
  const [removeError, setRemoveError] = useState<string | null>(null)
  const githubQuery = useQuery({
    queryKey: ['github', apiKey],
    queryFn: () => getGithubStatus(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const removeMutation = useMutation({
    mutationFn: () => removeGithubApp(apiKey ?? ''),
    onSuccess: () => {
      setConfirmRemove(false)
      setRemoveError(null)
      queryClient.setQueryData<GithubStatus>(['github', apiKey], {
        app: null,
        installation: null,
      })
      void queryClient.invalidateQueries({ queryKey: ['github', apiKey] })
    },
    onError: (cause) => {
      setRemoveError(
        githubErrorMessage(cause, 'Could not remove the GitHub App.'),
      )
    },
  })

  const canCreate = canCreateGithubApp(whoamiQuery.data)
  const status = githubQuery.data
  const app = status?.app ?? null
  const loading = githubQuery.isPending || whoamiQuery.isPending
  const error = githubQuery.error ?? whoamiQuery.error

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Instance</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          GitHub
        </h1>
        <p className="mt-1 max-w-3xl text-[12px] text-mut">
          Create the GitHub App for this installation. Each organisation
          connects its own installation from Organisation → Integrations.
        </p>
      </div>

      {loading ? (
        <p className="text-[12px] text-mut">Loading GitHub settings...</p>
      ) : null}

      {!loading && error ? (
        <div className="space-y-2">
          <p className="text-[12px] text-bad" role="alert">
            {githubErrorMessage(error, 'Could not load GitHub settings.')}
          </p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => {
              void githubQuery.refetch()
              void whoamiQuery.refetch()
            }}
          >
            Try again
          </Button>
        </div>
      ) : null}

      {!loading && !error && status && !app && canCreate ? (
        <CreateAppForm apiKey={apiKey ?? ''} />
      ) : null}

      {!loading && !error && status && !app && !canCreate ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            Only an instance admin can create the GitHub App.
          </CardContent>
        </Card>
      ) : null}

      {!loading && !error && status && app ? (
        <Card>
          <CardHeader>
            <div className="flex flex-wrap items-center gap-2">
              <CardTitle className="text-[13px]">GitHub App</CardTitle>
              <Badge variant="outline">{app.slug}</Badge>
            </div>
            <CardDescription>
              The GitHub App is created for this installation. Organisations
              connect their own installations from Integrations. Removing it
              here does not delete the App on GitHub.
            </CardDescription>
          </CardHeader>
          <CardContent className="flex flex-wrap items-center gap-2">
            <a
              href={`${app.web_url.replace(/\/+$/, '')}/apps/${app.slug}`}
              target="_blank"
              rel="noreferrer"
              className={cn(
                buttonVariants({ variant: 'outline', size: 'sm' }),
              )}
            >
              View the App on GitHub
            </a>
            <a
              href="/settings/integrations"
              className={cn(buttonVariants({ variant: 'link', size: 'sm' }))}
            >
              Go to Organisation → Integrations
            </a>
            {canCreate ? (
              <Button
                type="button"
                variant="destructive"
                size="sm"
                onClick={() => {
                  setRemoveError(null)
                  setConfirmRemove(true)
                }}
              >
                Remove app
              </Button>
            ) : null}
          </CardContent>
        </Card>
      ) : null}

      {confirmRemove && app ? (
        <ConfirmDialog
          title="Remove GitHub App?"
          description={
            <p>
              Remove{' '}
              <span className="font-mono font-medium text-fg">{app.slug}</span>?
              Every organisation loses its GitHub link, and goals can no longer
              push or open pull requests. The App must also be deleted on
              GitHub.
            </p>
          }
          confirmLabel="Remove app"
          pendingLabel="Removing..."
          pending={removeMutation.isPending}
          error={removeError}
          onCancel={() => {
            setConfirmRemove(false)
            setRemoveError(null)
          }}
          onConfirm={() => removeMutation.mutate()}
        />
      ) : null}
    </div>
  )
}
