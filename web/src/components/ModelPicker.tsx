import {
  useEffect,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from 'react'
import {
  filterModelOptions,
  modelChipLabel,
  typedModelChoice,
  type ModelOption,
} from '../lib/model'
import { cn } from '../lib/utils'

interface ModelPickerProps {
  models: readonly ModelOption[]
  model: string
  onChange: (value: string) => void
  pending?: boolean
  disabled?: boolean
  allowNone?: boolean
  noneLabel?: string
  ariaLabel?: string
  placeholder?: string
  placement?: 'up' | 'down'
}

export function ModelPicker({
  models,
  model,
  onChange,
  pending = false,
  disabled = false,
  allowNone = false,
  noneLabel = 'None',
  ariaLabel = 'Model',
  placeholder = 'Type a model, e.g. provider/model',
  placement = 'up',
}: ModelPickerProps) {
  const [open, setOpen] = useState(false)
  const [text, setText] = useState('')
  const containerRef = useRef<HTMLDivElement | null>(null)
  const inputRef = useRef<HTMLInputElement | null>(null)

  useEffect(() => {
    if (!open) return
    function handlePointer(event: MouseEvent) {
      if (!containerRef.current?.contains(event.target as Node)) {
        setOpen(false)
      }
    }
    document.addEventListener('mousedown', handlePointer)
    return () => document.removeEventListener('mousedown', handlePointer)
  }, [open])

  useEffect(() => {
    if (open) inputRef.current?.focus()
  }, [open])

  const isOpen = open && !disabled
  const visibleOptions = filterModelOptions(models, text)
  const typedChoice = typedModelChoice(models, text)
  const display =
    allowNone && model.trim() === ''
      ? noneLabel
      : modelChipLabel(model, pending)

  function choose(value: string) {
    onChange(value)
    setText('')
    setOpen(false)
  }

  function toggle() {
    if (disabled) return
    if (open) {
      setOpen(false)
      return
    }
    setText('')
    setOpen(true)
  }

  function handleKeyDown(event: ReactKeyboardEvent<HTMLInputElement>) {
    if (event.key === 'Escape') {
      setOpen(false)
      return
    }
    if (event.key === 'Enter') {
      event.preventDefault()
      const value = text.trim()
      if (value !== '') choose(value)
    }
  }

  return (
    <div ref={containerRef} className="relative">
      <button
        type="button"
        aria-label={ariaLabel}
        aria-haspopup="listbox"
        aria-expanded={isOpen}
        disabled={pending || disabled}
        onClick={toggle}
        className="inline-flex h-7 max-w-60 items-center gap-1.5 rounded-[3px] border border-line bg-panel px-2 font-mono text-[10.5px] text-fg transition-colors outline-none hover:bg-panel2 focus-visible:ring-1 focus-visible:ring-acc disabled:cursor-not-allowed disabled:opacity-50"
      >
        <span className="truncate">{display}</span>
        <span aria-hidden="true">▾</span>
      </button>
      {isOpen ? (
        <div
          className={cn(
            'absolute left-0 z-20 w-72 max-w-[calc(100vw-3rem)] rounded-[4px] border border-line bg-panel p-1',
            placement === 'up' ? 'bottom-full mb-1' : 'top-full mt-1',
          )}
        >
          <input
            ref={inputRef}
            type="text"
            aria-label="Model name"
            value={text}
            onChange={(event) => setText(event.target.value)}
            onKeyDown={handleKeyDown}
            placeholder={placeholder}
            className="mb-1 h-7 w-full rounded-[3px] border border-line bg-bg px-2 font-mono text-[10.5px] text-fg outline-none placeholder:text-mut focus-visible:ring-1 focus-visible:ring-acc"
          />
          <div
            role="listbox"
            aria-label="Models"
            className="max-h-56 overflow-y-auto"
          >
            {allowNone ? (
              <button
                type="button"
                role="option"
                aria-selected={model.trim() === ''}
                onClick={() => choose('')}
                className={cn(
                  'block w-full truncate rounded-[3px] px-2 py-1.5 text-left font-mono text-[10.5px] transition-colors',
                  model.trim() === ''
                    ? 'bg-panel2 text-fg'
                    : 'text-mut hover:bg-panel2 hover:text-fg',
                )}
              >
                {noneLabel}
              </button>
            ) : null}
            {typedChoice ? (
              <button
                type="button"
                role="option"
                aria-selected={false}
                onClick={() => choose(typedChoice)}
                className="block w-full truncate rounded-[3px] px-2 py-1.5 text-left font-mono text-[10.5px] text-fg transition-colors hover:bg-panel2"
              >
                Use {typedChoice}
              </button>
            ) : null}
            {visibleOptions.map((option) => (
              <button
                key={option.value}
                type="button"
                role="option"
                aria-selected={option.value === model}
                onClick={() => choose(option.value)}
                className={cn(
                  'block w-full truncate rounded-[3px] px-2 py-1.5 text-left font-mono text-[10.5px] transition-colors',
                  option.value === model
                    ? 'bg-panel2 text-fg'
                    : 'text-mut hover:bg-panel2 hover:text-fg',
                )}
              >
                {option.value}
              </button>
            ))}
            {models.length === 0 && !typedChoice ? (
              <p className="px-2 py-1.5 text-[11px] text-mut">
                Type a model name to use it.
              </p>
            ) : null}
          </div>
        </div>
      ) : null}
    </div>
  )
}
