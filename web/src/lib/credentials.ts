export type CredentialKind = 'loginToken' | 'apiKey'

export interface StoredCredential {
  kind: CredentialKind
  value: string
}

export interface CredentialStorage {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
  removeItem(key: string): void
}

export const API_KEY_STORAGE_KEY = 'sf.apiKey'
export const LOGIN_TOKEN_STORAGE_KEY = 'sf.loginToken'
export const ORG_NAME_STORAGE_KEY = 'sf.orgName'

export function isLoginToken(credential: string): boolean {
  return credential.startsWith('sfl_')
}

export function readCredential(
  storage: CredentialStorage,
): StoredCredential | null {
  const loginToken = storage.getItem(LOGIN_TOKEN_STORAGE_KEY)
  if (loginToken) {
    return { kind: 'loginToken', value: loginToken }
  }
  const apiKey = storage.getItem(API_KEY_STORAGE_KEY)
  if (apiKey) {
    return {
      kind: isLoginToken(apiKey) ? 'loginToken' : 'apiKey',
      value: apiKey,
    }
  }
  return null
}

export function storeLoginToken(
  storage: CredentialStorage,
  token: string,
  orgName: string,
): void {
  storage.removeItem(API_KEY_STORAGE_KEY)
  storage.setItem(LOGIN_TOKEN_STORAGE_KEY, token)
  storage.setItem(ORG_NAME_STORAGE_KEY, orgName)
}

export function storeApiKey(
  storage: CredentialStorage,
  apiKey: string,
): void {
  storage.removeItem(LOGIN_TOKEN_STORAGE_KEY)
  storage.removeItem(ORG_NAME_STORAGE_KEY)
  storage.setItem(API_KEY_STORAGE_KEY, apiKey)
}

export function readOrgName(storage: CredentialStorage): string | null {
  return storage.getItem(ORG_NAME_STORAGE_KEY)
}

export function clearCredentials(storage: CredentialStorage): void {
  storage.removeItem(API_KEY_STORAGE_KEY)
  storage.removeItem(LOGIN_TOKEN_STORAGE_KEY)
  storage.removeItem(ORG_NAME_STORAGE_KEY)
}
