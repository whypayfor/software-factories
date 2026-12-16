import type { ComponentProps } from 'react'
import { cn } from '../../lib/utils'

export function Kbd({ className, ...props }: ComponentProps<'kbd'>) {
  return (
    <kbd
      className={cn(
        'inline-flex items-center rounded-[3px] border border-line px-1 py-0.5 font-mono text-[9.5px] text-mut',
        className,
      )}
      {...props}
    />
  )
}
