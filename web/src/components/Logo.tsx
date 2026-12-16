import { logoBitmap } from '../lib/logo'
import { cn } from '../lib/utils'

interface LogoProps {
  size?: 16 | 24 | 96
  className?: string
}

interface Run {
  x: number
  y: number
  width: number
}

function bitmapRuns(rows: readonly string[]): Run[] {
  const runs: Run[] = []
  rows.forEach((row, y) => {
    let start = -1
    for (let x = 0; x <= row.length; x += 1) {
      const filled = row[x] === '#'
      if (filled && start === -1) start = x
      if (!filled && start !== -1) {
        runs.push({ x: start, y, width: x - start })
        start = -1
      }
    }
  })
  return runs
}

/** Draws the Prompt door mark on its fixed pixel grid. */
export function Logo({ size = 24, className }: LogoProps) {
  const runs = bitmapRuns(logoBitmap(size))
  return (
    <svg
      viewBox={`0 0 ${size} ${size}`}
      width={size}
      height={size}
      fill="currentColor"
      shapeRendering="crispEdges"
      aria-hidden="true"
      className={cn('shrink-0', className)}
    >
      {runs.map((run) => (
        <rect
          key={`${run.x}-${run.y}`}
          x={run.x}
          y={run.y}
          width={run.width}
          height={1}
        />
      ))}
    </svg>
  )
}

/** Draws the Prompt door mark with the Factories wordmark. */
export function Brand({ size = 24, className }: LogoProps) {
  return (
    <span className={cn('inline-flex items-center gap-2', className)}>
      <Logo size={size} className="text-[var(--acc)]" />
      <span className="text-[15px] font-semibold tracking-[-0.03em] text-fg">
        Factories
      </span>
    </span>
  )
}
