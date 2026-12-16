import { describe, expect, it } from 'vitest'
import {
  validateProviderForm,
  type ProviderFormValues,
} from './providerForm'

function validValues(
  overrides: Partial<ProviderFormValues> = {},
): ProviderFormValues {
  return {
    name: 'openrouter',
    kind: 'openai-compatible',
    baseUrl: 'http://127.0.0.1:9000/v1',
    apiKey: 'sk-secret',
    models: [
      { model: 'm1', input: '1.5', cachedInput: '0.25', output: '3' },
    ],
    ...overrides,
  }
}

describe('validateProviderForm', () => {
  it('builds the create request with numeric prices', () => {
    const result = validateProviderForm(validValues())
    expect(result).toEqual({
      ok: true,
      request: {
        name: 'openrouter',
        kind: 'openai-compatible',
        base_url: 'http://127.0.0.1:9000/v1',
        api_key: 'sk-secret',
        models: [
          { model: 'm1', input: 1.5, cached_input: 0.25, output: 3 },
        ],
      },
    })
  })

  it('defaults cached input to zero and omits base_url for built-in kinds', () => {
    const result = validateProviderForm(
      validValues({
        name: 'openai',
        kind: 'openai',
        baseUrl: '',
        models: [{ model: 'm1', input: '2', cachedInput: '', output: '4' }],
      }),
    )
    expect(result.ok).toBe(true)
    if (result.ok) {
      expect(result.request.base_url).toBeUndefined()
      expect(result.request.models[0]?.cached_input).toBe(0)
    }
  })

  it('validates provider names like the server', () => {
    for (const name of ['Bad', '-bad', 'a'.repeat(33), '', 'has space']) {
      const result = validateProviderForm(validValues({ name }))
      expect(result.ok, name).toBe(false)
      if (!result.ok) {
        expect(result.errors.name).toBe(
          'name must match ^[a-z0-9][a-z0-9-]{0,31}$',
        )
      }
    }
  })

  it('requires an http base url for openai-compatible', () => {
    const missing = validateProviderForm(validValues({ baseUrl: '   ' }))
    expect(missing.ok).toBe(false)
    if (!missing.ok) {
      expect(missing.errors.baseUrl).toBe(
        'base_url is required for openai-compatible',
      )
    }
    for (const baseUrl of ['ftp://example.test', 'not a url']) {
      const result = validateProviderForm(validValues({ baseUrl }))
      expect(result.ok, baseUrl).toBe(false)
      if (!result.ok) {
        expect(result.errors.baseUrl).toBe('base_url must be an http(s) url')
      }
    }
  })

  it('rejects an empty api key', () => {
    const result = validateProviderForm(validValues({ apiKey: '   ' }))
    expect(result.ok).toBe(false)
    if (!result.ok) {
      expect(result.errors.apiKey).toBe('api_key must not be empty')
    }
  })

  it('requires at least one model and a model name', () => {
    const none = validateProviderForm(validValues({ models: [] }))
    expect(none.ok).toBe(false)
    if (!none.ok) {
      expect(none.errors.models).toBe('at least one model is required')
    }
    const blank = validateProviderForm(
      validValues({
        models: [{ model: '  ', input: '1', cachedInput: '', output: '2' }],
      }),
    )
    expect(blank.ok).toBe(false)
    if (!blank.ok) {
      expect(blank.errors['models.0.model']).toBe('model name must not be empty')
    }
  })

  it('rejects negative, non-numeric and oversized prices', () => {
    const negative = validateProviderForm(
      validValues({
        models: [
          { model: 'm1', input: '-1', cachedInput: '-0.5', output: '-2' },
        ],
      }),
    )
    expect(negative.ok).toBe(false)
    if (!negative.ok) {
      expect(negative.errors['models.0.input']).toBe(
        'prices must be non-negative',
      )
      expect(negative.errors['models.0.cachedInput']).toBe(
        'prices must be non-negative',
      )
      expect(negative.errors['models.0.output']).toBe(
        'prices must be non-negative',
      )
    }

    const nonNumeric = validateProviderForm(
      validValues({
        models: [{ model: 'm1', input: 'abc', cachedInput: '', output: '2' }],
      }),
    )
    expect(nonNumeric.ok).toBe(false)

    const huge = validateProviderForm(
      validValues({
        models: [
          { model: 'm1', input: '9000000001', cachedInput: '', output: '2' },
        ],
      }),
    )
    expect(huge.ok).toBe(false)
    if (!huge.ok) {
      expect(huge.errors['models.0.input']).toBe('price is too large')
    }
  })

  it('accepts multiple model rows', () => {
    const result = validateProviderForm(
      validValues({
        models: [
          { model: 'm1', input: '1', cachedInput: '', output: '2' },
          { model: 'm2', input: '3', cachedInput: '1', output: '4' },
        ],
      }),
    )
    expect(result.ok).toBe(true)
    if (result.ok) {
      expect(result.request.models.map((model) => model.model)).toEqual([
        'm1',
        'm2',
      ])
    }
  })
})
