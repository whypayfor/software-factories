import { test, expect, type APIRequestContext, type Page } from '@playwright/test'
import { readStackConfig, skipReason, type StackConfig } from './stack-env'

const skip = skipReason()
const config: StackConfig | null = skip === null ? readStackConfig() : null

function stack(): StackConfig {
  if (!config) throw new Error('e2e stack is skipped')
  return config
}

test.describe('web UI end to end', () => {
  test.skip(skip !== null, skip ?? 'end-to-end stack is unavailable')

  async function signInWithApiKey(page: Page): Promise<void> {
    const cfg = stack()
    await page.goto(cfg.baseURL)
    await page.getByRole('button', { name: 'Use an API key instead' }).click()
    await page.getByLabel('API key').fill(cfg.apiKey)
    await page.getByRole('button', { name: 'Sign in' }).click()
    await expect(page).toHaveURL(/\/p\/default\/sessions$/)
    await expect(page.getByRole('heading', { name: 'Sessions' })).toBeVisible()
  }

  async function createSessionFromList(
    page: Page,
    prompt: string,
    spendCap?: string,
  ): Promise<void> {
    const cfg = stack()
    await page.getByLabel('Model').fill(cfg.model)
    if (spendCap !== undefined) {
      await page.getByLabel('Spend cap in dollars (optional)').fill(spendCap)
    }
    await page.getByLabel('Prompt').fill(prompt)
    await page.getByRole('button', { name: 'New session' }).click()
    await expect(page).toHaveURL(/\/p\/default\/sessions\/ses_/)
  }

  async function apiSession(
    request: APIRequestContext,
    body: Record<string, unknown>,
  ): Promise<{ id: string; status: string }> {
    const cfg = stack()
    const response = await request.post(
      `${cfg.baseURL}/v1/projects/default/sessions`,
      {
        headers: { Authorization: `Bearer ${cfg.apiKey}` },
        data: body,
      },
    )
    expect(response.status(), await response.text()).toBe(201)
    return (await response.json()) as { id: string; status: string }
  }

  async function waitForRunCompleted(
    request: APIRequestContext,
    sessionId: string,
  ): Promise<void> {
    const cfg = stack()
    const deadline = Date.now() + 120_000
    while (Date.now() < deadline) {
      const response = await request.get(
        `${cfg.baseURL}/v1/sessions/${sessionId}/events`,
        { headers: { Authorization: `Bearer ${cfg.apiKey}` } },
      )
      if (response.ok()) {
        const body = (await response.json()) as {
          events: Array<{ type: string }>
        }
        if (body.events.some((event) => event.type === 'run.completed')) {
          return
        }
      }
      await new Promise((resolve) => setTimeout(resolve, 1000))
    }
    throw new Error(`session ${sessionId} did not complete its run`)
  }

  async function waitForComputerRunning(
    request: APIRequestContext,
    computerId: string,
  ): Promise<void> {
    const cfg = stack()
    const deadline = Date.now() + 120_000
    while (Date.now() < deadline) {
      const response = await request.get(
        `${cfg.baseURL}/v1/computers/${computerId}`,
        { headers: { Authorization: `Bearer ${cfg.apiKey}` } },
      )
      if (response.ok()) {
        const body = (await response.json()) as { state: string }
        if (body.state === 'running') return
      }
      await new Promise((resolve) => setTimeout(resolve, 1000))
    }
    throw new Error(`computer ${computerId} did not become running`)
  }

  async function expectNoHorizontalScroll(page: Page): Promise<void> {
    const overflow = await page.evaluate(() => ({
      document: document.documentElement.scrollWidth,
      body: document.body.scrollWidth,
      viewport: window.innerWidth,
    }))
    expect(overflow.document).toBeLessThanOrEqual(overflow.viewport)
    expect(overflow.body).toBeLessThanOrEqual(overflow.viewport)
  }

  test('password sign in, session persistence and sign out', async ({
    page,
  }) => {
    const cfg = stack()
    await page.goto(cfg.baseURL)
    await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible()

    await page.getByLabel('Email').fill(cfg.email)
    await page.getByLabel('Password').fill('definitely-wrong')
    await page.getByRole('button', { name: 'Sign in' }).click()
    await expect(page.getByText('Wrong email or password.')).toBeVisible()

    await page.getByLabel('Password').fill(cfg.password)
    await page.getByRole('button', { name: 'Sign in' }).click()
    await expect(page).toHaveURL(/\/p\/default\/sessions$/)
    await expect(page.getByRole('heading', { name: 'Sessions' })).toBeVisible()

    await page.reload()
    await expect(page.getByRole('heading', { name: 'Sessions' })).toBeVisible()
    await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible()

    await page.getByRole('button', { name: 'Sign out' }).click()
    await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible()
    await expect(page.getByLabel('Email')).toBeVisible()
  })

  test('api key sign in', async ({ page }) => {
    await signInWithApiKey(page)
  })

  test('new session streams a reply and shows a cost line', async ({
    page,
  }) => {
    await signInWithApiKey(page)
    const prompt = 'Say hello for the e2e plain reply test'
    await createSessionFromList(page, prompt)

    await expect(page.getByText(prompt, { exact: true })).toBeVisible()
    await expect(
      page.getByText('Hello from the fake provider.', { exact: true }),
    ).toBeVisible()
    const usageLine = page.getByText(/Model fake\/fake-model/).first()
    await expect(usageLine).toBeVisible()
    await expect(usageLine).toContainText(/\$[0-9]+\.[0-9]{2}/)
    await expect(usageLine).not.toContainText('$0.00')

    await page
      .getByRole('navigation')
      .getByRole('link', { name: 'Sessions' })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/sessions$/)
    const row = page.locator('a', { hasText: prompt })
    await expect(row).toBeVisible()
    await expect(row.getByText(/^(idle|completed)$/)).toBeVisible()
  })

  test('a shell tool call shows its output', async ({ page }) => {
    await signInWithApiKey(page)
    const prompt = 'run-shell: echo e2e-shell-42'
    await createSessionFromList(page, prompt)

    await expect(page.getByText(prompt, { exact: true })).toBeVisible()
    await expect(page.getByText('echo e2e-shell-42').first()).toBeVisible()
    const output = page.locator('pre').filter({ hasText: 'e2e-shell-42' })
    await expect(output).toBeVisible()
    await expect(output).toHaveText(/^e2e-shell-42\s*$/)
    await expect(
      page.getByText('The shell command finished.', { exact: true }),
    ).toBeVisible()
  })

  test('a session over its spend cap ends with the budget exhausted notice', async ({
    page,
  }) => {
    await signInWithApiKey(page)
    const prompt = 'run-shell: echo budget-check'
    await createSessionFromList(page, prompt, '0.01')

    await expect(page.getByText(prompt, { exact: true })).toBeVisible()
    await expect(page.getByText('Budget exhausted', { exact: true })).toBeVisible()
  })

  test('computers page manages a persistent computer and its terminal', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const created = await request.post(
      `${cfg.baseURL}/v1/projects/default/computers`,
      {
        headers: { Authorization: `Bearer ${cfg.apiKey}` },
        data: {
          name: 'e2e-persistent-computer',
          resources: { vcpus: 2, memory_mib: 1024, disk_gib: 10 },
          persistent: true,
        },
      },
    )
    expect(created.status(), await created.text()).toBe(201)
    const computer = (await created.json()) as { id: string }
    await waitForComputerRunning(request, computer.id)

    await signInWithApiKey(page)
    await page.getByRole('link', { name: 'Computers' }).click()
    await expect(page).toHaveURL(/\/p\/default\/computers$/)

    const card = page.locator('div', { hasText: computer.id }).filter({
      has: page.getByRole('button', { name: 'Stop' }),
    }).last()
    await expect(card).toBeVisible()
    await expect(card.getByText('running', { exact: true })).toBeVisible()
    await expect(card.getByText('Persistent', { exact: true })).toBeVisible()

    await card.getByRole('button', { name: 'Stop' }).click()
    await expect(card.getByText('stopped', { exact: true })).toBeVisible({
      timeout: 30_000,
    })

    await card.getByRole('button', { name: 'Start' }).click()
    await expect(card.getByText('running', { exact: true })).toBeVisible({
      timeout: 60_000,
    })

    await card.getByRole('link', { name: 'Terminal' }).click()
    await expect(page).toHaveURL(
      new RegExp(`/p/default/computers/${computer.id}/terminal$`),
    )

    const rows = page.locator('.xterm-rows')
    await expect(rows).toBeVisible()
    await expect(rows).toContainText(/[$#]/, { timeout: 30_000 })
    await page.locator('.xterm-screen').click()
    await page.keyboard.type('echo e2e-$((6*7))')
    await page.keyboard.press('Enter')
    await expect(rows).toContainText('e2e-42', { timeout: 30_000 })
  })

  test('sessions list and session page fit a 380 px viewport', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const prompt = `narrow-layout-${'x'.repeat(200)} say hello`
    const session = await apiSession(request, {
      model: cfg.model,
      prompt,
    })
    await waitForRunCompleted(request, session.id)

    await page.setViewportSize({ width: 380, height: 800 })
    await signInWithApiKey(page)
    await expectNoHorizontalScroll(page)

    await page.goto(`${cfg.baseURL}/p/default/sessions/${session.id}`)
    await expect(page.getByText('Hello from the fake provider.', { exact: true })).toBeVisible()
    await expectNoHorizontalScroll(page)
  })
})
