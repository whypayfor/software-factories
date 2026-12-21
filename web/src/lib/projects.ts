import type { Project } from '../types'

/** Reports whether the UI should offer a project picker for the current route. */
export function hasProjectChoice(
  projects: Pick<Project, 'slug'>[],
  slug: string,
): boolean {
  if (projects.length > 1) return true
  return projects.length === 1 && projects[0]?.slug !== slug
}

/** Returns the current project's display name, falling back to the slug. */
export function currentProjectName(
  projects: Pick<Project, 'name' | 'slug'>[],
  slug: string,
): string {
  const project = projects.find((item) => item.slug === slug)
  if (!project) return slug
  return project.name || project.slug
}
