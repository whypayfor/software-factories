import { createElement, type ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { Project, Team } from '../types'

const state = vi.hoisted(() => ({
  projects: [] as Project[],
  slug: 'default',
}))

vi.mock('../auth', () => ({
  useAuth: () => ({
    apiKey: 'key',
    orgName: 'Acme',
    signOut: () => undefined,
  }),
}))

vi.mock('../hooks/useProjects', () => ({
  useProjects: () => ({ data: state.projects }),
}))

vi.mock('../hooks/useWhoami', () => ({
  useWhoami: () => ({ data: null }),
}))

vi.mock('@tanstack/react-query', () => {
  const mutation = {
    mutate: () => undefined,
    isPending: false,
    variables: undefined,
  }
  return {
    useQuery: () => ({
      data: [],
      isPending: false,
      isSuccess: true,
      isError: false,
    }),
    useQueries: () => [],
    useMutation: () => mutation,
    useQueryClient: () => ({
      invalidateQueries: () => undefined,
      setQueryData: () => undefined,
      getQueryData: () => undefined,
    }),
  }
})

vi.mock('@tanstack/react-router', async () => {
  const React = await import('react')
  return {
    Link: (props: { to?: string; children?: ReactNode }) =>
      React.createElement('a', { href: props.to }, props.children),
    useParams: () => ({ slug: state.slug }),
    useNavigate: () => () => undefined,
  }
})

import { TeamsTab } from '../components/people/TeamsTab'
import { ChatsPage } from '../pages/ChatsPage'
import { ComputersPage } from '../pages/ComputersPage'
import { GoalsPage } from '../pages/GoalsPage'
import { MorePage } from '../pages/MorePage'
import { currentProjectName, hasProjectChoice } from './projects'

describe('project helpers', () => {
  it('shows a project choice only when there is a choice to make', () => {
    expect(hasProjectChoice([], 'default')).toBe(false)
    expect(hasProjectChoice([{ slug: 'default' }], 'default')).toBe(false)
    expect(hasProjectChoice([{ slug: 'default' }], 'other')).toBe(true)
    expect(
      hasProjectChoice([{ slug: 'default' }, { slug: 'web' }], 'default'),
    ).toBe(true)
    expect(
      hasProjectChoice([{ slug: 'default' }, { slug: 'web' }], 'other'),
    ).toBe(true)
  })

  it('names the current project with its name, then its slug', () => {
    expect(currentProjectName([], 'default')).toBe('default')
    expect(
      currentProjectName([{ name: 'Default', slug: 'default' }], 'default'),
    ).toBe('Default')
    expect(currentProjectName([{ name: '', slug: 'default' }], 'default')).toBe(
      'default',
    )
    expect(
      currentProjectName(
        [
          { name: 'Default', slug: 'default' },
          { name: 'Web', slug: 'web' },
        ],
        'web',
      ),
    ).toBe('Web')
  })

  it('falls back to the slug when the current project is not in the list', () => {
    expect(
      currentProjectName(
        [
          { name: 'Default', slug: 'default' },
          { name: 'Web', slug: 'web' },
        ],
        'missing',
      ),
    ).toBe('missing')
  })
})

const defaultProject: Project = {
  id: 'prj_default',
  slug: 'default',
  name: 'Default',
}
const webProject: Project = {
  id: 'prj_web',
  slug: 'web',
  name: 'Web',
}
const team: Team = {
  id: 'tm_1',
  name: 'Platform',
  created_at: '2026-01-01T00:00:00Z',
  members: [],
}

function renderGoals(): string {
  return renderToStaticMarkup(createElement(GoalsPage))
}

function renderChats(): string {
  return renderToStaticMarkup(createElement(ChatsPage))
}

function renderComputers(): string {
  return renderToStaticMarkup(createElement(ComputersPage))
}

function renderMore(): string {
  return renderToStaticMarkup(createElement(MorePage))
}

function renderTeams(): string {
  return renderToStaticMarkup(
    createElement(TeamsTab, {
      teams: [team],
      members: [],
      whoami: null,
      callerRole: 'owner',
      canManage: true,
      pending: false,
      error: null,
    }),
  )
}

describe('single project hides project wording', () => {
  beforeEach(() => {
    state.slug = 'default'
    state.projects = [defaultProject]
  })

  it('has no project eyebrow on goals, chats and computers', () => {
    for (const html of [renderGoals(), renderChats(), renderComputers()]) {
      expect(html).not.toContain('label-mono">Project<')
      expect(html).not.toContain('label-mono">Default<')
    }
    expect(renderChats()).not.toContain('in this project')
    expect(renderComputers()).not.toContain('in this project')
  })

  it('hides the More page project card', () => {
    const html = renderMore()
    expect(html).not.toContain('aria-label="Project"')
    expect(html).not.toContain('label-mono">Project<')
  })

  it('shows a Role heading and no project select for teams', () => {
    const html = renderTeams()
    expect(html).toContain('label-mono">Role<')
    expect(html).not.toContain('Project roles')
    expect(html).not.toContain('project roles')
    expect(html).not.toContain('aria-label="Project for Platform"')
    expect(html).toContain('aria-label="Role for Platform"')
    expect(html).toContain('Add role')
  })
})

describe('multiple projects show the project', () => {
  beforeEach(() => {
    state.slug = 'default'
    state.projects = [defaultProject, webProject]
  })

  it('shows the current project name as the eyebrow', () => {
    for (const html of [renderGoals(), renderChats(), renderComputers()]) {
      expect(html).toContain('label-mono">Default<')
    }
    expect(renderChats()).toContain('in this project')
  })

  it('shows the More page project card', () => {
    const html = renderMore()
    expect(html).toContain('aria-label="Project"')
    expect(html).toContain('label-mono">Project<')
  })

  it('shows the Project roles heading and select for teams', () => {
    const html = renderTeams()
    expect(html).toContain('label-mono">Project roles<')
    expect(html).toContain('aria-label="Project for Platform"')
    expect(html).toContain('aria-label="Role for Platform"')
    expect(html).toContain('Add project role')
  })
})
