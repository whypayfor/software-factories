import { Link, useRouterState } from '@tanstack/react-router'
import { useState, type ReactNode } from 'react'
import { useWhoami } from '../hooks/useWhoami'
import {
  SETTINGS_RETURN_KEY,
  canSeeSettingsPage,
  settingsBackTarget,
  settingsGroups,
  settingsPageForPath,
  settingsPath,
} from '../lib/settings'
import { cn } from '../lib/utils'
import { Brand } from './Logo'
import { Card, CardContent } from './ui/card'

interface SettingsShellProps {
  slug: string
  children: ReactNode
}

function storedReturnPath(): string | null {
  try {
    return window.sessionStorage.getItem(SETTINGS_RETURN_KEY)
  } catch {
    return null
  }
}

function navLinkClass(active: boolean): string {
  return cn(
    'flex items-center gap-[9px] rounded-[4px] px-2 py-1.5 text-[12px] transition-colors',
    active
      ? 'bg-panel2 font-medium text-fg'
      : 'text-mut hover:bg-panel2 hover:text-fg',
  )
}

export function SettingsShell({ slug, children }: SettingsShellProps) {
  const pathname = useRouterState({
    select: (state) => state.location.pathname,
  })
  const whoamiQuery = useWhoami()
  const [stored] = useState(storedReturnPath)
  const backTo = settingsBackTarget(slug, stored)
  const basePath = `/p/${slug}/settings`
  const normalized = pathname.replace(/\/+$/, '')
  const isRoot = normalized === basePath
  const pageId = settingsPageForPath(slug, pathname) ?? 'appearance'
  const groups = settingsGroups(whoamiQuery.data)
  const allowed =
    whoamiQuery.isSuccess
      ? canSeeSettingsPage(whoamiQuery.data, pageId)
      : false

  const navContent = whoamiQuery.isPending ? (
    <p className="px-2 py-1 text-[11px] text-mut">Loading...</p>
  ) : whoamiQuery.isError ? (
    <p className="px-2 py-1 text-[11px] text-bad" role="alert">
      {whoamiQuery.error instanceof Error
        ? whoamiQuery.error.message
        : 'could not load your permissions'}
    </p>
  ) : (
    groups.map((group) => (
      <div key={group.id}>
        <div className="label-mono px-2 pt-4 pb-0.5">{group.label}</div>
        {group.items.map((item) => {
          const Icon = item.icon
          return (
            <Link
              key={item.id}
              to={settingsPath(slug, item.id)}
              className={navLinkClass(item.id === pageId)}
              aria-current={item.id === pageId ? 'page' : undefined}
            >
              <Icon
                size={14}
                strokeWidth={1.75}
                aria-hidden="true"
                className="shrink-0"
              />
              <span className="min-w-0 truncate">{item.label}</span>
            </Link>
          )
        })}
      </div>
    ))
  )

  const pageContent = whoamiQuery.isPending ? (
    <p className="text-[12px] text-mut">Loading...</p>
  ) : whoamiQuery.isError ? (
    <Card>
      <CardContent className="p-4 text-[12px] text-bad" role="alert">
        {whoamiQuery.error instanceof Error
          ? whoamiQuery.error.message
          : 'could not load your permissions'}
      </CardContent>
    </Card>
  ) : !allowed ? (
    <Card>
      <CardContent className="space-y-2 p-5">
        <h1 className="text-xl font-medium tracking-[-0.04em]">
          You do not have access
        </h1>
        <p className="text-[12px] text-mut">
          Your account does not have permission to open this settings page.
        </p>
      </CardContent>
    </Card>
  ) : (
    children
  )

  const mobileList = (
    <div className="space-y-4">
      <div>
        <div className="label-mono">Settings</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Settings
        </h1>
      </div>
      <Link
        to={backTo}
        className="block rounded-[6px] border border-line bg-panel px-3 py-2.5 text-[13px] transition-colors hover:bg-panel2"
      >
        ← Back to Factories
      </Link>
      <nav aria-label="Settings sections" className="space-y-4">
        {groups.map((group) => (
          <div key={group.id} className="space-y-1.5">
            <div className="label-mono">{group.label}</div>
            <div className="overflow-hidden rounded-[6px] border border-line bg-panel">
              {group.items.map((item) => {
                const Icon = item.icon
                return (
                  <Link
                    key={item.id}
                    to={settingsPath(slug, item.id)}
                    className="flex items-center justify-between border-b border-line px-3 py-2.5 text-[13px] transition-colors last:border-b-0 hover:bg-panel2"
                  >
                    <span className="flex items-center gap-[9px]">
                      <Icon
                        size={14}
                        strokeWidth={1.75}
                        aria-hidden="true"
                        className="shrink-0"
                      />
                      <span>{item.label}</span>
                    </span>
                    <span
                      aria-hidden="true"
                      className="font-mono text-[11px] text-mut"
                    >
                      ›
                    </span>
                  </Link>
                )
              })}
            </div>
          </div>
        ))}
      </nav>
    </div>
  )

  return (
    <div className="flex min-h-screen bg-bg text-fg">
      <aside
        aria-label="Settings navigation"
        className="sticky top-0 hidden h-screen w-52 shrink-0 flex-col border-r border-line bg-side md:flex"
      >
        <div className="px-3 pt-3 pb-2">
          <Link
            to={backTo}
            className="inline-flex outline-none focus-visible:ring-1 focus-visible:ring-acc"
          >
            <Brand size={24} />
          </Link>
        </div>
        <div className="px-2 pb-2">
          <Link
            to={backTo}
            className="block rounded-[4px] px-2 py-1.5 text-[12px] text-mut transition-colors hover:bg-panel2 hover:text-fg"
          >
            ← Back to Factories
          </Link>
        </div>
        <nav
          aria-label="Settings sections"
          className="min-h-0 flex-1 overflow-y-auto px-2 pb-3"
        >
          {navContent}
        </nav>
      </aside>

      <div className="min-w-0 flex-1">
        {isRoot ? (
          <>
            <div className="px-3 py-4 sm:px-4 md:hidden">
              {whoamiQuery.isSuccess ? mobileList : pageContent}
            </div>
            <main className="mx-auto hidden w-full max-w-5xl px-3 py-4 sm:px-4 sm:py-6 md:block">
              {pageContent}
            </main>
          </>
        ) : (
          <main className="mx-auto w-full max-w-5xl px-3 py-4 sm:px-4 sm:py-6">
            <div className="mb-3 md:hidden">
              <Link
                to={basePath}
                className="text-[11px] text-mut underline-offset-2 hover:underline"
              >
                ← Settings
              </Link>
            </div>
            {pageContent}
          </main>
        )}
      </div>
    </div>
  )
}
