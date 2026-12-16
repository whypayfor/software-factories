import { describe, expect, it } from 'vitest'
import {
  describeSecretInjection,
  injectionFormValues,
  mapSecretApiError,
  overriddenOrgSecretIds,
  validateSecretForm,
  type SecretFormValues,
} from './secrets'

function validForm(overrides: Partial<SecretFormValues> = {}): SecretFormValues {
  return {
    name: 'GITHUB_TOKEN',
    value: 'MARKER-not-a-real-secret',
    hosts: 'api.github.com\n*.githubusercontent.com',
    injectionKind: 'bearer',
    header: 'x-api-key',
    prefix: '',
    username: 'git',
    ...overrides,
  }
}

describe('secret form validation', () => {
  it('accepts each injection kind with valid values', () => {
    const bearer = validateSecretForm(validForm(), 'create')
    expect(bearer).toMatchObject({
      ok: true,
      payload: {
        name: 'GITHUB_TOKEN',
        hosts: ['api.github.com', '*.githubusercontent.com'],
        injection: { kind: 'header', header: 'authorization', prefix: 'Bearer ' },
      },
    })

    const header = validateSecretForm(
      validForm({ injectionKind: 'header', header: 'x-api-key', prefix: 'Token ' }),
      'create',
    )
    expect(header).toMatchObject({
      ok: true,
      payload: {
        injection: { kind: 'header', header: 'x-api-key', prefix: 'Token ' },
      },
    })

    const basic = validateSecretForm(
      validForm({ injectionKind: 'basic_auth', username: 'git' }),
      'create',
    )
    expect(basic).toMatchObject({
      ok: true,
      payload: { injection: { kind: 'basic_auth', username: 'git' } },
    })
  })

  it('matches the API name pattern', () => {
    for (const name of ['bad', '1BAD', 'BAD-NAME', 'A'.repeat(129), '']) {
      const result = validateSecretForm(validForm({ name }), 'create')
      expect(result.ok).toBe(false)
      if (!result.ok) {
        expect(result.errors.name).toBe(
          'name must match ^[A-Z_][A-Z0-9_]{0,127}$',
        )
      }
    }
    expect(
      validateSecretForm(validForm({ name: '_PRIVATE_2' }), 'create').ok,
    ).toBe(true)
  })

  it('requires a value on create but allows an empty value on edit', () => {
    const emptyCreate = validateSecretForm(validForm({ value: '' }), 'create')
    expect(emptyCreate.ok).toBe(false)
    if (!emptyCreate.ok) {
      expect(emptyCreate.errors.value).toBe(
        'value must be between 1 and 10000 characters',
      )
    }
    const emptyEdit = validateSecretForm(validForm({ value: '' }), 'edit')
    expect(emptyEdit.ok).toBe(true)

    const tooLong = validateSecretForm(
      validForm({ value: 'x'.repeat(10001) }),
      'edit',
    )
    expect(tooLong.ok).toBe(false)
  })

  it('validates hosts like the API', () => {
    for (const hosts of [
      '',
      '\n  \n',
      Array.from({ length: 33 }, (_, index) => `h${index}.example.com`).join(
        '\n',
      ),
    ]) {
      const result = validateSecretForm(validForm({ hosts }), 'create')
      expect(result.ok).toBe(false)
      if (!result.ok) {
        expect(result.errors.hosts).toBe('hosts must have between 1 and 32 entries')
      }
    }
    for (const host of [
      '*',
      '*.com',
      'Example.com',
      'https://example.com',
      'example.com:443',
      'example.com/path',
      '10.0.0.1',
    ]) {
      const result = validateSecretForm(validForm({ hosts: host }), 'create')
      expect(result.ok).toBe(false)
      if (!result.ok) {
        expect(result.errors.hosts).toBe(`invalid host: ${host}`)
      }
    }
    expect(
      validateSecretForm(
        validForm({ hosts: '  api.example.com \r\n\n*.internal.example.com  ' }),
        'create',
      ),
    ).toMatchObject({
      ok: true,
      payload: { hosts: ['api.example.com', '*.internal.example.com'] },
    })
  })

  it('validates header names, forbidden headers and prefixes', () => {
    const upper = validateSecretForm(
      validForm({ injectionKind: 'header', header: 'Authorization' }),
      'create',
    )
    expect(upper.ok).toBe(false)
    if (!upper.ok) {
      expect(upper.errors.header).toBe('header must be a valid lowercase token')
    }
    for (const header of ['host', 'content-length', 'transfer-encoding', 'connection']) {
      const result = validateSecretForm(
        validForm({ injectionKind: 'header', header }),
        'create',
      )
      expect(result.ok).toBe(false)
      if (!result.ok) {
        expect(result.errors.header).toBe(`header is not allowed: ${header}`)
      }
    }
    const control = validateSecretForm(
      validForm({
        injectionKind: 'header',
        header: 'authorization',
        prefix: 'Bearer\r\nX: 1',
      }),
      'create',
    )
    expect(control.ok).toBe(false)
    if (!control.ok) {
      expect(control.errors.prefix).toBe(
        'header prefix must not contain control characters',
      )
    }
  })
})

describe('secret form error mapping', () => {
  it('routes API validation messages to the matching field', () => {
    const cases: Array<[string, string]> = [
      ['name must match ^[A-Z_][A-Z0-9_]{0,127}$', 'name'],
      ['value must be between 1 and 10000 characters', 'value'],
      ['hosts must have between 1 and 32 entries', 'hosts'],
      ['invalid host: Bad.example', 'hosts'],
      ['header must be a valid lowercase token', 'header'],
      ['header is not allowed: host', 'header'],
      ['header prefix must not contain control characters', 'prefix'],
    ]
    for (const [message, field] of cases) {
      const mapping = mapSecretApiError(new Error(message))
      expect(mapping.formError).toBeNull()
      expect(mapping.errors).toEqual({ [field]: message })
    }
    const conflict = mapSecretApiError(new Error('secret already exists'))
    expect(conflict.errors).toEqual({})
    expect(conflict.formError).toBe('secret already exists')
  })
})

describe('organisation secret override marker', () => {
  const personal = [
    { id: 'sec_personal_1', name: 'GITHUB_TOKEN' },
    { id: 'sec_personal_2', name: 'NPM_TOKEN' },
  ]
  const organisation = [
    { id: 'sec_org_1', name: 'GITHUB_TOKEN' },
    { id: 'sec_org_2', name: 'SENTRY_DSN' },
  ]

  it('marks only organisation secrets shadowed by a personal secret', () => {
    const overridden = overriddenOrgSecretIds(organisation, personal)
    expect([...overridden]).toEqual(['sec_org_1'])
    expect(overridden.has('sec_org_2')).toBe(false)
  })

  it('marks nothing when there are no personal secrets', () => {
    expect(overriddenOrgSecretIds(organisation, []).size).toBe(0)
  })
})

describe('secret display helpers', () => {
  it('describes each injection form', () => {
    expect(
      describeSecretInjection({
        kind: 'header',
        header: 'authorization',
        prefix: 'Bearer ',
      }),
    ).toBe('Bearer')
    expect(
      describeSecretInjection({
        kind: 'header',
        header: 'x-api-key',
        prefix: '',
      }),
    ).toBe('Header x-api-key')
    expect(
      describeSecretInjection({
        kind: 'header',
        header: 'x-api-key',
        prefix: 'Token ',
      }),
    ).toBe('Header x-api-key with prefix "Token "')
    expect(
      describeSecretInjection({ kind: 'basic_auth', username: 'git' }),
    ).toBe('Basic auth as git')
  })

  it('maps an injection back into edit form values', () => {
    expect(
      injectionFormValues({
        kind: 'header',
        header: 'authorization',
        prefix: 'Bearer ',
      }),
    ).toEqual({
      injectionKind: 'bearer',
      header: 'authorization',
      prefix: 'Bearer ',
      username: '',
    })
    expect(
      injectionFormValues({ kind: 'basic_auth', username: 'git' }),
    ).toEqual({
      injectionKind: 'basic_auth',
      header: '',
      prefix: '',
      username: 'git',
    })
  })
})
