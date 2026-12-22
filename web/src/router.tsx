import {
  createRootRoute,
  createRoute,
  createRouter,
  Outlet,
  useNavigate,
  useParams,
  useRouterState,
} from '@tanstack/react-router'
import { useEffect } from 'react'
import { useAuth } from './auth'
import { desktopInfo, isDesktop } from './lib/desktop'
import { AcceptInvitePage } from './pages/AcceptInvitePage'
import { ApiKeysPage } from './pages/ApiKeysPage'
import { AuditLogPage } from './pages/AuditLogPage'
import { ChatsPage } from './pages/ChatsPage'
import { ComputersPage } from './pages/ComputersPage'
import { DesktopConnectPage } from './pages/DesktopConnectPage'
import {
  GithubAppCallbackPage,
  GithubOAuthCallbackPage,
} from './pages/GithubCallbackPages'
import {
  GithubSettingsPage,
  GithubSettingsRootPage,
} from './pages/GithubSettingsPage'
import { GoalPage } from './pages/GoalPage'
import { GoalsPage } from './pages/GoalsPage'
import { GoalSetupPage } from './pages/GoalSetupPage'
import { HomePage } from './pages/HomePage'
import { HomeRedirect } from './pages/HomeRedirect'
import { InboxPage } from './pages/InboxPage'
import {
  IntegrationsPage,
  IntegrationsRootPage,
} from './pages/IntegrationsPage'
import { InstanceMemoriesPage } from './pages/InstanceMemoriesPage'
import { MemoriesPage } from './pages/MemoriesPage'
import { MinionPage } from './pages/MinionPage'
import { MinionsPage } from './pages/MinionsPage'
import { ModelsPage } from './pages/ModelsPage'
import { MorePage } from './pages/MorePage'
import { NodesPage } from './pages/NodesPage'
import { OrganisationMemoriesPage } from './pages/OrganisationMemoriesPage'
import { PeoplePage } from './pages/PeoplePage'
import { ProjectLayout } from './pages/ProjectLayout'
import { ProvidersPage } from './pages/ProvidersPage'
import { SecretsPage } from './pages/SecretsPage'
import { SessionPage } from './pages/SessionPage'
import { SettingsPage } from './pages/SettingsPage'
import { SignInPage } from './pages/SignInPage'
import { TerminalPage } from './pages/TerminalPage'
import { VoiceDictationPage } from './pages/VoiceDictationPage'

function AuthGate() {
  const { apiKey, desktopConnect } = useAuth()
  const pathname = useRouterState({
    select: (state) => state.location.pathname,
  })
  if (
    isDesktop() &&
    (desktopConnect || (desktopInfo()?.instanceUrl ?? '') === '')
  ) {
    return <DesktopConnectPage />
  }
  if (pathname === '/accept-invite') return <Outlet />
  if (!apiKey) return <SignInPage />
  return <Outlet />
}

function MinionsRedirect() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const navigate = useNavigate()
  useEffect(() => {
    void navigate({
      to: '/p/$slug/settings/minions',
      params: { slug },
      replace: true,
    })
  }, [navigate, slug])
  return null
}

const rootRoute = createRootRoute({
  component: AuthGate,
})

const indexRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/',
  component: HomeRedirect,
})

const acceptInviteRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/accept-invite',
  component: AcceptInvitePage,
})

const githubSettingsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/settings/github',
  component: GithubSettingsRootPage,
})

const integrationsSettingsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/settings/integrations',
  component: IntegrationsRootPage,
})

const githubAppCallbackRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/settings/github/app-callback',
  component: GithubAppCallbackPage,
})

const githubOAuthCallbackRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/settings/github/callback',
  component: GithubOAuthCallbackPage,
})

const projectRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/p/$slug',
  component: ProjectLayout,
})

const projectIndexRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/',
  component: HomePage,
})

const chatsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/chats',
  component: ChatsPage,
})

const sessionRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/sessions/$sessionId',
  component: SessionPage,
})

const inboxRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/inbox',
  component: InboxPage,
})

const goalsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/goals',
  component: GoalsPage,
})

const goalSetupRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/goals/new',
  component: GoalSetupPage,
})

const goalRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/goals/$goalId',
  validateSearch: (
    search: Record<string, unknown>,
  ): { agent?: string; dir?: string; file?: string; run?: number } => {
    const result: { agent?: string; dir?: string; file?: string; run?: number } =
      {}
    if (typeof search.agent === 'string' && search.agent !== '') {
      result.agent = search.agent
    }
    if (typeof search.dir === 'string' && search.dir !== '') {
      result.dir = search.dir
    }
    if (typeof search.file === 'string' && search.file !== '') {
      result.file = search.file
    }
    const rawRun =
      typeof search.run === 'string'
        ? search.run
        : typeof search.run === 'number'
          ? String(search.run)
          : ''
    if (/^\d+$/.test(rawRun)) {
      const run = Number(rawRun)
      if (Number.isSafeInteger(run) && run > 0) result.run = run
    }
    return result
  },
  component: GoalPage,
})

const minionsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/minions',
  component: MinionsRedirect,
})

const settingsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings',
  component: SettingsPage,
})

const settingsAppearanceRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/appearance',
  component: SettingsPage,
})

const apiKeysRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/api-keys',
  component: ApiKeysPage,
})

const memoriesRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/memories',
  component: MemoriesPage,
})

const organisationMemoriesRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/organisation-memories',
  component: OrganisationMemoriesPage,
})

const instanceMemoriesRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/instance-memories',
  component: InstanceMemoriesPage,
})

const peopleRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/people',
  component: PeoplePage,
})

const providersRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/providers',
  component: ProvidersPage,
})

const modelsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/models',
  component: ModelsPage,
})

const auditRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/audit',
  component: AuditLogPage,
})

const minionsSettingsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/minions',
  component: MinionsPage,
})

const minionSettingsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/minions/$minionId',
  component: MinionPage,
})

const secretsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/secrets',
  component: SecretsPage,
})

const nodesRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/nodes',
  component: NodesPage,
})

const githubProjectRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/github',
  component: GithubSettingsPage,
})

const voiceSettingsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/voice',
  component: VoiceDictationPage,
})

const integrationsProjectRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/integrations',
  component: IntegrationsPage,
})

const moreRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/more',
  component: MorePage,
})

const computersRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/computers',
  component: ComputersPage,
})

const terminalRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/computers/$computerId/terminal',
  component: TerminalPage,
})

const routeTree = rootRoute.addChildren([
  indexRoute,
  acceptInviteRoute,
  githubSettingsRoute,
  integrationsSettingsRoute,
  githubAppCallbackRoute,
  githubOAuthCallbackRoute,
  projectRoute.addChildren([
    projectIndexRoute,
    chatsRoute,
    sessionRoute,
    inboxRoute,
    goalsRoute,
    goalSetupRoute,
    goalRoute,
    minionsRoute,
    settingsRoute,
    settingsAppearanceRoute,
    apiKeysRoute,
    memoriesRoute,
    organisationMemoriesRoute,
    instanceMemoriesRoute,
    peopleRoute,
    providersRoute,
    modelsRoute,
    auditRoute,
    minionsSettingsRoute,
    minionSettingsRoute,
    secretsRoute,
    nodesRoute,
    githubProjectRoute,
    voiceSettingsRoute,
    integrationsProjectRoute,
    moreRoute,
    computersRoute,
    terminalRoute,
  ]),
])

export const router = createRouter({ routeTree })

declare module '@tanstack/react-router' {
  interface Register {
    router: typeof router
  }
}
