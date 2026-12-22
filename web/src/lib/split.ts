export const SPLIT_STORAGE_KEY = 'sf.goalSplit'
export const DEFAULT_SPLIT = 0.62
export const MIN_CHAT_WIDTH = 420
export const MIN_PANEL_WIDTH = 360
export const SPLIT_STEP = 0.02

export interface SplitStorage {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
}

export interface SplitBounds {
  min: number
  max: number
}

export interface SplitPercentages {
  now: number
  min: number
  max: number
}

export function splitBounds(containerWidth: number): SplitBounds {
  if (!Number.isFinite(containerWidth) || containerWidth <= 0) {
    return { min: 0, max: 1 }
  }
  const maxChatWidth = containerWidth - MIN_PANEL_WIDTH
  if (maxChatWidth < MIN_CHAT_WIDTH) {
    const fraction = Math.max(0, maxChatWidth) / containerWidth
    return { min: fraction, max: fraction }
  }
  return {
    min: MIN_CHAT_WIDTH / containerWidth,
    max: maxChatWidth / containerWidth,
  }
}

export function clampSplit(
  fraction: number,
  containerWidth: number,
): number {
  const requested = Number.isFinite(fraction) ? fraction : DEFAULT_SPLIT
  const { min, max } = splitBounds(containerWidth)
  return Math.min(max, Math.max(min, requested))
}

export function splitPercentages(
  fraction: number,
  containerWidth: number,
): SplitPercentages {
  const { min, max } = splitBounds(containerWidth)
  const clamped = clampSplit(fraction, containerWidth)
  return {
    now: Math.round(clamped * 100),
    min: Math.round(min * 100),
    max: Math.round(max * 100),
  }
}

export function handleSplitKey(
  fraction: number,
  key: string,
  containerWidth: number,
): number | null {
  const current = clampSplit(fraction, containerWidth)
  const { min, max } = splitBounds(containerWidth)
  switch (key) {
    case 'ArrowLeft':
      return clampSplit(current - SPLIT_STEP, containerWidth)
    case 'ArrowRight':
      return clampSplit(current + SPLIT_STEP, containerWidth)
    case 'Home':
      return min
    case 'End':
      return max
    case 'Enter':
      return clampSplit(DEFAULT_SPLIT, containerWidth)
    default:
      return null
  }
}

export function readSplit(storage: SplitStorage): number {
  try {
    const raw = storage.getItem(SPLIT_STORAGE_KEY)
    if (raw === null) return DEFAULT_SPLIT
    const value = Number(raw)
    if (!Number.isFinite(value) || value <= 0 || value >= 1) {
      return DEFAULT_SPLIT
    }
    return value
  } catch {
    return DEFAULT_SPLIT
  }
}

export function writeSplit(
  storage: SplitStorage,
  fraction: number,
): void {
  if (!Number.isFinite(fraction) || fraction <= 0 || fraction >= 1) return
  try {
    storage.setItem(SPLIT_STORAGE_KEY, String(fraction))
  } catch {
    return
  }
}
