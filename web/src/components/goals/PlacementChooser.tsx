import { PLACEMENT_CHOICES } from '../../lib/goals'
import { cn } from '../../lib/utils'
import type { Placement } from '../../types'

interface PlacementChooserProps {
  value: Placement
  onChange: (value: Placement) => void
  ariaLabel?: string
  disabled?: boolean
}

export function PlacementChooser({
  value,
  onChange,
  ariaLabel = 'Default placement',
  disabled = false,
}: PlacementChooserProps) {
  return (
    <div
      role="radiogroup"
      aria-label={ariaLabel}
      className="grid gap-2 sm:grid-cols-2"
    >
      {PLACEMENT_CHOICES.map((choice) => {
        const selected = choice.value === value
        return (
          <button
            key={choice.value}
            type="button"
            role="radio"
            aria-checked={selected}
            disabled={disabled}
            onClick={() => onChange(choice.value)}
            className={cn(
              'min-w-0 rounded-[5px] border bg-panel px-3 py-2.5 text-left transition-colors outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:cursor-not-allowed disabled:opacity-50',
              selected
                ? 'border-acc [box-shadow:inset_0_0_0_1px_var(--acc)]'
                : 'border-line hover:bg-panel2',
            )}
          >
            <span className="block text-[12px] font-medium text-fg">
              {choice.title}
            </span>
            <span className="mt-0.5 block text-[11px] leading-snug text-mut">
              {choice.description}
            </span>
          </button>
        )
      })}
    </div>
  )
}
