import { useQuery } from '@tanstack/react-query'
import { Link, useNavigate, useParams } from '@tanstack/react-router'
import { listProjects } from '../api'
import { useAuth } from '../auth'
import { Button } from '../components/ui/button'
import { Card, CardContent } from '../components/ui/card'

export function MorePage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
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
    <div className="space-y-5">
      <div>
        <div className="label-mono">Menu</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">More</h1>
      </div>

      <Card>
        <CardContent className="space-y-2 p-3">
          <div className="label-mono">Project</div>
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
            className="h-8 w-full min-w-0 rounded-[4px] border border-line bg-panel px-2 font-mono text-[11px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:opacity-50"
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
        </CardContent>
      </Card>

      <div className="space-y-2">
        <Link
          to="/p/$slug/computers"
          params={{ slug }}
          className="block rounded-[6px] border border-line bg-panel px-3 py-2.5 text-[13px] transition-colors hover:bg-panel2"
        >
          Computers
        </Link>
        <Link
          to="/p/$slug/minions"
          params={{ slug }}
          className="block rounded-[6px] border border-line bg-panel px-3 py-2.5 text-[13px] transition-colors hover:bg-panel2"
        >
          Minions
        </Link>
        <Link
          to="/p/$slug/settings"
          params={{ slug }}
          className="block rounded-[6px] border border-line bg-panel px-3 py-2.5 text-[13px] transition-colors hover:bg-panel2"
        >
          Settings
        </Link>
      </div>

      <div className="flex items-center justify-between gap-3 rounded-[6px] border border-line bg-panel px-3 py-2.5">
        <span className="min-w-0 truncate text-[12px] text-mut">
          {orgName ?? 'Account'}
        </span>
        <Button
          variant="outline"
          size="sm"
          onClick={() => {
            void signOut()
          }}
        >
          Sign out
        </Button>
      </div>
    </div>
  )
}
