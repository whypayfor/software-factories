import { useQuery } from '@tanstack/react-query'
import { Link, useNavigate } from '@tanstack/react-router'
import { listProjects } from '../api'
import { useAuth } from '../auth'
import { Button, buttonVariants } from './ui/button'
import { cn } from '../lib/utils'

export function AppHeader({ slug }: { slug: string }) {
  const { apiKey, orgName, signOut } = useAuth()
  const navigate = useNavigate()
  const projectsQuery = useQuery({
    queryKey: ['projects', apiKey],
    queryFn: () => listProjects(apiKey ?? ''),
    enabled: apiKey !== null,
    staleTime: 30_000,
  })
  const projects = projectsQuery.data ?? []
  const hasCurrent = projects.some((project) => project.slug === slug)

  return (
    <header className="border-b bg-card/60">
      <div className="mx-auto flex max-w-5xl flex-wrap items-center gap-2 px-3 py-3 sm:px-4">
        <Link
          to="/p/$slug/sessions"
          params={{ slug }}
          className="mr-1 text-sm font-semibold tracking-tight"
        >
          Software Factories
        </Link>
        <nav className="flex items-center gap-1">
          <Link
            to="/p/$slug/sessions"
            params={{ slug }}
            className={cn(buttonVariants({ variant: 'ghost', size: 'sm' }))}
            activeProps={{ className: 'bg-accent text-accent-foreground' }}
          >
            Sessions
          </Link>
          <Link
            to="/p/$slug/computers"
            params={{ slug }}
            className={cn(buttonVariants({ variant: 'ghost', size: 'sm' }))}
            activeProps={{ className: 'bg-accent text-accent-foreground' }}
          >
            Computers
          </Link>
        </nav>
        <div className="ml-auto flex min-w-0 flex-wrap items-center gap-2">
          <select
            aria-label="Project"
            value={slug}
            disabled={projectsQuery.isPending || projects.length === 0}
            onChange={(event) => {
              const nextSlug = event.target.value
              void navigate({
                to: '/p/$slug/sessions',
                params: { slug: nextSlug },
              })
            }}
            className="h-8 max-w-44 min-w-0 rounded-md border border-input bg-background px-2 text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-50"
          >
            {!hasCurrent && slug ? (
              <option value={slug}>{slug}</option>
            ) : null}
            {projects.map((project) => (
              <option key={project.id} value={project.slug}>
                {project.name}
              </option>
            ))}
          </select>
          {orgName ? (
            <span className="truncate text-sm text-muted-foreground">
              {orgName}
            </span>
          ) : null}
          <Button
            variant="ghost"
            size="sm"
            onClick={() => {
              void signOut()
            }}
          >
            Sign out
          </Button>
        </div>
      </div>
    </header>
  )
}
