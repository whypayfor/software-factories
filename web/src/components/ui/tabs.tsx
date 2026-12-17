import type { ReactNode } from 'react'
import { cn } from '../../lib/utils'

export interface TabItem<T extends string> {
  value: T
  label: ReactNode
  count?: number
  quietCount?: boolean
  disabled?: boolean
  title?: string
}

interface TabsProps<T extends string> {
  items: readonly TabItem<T>[]
  value: T
  onChange: (value: T) => void
  ariaLabel?: string
  className?: string
}

export function Tabs<T extends string>({
  items,
  value,
  onChange,
  ariaLabel,
  className,
}: TabsProps<T>) {
  return (
    <div
      role="tablist"
      aria-label={ariaLabel}
      className={cn('flex gap-4 border-b border-line', className)}
    >
      {items.map((item) => {
        const selected = item.value === value
        return (
          <button
            key={item.value}
            type="button"
            role="tab"
            aria-selected={selected}
            aria-disabled={item.disabled || undefined}
            disabled={item.disabled}
            title={item.title}
            onClick={() => {
              if (!item.disabled) onChange(item.value)
            }}
            className={cn(
              '-mb-px inline-flex shrink-0 items-center gap-1.5 border-b-2 border-transparent pb-2 text-[12px] whitespace-nowrap transition-colors outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:cursor-not-allowed disabled:opacity-45',
              selected ? 'border-acc text-fg' : 'text-mut hover:text-fg',
            )}
          >
            {item.label}
            {item.count !== undefined ? (
              <span
                className={cn(
                  'rounded-[2px] px-1 font-mono text-[9px] font-medium',
                  item.quietCount ? 'bg-panel2 text-mut' : 'bg-acc text-acc-fg',
                )}
              >
                {item.count}
              </span>
            ) : null}
          </button>
        )
      })}
    </div>
  )
}
