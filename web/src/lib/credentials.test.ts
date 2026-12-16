import { describe, expect, it } from 'vitest'
import {
  API_KEY_STORAGE_KEY,
  LOGIN_TOKEN_STORAGE_KEY,
  ORG_NAME_STORAGE_KEY,
  clearCredentials,
  readCredential,
  readOrgName,
  storeApiKey,
  storeLoginToken,
  type CredentialStorage,
} from './credentials'

function memoryStorage(): CredentialStorage {
  const values = new Map<string, string>()
  return {
    getItem: (key) => values.get(key) ?? null,
    setItem: (key, value) => {
      values.set(key, value)
    },
    removeItem: (key) => {
      values.delete(key)
    },
  }
}

describe('credential storage', () => {
  it('stores a login token together with the org name', () => {
    const storage = memoryStorage()
    storeLoginToken(storage, 'sfl_abc', 'Acme')

    expect(readCredential(storage)).toEqual({
      kind: 'loginToken',
      value: 'sfl_abc',
    })
    expect(readOrgName(storage)).toBe('Acme')
    expect(storage.getItem(API_KEY_STORAGE_KEY)).toBeNull()
  })

  it('stores an API key without an org name and clears a previous login token', () => {
    const storage = memoryStorage()
    storeLoginToken(storage, 'sfl_abc', 'Acme')
    storeApiKey(storage, 'sf_key')

    expect(readCredential(storage)).toEqual({ kind: 'apiKey', value: 'sf_key' })
    expect(readOrgName(storage)).toBeNull()
    expect(storage.getItem(LOGIN_TOKEN_STORAGE_KEY)).toBeNull()
  })

  it('treats a login token stored as an API key as a login token', () => {
    const storage = memoryStorage()
    storage.setItem(API_KEY_STORAGE_KEY, 'sfl_legacy')

    expect(readCredential(storage)).toEqual({
      kind: 'loginToken',
      value: 'sfl_legacy',
    })
  })

  it('sign-out clears both a stored login token and a stored API key', () => {
    const storage = memoryStorage()
    storage.setItem(API_KEY_STORAGE_KEY, 'sf_key')
    storage.setItem(LOGIN_TOKEN_STORAGE_KEY, 'sfl_abc')
    storage.setItem(ORG_NAME_STORAGE_KEY, 'Acme')

    clearCredentials(storage)

    expect(readCredential(storage)).toBeNull()
    expect(readOrgName(storage)).toBeNull()
    expect(storage.getItem(API_KEY_STORAGE_KEY)).toBeNull()
    expect(storage.getItem(LOGIN_TOKEN_STORAGE_KEY)).toBeNull()
  })
})
