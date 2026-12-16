import { existsSync, readFileSync } from 'node:fs'

const stackDir = process.env.SF_E2E_DIR ?? '/tmp/sfn-e2e'
const skipFile = `${stackDir}/skip`
const envFile = `${stackDir}/stack.env`

export interface StackConfig {
  baseURL: string
  apiKey: string
  email: string
  password: string
  model: string
  fakeURL: string
  db: string
  logDir: string
}

export function skipReason(): string | null {
  if (!existsSync(skipFile)) return null
  const reason = readFileSync(skipFile, 'utf8').trim()
  return reason || 'end-to-end stack is unavailable'
}

export function readStackConfig(): StackConfig {
  if (!existsSync(envFile)) {
    throw new Error(`e2e stack env file is missing: ${envFile}`)
  }
  const values = new Map<string, string>()
  for (const line of readFileSync(envFile, 'utf8').split('\n')) {
    if (!line.trim()) continue
    const index = line.indexOf('=')
    if (index === -1) continue
    values.set(line.slice(0, index), line.slice(index + 1))
  }
  const required = (key: string): string => {
    const value = values.get(key)
    if (!value) throw new Error(`missing ${key} in ${envFile}`)
    return value
  }
  return {
    baseURL: required('SF_E2E_BASE_URL'),
    apiKey: required('SF_E2E_API_KEY'),
    email: required('SF_E2E_EMAIL'),
    password: required('SF_E2E_PASSWORD'),
    model: required('SF_E2E_MODEL'),
    fakeURL: required('SF_E2E_FAKE_URL'),
    db: required('SF_E2E_DB'),
    logDir: required('SF_E2E_LOG_DIR'),
  }
}
