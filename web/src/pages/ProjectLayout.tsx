import { Outlet, useParams } from '@tanstack/react-router'
import { AppShell } from '../components/AppShell'

export function ProjectLayout() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''

  return (
    <AppShell slug={slug}>
      <Outlet />
    </AppShell>
  )
}
