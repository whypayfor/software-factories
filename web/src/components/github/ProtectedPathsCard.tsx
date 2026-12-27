import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import {
  getProtectedPaths,
  resetProtectedPaths,
  saveProtectedPaths,
} from '../../api'
import { githubErrorMessage } from '../../lib/github'
import {
  PROTECTED_PATHS_MODES,
  protectedPathRules,
  protectedPathsDraft,
  type ProtectedPathsDraft,
} from '../../lib/protectedPaths'
import type { ProtectedPathsSettings } from '../../types'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Label } from '../ui/label'
import { SegmentedControl } from '../ui/segmented'
import { Textarea } from '../ui/textarea'

interface ProtectedPathsCardProps {
  apiKey: string | null
  canManage: boolean
}

/** Lets an organisation choose which files agents may not change unnoticed. */
export function ProtectedPathsCard({
  apiKey,
  canManage,
}: ProtectedPathsCardProps) {
  const queryClient = useQueryClient()
  const queryKey = ['github-protected-paths', apiKey]
  const [edited, setEdited] = useState<ProtectedPathsDraft | null>(null)
  const settingsQuery = useQuery({
    queryKey,
    queryFn: () => getProtectedPaths(apiKey ?? ''),
    enabled: apiKey !== null,
  })
  const onSuccess = (settings: ProtectedPathsSettings) => {
    queryClient.setQueryData(queryKey, settings)
    setEdited(null)
  }
  const saveMutation = useMutation({
    mutationFn: (draft: ProtectedPathsDraft) =>
      saveProtectedPaths(apiKey ?? '', {
        rules: protectedPathRules(draft),
        on_match: draft.mode,
      }),
    onSuccess,
  })
  const resetMutation = useMutation({
    mutationFn: () => resetProtectedPaths(apiKey ?? ''),
    onSuccess,
  })

  const settings = settingsQuery.data
  const draft = edited ?? (settings ? protectedPathsDraft(settings) : null)
  const pending = saveMutation.isPending || resetMutation.isPending
  const error = settingsQuery.error ?? saveMutation.error ?? resetMutation.error
  const mode = PROTECTED_PATHS_MODES.find((entry) => entry.value === draft?.mode)
  const edit = (change: Partial<ProtectedPathsDraft>) => {
    if (!draft) return
    saveMutation.reset()
    resetMutation.reset()
    setEdited({ ...draft, ...change })
  }

  return (
    <Card>
      <CardContent className="space-y-4 p-4">
        <div className="space-y-1">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h2 className="text-[14px] font-medium tracking-[-0.03em]">
              Protected files
            </h2>
            {settings?.is_default ? (
              <Badge variant="outline">recommended rules</Badge>
            ) : null}
          </div>
          <p className="max-w-3xl text-[12px] text-mut">
            Stops an agent from weakening tests, lint rules or CI in a pull
            request without anyone noticing. Tests written inside a source file
            are not covered.
          </p>
        </div>

        {settingsQuery.isPending ? (
          <p className="text-[12px] text-mut">Loading protected files...</p>
        ) : null}

        {draft ? (
          <form
            className="space-y-4"
            onSubmit={(event: FormEvent) => {
              event.preventDefault()
              saveMutation.mutate(draft)
            }}
          >
            <div className="space-y-1.5">
              <div className="label-mono">When an agent changes one</div>
              <SegmentedControl
                ariaLabel="When an agent changes a protected file"
                value={draft.mode}
                onChange={(value) => edit({ mode: value })}
                options={PROTECTED_PATHS_MODES.map((entry) => ({
                  value: entry.value,
                  label: entry.label,
                  disabled: !canManage || pending,
                }))}
              />
              <p className="text-[12px] text-mut">{mode?.description}</p>
            </div>

            {draft.mode !== 'allow' ? (
              <div className="grid gap-4 md:grid-cols-2">
                <div className="space-y-1.5">
                  <Label htmlFor="protected-additions">
                    Adding is fine, removing is not
                  </Label>
                  <Textarea
                    id="protected-additions"
                    className="min-h-44 font-mono text-[11px]"
                    spellCheck={false}
                    readOnly={!canManage}
                    disabled={pending}
                    value={draft.additionsOnly}
                    onChange={(event) =>
                      edit({ additionsOnly: event.target.value })
                    }
                  />
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="protected-no-change">Any change counts</Label>
                  <Textarea
                    id="protected-no-change"
                    className="min-h-44 font-mono text-[11px]"
                    spellCheck={false}
                    readOnly={!canManage}
                    disabled={pending}
                    value={draft.noChange}
                    onChange={(event) => edit({ noChange: event.target.value })}
                  />
                </div>
                <p className="text-[11px] text-mut md:col-span-2">
                  One pattern per line, from the root of the repository.{' '}
                  <code>*</code> stays within one folder and <code>**</code>{' '}
                  crosses folders.
                </p>
              </div>
            ) : null}

            {canManage ? (
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  type="submit"
                  size="sm"
                  disabled={edited === null || pending}
                >
                  {saveMutation.isPending ? 'Saving...' : 'Save'}
                </Button>
                {!settings?.is_default ? (
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    disabled={pending}
                    onClick={() => resetMutation.mutate()}
                  >
                    {resetMutation.isPending
                      ? 'Restoring...'
                      : 'Use recommended rules'}
                  </Button>
                ) : null}
              </div>
            ) : (
              <p className="text-[12px] text-mut">
                Only an organisation owner or admin can change this.
              </p>
            )}
          </form>
        ) : null}

        {error ? (
          <p className="text-[12px] text-bad" role="alert">
            {githubErrorMessage(error, 'Could not update the protected files.')}
          </p>
        ) : null}
      </CardContent>
    </Card>
  )
}
