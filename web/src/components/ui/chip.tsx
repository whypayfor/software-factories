import type { ComponentProps } from 'react'
import { cn } from '../../lib/utils'

interface ChipProps extends ComponentProps<'span'> {
  active?: boolean
}

export function Chip({ className, active, ...props }: ChipProps) {
  return (
    <span
      className={cn(
        'inline-flex items-center whitespace-nowrap rounded-[3px] border px-1.5 py-0.5 font-mono text-[10.5px]',
        active
          ? 'border-transparent bg-primary text-primary-foreground'
          : 'border-line bg-panel text-fg',
        className,
      )}
      {...props}
    />
  )
}
