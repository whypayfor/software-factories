import { Outlet, useNavigate, useParams } from '@tanstack/react-router'
import { useEffect } from 'react'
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

export function ProjectIndexRedirect() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const navigate = useNavigate()

  useEffect(() => {
    void navigate({
      to: '/p/$slug/sessions',
      params: { slug },
      replace: true,
    })
  }, [navigate, slug])

  return null
}
