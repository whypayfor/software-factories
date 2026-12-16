import type { ModelInfo } from '../types'

export const MODEL_STORAGE_KEY = 'sf.model'

export interface ModelOption {
  value: string
  providerName: string
  model: string
}

export interface ModelStorage {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
}

export function modelOptionsFromModels(
  models: readonly ModelInfo[],
): ModelOption[] {
  const options: ModelOption[] = []
  for (const info of models) {
    const value = info.id.trim()
    if (!value) continue
    options.push({
      value,
      providerName: info.provider,
      model: info.model,
    })
  }
  return options
}

export function filterModelOptions(
  options: readonly ModelOption[],
  query: string,
): ModelOption[] {
  const needle = query.trim().toLowerCase()
  if (!needle) return [...options]
  return options.filter((option) =>
    option.value.toLowerCase().includes(needle),
  )
}

export function typedModelChoice(
  options: readonly ModelOption[],
  text: string,
): string | null {
  const value = text.trim()
  if (!value) return null
  if (options.some((option) => option.value === value)) return null
  return value
}

export function modelChipLabel(model: string, pending: boolean): string {
  const value = model.trim()
  if (value) return value
  return pending ? 'Loading...' : 'Choose a model'
}

export function readStoredModel(storage: ModelStorage | null): string {
  if (!storage) return ''
  try {
    return storage.getItem(MODEL_STORAGE_KEY) ?? ''
  } catch {
    return ''
  }
}

export function writeStoredModel(
  storage: ModelStorage | null,
  model: string,
): void {
  if (!storage) return
  try {
    storage.setItem(MODEL_STORAGE_KEY, model)
  } catch {
    return
  }
}

export function resolveModelChoice(
  options: readonly ModelOption[],
  stored: string,
): string {
  const trimmed = stored.trim()
  if (trimmed) return trimmed
  return options[0]?.value ?? ''
}
