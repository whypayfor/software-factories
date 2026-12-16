import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'
import { readStackConfig, skipReason } from './stack-env'

const here = dirname(fileURLToPath(import.meta.url))
const script = join(here, 'stack.sh')

export default function globalSetup(): void {
  const result = spawnSync('bash', [script, 'start'], {
    stdio: 'inherit',
    env: process.env,
  })
  if (result.status === 42) {
    const reason = skipReason()
    console.log(`Skipping e2e suite: ${reason ?? 'stack prerequisites are unavailable'}`)
    return
  }
  if (result.status !== 0) {
    throw new Error(`e2e stack failed to start (exit ${result.status ?? 'signal'})`)
  }
  const config = readStackConfig()
  process.env.SF_E2E_BASE_URL = config.baseURL
  process.env.SF_E2E_API_KEY = config.apiKey
}
