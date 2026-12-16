import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'

const here = dirname(fileURLToPath(import.meta.url))
const script = join(here, 'stack.sh')

export default function globalTeardown(): void {
  const result = spawnSync('bash', [script, 'stop'], {
    stdio: 'inherit',
    env: process.env,
  })
  if (result.status !== 0) {
    console.error(`e2e stack teardown exited with ${result.status ?? 'signal'}`)
  }
}
