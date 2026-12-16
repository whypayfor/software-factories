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
import { AcceptInvitePage } from './pages/AcceptInvitePage'
import { ApiKeysPage } from './pages/ApiKeysPage'
import { AuditLogPage } from './pages/AuditLogPage'
import { ChatsPage } from './pages/ChatsPage'
import { ComingSoonPage } from './pages/ComingSoonPage'
import { ComputersPage } from './pages/ComputersPage'
import { HomePage } from './pages/HomePage'
import { HomeRedirect } from './pages/HomeRedirect'
import { InboxPage } from './pages/InboxPage'
import { MorePage } from './pages/MorePage'
import { PeoplePage } from './pages/PeoplePage'
import { PlaceholderSettingsPage } from './pages/PlaceholderSettingsPage'
import { ProjectLayout } from './pages/ProjectLayout'
import { ProvidersPage } from './pages/ProvidersPage'
import { SessionPage } from './pages/SessionPage'
import { SettingsPage } from './pages/SettingsPage'
import { SignInPage } from './pages/SignInPage'
import { TerminalPage } from './pages/TerminalPage'

function AuthGate() {
  const { apiKey } = useAuth()
  const pathname = useRouterState({
    select: (state) => state.location.pathname,
  })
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
  component: () => (
    <ComingSoonPage
      title="Goals"
      description="Shared, outcome-level work with one orchestrator and the agents it starts."
    />
  ),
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

const auditRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/audit',
  component: AuditLogPage,
})

const minionsSettingsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/minions',
  component: () => (
    <PlaceholderSettingsPage
      title="Minions"
      description="Organisation-level identities that shared work runs as, with their own credentials, secrets and computers."
    />
  ),
})

const secretsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/secrets',
  component: () => (
    <PlaceholderSettingsPage
      title="Secrets"
      description="Personal, organisation and minion secrets will be managed here."
    />
  ),
})

const nodesRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/nodes',
  component: () => (
    <PlaceholderSettingsPage
      title="Nodes"
      description="Pools and nodes that run computers will be managed here."
    />
  ),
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
  projectRoute.addChildren([
    projectIndexRoute,
    chatsRoute,
    sessionRoute,
    inboxRoute,
    goalsRoute,
    minionsRoute,
    settingsRoute,
    settingsAppearanceRoute,
    apiKeysRoute,
    peopleRoute,
    providersRoute,
    auditRoute,
    minionsSettingsRoute,
    secretsRoute,
    nodesRoute,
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
