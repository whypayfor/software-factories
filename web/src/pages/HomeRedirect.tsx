import { useQuery } from '@tanstack/react-query'
import { useNavigate } from '@tanstack/react-router'
import { useEffect } from 'react'
import { listProjects } from '../api'
import { useAuth } from '../auth'
import { Button } from '../components/ui/button'
import { Card, CardContent } from '../components/ui/card'

export function HomeRedirect() {
  const { apiKey, signOut } = useAuth()
  const navigate = useNavigate()
  const projectsQuery = useQuery({
    queryKey: ['projects', apiKey],
    queryFn: () => listProjects(apiKey ?? ''),
    enabled: apiKey !== null,
  })
  const firstSlug = projectsQuery.data?.[0]?.slug

  useEffect(() => {
    if (!firstSlug) return
    void navigate({
      to: '/p/$slug/sessions',
      params: { slug: firstSlug },
      replace: true,
    })
  }, [firstSlug, navigate])

  return (
    <main className="flex min-h-screen items-center justify-center p-4">
      <Card className="w-full max-w-sm">
        <CardContent className="space-y-3 pt-4">
          {projectsQuery.isPending ? (
            <p className="text-sm text-muted-foreground">Loading projects...</p>
          ) : null}
          {projectsQuery.isError ? (
            <>
              <p className="text-sm text-destructive" role="alert">
                {projectsQuery.error instanceof Error
                  ? projectsQuery.error.message
                  : 'failed to load projects'}
              </p>
              <Button
                variant="outline"
                size="sm"
                onClick={() => {
                  void signOut()
                }}
              >
                Sign out
              </Button>
            </>
          ) : null}
          {projectsQuery.isSuccess && projectsQuery.data.length === 0 ? (
            <>
              <p className="text-sm text-muted-foreground">
                No projects are available for this account.
              </p>
              <Button
                variant="outline"
                size="sm"
                onClick={() => {
                  void signOut()
                }}
              >
                Sign out
              </Button>
            </>
          ) : null}
        </CardContent>
      </Card>
    </main>
  )
}
