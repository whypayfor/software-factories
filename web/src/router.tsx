import {
  createRootRoute,
  createRoute,
  createRouter,
  Outlet,
} from '@tanstack/react-router'
import { useAuth } from './auth'
import { ComputersPage } from './pages/ComputersPage'
import { HomeRedirect } from './pages/HomeRedirect'
import { ProjectIndexRedirect, ProjectLayout } from './pages/ProjectLayout'
import { SessionPage } from './pages/SessionPage'
import { SessionsPage } from './pages/SessionsPage'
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
  component: ProjectIndexRedirect,
})

const sessionsRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/sessions',
  component: SessionsPage,
})

const sessionRoute = createRoute({
  getParentRoute: () => projectRoute,
  path: '/sessions/$sessionId',
  component: SessionPage,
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
    sessionsRoute,
    sessionRoute,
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
