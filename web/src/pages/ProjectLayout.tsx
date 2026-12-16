import { Outlet, useNavigate, useParams } from '@tanstack/react-router'
import { useEffect } from 'react'
import { AppHeader } from '../components/AppHeader'

export function ProjectLayout() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''

  return (
    <div className="min-h-screen bg-background">
      <AppHeader slug={slug} />
      <main className="mx-auto max-w-5xl px-3 py-4 sm:px-4 sm:py-6">
        <Outlet />
      </main>
    </div>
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
