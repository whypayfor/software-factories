import {
  createRootRoute,
  createRoute,
  createRouter,
  Outlet,
} from '@tanstack/react-router'
import { useAuth } from './auth'
import { ChatsPage } from './pages/ChatsPage'
import { ComingSoonPage } from './pages/ComingSoonPage'
import { ComputersPage } from './pages/ComputersPage'
import { HomePage } from './pages/HomePage'
import { HomeRedirect } from './pages/HomeRedirect'
import { InboxPage } from './pages/InboxPage'
import { MorePage } from './pages/MorePage'
import { ProjectLayout } from './pages/ProjectLayout'
import { ProvidersPage } from './pages/ProvidersPage'
import { SessionPage } from './pages/SessionPage'
import { SettingsPage } from './pages/SettingsPage'
import { SignInPage } from './pages/SignInPage'
import { TerminalPage } from './pages/TerminalPage'

function AuthGate() {
  const { apiKey } = useAuth()
  if (!apiKey) return <SignInPage />
  return <Outlet />
}

const rootRoute = createRootRoute({
  component: AuthGate,
})

const indexRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/',
  component: HomeRedirect,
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
  component: () => (
    <ComingSoonPage
      title="Minions"
      description="Organisation-level profiles that work runs as, with their own credentials, secrets and computers."
    />
  ),
})

const settingsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings',
  component: SettingsPage,
})

const providersRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/settings/providers',
  component: ProvidersPage,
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
  projectRoute.addChildren([
    projectIndexRoute,
    chatsRoute,
    sessionRoute,
    inboxRoute,
    goalsRoute,
    minionsRoute,
    settingsRoute,
    providersRoute,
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
