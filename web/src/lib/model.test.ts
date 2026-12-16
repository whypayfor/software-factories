import { describe, expect, it } from 'vitest'
import type { ModelInfo } from '../types'
import {
  MODEL_STORAGE_KEY,
  filterModelOptions,
  modelChipLabel,
  modelOptionsFromModels,
  readStoredModel,
  resolveModelChoice,
  typedModelChoice,
  writeStoredModel,
  type ModelStorage,
} from './model'

function model(provider: string, name: string): ModelInfo {
  return {
    id: `${provider}/${name}`,
    provider,
    model: name,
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

describe('model picker list', () => {
  it('builds provider/model choices from the models list', () => {
    const options = modelOptionsFromModels([
      model('acme', 'sonnet'),
      model('acme', 'haiku'),
      model('openrouter', 'deepseek/deepseek-v4'),
    ])
    expect(options.map((option) => option.value)).toEqual([
      'acme/sonnet',
      'acme/haiku',
      'openrouter/deepseek/deepseek-v4',
    ])
    expect(options[0]).toEqual({
      value: 'acme/sonnet',
      providerName: 'acme',
      model: 'sonnet',
    })
  })

  it('skips blank ids and filters choices by typed text', () => {
    const options = modelOptionsFromModels([
      model('acme', 'sonnet'),
      model('openrouter', 'deepseek/deepseek-v4'),
      { id: '  ', provider: 'blank', model: 'blank' },
    ])
    expect(filterModelOptions(options, '').map((option) => option.value)).toEqual(
      ['acme/sonnet', 'openrouter/deepseek/deepseek-v4'],
    )
    expect(
      filterModelOptions(options, 'DEEPSEEK').map((option) => option.value),
    ).toEqual(['openrouter/deepseek/deepseek-v4'])
  })
})

describe('model free-text entry', () => {
  it('offers typed text that is not in the list', () => {
    const options = modelOptionsFromModels([model('acme', 'sonnet')])
    expect(typedModelChoice(options, ' acme/custom ')).toBe('acme/custom')
    expect(typedModelChoice(options, 'acme/sonnet')).toBeNull()
    expect(typedModelChoice(options, '   ')).toBeNull()
  })
})

describe('model picker empty state', () => {
  it('shows choose a model instead of no models', () => {
    expect(modelChipLabel('', false)).toBe('Choose a model')
    expect(modelChipLabel('', true)).toBe('Loading...')
    expect(modelChipLabel('acme/sonnet', false)).toBe('acme/sonnet')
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
    const options = modelOptionsFromModels([
      model('fake', 'other-model'),
      model('fake', 'fake-model'),
    ])
    expect(resolveModelChoice(options, 'fake/fake-model')).toBe(
      'fake/fake-model',
    )
  })

  it('keeps a remembered typed model that is not listed', () => {
    const options = modelOptionsFromModels([model('fake', 'm1')])
    expect(resolveModelChoice(options, 'fake/custom-model')).toBe(
      'fake/custom-model',
    )
  })

  it('falls back to the first model when nothing is remembered', () => {
    const options = modelOptionsFromModels([
      model('fake', 'm1'),
      model('fake', 'm2'),
    ])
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
