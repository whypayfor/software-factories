import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
import {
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
import { useWhoami } from '../hooks/useWhoami'
import {
  canCreateGithubApp,
  canManageGithub,
  githubAccountKindLabel,
  githubErrorMessage,
  githubInstallationSettingsUrl,
} from '../lib/github'
import { cn } from '../lib/utils'
import type { GithubStatus } from '../types'

interface GithubRepositorySummary {
  full_name: string
  default_branch: string
  private: boolean
}

interface GithubRepositoriesResponse {
  repositories: GithubRepositorySummary[]
}

async function fetchGithubRepositories(
  apiKey: string,
): Promise<GithubRepositoriesResponse> {
  const response = await fetch('/v1/github/repositories?per_page=100', {
    headers: { Authorization: `Bearer ${apiKey}` },
  })
  if (!response.ok) {
    throw new Error(`could not load repositories (${response.status})`)
  }
  return (await response.json()) as GithubRepositoriesResponse
}

export function IntegrationsRootPage() {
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
      <IntegrationsPage />
    </SettingsShell>
  )
}

export function IntegrationsPage() {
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

  const installation = githubQuery.data?.installation ?? null
  const repositoriesQuery = useQuery({
    queryKey: ['github-repositories', apiKey, installation?.installation_id],
    queryFn: () => fetchGithubRepositories(apiKey ?? ''),
    enabled:
      apiKey !== null && installation !== null && !installation.suspended,
    retry: false,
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
  const loading = githubQuery.isPending || whoamiQuery.isPending
  const error = githubQuery.error ?? whoamiQuery.error
  const flowPending = installMutation.isPending || linkMutation.isPending
  const repositories = repositoriesQuery.data?.repositories ?? []

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Organisation</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Integrations
        </h1>
        <p className="mt-1 max-w-3xl text-[12px] text-mut">
          The services this organisation is connected to, shared by everyone in
          it.
        </p>
      </div>

      {loading ? (
        <p className="text-[12px] text-mut">Loading integrations...</p>
      ) : null}

      {!loading && error ? (
        <div className="space-y-2">
          <p className="text-[12px] text-bad" role="alert">
            {githubErrorMessage(error, 'Could not load integrations.')}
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
        <Card>
          <CardHeader>
            <div className="flex flex-wrap items-center gap-2">
              <CardTitle className="text-[13px]">GitHub</CardTitle>
              <Badge variant="outline">Not available</Badge>
            </div>
            <CardDescription>
              An instance admin needs to create the GitHub App first.
            </CardDescription>
          </CardHeader>
          {canCreate ? (
            <CardContent>
              <a
                href="/settings/github"
                className={cn(
                  buttonVariants({ variant: 'outline', size: 'sm' }),
                )}
              >
                Go to Instance → GitHub
              </a>
            </CardContent>
          ) : null}
        </Card>
      ) : null}

      {!loading && !error && status && app && !installation ? (
        <Card>
          <CardHeader>
            <div className="flex flex-wrap items-center gap-2">
              <CardTitle className="text-[13px]">GitHub</CardTitle>
              <Badge variant="outline">{app.slug}</Badge>
              <Badge variant="outline">Not connected</Badge>
            </div>
            <CardDescription>
              Connect this organisation to the GitHub App so agents can clone
              repositories, push branches and open pull requests.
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
                Ask an organisation owner or admin to install or link the GitHub
                App.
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

      {!loading && !error && status && app && installation ? (
        <div className="space-y-3">
          <Card>
            <CardContent className="space-y-4 p-4">
              <div className="flex flex-wrap items-start justify-between gap-2">
                <div className="min-w-0 space-y-1">
                  <div className="label-mono">GitHub</div>
                  <h2 className="text-[14px] font-medium tracking-[-0.03em] break-words">
                    {installation.account_login}
                  </h2>
                  <div className="font-mono text-[10.5px] break-all text-mut">
                    {githubAccountKindLabel(installation.account_kind)} ·
                    installation {installation.installation_id}
                  </div>
                </div>
                <Badge
                  variant={installation.suspended ? 'warning' : 'success'}
                >
                  {installation.suspended ? 'suspended' : 'connected'}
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
              ) : (
                <div className="space-y-1.5">
                  <div className="label-mono">Repositories covered</div>
                  {repositoriesQuery.isPending ? (
                    <p className="text-[12px] text-mut">
                      Loading repositories...
                    </p>
                  ) : repositoriesQuery.isError ? (
                    <p className="text-[12px] text-mut">
                      Repository details could not be loaded.
                    </p>
                  ) : repositories.length > 0 ? (
                    <ul className="space-y-1">
                      {repositories.map((repository) => (
                        <li
                          key={repository.full_name}
                          className="font-mono text-[11px] break-all text-fg"
                        >
                          {repository.full_name}
                        </li>
                      ))}
                    </ul>
                  ) : (
                    <p className="text-[12px] text-mut">
                      No repositories are covered by this installation.
                    </p>
                  )}
                </div>
              )}

              {canManage ? (
                <div className="flex flex-wrap items-center gap-2">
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
                  <Button
                    type="button"
                    variant="destructive"
                    size="sm"
                    onClick={() => {
                      setDisconnectError(null)
                      setConfirmDisconnect(true)
                    }}
                  >
                    Disconnect
                  </Button>
                </div>
              ) : null}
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
