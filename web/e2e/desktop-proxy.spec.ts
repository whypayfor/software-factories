import { test, expect } from '@playwright/test'
import { spawn, type ChildProcess } from 'node:child_process'
import { existsSync, mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { readStackConfig, skipReason } from './stack-env'

const skip = skipReason()
const root = join(dirname(fileURLToPath(import.meta.url)), '..', '..')
const binary = join(root, 'target', 'debug', 'examples', 'serve')

function launchUrl(child: ChildProcess): Promise<string> {
  return new Promise((resolve, reject) => {
    child.once('exit', () => reject(new Error('desktop proxy exited early')))
    child.stdout?.once('data', (data: Buffer) =>
      resolve(data.toString().trim()),
    )
  })
}

test.describe('real desktop proxy', () => {
  test.skip(skip !== null, skip ?? '')

  let child: ChildProcess
  let dataDir: string
  let launch: string

  test.beforeEach(async () => {
    if (!existsSync(binary)) {
      throw new Error(
        'build it first: cargo build -p sf-desktop-core --example serve',
      )
    }
    dataDir = mkdtempSync(join(tmpdir(), 'sf-desktop-e2e-'))
    child = spawn(binary, [join(root, 'web', 'dist'), dataDir], {
      stdio: ['pipe', 'pipe', 'inherit'],
    })
    launch = await launchUrl(child)
  })

  test.afterEach(() => {
    child.kill()
    rmSync(dataDir, { recursive: true, force: true })
  })

  test('connects, signs in and stays signed in without policy violations', async ({
    page,
  }) => {
    const config = readStackConfig()
    const violations: string[] = []
    page.on('console', (message) => {
      if (message.text().includes('Content Security Policy')) {
        violations.push(message.text())
      }
    })

    await page.goto(launch)
    await page.getByLabel('Instance address').fill(config.baseURL)
    await page.getByRole('button', { name: 'Connect' }).click()

    await expect(page.getByText(config.baseURL)).toBeVisible()
    await page.getByLabel('Email').fill(config.email)
    await page.getByLabel('Password').fill(config.password)
    await page.getByRole('button', { name: 'Sign in' }).click()
    await expect(page.getByRole('link', { name: 'Settings' })).toBeVisible()

    await page.goto(launch)
    await expect(page.getByRole('link', { name: 'Settings' })).toBeVisible()
    await expect(page.getByLabel('Password')).toHaveCount(0)
    expect(violations).toEqual([])
  })

  test('chooses the text size and follows the keyboard shortcuts', async ({
    page,
  }) => {
    const config = readStackConfig()
    await page.goto(launch)
    await page.getByLabel('Instance address').fill(config.baseURL)
    await page.getByRole('button', { name: 'Connect' }).click()

    await expect(page.getByText(config.baseURL)).toBeVisible()
    await page.getByLabel('Email').fill(config.email)
    await page.getByLabel('Password').fill(config.password)
    await page.getByRole('button', { name: 'Sign in' }).click()
    await expect(page.getByRole('link', { name: 'Settings' })).toBeVisible()

    await page.getByRole('link', { name: 'Settings' }).click()
    await page
      .getByRole('complementary', { name: 'Settings navigation' })
      .getByRole('link', { name: 'Appearance', exact: true })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/settings\/appearance$/)

    const textSize = page.getByRole('group', { name: 'Text size' })
    const saved125 = page.waitForResponse(
      (response) =>
        response.url().endsWith('/desktop/zoom') &&
        response.request().method() === 'POST',
    )
    await textSize.getByRole('button', { name: '125%' }).click()
    expect((await saved125).status()).toBe(204)
    await expect(
      textSize.getByRole('button', { name: '125%' }),
    ).toHaveAttribute('aria-pressed', 'true')

    await page.reload()
    await expect(
      page.getByRole('group', { name: 'Text size' }).getByRole('button', {
        name: '125%',
      }),
    ).toHaveAttribute('aria-pressed', 'true')

    const saved110 = page.waitForResponse(
      (response) =>
        response.url().endsWith('/desktop/zoom') &&
        response.request().method() === 'POST',
    )
    await page.keyboard.press('Control+Minus')
    expect((await saved110).status()).toBe(204)
    await expect(
      page.getByRole('group', { name: 'Text size' }).getByRole('button', {
        name: '110%',
      }),
    ).toHaveAttribute('aria-pressed', 'true')
  })
})
