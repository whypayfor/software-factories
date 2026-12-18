import { useQueryClient } from '@tanstack/react-query'
import { useEffect, useRef, useState, type ReactNode } from 'react'
import {
  ApiError,
  completeGithubAppCallback,
  completeGithubOAuthCallback,
} from '../api'
import { useAuth } from '../auth'
import { Brand } from '../components/Logo'
import { buttonVariants } from '../components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '../components/ui/card'
import {
  createOnceCallbackGuard,
  githubAccountKindLabel,
  githubErrorMessage,
  githubLinkRefusalMessage,
  parseGithubCallbackQuery,
  type OnceCallbackGuard,
} from '../lib/github'
import { cn } from '../lib/utils'
import type { GithubOAuthCallbackRequest, GithubStatus } from '../types'

type CallbackState =
  | { kind: 'pending' }
  | { kind: 'success'; status: GithubStatus }
  | { kind: 'error'; message: string }

function replaceWithSettingsUrl(path: string): void {
  History.prototype.replaceState.call(
    window.history,
    window.history.state,
    '',
    path,
  )
}

function CallbackCard({
  title,
  description,
  children,
}: {
  title: string
  description: string
  children: ReactNode
}) {
  return (
    <main className="flex min-h-screen items-center justify-center bg-bg p-4 text-fg">
      <div className="w-full max-w-md space-y-5">
        <div className="flex justify-center">
          <Brand size={24} />
        </div>
        <Card>
          <CardHeader>
            <CardTitle className="text-base">{title}</CardTitle>
            <CardDescription>{description}</CardDescription>
          </CardHeader>
          <CardContent className="space-y-4">{children}</CardContent>
        </Card>
      </div>
    </main>
  )
}

function SettingsLink({ href, label }: { href: string; label: string }) {
  return (
    <a
      href={href}
      className={cn(buttonVariants({ variant: 'outline', size: 'sm' }))}
    >
      {label}
    </a>
  )
}

export function GithubAppCallbackPage() {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const guardRef = useRef<OnceCallbackGuard | null>(null)
  if (guardRef.current === null) {
    guardRef.current = createOnceCallbackGuard()
  }
  const [state, setState] = useState<CallbackState>({ kind: 'pending' })

  useEffect(() => {
    if (!apiKey) return
    const guard = guardRef.current
    if (!guard) return
    const parsed = parseGithubCallbackQuery(window.location.search)
    const promise = guard(async () => {
      if (!parsed.code || !parsed.state) {
        throw new Error(
          'The GitHub callback is missing its code or state. Start again from the GitHub settings page.',
        )
      }
      return completeGithubAppCallback(apiKey, {
        code: parsed.code,
        state: parsed.state,
      })
    })
    if (!promise) return
    promise
      .then((status) => {
        queryClient.setQueryData(['github', apiKey], status)
        replaceWithSettingsUrl('/settings/github')
        setState({ kind: 'success', status })
      })
      .catch((cause) => {
        replaceWithSettingsUrl('/settings/github')
        setState({
          kind: 'error',
          message: githubErrorMessage(
            cause,
            'Could not create the GitHub App. Start again from the GitHub settings page.',
          ),
        })
      })
  }, [apiKey, queryClient])

  if (state.kind === 'pending') {
    return (
      <CallbackCard
        title="Creating GitHub App"
        description="Confirming the App with GitHub."
      >
        <p className="text-[12px] text-mut" role="status">
          Connecting to GitHub...
        </p>
      </CallbackCard>
    )
  }

  if (state.kind === 'error') {
    return (
      <CallbackCard
        title="Could not create GitHub App"
        description="The GitHub App was not created."
      >
        <p className="text-[12px] text-bad" role="alert">
          {state.message}
        </p>
        <SettingsLink href="/settings/github" label="Back to GitHub settings" />
      </CallbackCard>
    )
  }

  const app = state.status.app
  return (
    <CallbackCard
      title="GitHub App created"
      description="The App is ready to install on a GitHub account."
    >
      <p className="text-[12px] text-fg">
        {app ? (
          <>
            The GitHub App{' '}
            <span className="font-mono break-all">{app.slug}</span> is
            connected.
          </>
        ) : (
          'The GitHub App is connected.'
        )}
      </p>
      <SettingsLink href="/settings/github" label="Go to GitHub settings" />
    </CallbackCard>
  )
}

export function GithubOAuthCallbackPage() {
  const { apiKey } = useAuth()
  const queryClient = useQueryClient()
  const guardRef = useRef<OnceCallbackGuard | null>(null)
  if (guardRef.current === null) {
    guardRef.current = createOnceCallbackGuard()
  }
  const [state, setState] = useState<CallbackState>({ kind: 'pending' })

  useEffect(() => {
    if (!apiKey) return
    const guard = guardRef.current
    if (!guard) return
    const parsed = parseGithubCallbackQuery(window.location.search)
    const body: GithubOAuthCallbackRequest = {}
    if (parsed.code) body.code = parsed.code
    if (parsed.state) body.state = parsed.state
    if (parsed.installationId !== undefined) {
      body.installation_id = parsed.installationId
    }
    const promise = guard(() =>
      completeGithubOAuthCallback(apiKey, body),
    )
    if (!promise) return
    promise
      .then((status) => {
        queryClient.setQueryData(['github', apiKey], status)
        replaceWithSettingsUrl('/settings/integrations')
        setState({ kind: 'success', status })
      })
      .catch((cause) => {
        replaceWithSettingsUrl('/settings/integrations')
        const reason = cause instanceof ApiError ? cause.code : null
        setState({
          kind: 'error',
          message: githubLinkRefusalMessage(reason),
        })
      })
  }, [apiKey, queryClient])

  if (state.kind === 'pending') {
    return (
      <CallbackCard
        title="Linking GitHub installation"
        description="Finishing the GitHub sign-in."
      >
        <p className="text-[12px] text-mut" role="status">
          Linking the installation...
        </p>
      </CallbackCard>
    )
  }

  if (state.kind === 'error') {
    return (
      <CallbackCard
        title="Could not link GitHub"
        description="The installation was not linked to this organisation."
      >
        <p className="text-[12px] text-bad" role="alert">
          {state.message}
        </p>
        <SettingsLink href="/settings/integrations" label="Try again" />
      </CallbackCard>
    )
  }

  const installation = state.status.installation
  return (
    <CallbackCard
      title="GitHub installation linked"
      description="Agents can now use the repositories the App can reach."
    >
      {installation ? (
        <div className="space-y-1">
          <p className="text-[12px] text-fg">
            Linked{' '}
            <span className="font-medium break-words">
              {installation.account_login}
            </span>
            .
          </p>
          <p className="font-mono text-[10.5px] text-mut">
            {githubAccountKindLabel(installation.account_kind)} · installation{' '}
            {installation.installation_id}
          </p>
        </div>
      ) : (
        <p className="text-[12px] text-fg">The installation is linked.</p>
      )}
      <SettingsLink href="/settings/integrations" label="Go to Integrations" />
    </CallbackCard>
  )
}
