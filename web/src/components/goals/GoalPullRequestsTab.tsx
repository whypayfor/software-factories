import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { useState } from 'react'
import {
  getGithubStatus,
  listGoalPullRequests,
  refreshGoalPullRequest,
} from '../../api'
import { formatDateTime, formatRelativeTime } from '../../lib/format'
import {
  goalPullRequestChecksLabel,
  goalPullRequestReviewLabel,
  goalPullRequestSentence,
  goalPullRequestStateLabel,
  updateGoalErrorMessage,
} from '../../lib/goals'
import { protectedFileLabel } from '../../lib/protectedPaths'
import type { Goal, GoalAgent, GoalPullRequest } from '../../types'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'

interface GoalPullRequestsTabProps {
  apiKey: string | null
  slug: string
  goal: Goal
  agents: GoalAgent[]
  pollInterval: number | false
}

function openerLabel(pull: GoalPullRequest, agents: GoalAgent[]): string {
  if (!pull.session_id) return 'opened by a person'
  const agent = agents.find((entry) => entry.id === pull.session_id)
  return `opened by ${agent?.title || pull.session_id}`
}

export function GoalPullRequestsTab({
  apiKey,
  slug,
  goal,
  agents,
  pollInterval,
}: GoalPullRequestsTabProps) {
  const queryClient = useQueryClient()
  const [refreshingId, setRefreshingId] = useState<string | null>(null)
  const [refreshError, setRefreshError] = useState<string | null>(null)
  const pullRequestsQuery = useQuery({
    queryKey: ['goal-prs', apiKey, goal.id],
    queryFn: () => listGoalPullRequests(apiKey ?? '', goal.id),
    enabled: apiKey !== null && goal.id !== '',
    refetchInterval: pollInterval,
  })
  const githubQuery = useQuery({
    queryKey: ['github', apiKey],
    queryFn: () => getGithubStatus(apiKey ?? ''),
    enabled: apiKey !== null,
  })
  const refreshMutation = useMutation({
    mutationFn: (pullId: string) =>
      refreshGoalPullRequest(apiKey ?? '', goal.id, pullId),
    onMutate: (pullId) => {
      setRefreshingId(pullId)
      setRefreshError(null)
    },
    onSuccess: () => {
      void queryClient.invalidateQueries({
        queryKey: ['goal-prs', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-tasks', apiKey, goal.id],
      })
    },
    onError: (cause) => {
      setRefreshError(
        updateGoalErrorMessage(cause, 'Could not refresh the pull request.'),
      )
    },
    onSettled: () => {
      setRefreshingId(null)
    },
  })
  const pullRequests = pullRequestsQuery.data ?? []
  const installation = githubQuery.data?.installation ?? null
  const showGithubLink =
    !githubQuery.isPending && (githubQuery.data ? installation === null : false)

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex flex-none items-center justify-between gap-2 border-b border-line px-3 py-2">
        <span className="label-mono">Pull requests</span>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-3">
        {pullRequestsQuery.isPending ? (
          <p className="text-[12px] text-mut">Loading pull requests...</p>
        ) : null}
        {pullRequestsQuery.error ? (
          <p className="text-[12px] text-bad" role="alert">
            {updateGoalErrorMessage(
              pullRequestsQuery.error,
              'Failed to load pull requests.',
            )}
          </p>
        ) : null}
        {refreshError ? (
          <p className="mb-2 text-[12px] text-bad" role="alert">
            {refreshError}
          </p>
        ) : null}
        {!pullRequestsQuery.isPending &&
        !pullRequestsQuery.error &&
        pullRequests.length === 0 ? (
          <div className="space-y-2 text-[12px] text-mut">
            <p>
              No pull requests yet. Agents open pull requests when they push a
              branch by calling pull_request_open.
            </p>
            {showGithubLink ? (
              <p>
                <Link
                  to="/p/$slug/settings/github"
                  params={{ slug }}
                  className="text-acc underline-offset-2 hover:underline"
                >
                  Settings → GitHub
                </Link>{' '}
                to link an installation.
              </p>
            ) : null}
          </div>
        ) : null}
        <ul className="space-y-2">
          {pullRequests.map((pull) => {
            const sentence = goalPullRequestSentence(pull)
            const refreshing = refreshingId === pull.id
            const repositoryLabel =
              pull.number !== null
                ? `${pull.repository}#${pull.number}`
                : pull.repository
            return (
              <li
                key={pull.id}
                data-pull-request-id={pull.id}
                className="rounded-[5px] border border-line bg-panel px-3 py-2"
              >
                <div className="flex flex-wrap items-start gap-x-2 gap-y-1.5">
                  <div className="min-w-0 flex-1 basis-56">
                    <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
                      {pull.url !== '' ? (
                        <a
                          href={pull.url}
                          target="_blank"
                          rel="noopener noreferrer"
                          className="font-mono text-[11px] text-acc underline-offset-2 hover:underline"
                        >
                          {repositoryLabel}
                        </a>
                      ) : (
                        <span className="font-mono text-[11px] text-fg">
                          {repositoryLabel}
                        </span>
                      )}
                      <span className="min-w-0 text-[12.5px] font-medium break-words">
                        {pull.title}
                      </span>
                    </div>
                    <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-1 font-mono text-[10px] text-mut">
                      {pull.task !== null ? (
                        <span>T-{pull.task}</span>
                      ) : (
                        <span>No task</span>
                      )}
                      <span>{openerLabel(pull, agents)}</span>
                      <span title={formatDateTime(pull.synced_at)}>
                        synced {formatRelativeTime(pull.synced_at)}
                      </span>
                    </div>
                    <div className="mt-1.5 flex flex-wrap items-center gap-1.5">
                      <Badge variant="outline">
                        {goalPullRequestStateLabel(pull.state)}
                      </Badge>
                      {pull.draft ? (
                        <Badge variant="outline">draft</Badge>
                      ) : null}
                      <Badge variant="outline">
                        {goalPullRequestChecksLabel(pull.checks)}
                      </Badge>
                      <Badge variant="outline">
                        {goalPullRequestReviewLabel(pull.review)}
                      </Badge>
                    </div>
                    {pull.protected_files.length > 0 ? (
                      <details className="mt-2 rounded-[4px] border border-warn/30 bg-warn/10 px-2.5 py-1.5 text-[11px] text-warn">
                        <summary className="cursor-pointer">
                          Changes{' '}
                          {pull.protected_files.length === 1
                            ? 'a protected file'
                            : `${pull.protected_files.length} protected files`}
                          . Review before merging.
                        </summary>
                        <ul className="mt-1.5 space-y-0.5 font-mono text-[10.5px] break-all">
                          {pull.protected_files.map((file) => (
                            <li key={file.path}>{protectedFileLabel(file)}</li>
                          ))}
                        </ul>
                      </details>
                    ) : null}
                    {sentence ? (
                      <p className="mt-1.5 text-[11px] text-mut" role="status">
                        {sentence}
                      </p>
                    ) : null}
                  </div>
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    className="h-6 px-2 text-[10.5px]"
                    disabled={refreshing}
                    onClick={() => refreshMutation.mutate(pull.id)}
                  >
                    {refreshing ? 'Refreshing...' : 'Refresh'}
                  </Button>
                </div>
              </li>
            )
          })}
        </ul>
      </div>
    </div>
  )
}
