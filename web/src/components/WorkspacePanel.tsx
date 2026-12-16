import { useQuery } from '@tanstack/react-query'
import { useState, type CSSProperties } from 'react'
import { getComputer } from '../api'
import { useAuth } from '../auth'
import type { ChangedFile } from '../lib/changes'
import { cn } from '../lib/utils'
import { ChangesTab } from './ChangesTab'
import { TerminalView } from './TerminalView'
import { Button } from './ui/button'
import { Tabs } from './ui/tabs'

export type WorkspaceTab = 'changes' | 'terminal' | 'files'

interface WorkspacePanelProps {
  width: number
  computerId: string | null
  activeTab: WorkspaceTab
  onTabChange: (tab: WorkspaceTab) => void
  changes: ChangedFile[]
  selectedPath: string | null
  onSelectPath: (path: string) => void
  onShowInChat: (toolCallId: string) => void
  onClose: () => void
}

export function WorkspacePanel({
  width,
  computerId,
  activeTab,
  onTabChange,
  changes,
  selectedPath,
  onSelectPath,
  onShowInChat,
  onClose,
}: WorkspacePanelProps) {
  const { apiKey } = useAuth()
  const [terminalMounted, setTerminalMounted] = useState(false)
  const [unavailable, setUnavailable] = useState<{
    computerId: string | null
    message: string
  } | null>(null)
  const unavailableMessage =
    unavailable && unavailable.computerId === computerId
      ? unavailable.message
      : null

  const computerQuery = useQuery({
    queryKey: ['computer', apiKey, computerId],
    queryFn: () => getComputer(apiKey ?? '', computerId ?? ''),
    enabled:
      apiKey !== null &&
      computerId !== null &&
      activeTab === 'terminal',
    refetchInterval: 3000,
  })

  function handleTabChange(tab: WorkspaceTab) {
    onTabChange(tab)
    if (tab === 'terminal') setTerminalMounted(true)
  }

  function renderTerminal() {
    if (!computerId) {
      return (
        <p className="text-[12px] text-mut">This chat has no computer.</p>
      )
    }
    if (computerQuery.isPending) {
      return (
        <p className="text-[12px] text-mut">Checking the computer...</p>
      )
    }
    if (computerQuery.isError) {
      return (
        <p className="text-[12px] text-bad" role="alert">
          {computerQuery.error instanceof Error
            ? computerQuery.error.message
            : 'failed to load the computer'}
        </p>
      )
    }
    const computer = computerQuery.data
    if (!computer) {
      return <p className="text-[12px] text-mut">Computer not found.</p>
    }
    if (computer.state !== 'running') {
      return (
        <div className="flex h-full items-center justify-center p-6 text-center">
          <div>
            <p className="text-[13px] font-medium">
              The computer is not running
            </p>
            <p className="mt-1 text-[11px] text-mut">
              State: {computer.state}
              {computer.reason ? ` · ${computer.reason}` : ''}
            </p>
          </div>
        </div>
      )
    }
    if (unavailableMessage) {
      return (
        <div className="flex h-full items-center justify-center p-6 text-center">
          <p className="text-[13px] font-medium">{unavailableMessage}</p>
        </div>
      )
    }
    return (
      <div className="min-h-0 flex-1 overflow-hidden rounded-[4px] border border-line bg-card p-2">
        <TerminalView
          computerId={computerId}
          onUnavailable={(message) =>
            setUnavailable({ computerId, message })
          }
        />
      </div>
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
              count: changes.length,
            },
            { value: 'terminal', label: 'Terminal' },
            { value: 'files', label: 'Files' },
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
          <div className="h-full overflow-y-auto p-4">
            <p className="text-[12px] text-mut">
              Files are coming with the files API.
            </p>
          </div>
        ) : null}
        {terminalMounted ? (
          <div
            className={cn(
              'flex h-full min-h-0 flex-col p-3',
              activeTab !== 'terminal' && 'hidden',
            )}
          >
            {renderTerminal()}
          </div>
        ) : null}
      </div>
    </aside>
  )
}
