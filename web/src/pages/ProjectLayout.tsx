import { Outlet, useParams, useRouterState } from '@tanstack/react-router'
import { AppShell } from '../components/AppShell'
import { SettingsShell } from '../components/SettingsShell'

export function ProjectLayout() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const pathname = useRouterState({
    select: (state) => state.location.pathname,
  })

  if (pathname.startsWith(`/p/${slug}/settings`)) {
    return (
      <SettingsShell slug={slug}>
        <Outlet />
      </SettingsShell>
    )
  }

  return (
    <AppShell slug={slug}>
      <Outlet />
    </AppShell>
  )
}
