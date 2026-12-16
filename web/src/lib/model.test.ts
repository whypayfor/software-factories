import { describe, expect, it } from 'vitest'
import type { Provider } from '../types'
import {
  MODEL_STORAGE_KEY,
  flattenProviderModels,
  readStoredModel,
  resolveModelChoice,
  writeStoredModel,
  type ModelStorage,
} from './model'

function provider(
  name: string,
  enabled: boolean,
  models: string[],
): Provider {
  return {
    id: `prv_${name}`,
    name,
    kind: 'openai-compatible',
    base_url: null,
    enabled,
    created_at: '2026-01-01T00:00:00Z',
    models: models.map((model) => ({
      model,
      input: 1,
      cached_input: 0,
      output: 2,
    })),
  }
}

function memoryStorage(): ModelStorage {
  const values = new Map<string, string>()
  return {
    getItem: (key) => values.get(key) ?? null,
    setItem: (key, value) => {
      values.set(key, value)
    },
  }
}

describe('flattenProviderModels', () => {
  it('flattens enabled providers into provider/model choices', () => {
    const options = flattenProviderModels([
      provider('acme', true, ['sonnet', 'haiku']),
      provider('openrouter', true, ['deepseek/deepseek-v4']),
    ])
    expect(options.map((option) => option.value)).toEqual([
      'acme/sonnet',
      'acme/haiku',
      'openrouter/deepseek/deepseek-v4',
    ])
  })

  it('skips disabled providers and blank model names', () => {
    const options = flattenProviderModels([
      provider('off', false, ['m1']),
      provider('on', true, ['m1', '  ']),
    ])
    expect(options.map((option) => option.value)).toEqual(['on/m1'])
  })
})

describe('remembered model choice', () => {
  it('round trips the stored model', () => {
    const storage = memoryStorage()
    writeStoredModel(storage, 'fake/fake-model')
    expect(storage.getItem(MODEL_STORAGE_KEY)).toBe('fake/fake-model')
    expect(readStoredModel(storage)).toBe('fake/fake-model')
  })

  it('keeps a stored choice that is still listed', () => {
    const options = flattenProviderModels([
      provider('fake', true, ['other-model', 'fake-model']),
    ])
    expect(resolveModelChoice(options, 'fake/fake-model')).toBe(
      'fake/fake-model',
    )
  })

  it('falls back to the first model when the stored choice is gone', () => {
    const options = flattenProviderModels([provider('fake', true, ['m1', 'm2'])])
    expect(resolveModelChoice(options, 'old/model')).toBe('fake/m1')
    expect(resolveModelChoice(options, '')).toBe('fake/m1')
  })

  it('keeps free text when no models are listed', () => {
    expect(resolveModelChoice([], 'custom/model')).toBe('custom/model')
  })

  it('reads and writes safely when storage is unavailable', () => {
    expect(readStoredModel(null)).toBe('')
    expect(() => writeStoredModel(null, 'x/y')).not.toThrow()
  })
})
