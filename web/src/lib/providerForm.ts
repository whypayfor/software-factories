import type {
  CreatableProviderKind,
  CreateProviderRequest,
  ModelPriceInput,
} from '../types'

const NAME_PATTERN = /^[a-z0-9][a-z0-9-]{0,31}$/
const MAX_PRICE_MICROS = 9.0e15
const CREATABLE_KINDS: readonly CreatableProviderKind[] = [
  'anthropic',
  'openai',
  'openai-compatible',
]

export interface ProviderModelFormRow {
  model: string
  input: string
  cachedInput: string
  output: string
}

export interface ProviderFormValues {
  name: string
  kind: CreatableProviderKind
  baseUrl: string
  apiKey: string
  models: readonly ProviderModelFormRow[]
}

export type ProviderFormErrors = Record<string, string>

export type ProviderFormResult =
  | { ok: true; request: CreateProviderRequest }
  | { ok: false; errors: ProviderFormErrors }

function dollarsToMicros(dollars: number): number | null {
  if (!Number.isFinite(dollars) || dollars < 0) return null
  const micros = Math.round(dollars * 1_000_000)
  if (micros > MAX_PRICE_MICROS) return null
  return micros
}

function parsePrice(
  raw: string,
  required: boolean,
): { ok: true; value: number } | { ok: false; message: string } {
  const trimmed = raw.trim()
  if (trimmed === '') {
    if (!required) return { ok: true, value: 0 }
    return { ok: false, message: 'price must be a number' }
  }
  const value = Number(trimmed)
  if (!Number.isFinite(value)) {
    return { ok: false, message: 'prices must be non-negative' }
  }
  if (value < 0) {
    return { ok: false, message: 'prices must be non-negative' }
  }
  const micros = dollarsToMicros(value)
  if (micros === null) {
    return { ok: false, message: 'price is too large' }
  }
  return { ok: true, value }
}

function isValidHttpUrl(raw: string): boolean {
  try {
    const parsed = new URL(raw)
    return (
      (parsed.protocol === 'http:' || parsed.protocol === 'https:') &&
      parsed.hostname.length > 0
    )
  } catch {
    return false
  }
}

export function validateProviderForm(
  values: ProviderFormValues,
): ProviderFormResult {
  const errors: ProviderFormErrors = {}
  const name = values.name.trim()
  if (!NAME_PATTERN.test(name)) {
    errors.name = 'name must match ^[a-z0-9][a-z0-9-]{0,31}$'
  }

  if (!CREATABLE_KINDS.includes(values.kind)) {
    errors.kind = 'unsupported provider kind'
  }

  const baseUrl = values.baseUrl.trim()
  if (baseUrl === '') {
    if (values.kind === 'openai-compatible') {
      errors.baseUrl = 'base_url is required for openai-compatible'
    }
  } else if (!isValidHttpUrl(baseUrl)) {
    errors.baseUrl = 'base_url must be an http(s) url'
  }

  const apiKey = values.apiKey.trim()
  if (apiKey === '') {
    errors.apiKey = 'api_key must not be empty'
  }

  if (values.models.length === 0) {
    errors.models = 'at least one model is required'
  }

  const models: ModelPriceInput[] = []
  values.models.forEach((row, index) => {
    const model = row.model.trim()
    if (!model) {
      errors[`models.${index}.model`] = 'model name must not be empty'
    }
    const input = parsePrice(row.input, true)
    if (!input.ok) errors[`models.${index}.input`] = input.message
    const cachedInput = parsePrice(row.cachedInput, false)
    if (!cachedInput.ok) {
      errors[`models.${index}.cachedInput`] = cachedInput.message
    }
    const output = parsePrice(row.output, true)
    if (!output.ok) errors[`models.${index}.output`] = output.message
    if (model && input.ok && cachedInput.ok && output.ok) {
      models.push({
        model,
        input: input.value,
        cached_input: cachedInput.value,
        output: output.value,
      })
    }
  })

  if (Object.keys(errors).length > 0) {
    return { ok: false, errors }
  }

  const request: CreateProviderRequest = {
    name,
    kind: values.kind,
    api_key: apiKey,
    models,
  }
  if (baseUrl !== '') request.base_url = baseUrl
  return { ok: true, request }
}
