import {
  useEffect,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
} from 'react'
import {
  DEFAULT_SPLIT,
  clampSplit,
  handleSplitKey,
  splitPercentages,
} from '../../lib/split'

interface SplitHandleProps {
  fraction: number
  containerWidth: number
  onPreview: (fraction: number) => void
  onCommit: (fraction: number) => void
}

interface DragState {
  pointerId: number
  left: number
  width: number
  offset: number
  last: number
  moved: boolean
  previousUserSelect: string
  previousCursor: string
}

function restoreBody(drag: DragState): void {
  document.body.style.userSelect = drag.previousUserSelect
  document.body.style.cursor = drag.previousCursor
}

export function SplitHandle({
  fraction,
  containerWidth,
  onPreview,
  onCommit,
}: SplitHandleProps) {
  const handleRef = useRef<HTMLDivElement | null>(null)
  const dragRef = useRef<DragState | null>(null)
  const [dragFraction, setDragFraction] = useState<number | null>(null)
  const percentages = splitPercentages(
    dragFraction ?? fraction,
    containerWidth,
  )

  useEffect(() => {
    return () => {
      const drag = dragRef.current
      if (!drag) return
      dragRef.current = null
      restoreBody(drag)
    }
  }, [])

  function handlePointerDown(event: ReactPointerEvent<HTMLDivElement>) {
    if (!event.isPrimary || event.button !== 0) return
    const container = handleRef.current?.parentElement
    if (!container) return
    const rect = container.getBoundingClientRect()
    if (rect.width <= 0) return
    const handleRect = event.currentTarget.getBoundingClientRect()
    const handleCenter = handleRect.left + handleRect.width / 2
    const current = clampSplit(
      (handleCenter - rect.left) / rect.width,
      rect.width,
    )
    event.currentTarget.focus({ preventScroll: true })
    event.currentTarget.setPointerCapture(event.pointerId)
    const body = document.body
    const previousUserSelect = body.style.userSelect
    const previousCursor = body.style.cursor
    body.style.userSelect = 'none'
    body.style.cursor = 'col-resize'
    dragRef.current = {
      pointerId: event.pointerId,
      left: rect.left,
      width: rect.width,
      offset: event.clientX - handleCenter,
      last: current,
      moved: false,
      previousUserSelect,
      previousCursor,
    }
    setDragFraction(current)
  }

  function handlePointerMove(event: ReactPointerEvent<HTMLDivElement>) {
    const drag = dragRef.current
    if (!drag || drag.pointerId !== event.pointerId) return
    const container = handleRef.current?.parentElement
    const rect = container
      ? container.getBoundingClientRect()
      : { left: drag.left, width: drag.width }
    if (rect.width <= 0) return
    drag.left = rect.left
    drag.width = rect.width
    const next = clampSplit(
      (event.clientX - drag.offset - rect.left) / rect.width,
      rect.width,
    )
    if (next === drag.last) return
    drag.last = next
    drag.moved = true
    setDragFraction(next)
    onPreview(next)
  }

  function finishDrag(event: ReactPointerEvent<HTMLDivElement>) {
    const drag = dragRef.current
    if (!drag || drag.pointerId !== event.pointerId) return
    dragRef.current = null
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId)
    }
    restoreBody(drag)
    setDragFraction(null)
    if (drag.moved) onCommit(drag.last)
  }

  function handleDoubleClick() {
    onCommit(clampSplit(DEFAULT_SPLIT, containerWidth))
  }

  function handleKeyDown(event: ReactKeyboardEvent<HTMLDivElement>) {
    const next = handleSplitKey(fraction, event.key, containerWidth)
    if (next === null) return
    event.preventDefault()
    onCommit(next)
  }

  const dragging = dragFraction !== null

  return (
    <div
      ref={handleRef}
      role="separator"
      aria-orientation="vertical"
      aria-label="Resize chat and panel"
      aria-valuenow={percentages.now}
      aria-valuemin={percentages.min}
      aria-valuemax={percentages.max}
      tabIndex={0}
      onPointerDown={handlePointerDown}
      onPointerMove={handlePointerMove}
      onPointerUp={finishDrag}
      onPointerCancel={finishDrag}
      onDoubleClick={handleDoubleClick}
      onKeyDown={handleKeyDown}
      className="group absolute inset-y-0 left-[var(--goal-chat-width)] z-10 hidden w-[9px] -translate-x-1/2 cursor-col-resize touch-none items-stretch justify-center outline-none select-none lg:flex"
    >
      <span
        aria-hidden="true"
        className={
          dragging
            ? 'w-px bg-acc transition-colors'
            : 'w-px bg-line transition-colors group-hover:bg-acc group-focus-visible:bg-acc'
        }
      />
    </div>
  )
}
