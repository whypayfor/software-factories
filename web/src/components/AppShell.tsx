import { useQuery } from '@tanstack/react-query'
import { Link, useNavigate, useRouterState } from '@tanstack/react-router'
import {
  Inbox,
  MessagesSquare,
  Monitor,
  Settings,
  Target,
} from 'lucide-react'
import { useEffect, useMemo, useState, type ReactNode } from 'react'
import { listSessions } from '../api'
import { useAuth } from '../auth'
import { useInboxQuery } from '../hooks/useInboxQuery'
import { useProjects } from '../hooks/useProjects'
import { useWhoami } from '../hooks/useWhoami'
import { desktopInfo, isDesktop } from '../lib/desktop'
import { blockingSessionIds } from '../lib/inbox'
import { hasProjectChoice } from '../lib/projects'
import { SETTINGS_RETURN_KEY } from '../lib/settings'
import { cn } from '../lib/utils'
import type { Project, Whoami } from '../types'
import { Brand } from './Logo'

interface AppShellProps {
  slug: string
  children: ReactNode
}

/** Returns the project picker option text, preferring the project name. */
export function projectOptionLabel(
  project: Pick<Project, 'name' | 'slug'>,
): string {
  return project.name || project.slug
}

/** Returns the account button's first line for the signed-in principal. */
export function accountIdentityLabel(user: Whoami['user']): string {
  if (!user) return 'Service account'
  return user.name || user.email
}

function instanceHost(url: string): string {
  try {
    return new URL(url).host
  } catch {
    return url
  }
}

export function AppShell({ slug, children }: AppShellProps) {
  const { apiKey, orgName, signOut, changeDesktopInstance } = useAuth()
  const whoamiQuery = useWhoami()
  const user = whoamiQuery.data?.user ?? null
  const organisation = whoamiQuery.data?.org_name ?? orgName ?? ''
  const identity = whoamiQuery.isSuccess ? accountIdentityLabel(user) : ''
  const desktopInstanceUrl = isDesktop()
    ? (desktopInfo()?.instanceUrl ?? '')
    : ''
  const desktopHost = desktopInstanceUrl
    ? instanceHost(desktopInstanceUrl)
    : ''
  const navigate = useNavigate()
  const pathname = useRouterState({
    select: (state) => state.location.pathname,
  })
  const isChatPage = /^\/p\/[^/]+\/sessions\/[^/]+$/.test(pathname)
  const isGoalPage =
    /^\/p\/[^/]+\/goals\/[^/]+$/.test(pathname) &&
    !pathname.endsWith('/goals/new')
  const [accountOpen, setAccountOpen] = useState(false)

  const projectsQuery = useProjects()

  const sessionsQuery = useQuery({
    queryKey: ['sessions', apiKey, slug],
    queryFn: () => listSessions(apiKey ?? '', slug),
    enabled: apiKey !== null && slug !== '',
    refetchInterval: 3000,
  })

  const projects = projectsQuery.data ?? []
  const hasCurrent = projects.some((project) => project.slug === slug)

  const inboxQuery = useInboxQuery(apiKey, slug)
  const inboxCount = inboxQuery.data?.blocking ?? 0
  const blockingSessions = useMemo(
    () => blockingSessionIds(inboxQuery.data?.items ?? []),
    [inboxQuery.data?.items],
  )

  useEffect(() => {
    document.title = inboxCount > 0 ? `(${inboxCount}) Factories` : 'Factories'
    return () => {
      document.title = 'Factories'
    }
  }, [inboxCount])

  useEffect(() => {
    try {
      window.sessionStorage.setItem(SETTINGS_RETURN_KEY, pathname)
    } catch {
      return
    }
  }, [pathname])

  const sessions = useMemo(() => {
    const list = sessionsQuery.data ?? []
    return [...list].sort(
      (a, b) =>
        new Date(b.created_at).getTime() - new Date(a.created_at).getTime(),
    )
  }, [sessionsQuery.data])

  const recentSessions = sessions.slice(0, 8)

  const rowClass =
    'flex items-center gap-2 rounded-[4px] px-2 py-1.5 text-[12px] text-mut transition-colors hover:bg-panel2 hover:text-fg data-[status=active]:bg-panel2 data-[status=active]:text-fg'
  const tabClass =
    'flex flex-1 flex-col items-center justify-center py-2 text-[10px] text-mut data-[status=active]:text-fg data-[status=active]:[box-shadow:inset_0_2px_0_var(--acc)]'

  return (
    <div className="flex min-h-screen bg-bg text-fg">
      <aside
        aria-label="Sidebar"
        className="sticky top-0 hidden h-screen w-56 shrink-0 flex-col border-r border-line bg-side md:flex"
      >
        <div className="px-3 pt-3 pb-2">
          <Link
            to="/p/$slug"
            params={{ slug }}
            className="inline-flex outline-none focus-visible:ring-1 focus-visible:ring-acc"
          >
            <Brand size={24} />
          </Link>
        </div>

        <div className="space-y-2 px-2 pb-2">
          {hasProjectChoice(projects, slug) ? (
          <div className="space-y-1">
            <label
              htmlFor="sidebar-project-picker"
              className="label-mono block"
            >
              Project
            </label>
            <select
              id="sidebar-project-picker"
              value={slug}
              disabled={projectsQuery.isPending || projects.length === 0}
              onChange={(event) => {
                const nextSlug = event.target.value
                void navigate({
                  to: '/p/$slug',
                  params: { slug: nextSlug },
                })
              }}
              className="h-7 w-full min-w-0 rounded-[4px] border border-line bg-panel px-2 font-mono text-[10.5px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:opacity-50"
            >
              {!hasCurrent && slug ? (
                <option value={slug}>{slug}</option>
              ) : null}
              {projects.map((project) => (
                <option key={project.id} value={project.slug}>
                  {projectOptionLabel(project)}
                </option>
              ))}
            </select>
          </div>
          ) : null}
          <Link
            to="/p/$slug"
            params={{ slug }}
            className="flex items-center justify-between rounded-[4px] border border-line bg-panel px-2 py-1.5 text-[12px] text-fg transition-colors hover:bg-panel2"
          >
            <span>New chat</span>
            <span className="font-mono text-[11px] text-mut">+</span>
          </Link>
        </div>

        <nav
          aria-label="Sidebar navigation"
          className="min-h-0 flex-1 overflow-y-auto px-2 pb-2"
        >
          <Link
            to="/p/$slug/inbox"
            params={{ slug }}
            className={rowClass}
          >
            <Inbox
              size={14}
              strokeWidth={1.75}
              aria-hidden="true"
              className="shrink-0"
            />
            <span className="min-w-0 flex-1 truncate">Inbox</span>
            {inboxCount > 0 ? (
              <span className="rounded-[2px] bg-acc px-1.5 font-mono text-[10px] font-medium text-acc-fg">
                {inboxCount}
              </span>
            ) : null}
          </Link>
          <div className="flex items-center gap-1">
            <Link
              to="/p/$slug/goals"
              params={{ slug }}
              className={cn(rowClass, 'min-w-0 flex-1')}
            >
              <Target
                size={14}
                strokeWidth={1.75}
                aria-hidden="true"
                className="shrink-0"
              />
              <span className="min-w-0 flex-1 truncate">Goals</span>
            </Link>
            <Link
              to="/p/$slug/goals/new"
              params={{ slug }}
              aria-label="New goal"
              title="New goal"
              className="flex size-6 shrink-0 items-center justify-center rounded-[4px] font-mono text-[12px] text-mut transition-colors outline-none hover:bg-panel2 hover:text-fg focus-visible:ring-1 focus-visible:ring-acc"
            >
              +
            </Link>
          </div>

          <Link
            to="/p/$slug/chats"
            params={{ slug }}
            className={rowClass}
          >
            <MessagesSquare
              size={14}
              strokeWidth={1.75}
              aria-hidden="true"
              className="shrink-0"
            />
            <span className="min-w-0 flex-1 truncate">Chats</span>
          </Link>
          <div className="label-mono px-2 pt-3 pb-1">Recent</div>
          {recentSessions.length === 0 ? (
            <p className="px-2 py-1 text-[11px] text-mut">No chats yet</p>
          ) : (
            recentSessions.map((session) => (
              <Link
                key={session.id}
                to="/p/$slug/sessions/$sessionId"
                params={{ slug, sessionId: session.id }}
                className={rowClass}
                  >
                {blockingSessions.has(session.id) ? (
                  <span
                    aria-label="Needs you"
                    className="size-1.5 shrink-0 rounded-full bg-warn"
                  />
                ) : null}
                <span className="min-w-0 flex-1 truncate">
                  {session.title || 'Untitled chat'}
                </span>
              </Link>
            ))
          )}
        </nav>

        <div className="space-y-0.5 border-t border-line px-2 py-2">
          <Link
            to="/p/$slug/computers"
            params={{ slug }}
            className={rowClass}
          >
            <Monitor
              size={14}
              strokeWidth={1.75}
              aria-hidden="true"
              className="shrink-0"
            />
            <span className="min-w-0 flex-1 truncate">Computers</span>
          </Link>
          <Link
            to="/p/$slug/settings"
            params={{ slug }}
            className={rowClass}
          >
            <Settings
              size={14}
              strokeWidth={1.75}
              aria-hidden="true"
              className="shrink-0"
            />
            <span className="min-w-0 flex-1 truncate">Settings</span>
          </Link>
        </div>

        <div className="relative border-t border-line px-2 py-2">
          <button
            type="button"
            aria-label="Account menu"
            aria-expanded={accountOpen}
            onClick={() => setAccountOpen((open) => !open)}
            className="flex w-full items-center justify-between gap-2 rounded-[4px] px-2 py-1.5 text-left transition-colors hover:bg-panel2"
          >
            <span className="min-w-0 flex-1">
              <span
                title={identity}
                className="block truncate text-[12px] text-fg"
              >
                {identity}
              </span>
              {organisation ? (
                <span
                  title={organisation}
                  className="block truncate text-[11px] text-mut"
                >
                  {organisation}
                </span>
              ) : null}
            </span>
            <span className="font-mono text-[10px] text-mut">▾</span>
          </button>
          {accountOpen ? (
            <div className="absolute right-2 bottom-full left-2 mb-1 rounded-[4px] border border-line bg-panel p-1">
              {user ? (
                <div
                  title={user.email}
                  className="truncate px-2 py-1 text-[11px] text-mut"
                >
                  {user.email}
                </div>
              ) : null}
              {desktopHost ? (
                <div
                  title={desktopInstanceUrl}
                  className="truncate px-2 pb-1 font-mono text-[10px] text-mut"
                >
                  {desktopHost}
                </div>
              ) : null}
              {desktopHost ? (
                <button
                  type="button"
                  onClick={() => {
                    setAccountOpen(false)
                    void changeDesktopInstance()
                  }}
                  className="w-full rounded-[3px] px-2 py-1.5 text-left text-[12px] text-fg transition-colors hover:bg-panel2"
                >
                  Change instance
                </button>
              ) : null}
              <button
                type="button"
                onClick={() => {
                  setAccountOpen(false)
                  void signOut()
                }}
                className="w-full rounded-[3px] px-2 py-1.5 text-left text-[12px] text-fg transition-colors hover:bg-panel2"
              >
                Sign out
              </button>
            </div>
          ) : null}
        </div>
      </aside>

      <main className="min-w-0 flex-1 pb-16 md:pb-0">
        {isChatPage || isGoalPage ? (
          children
        ) : (
          <div className="mx-auto w-full max-w-5xl px-3 py-4 sm:px-4 sm:py-6">
            {children}
          </div>
        )}
      </main>

      <nav
        aria-label="Phone navigation"
        className="fixed inset-x-0 bottom-0 z-30 flex border-t border-line bg-side md:hidden"
      >
        <Link
          to="/p/$slug/chats"
          params={{ slug }}
          className={tabClass}
        >
          Chat
        </Link>
        <Link
          to="/p/$slug/inbox"
          params={{ slug }}
          className={tabClass}
        >
          <span className="inline-flex items-center gap-1">
            Inbox
            {inboxCount > 0 ? (
              <span className="rounded-[2px] bg-acc px-1 font-mono text-[9px] font-medium text-acc-fg">
                {inboxCount}
              </span>
            ) : null}
          </span>
        </Link>
        <Link
          to="/p/$slug/goals"
          params={{ slug }}
          className={tabClass}
        >
          Goals
        </Link>
        <Link
          to="/p/$slug/more"
          params={{ slug }}
          className={tabClass}
        >
          More
        </Link>
      </nav>
    </div>
  )
}
