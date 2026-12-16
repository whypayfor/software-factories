import type { Provider } from '../types'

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

export function flattenProviderModels(
  providers: readonly Provider[],
): ModelOption[] {
  const options: ModelOption[] = []
  for (const provider of providers) {
    if (!provider.enabled) continue
    for (const price of provider.models) {
      const model = price.model.trim()
      if (!model) continue
      options.push({
        value: `${provider.name}/${model}`,
        providerName: provider.name,
        model,
      })
    }
  }
  return options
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
  if (trimmed && options.some((option) => option.value === trimmed)) {
    return trimmed
  }
  return options[0]?.value ?? trimmed
}
