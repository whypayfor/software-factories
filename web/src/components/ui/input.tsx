import type { ComponentProps } from 'react'
import { cn } from '../../lib/utils'

export function Input({ className, type, ...props }: ComponentProps<'input'>) {
  return (
    <input
      type={type}
      className={cn(
        'flex h-8 w-full min-w-0 rounded-[4px] border border-line bg-panel px-2.5 py-1 text-[13px] text-fg transition-colors outline-none placeholder:text-mut focus-visible:border-acc focus-visible:ring-1 focus-visible:ring-acc disabled:cursor-not-allowed disabled:opacity-50',
        className,
      )}
      {...props}
    />
  )
}
