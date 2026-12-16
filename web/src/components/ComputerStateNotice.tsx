import type { ComputerAvailability } from '../lib/computerState'
import { Button } from './ui/button'

interface ComputerStateNoticeProps {
  availability: ComputerAvailability
  onStart?: () => void
  starting?: boolean
  startError?: string | null
}

export function ComputerStateNotice({
  availability,
  onStart,
  starting = false,
  startError = null,
}: ComputerStateNoticeProps) {
  if (
    availability.kind !== 'gone' &&
    availability.kind !== 'stopped' &&
    availability.kind !== 'not-running'
  ) {
    return null
  }
  const canStart =
    (availability.kind === 'stopped' ||
      availability.kind === 'not-running') &&
    availability.canStart
  return (
    <div className="flex h-full items-center justify-center overflow-y-auto p-6 text-center">
      <div className="max-w-[320px]">
        <p className="text-[13px] font-medium tracking-[-0.02em]">
          {availability.title}
        </p>
        <p className="mt-1.5 text-[11px] leading-relaxed text-mut">
          {availability.detail}
        </p>
        {canStart && onStart ? (
          <Button
            size="sm"
            variant="outline"
            className="mt-3"
            disabled={starting}
            onClick={onStart}
          >
            {starting ? 'Starting...' : 'Start'}
          </Button>
        ) : null}
        {startError ? (
          <p className="mt-2 text-[11px] text-bad" role="alert">
            {startError}
          </p>
        ) : null}
      </div>
    </div>
  )
}
