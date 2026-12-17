import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import {
  createGithubAppManifest,
  disconnectGithubInstallation,
  getGithubStatus,
  listProjects,
  startGithubInstall,
  startGithubLink,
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
import {
  buildGithubManifestForm,
  buildGithubManifestRequest,
  canCreateGithubApp,
  canManageGithub,
  githubAccountKindLabel,
  githubErrorMessage,
  githubInstallationSettingsUrl,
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
        buildGithubManifestRequest(values, window.location.origin),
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

function LinkedInstallation({
  status,
  canManage,
  onDisconnect,
}: {
  status: GithubStatus
  canManage: boolean
  onDisconnect: () => void
}) {
  const { app, installation } = status
  if (!installation) return null
  return (
    <div className="space-y-3">
      <Card>
        <CardContent className="space-y-4 p-4">
          <div className="flex flex-wrap items-start justify-between gap-2">
            <div className="min-w-0 space-y-1">
              <div className="label-mono">Linked installation</div>
              <h2 className="text-[14px] font-medium tracking-[-0.03em] break-words">
                {installation.account_login}
              </h2>
              <div className="font-mono text-[10.5px] break-all text-mut">
                {githubAccountKindLabel(installation.account_kind)} ·
                installation {installation.installation_id}
              </div>
            </div>
            <Badge variant={installation.suspended ? 'warning' : 'success'}>
              {installation.suspended ? 'suspended' : 'linked'}
            </Badge>
          </div>

          {installation.suspended ? (
            <div
              role="status"
              className="rounded-[4px] border border-warn/30 bg-warn/10 px-3 py-2 text-[12px] text-warn"
            >
              This installation is suspended on GitHub. Restore it on GitHub
              before agents can use it.
            </div>
          ) : null}

          <div className="flex flex-wrap items-center gap-2">
            {app ? (
              <a
                href={githubInstallationSettingsUrl(
                  app.web_url,
                  installation.installation_id,
                )}
                target="_blank"
                rel="noreferrer"
                className={cn(
                  buttonVariants({ variant: 'outline', size: 'sm' }),
                )}
              >
                Manage repositories on GitHub
              </a>
            ) : null}
            {canManage ? (
              <Button
                type="button"
                variant="destructive"
                size="sm"
                onClick={onDisconnect}
              >
                Disconnect
              </Button>
            ) : null}
          </div>
        </CardContent>
      </Card>

      <Card className="border-warn/30 bg-warn/10">
        <CardContent className="space-y-1 p-4">
          <div className="label-mono">Note</div>
          <p className="text-[12px] text-fg">
            Agents can push to any branch the App can reach; protect your
            default branch with a ruleset on GitHub.
          </p>
        </CardContent>
      </Card>
    </div>
  )
}

export function GithubSettingsPage() {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const whoamiQuery = useWhoami()
  const [flowError, setFlowError] = useState<string | null>(null)
  const [confirmDisconnect, setConfirmDisconnect] = useState(false)
  const [disconnectError, setDisconnectError] = useState<string | null>(null)

  const githubQuery = useQuery({
    queryKey: ['github', apiKey],
    queryFn: () => getGithubStatus(apiKey ?? ''),
    enabled: apiKey !== null,
  })

  const installMutation = useMutation({
    mutationFn: () => startGithubInstall(apiKey ?? ''),
    onSuccess: (response) => {
      window.location.assign(response.url)
    },
    onError: (cause) => {
      setFlowError(
        githubErrorMessage(cause, 'Could not start installing the GitHub App.'),
      )
    },
  })

  const linkMutation = useMutation({
    mutationFn: () => startGithubLink(apiKey ?? ''),
    onSuccess: (response) => {
      window.location.assign(response.url)
    },
    onError: (cause) => {
      setFlowError(
        githubErrorMessage(cause, 'Could not start linking the installation.'),
      )
    },
  })

  const disconnectMutation = useMutation({
    mutationFn: () => disconnectGithubInstallation(apiKey ?? ''),
    onSuccess: () => {
      setConfirmDisconnect(false)
      setDisconnectError(null)
      queryClient.setQueryData<GithubStatus>(
        ['github', apiKey],
        (current) =>
          current ? { ...current, installation: null } : current,
      )
      void queryClient.invalidateQueries({ queryKey: ['github', apiKey] })
    },
    onError: (cause) => {
      setDisconnectError(
        githubErrorMessage(
          cause,
          'Could not disconnect the GitHub installation.',
        ),
      )
    },
  })

  const canCreate = canCreateGithubApp(whoamiQuery.data)
  const canManage = canManageGithub(whoamiQuery.data)
  const status = githubQuery.data
  const app = status?.app ?? null
  const installation = status?.installation ?? null
  const loading = githubQuery.isPending || whoamiQuery.isPending
  const error = githubQuery.error ?? whoamiQuery.error
  const flowPending = installMutation.isPending || linkMutation.isPending

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Instance</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          GitHub
        </h1>
        <p className="mt-1 max-w-3xl text-[12px] text-mut">
          Connect a GitHub App so agents can clone repositories, push branches
          and open pull requests.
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

      {!loading && !error && status && !app ? (
        canCreate ? (
          <CreateAppForm apiKey={apiKey ?? ''} />
        ) : (
          <Card>
            <CardContent className="space-y-1 p-4">
              <p className="text-[12px] text-fg">
                The instance owner has not connected GitHub yet.
              </p>
              <p className="text-[12px] text-mut">
                Ask the instance owner to create the GitHub App before
                installing it on this organisation.
              </p>
            </CardContent>
          </Card>
        )
      ) : null}

      {!loading && !error && status && app && !installation ? (
        <Card>
          <CardHeader>
            <div className="flex flex-wrap items-center gap-2">
              <CardTitle className="text-[13px]">
                Install the GitHub App
              </CardTitle>
              <Badge variant="outline">{app.slug}</Badge>
            </div>
            <CardDescription>
              The GitHub App is connected to this instance, but no installation
              is linked to this organisation yet.
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-3">
            {canManage ? (
              <>
                <p className="text-[12px] text-mut">
                  You must be an admin of the GitHub organisation.
                </p>
                <div className="flex flex-wrap items-center gap-2">
                  <Button
                    type="button"
                    disabled={flowPending}
                    onClick={() => {
                      setFlowError(null)
                      installMutation.mutate()
                    }}
                  >
                    {installMutation.isPending
                      ? 'Opening GitHub...'
                      : 'Install on GitHub'}
                  </Button>
                  <Button
                    type="button"
                    variant="link"
                    disabled={flowPending}
                    onClick={() => {
                      setFlowError(null)
                      linkMutation.mutate()
                    }}
                  >
                    {linkMutation.isPending
                      ? 'Opening GitHub...'
                      : 'I already installed it'}
                  </Button>
                </div>
              </>
            ) : (
              <p className="text-[12px] text-mut">
                Ask an organisation owner or admin to install or link the
                GitHub App.
              </p>
            )}
            {flowError ? (
              <p className="text-[12px] text-bad" role="alert">
                {flowError}
              </p>
            ) : null}
          </CardContent>
        </Card>
      ) : null}

      {!loading && !error && status && installation ? (
        <LinkedInstallation
          status={status}
          canManage={canManage}
          onDisconnect={() => {
            setDisconnectError(null)
            setConfirmDisconnect(true)
          }}
        />
      ) : null}

      {confirmDisconnect && installation ? (
        <ConfirmDialog
          title="Disconnect GitHub?"
          description={
            <p>
              Disconnect{' '}
              <span className="font-medium text-fg">
                {installation.account_login}
              </span>
              ? Agents will no longer be able to use its repositories until an
              installation is linked again.
            </p>
          }
          confirmLabel="Disconnect"
          pendingLabel="Disconnecting..."
          pending={disconnectMutation.isPending}
          error={disconnectError}
          onCancel={() => {
            setConfirmDisconnect(false)
            setDisconnectError(null)
          }}
          onConfirm={() => disconnectMutation.mutate()}
        />
      ) : null}
    </div>
  )
}
