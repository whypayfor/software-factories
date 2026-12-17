import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState, type CSSProperties } from 'react'
import { getComputer, startComputer } from '../api'
import { useAuth } from '../auth'
import { canReadActivity, type ActivityTarget } from '../lib/activity'
import type { ChangedFile } from '../lib/changes'
import {
  resolveComputerAvailability,
  type ComputerAvailability,
} from '../lib/computerState'
import { cn } from '../lib/utils'
import { useWhoami } from '../hooks/useWhoami'
import { ActivitySection } from './ActivitySection'
import { ChangesTab } from './ChangesTab'
import { ComputerStateNotice } from './ComputerStateNotice'
import { FilesTab } from './FilesTab'
import { RunDetailsTab } from './RunDetailsTab'
import { TerminalView } from './TerminalView'
import { Button } from './ui/button'
import { Tabs } from './ui/tabs'

export type WorkspaceTab =
  | 'changes'
  | 'terminal'
  | 'files'
  | 'activity'
  | 'details'

interface WorkspacePanelProps {
  width: number
  computerId: string | null
  sessionTarget: ActivityTarget | null
  activeTab: WorkspaceTab
  onTabChange: (tab: WorkspaceTab) => void
  changes: ChangedFile[]
  runRevision: number
  selectedPath: string | null
  onSelectPath: (path: string) => void
  onShowChanges: (path: string) => void
  onShowInChat: (toolCallId: string) => void
  onClose: () => void
}

export function WorkspacePanel({
  width,
  computerId,
  sessionTarget,
  activeTab,
  onTabChange,
  changes,
  runRevision,
  selectedPath,
  onSelectPath,
  onShowChanges,
  onShowInChat,
  onClose,
}: WorkspacePanelProps) {
  const { apiKey } = useAuth()
  const whoami = useWhoami().data
  const queryClient = useQueryClient()
  const [terminalMounted, setTerminalMounted] = useState(false)
  const canSeeActivity =
    sessionTarget !== null && canReadActivity(whoami, sessionTarget)
  const sessionId =
    sessionTarget?.kind === 'session' ? sessionTarget.id : null
  const [unavailable, setUnavailable] = useState<{
    computerId: string | null
    message: string
  } | null>(null)
  const unavailableMessage =
    unavailable && unavailable.computerId === computerId
      ? unavailable.message
      : null

  const needsComputer = activeTab === 'terminal' || activeTab === 'files'
  const computerQuery = useQuery({
    queryKey: ['computer', apiKey, computerId],
    queryFn: () => getComputer(apiKey ?? '', computerId ?? ''),
    enabled: apiKey !== null && computerId !== null && needsComputer,
    refetchInterval: 3000,
  })

  const startMutation = useMutation({
    mutationFn: () => startComputer(apiKey ?? '', computerId ?? ''),
    onSuccess: () => {
      setUnavailable(null)
      void queryClient.invalidateQueries({
        queryKey: ['computer', apiKey, computerId],
      })
    },
  })

  const availability = resolveComputerAvailability({
    computerId,
    isPending: computerQuery.isPending,
    error: computerQuery.error,
    computer: computerQuery.data,
  })

  function handleTabChange(tab: WorkspaceTab) {
    onTabChange(tab)
    if (tab === 'terminal') setTerminalMounted(true)
  }

  function startComputerNow() {
    setUnavailable(null)
    startMutation.mutate()
  }

  function renderComputerState(state: ComputerAvailability) {
    if (state.kind === 'checking') {
      return (
        <p className="text-[12px] text-mut">Checking the computer...</p>
      )
    }
    if (state.kind === 'error') {
      return (
        <p className="text-[12px] text-bad" role="alert">
          {state.message}
        </p>
      )
    }
    if (state.kind === 'running') return null
    return (
      <ComputerStateNotice
        availability={state}
        onStart={startComputerNow}
        starting={startMutation.isPending}
        startError={
          startMutation.isError
            ? startMutation.error instanceof Error
              ? startMutation.error.message
              : 'failed to start the computer'
            : null
        }
      />
    )
  }

  function renderComputerDependent() {
    if (availability.kind !== 'running') {
      return renderComputerState(availability)
    }
    if (unavailableMessage) {
      return (
        <ComputerStateNotice
          availability={{
            kind: 'not-running',
            computer: availability.computer,
            title: "This chat's computer is not running",
            detail: unavailableMessage,
            canStart: true,
          }}
          onStart={startComputerNow}
          starting={startMutation.isPending}
          startError={
            startMutation.isError
              ? startMutation.error instanceof Error
                ? startMutation.error.message
                : 'failed to start the computer'
              : null
          }
        />
      )
    }
    return null
  }

  function renderTerminal() {
    const blocked = renderComputerDependent()
    if (blocked) return blocked
    if (!computerId || !apiKey) return null
    return (
      <div className="min-h-0 flex-1 overflow-hidden rounded-[4px] border border-line bg-card p-2">
        <TerminalView
          computerId={computerId}
          onUnavailable={(message) => {
            setUnavailable({ computerId, message })
            void queryClient.invalidateQueries({
              queryKey: ['computer', apiKey, computerId],
            })
          }}
        />
      </div>
    )
  }

  function renderFiles() {
    const blocked = renderComputerDependent()
    if (blocked) return blocked
    if (!computerId || !apiKey) return null
    return (
      <FilesTab
        apiKey={apiKey}
        computerId={computerId}
        changedFiles={changes}
        runRevision={runRevision}
        onShowChanges={onShowChanges}
      />
    )
  }

  const style = { '--panel-width': `${width}px` } as CSSProperties

  return (
    <aside
      id="workspace-panel"
      style={style}
      aria-label="Workspace panel"
      className="fixed inset-0 z-40 flex h-full min-h-0 w-full flex-col border-line bg-bg lg:static lg:z-auto lg:w-[var(--panel-width)] lg:shrink-0 lg:border-l"
    >
      <div className="flex flex-none items-center justify-between border-b border-line px-3 py-2 lg:hidden">
        <span className="label-mono">Workspace</span>
        <Button size="sm" variant="outline" onClick={onClose}>
          Close
        </Button>
      </div>
      <div className="flex-none px-3 pt-3">
        <Tabs
          ariaLabel="Workspace"
          value={activeTab}
          onChange={handleTabChange}
          items={[
            {
              value: 'changes',
              label: 'Changes',
              count: changes.length > 0 ? changes.length : undefined,
            },
            { value: 'terminal', label: 'Terminal' },
            { value: 'files', label: 'Files' },
            ...(sessionId
              ? [{ value: 'details' as const, label: 'Run details' }]
              : []),
            ...(canSeeActivity
              ? [{ value: 'activity' as const, label: 'Activity' }]
              : []),
          ]}
        />
      </div>
      <div className="min-h-0 flex-1 overflow-hidden">
        {activeTab === 'changes' ? (
          <ChangesTab
            files={changes}
            selectedPath={selectedPath}
            onSelectPath={onSelectPath}
            onShowInChat={onShowInChat}
          />
        ) : null}
        {activeTab === 'files' ? (
          <div className="flex h-full min-h-0 flex-col">
            {renderFiles()}
          </div>
        ) : null}
        {activeTab === 'details' && sessionId ? (
          <div className="h-full min-h-0 overflow-y-auto p-3">
            <RunDetailsTab sessionId={sessionId} />
          </div>
        ) : null}
        {activeTab === 'activity' && sessionTarget ? (
          <div className="h-full min-h-0 overflow-y-auto p-3">
            <ActivitySection target={sessionTarget} whoami={whoami} />
          </div>
        ) : null}
        {terminalMounted ? (
          <div
            className={cn(
              'flex h-full min-h-0 flex-col p-3',
              activeTab !== 'terminal' && 'hidden',
            )}
          >
            {activeTab === 'terminal' ||
            (availability.kind === 'running' && !unavailableMessage)
              ? renderTerminal()
              : null}
          </div>
        ) : null}
      </div>
    </aside>
  )
}
