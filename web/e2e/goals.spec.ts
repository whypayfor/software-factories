import { mkdir, readFile } from 'node:fs/promises'
import { test, expect, type APIRequestContext, type Page } from '@playwright/test'
import { FakeGithubServer } from './fake-github'
import { readStackConfig, skipReason, type StackConfig } from './stack-env'

const skip = skipReason()
const config: StackConfig | null = skip === null ? readStackConfig() : null

function stack(): StackConfig {
  if (!config) throw new Error('e2e stack is skipped')
  return config
}

test.describe('goals web UI', () => {
  test.skip(skip !== null, skip ?? 'end-to-end stack is unavailable')

  function authHeaders(): Record<string, string> {
    return { Authorization: `Bearer ${stack().apiKey}` }
  }

  async function signInWithApiKey(page: Page): Promise<void> {
    const cfg = stack()
    await page.goto(cfg.baseURL)
    await page.getByRole('button', { name: 'Use an API key instead' }).click()
    await page.getByLabel('API key').fill(cfg.apiKey)
    await page.getByRole('button', { name: 'Sign in' }).click()
    await expect(page).toHaveURL(/\/p\/default$/)
    await expect(
      page.getByRole('heading', { name: 'What should we work on?' }),
    ).toBeVisible()
  }

  async function waitForSetupNode(request: APIRequestContext): Promise<void> {
    const cfg = stack()
    const deadline = Date.now() + 60_000
    while (Date.now() < deadline) {
      const response = await request.get(`${cfg.baseURL}/v1/setup`, {
        headers: authHeaders(),
      })
      if (response.ok()) {
        const body = (await response.json()) as { node_online: boolean }
        if (body.node_online) return
      }
      await new Promise((resolve) => setTimeout(resolve, 500))
    }
    throw new Error('the e2e node did not become online')
  }

  async function grantDefaultOrg(
    request: APIRequestContext,
    providerId: string,
  ): Promise<void> {
    const cfg = stack()
    const whoami = await request.get(`${cfg.baseURL}/v1/whoami`, {
      headers: authHeaders(),
    })
    expect(whoami.status(), await whoami.text()).toBe(200)
    const { org } = (await whoami.json()) as { org: string }
    const granted = await request.put(
      `${cfg.baseURL}/v1/instance/providers/${providerId}/access`,
      {
        headers: authHeaders(),
        data: {
          all_orgs: false,
          orgs: [{ org_id: org, models: null }],
        },
      },
    )
    expect(granted.status(), await granted.text()).toBe(200)
  }

  async function ensureProvider(request: APIRequestContext): Promise<void> {
    const cfg = stack()
    const listed = await request.get(`${cfg.baseURL}/v1/instance/providers`, {
      headers: authHeaders(),
    })
    expect(listed.status(), await listed.text()).toBe(200)
    const body = (await listed.json()) as {
      providers: Array<{ id: string; enabled: boolean }>
    }
    if (body.providers.some((provider) => provider.enabled)) return
    const disabled = body.providers[0]
    if (disabled) {
      const patched = await request.patch(
        `${cfg.baseURL}/v1/instance/providers/${disabled.id}`,
        { headers: authHeaders(), data: { enabled: true } },
      )
      expect(patched.status(), await patched.text()).toBe(200)
      await grantDefaultOrg(request, disabled.id)
      return
    }
    const created = await request.post(`${cfg.baseURL}/v1/instance/providers`, {
      headers: authHeaders(),
      data: {
        name: 'fake',
        kind: 'openai-compatible',
        base_url: `${cfg.fakeURL}/v1`,
        api_key: 'fake-key-not-real',
        models: [
          {
            model: 'fake-model',
            input: 1000,
            cached_input: 0,
            output: 1000,
          },
        ],
      },
    })
    expect(created.status(), await created.text()).toBe(201)
    const provider = (await created.json()) as { id: string }
    await grantDefaultOrg(request, provider.id)
  }

  async function saveGoalShots(page: Page, name: string): Promise<void> {
    await mkdir('/tmp/sf-shots/goals', { recursive: true })
    const originalViewport = page.viewportSize() ?? {
      width: 1280,
      height: 900,
    }
    for (const scheme of ['dark', 'light'] as const) {
      await page.emulateMedia({ colorScheme: scheme })
      for (const width of [1280, 380]) {
        await page.setViewportSize({
          width,
          height: width === 380 ? 800 : 900,
        })
        await page.waitForTimeout(120)
        await page.screenshot({
          path: `/tmp/sf-shots/goals/${name}-${scheme}-${width}.png`,
          fullPage: true,
        })
      }
    }
    await page.emulateMedia({ colorScheme: null })
    await page.setViewportSize(originalViewport)
  }

  async function saveThreadShots(
    page: Page,
    name: string,
    widths: number[] = [1280, 380],
  ): Promise<void> {
    await mkdir('/tmp/sf-shots/thread', { recursive: true })
    const originalViewport = page.viewportSize() ?? {
      width: 1280,
      height: 900,
    }
    for (const scheme of ['dark', 'light'] as const) {
      await page.emulateMedia({ colorScheme: scheme })
      for (const width of widths) {
        await page.setViewportSize({
          width,
          height: width === 380 ? 800 : 900,
        })
        await page.waitForTimeout(180)
        await page.screenshot({
          path: `/tmp/sf-shots/thread/${name}-${scheme}-${width}.png`,
          fullPage: true,
        })
      }
    }
    await page.emulateMedia({ colorScheme: null })
    await page.setViewportSize(originalViewport)
  }

  async function saveFileShots(
    page: Page,
    name: string,
    widths: number[] = [1280],
  ): Promise<void> {
    await mkdir('/tmp/sf-shots/files', { recursive: true })
    const originalViewport = page.viewportSize() ?? {
      width: 1280,
      height: 900,
    }
    for (const scheme of ['dark', 'light'] as const) {
      await page.emulateMedia({ colorScheme: scheme })
      for (const width of widths) {
        await page.setViewportSize({
          width,
          height: width === 380 ? 800 : 900,
        })
        await page.waitForTimeout(150)
        await page.screenshot({
          path: `/tmp/sf-shots/files/${name}-${scheme}-${width}.png`,
          fullPage: true,
        })
      }
    }
    await page.emulateMedia({ colorScheme: null })
    await page.setViewportSize(originalViewport)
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

  async function taskOrder(page: Page): Promise<string[]> {
    return page
      .locator('main li[data-task-number]')
      .evaluateAll((elements) =>
        elements.map((element) => element.getAttribute('data-task-number') ?? ''),
      )
  }

  interface MinionApiRecord {
    id: string
    name: string
    is_default: boolean
  }

  async function defaultMinion(
    request: APIRequestContext,
  ): Promise<MinionApiRecord> {
    const cfg = stack()
    const listed = await request.get(`${cfg.baseURL}/v1/minions`, {
      headers: authHeaders(),
    })
    expect(listed.status(), await listed.text()).toBe(200)
    const body = (await listed.json()) as { minions: MinionApiRecord[] }
    const minion = body.minions.find((entry) => entry.is_default)
    expect(minion).toBeTruthy()
    if (!minion) throw new Error('default minion missing')
    return minion
  }

  async function cleanupGoalAgents(
    request: APIRequestContext,
    goalId: string,
  ): Promise<void> {
    const cfg = stack()
    const listed = await request.get(
      `${cfg.baseURL}/v1/goals/${goalId}/agents`,
      { headers: authHeaders() },
    )
    if (!listed.ok()) return
    const body = (await listed.json()) as {
      agents: Array<{ id: string }>
    }
    for (const agent of body.agents) {
      await request
        .post(`${cfg.baseURL}/v1/sessions/${agent.id}/cancel`, {
          headers: authHeaders(),
        })
        .catch(() => undefined)
      const sessionResponse = await request.get(
        `${cfg.baseURL}/v1/sessions/${agent.id}`,
        { headers: authHeaders() },
      )
      if (!sessionResponse.ok()) continue
      const session = (await sessionResponse.json()) as {
        computer_id: string | null
      }
      if (session.computer_id) {
        await request
          .delete(`${cfg.baseURL}/v1/computers/${session.computer_id}`, {
            headers: authHeaders(),
          })
          .catch(() => undefined)
      }
    }
  }

  test('private goal: setup, tasks, agent start, refusal and limits', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await waitForSetupNode(request)
    await ensureProvider(request)
    await signInWithApiKey(page)

    const sidebar = page.getByRole('complementary', { name: 'Sidebar' })
    await sidebar.getByRole('link', { name: 'Goals', exact: true }).click()
    await expect(page).toHaveURL(/\/p\/default\/goals$/)
    await expect(
      page.getByRole('heading', { name: 'Goals', exact: true }),
    ).toBeVisible()
    await expect(page.getByRole('main').getByRole('link', { name: 'New goal' })).toHaveCount(
      1,
    )

    await page
      .getByRole('main')
      .getByRole('link', { name: 'New goal' })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/goals\/new$/)

    await expect(
      page.getByRole('heading', { name: 'What is this goal?' }),
    ).toBeVisible()
    await page.getByLabel('Goal name').fill('Private billing work')
    await saveGoalShots(page, 'setup-1-name')
    await page.getByRole('button', { name: 'Continue' }).click()

    await expect(
      page.getByRole('heading', { name: 'Who is this goal for?' }),
    ).toBeVisible()
    await expect(page.getByRole('radio', { name: /Private/ })).toHaveAttribute(
      'aria-checked',
      'true',
    )
    await saveGoalShots(page, 'setup-2-who')
    await page.getByRole('button', { name: 'Continue' }).click()

    await expect(
      page.getByRole('heading', { name: 'Where should agents run?' }),
    ).toBeVisible()
    await expect(
      page.getByRole('radio', { name: /Fresh computer/ }),
    ).toHaveAttribute('aria-checked', 'true')
    await saveGoalShots(page, 'setup-3-where')
    await page.getByRole('button', { name: 'Create goal' }).click()
    await expect(page).toHaveURL(/\/p\/default\/goals\/goal_/)

    const goalId = page.url().split('/').pop() ?? ''
    expect(goalId).toBeTruthy()
    const strip = page.locator('header[aria-label="Goal status"]')

    try {
      await expect(
        page.getByRole('heading', {
          name: 'Private billing work',
          exact: true,
        }),
      ).toBeVisible()
      await expect(strip).toContainText('Private')
      await expect(strip).toContainText(/Agents\s+0\s*\/\s*5/)
      await expect(page.getByRole('tab', { name: 'Tasks' })).toHaveAttribute(
        'aria-selected',
        'true',
      )
      await expect(
        page.getByRole('tab', { name: 'Pull requests' }),
      ).toBeEnabled()
      await expect(page.getByRole('tab', { name: /Files/ })).toBeEnabled()
      await expect(
        page.getByRole('heading', { name: 'What should this goal reach?' }),
      ).toBeVisible()

      const addInput = page.getByLabel('Add a task')
      await addInput.fill('First task')
      await page.getByRole('button', { name: 'Add task' }).click()
      await expect(page.locator('li[data-task-number="1"]')).toBeVisible()
      await addInput.fill('Second task')
      await page.getByRole('button', { name: 'Add task' }).click()
      await expect(page.locator('li[data-task-number="2"]')).toBeVisible()

      let row1 = page.locator('li[data-task-number="1"]')
      const row2 = page.locator('li[data-task-number="2"]')
      await row1.getByRole('button', { name: 'Edit', exact: true }).click()
      await row1
        .getByLabel('Description')
        .fill('slow-response keep working on billing')
      await row1.getByRole('button', { name: 'Save task' }).click()
      await expect(
        row1.getByRole('button', { name: 'Edit', exact: true }),
      ).toBeVisible()

      await row2.getByRole('button', { name: 'Edit', exact: true }).click()
      await row2.getByLabel('T-1').check()
      await row2.getByRole('button', { name: 'Save task' }).click()
      await expect(row2).toContainText('depends on T-1')

      await page.getByRole('button', { name: 'Move T-2 up' }).click()
      await expect.poll(() => taskOrder(page)).toEqual(['2', '1'])
      await page.getByRole('button', { name: 'Move T-1 up' }).click()
      await expect.poll(() => taskOrder(page)).toEqual(['1', '2'])
      await saveGoalShots(page, 'goal-tasks')

      row1 = page.locator('li[data-task-number="1"]')
      await row1.getByRole('button', { name: 'Start agent' }).click()
      const dialog = page.getByRole('dialog', { name: 'Start agent' })
      await expect(dialog).toBeVisible()
      await expect(dialog.getByLabel('Prompt')).toHaveValue(/First task/)
      await expect(dialog.getByLabel('Prompt')).toHaveValue(
        /slow-response keep working on billing/,
      )
      await expect(
        dialog.getByRole('radio', { name: /Fresh computer/ }),
      ).toHaveAttribute('aria-checked', 'true')
      await expect(dialog.getByRole('button', { name: 'Model' })).toContainText(
        cfg.model,
      )
      await dialog.getByLabel('Extra instructions').fill('Keep it tidy')
      await saveGoalShots(page, 'start-agent-form')
      await dialog.getByRole('button', { name: 'Start agent' }).click()
      await expect(dialog).toHaveCount(0)

      await expect(row1.getByText('in progress', { exact: true })).toBeVisible()
      await expect(
        row1.getByRole('button', { name: /slow-response keep working/ }),
      ).toBeVisible()
      const chatSection = page.getByRole('region', { name: 'Agent chat' })
      await expect(chatSection).toBeVisible()

      await row1.getByRole('button', { name: 'Edit', exact: true }).click()
      await row1.getByLabel('Status').selectOption('todo')
      await row1.getByRole('button', { name: 'Save task' }).click()
      await expect(row1.getByText('todo', { exact: true })).toBeVisible()
      await row1.getByRole('button', { name: 'Start agent' }).click()
      const refusedDialog = page.getByRole('dialog', { name: 'Start agent' })
      await expect(
        refusedDialog.getByRole('button', { name: 'Model' }),
      ).toContainText(cfg.model)
      await refusedDialog.getByRole('button', { name: 'Start agent' }).click()
      await expect(refusedDialog.getByRole('alert')).toContainText(
        'task already has a live agent',
      )
      await saveGoalShots(page, 'start-agent-refusal')
      await refusedDialog.getByRole('button', { name: 'Cancel' }).click()
      await expect(refusedDialog).toHaveCount(0)

      await row1.getByRole('button', { name: 'Edit', exact: true }).click()
      await row1.getByLabel('Status').selectOption('in_progress')
      await row1.getByRole('button', { name: 'Save task' }).click()
      await expect(row1.getByText('in progress', { exact: true })).toBeVisible()

      await page.getByRole('tab', { name: 'Agents' }).click()
      await expect(page.getByText('T-1', { exact: true }).first()).toBeVisible()
      await expect(
        page.getByRole('main').getByText(cfg.model, { exact: true }).first(),
      ).toBeVisible()
      await page.getByRole('tab', { name: 'Tasks' }).click()
      await expect(
        page
          .getByRole('region', { name: 'Agent chat' })
          .getByText(/Slow response from the fake provider/)
          .first(),
      ).toBeVisible({ timeout: 60_000 })
      await saveGoalShots(page, 'goal-agent-selected')

      await page.setViewportSize({ width: 380, height: 800 })
      await expectNoHorizontalScroll(page)
      const chatSheet = page.getByRole('region', { name: 'Agent chat' })
      await expect(
        chatSheet.getByRole('button', { name: 'Back to thread' }),
      ).toBeVisible()
      await chatSheet.getByRole('button', { name: 'Back to thread' }).click()
      await expect(
        page.getByRole('heading', { name: 'What should this goal reach?' }),
      ).toBeVisible()
      await expectNoHorizontalScroll(page)
      await page.setViewportSize({ width: 1280, height: 900 })

      await page.getByRole('tab', { name: 'Settings' }).click()
      await expect(
        page.getByRole('heading', { name: 'Limits', exact: true }),
      ).toBeVisible()
      await page.getByLabel('Agents at once').fill('2')
      await page.getByLabel('Limit for the whole goal').fill('5')
      await page.getByLabel('Limit per run').fill('2.5')
      await page.getByRole('button', { name: 'Save limits' }).click()
      await expect(
        page.getByRole('status').filter({ hasText: 'Saved.' }).first(),
      ).toBeVisible()
      await expect
        .poll(async () => {
          const response = await request.get(
            `${cfg.baseURL}/v1/goals/${goalId}`,
            { headers: authHeaders() },
          )
          const body = (await response.json()) as {
            max_agents: number
            max_cost_micros: number | null
            max_run_cost_micros: number | null
          }
          return {
            max_agents: body.max_agents,
            max_cost_micros: body.max_cost_micros,
            max_run_cost_micros: body.max_run_cost_micros,
          }
        })
        .toEqual({
          max_agents: 2,
          max_cost_micros: 5_000_000,
          max_run_cost_micros: 2_500_000,
        })
      await expect(strip).toContainText(/Agents\s+\d+\s*\/\s*2/)
      await expect(strip).toContainText('$5.00')
      await saveGoalShots(page, 'goal-settings')

      await page.getByRole('radio', { name: /Shared computer/ }).click()
      await page.getByRole('button', { name: 'Save placement' }).click()
      await expect
        .poll(async () => {
          const response = await request.get(
            `${cfg.baseURL}/v1/goals/${goalId}`,
            { headers: authHeaders() },
          )
          const body = (await response.json()) as { default_placement: string }
          return body.default_placement
        })
        .toBe('shared')

      await page.getByRole('tab', { name: 'Activity' }).click()
      await expect(page.getByText('goal.created').first()).toBeVisible()

      const agentsResponse = await request.get(
        `${cfg.baseURL}/v1/goals/${goalId}/agents`,
        { headers: authHeaders() },
      )
      const agentsBody = (await agentsResponse.json()) as {
        agents: Array<{ id: string }>
      }
      const agentId = agentsBody.agents[0]?.id
      if (agentId) {
        await page.goto(`${cfg.baseURL}/p/default/sessions/${agentId}`)
        const goalLink = page
          .getByRole('main')
          .getByRole('link', { name: /Goal.*T-1/ })
        await expect(goalLink).toBeVisible()
      }

      const blocked = await request.patch(
        `${cfg.baseURL}/v1/goals/${goalId}/tasks/2`,
        { headers: authHeaders(), data: { status: 'blocked' } },
      )
      expect(blocked.status(), await blocked.text()).toBe(200)
      await page.goto(`${cfg.baseURL}/p/default/goals`)
      const privateRow = page
        .getByRole('main')
        .getByRole('link', { name: /Private billing work/ })
      await expect(privateRow).toBeVisible()
      await expect(privateRow.locator('[aria-label="Needs you"]')).toBeVisible()
      await expect(privateRow).toContainText('0 / 2 tasks')
    } finally {
      await cleanupGoalAgents(request, goalId)
    }
  })

  test('shared goal: default minion, members and goals list', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await signInWithApiKey(page)
    const minion = await defaultMinion(request)
    const email = `e2e-goal-member-${Date.now()}@example.com`
    const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
      headers: authHeaders(),
      data: { email, role: 'member' },
    })
    expect(invited.status(), await invited.text()).toBe(201)
    const invite = (await invited.json()) as { token: string }
    const accepted = await request.post(`${cfg.baseURL}/v1/invites/accept`, {
      data: {
        token: invite.token,
        display_name: 'Goal Member',
        password: 'e2e-goal-member-password',
      },
    })
    expect(accepted.status(), await accepted.text()).toBe(200)
    const acceptedBody = (await accepted.json()) as {
      user: { id: string }
    }
    const memberUserId = acceptedBody.user.id

    try {
      const sidebar = page.getByRole('complementary', { name: 'Sidebar' })
      await page.goto(`${cfg.baseURL}/p/default/goals`)
      await sidebar.getByRole('link', { name: 'New goal' }).click()
      await expect(page).toHaveURL(/\/p\/default\/goals\/new$/)

      await page.getByLabel('Goal name').fill('Shared release goal')
      await page.getByRole('button', { name: 'Continue' }).click()
      await page.getByRole('radio', { name: /Shared/ }).click()
      await expect(page.getByRole('radio', { name: /Shared/ })).toHaveAttribute(
        'aria-checked',
        'true',
      )
      await page.getByRole('button', { name: 'Continue' }).click()
      await expect(
        page.getByRole('heading', { name: 'Where should agents run?' }),
      ).toBeVisible()
      await expect(page.getByLabel('Minion')).toHaveValue(minion.id)
      await saveGoalShots(page, 'setup-3-where-shared')
      await page.getByRole('button', { name: 'Create goal' }).click()
      await expect(page).toHaveURL(/\/p\/default\/goals\/goal_/)

      const goalId = page.url().split('/').pop() ?? ''
      expect(goalId).toBeTruthy()
      const strip = page.locator('header[aria-label="Goal status"]')
      await expect(
        page.getByRole('heading', {
          name: 'Shared release goal',
          exact: true,
        }),
      ).toBeVisible()
      await expect(strip).toContainText(`Shared as ${minion.name}`)

      await page.getByRole('tab', { name: 'Settings' }).click()
      await expect(
        page.getByRole('heading', { name: 'Members', exact: true }),
      ).toBeVisible()
      const creatorRow = page
        .locator('main ul li')
        .filter({ hasText: cfg.email })
        .first()
      await expect(creatorRow).toContainText('Creator')
      await expect(creatorRow.getByRole('button', { name: /Remove/ })).toHaveCount(
        0,
      )

      const addSelect = page.getByLabel('Add member')
      await expect(
        addSelect.locator('option').filter({ hasText: email }),
      ).toHaveCount(1)
      await addSelect.selectOption({ label: `Goal Member · ${email}` })
      await page.getByRole('button', { name: 'Add member' }).click()
      await expect(page.getByText(email, { exact: true })).toBeVisible()
      const removeButton = page.getByRole('button', {
        name: 'Remove Goal Member',
      })
      await expect(removeButton).toBeVisible()
      await page.evaluate(() => {
        document
          .querySelectorAll('main .overflow-y-auto')
          .forEach((element) => {
            element.scrollTop = 0
          })
      })
      await saveGoalShots(page, 'goal-settings-shared')
      await removeButton.click()
      await expect(page.getByText(email, { exact: true })).toHaveCount(0)

      await page.goto(`${cfg.baseURL}/p/default/goals`)
      await expect(
        page.getByRole('heading', { name: 'Goals', exact: true }),
      ).toBeVisible()
      const sharedRow = page
        .getByRole('main')
        .getByRole('link', { name: /Shared release goal/ })
      await expect(sharedRow).toBeVisible()
      await expect(sharedRow).toContainText(`Shared as ${minion.name}`)
      await expect(sharedRow).toContainText('0 / 0 tasks')
      await expect(sharedRow).toContainText('$0.00')
      await saveGoalShots(page, 'goals-list')
    } finally {
      const membersResponse = await request.get(`${cfg.baseURL}/v1/members`, {
        headers: authHeaders(),
      })
      if (membersResponse.ok()) {
        const body = (await membersResponse.json()) as {
          members: Array<{ user: string; email: string }>
        }
        const member = body.members.find((entry) => entry.email === email)
        if (member) {
          await request.delete(
            `${cfg.baseURL}/v1/members/${member.user || memberUserId}`,
            { headers: authHeaders() },
          )
        }
      }
    }
  })

  test('goal thread: orchestrator, board tools, second person, agent chat, settings and stop', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await waitForSetupNode(request)
    await ensureProvider(request)
    await signInWithApiKey(page)
    const minion = await defaultMinion(request)
    const email = `e2e-thread-member-${Date.now()}@example.com`
    const password = 'e2e-thread-member-password'
    const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
      headers: authHeaders(),
      data: { email, role: 'member' },
    })
    expect(invited.status(), await invited.text()).toBe(201)
    const invite = (await invited.json()) as { token: string }
    const accepted = await request.post(`${cfg.baseURL}/v1/invites/accept`, {
      data: {
        token: invite.token,
        display_name: 'Thread Member',
        password,
      },
    })
    expect(accepted.status(), await accepted.text()).toBe(200)
    const acceptedBody = (await accepted.json()) as {
      user: { id: string }
    }
    const memberUserId = acceptedBody.user.id
    const loggedIn = await request.post(`${cfg.baseURL}/v1/auth/login`, {
      data: { email, password },
    })
    expect(loggedIn.status(), await loggedIn.text()).toBe(200)
    const memberToken = ((await loggedIn.json()) as { token: string }).token

    let goalId = ''
    try {
      const sidebar = page.getByRole('complementary', { name: 'Sidebar' })
      await page.goto(`${cfg.baseURL}/p/default/goals`)
      await sidebar.getByRole('link', { name: 'New goal' }).click()
      await page.getByLabel('Goal name').fill('Thread billing goal')
      await page.getByRole('button', { name: 'Continue' }).click()
      await page.getByRole('radio', { name: /Shared/ }).click()
      await page.getByRole('button', { name: 'Continue' }).click()
      await expect(page.getByLabel('Minion')).toHaveValue(minion.id)
      await page.getByRole('button', { name: 'Create goal' }).click()
      await expect(page).toHaveURL(/\/p\/default\/goals\/goal_/)
      goalId = page.url().split('/').pop()?.split('?')[0] ?? ''
      expect(goalId).toBeTruthy()
      const strip = page.locator('header[aria-label="Goal status"]')
      await expect(strip).toContainText('Orchestrator not started')
      await expect(
        page.getByRole('heading', { name: 'What should this goal reach?' }),
      ).toBeVisible()
      await saveThreadShots(page, 'thread-empty')

      await page.getByRole('tab', { name: 'Settings' }).click()
      const modelPicker = page.getByRole('button', { name: 'Orchestrator model' })
      await expect(modelPicker).toContainText('default')
      await modelPicker.click()
      await page.getByRole('option', { name: cfg.model, exact: true }).click()
      await page.getByRole('button', { name: 'Save model' }).click()
      await expect(
        page.getByRole('status').filter({ hasText: 'Saved.' }).first(),
      ).toBeVisible()
      await expect
        .poll(async () => {
          const response = await request.get(
            `${cfg.baseURL}/v1/goals/${goalId}`,
            { headers: authHeaders() },
          )
          const body = (await response.json()) as {
            orchestrator_model: string | null
          }
          return body.orchestrator_model
        })
        .toBe(cfg.model)
      await saveThreadShots(page, 'settings', [1280])
      await page.getByRole('tab', { name: 'Tasks' }).click()

      const composer = page.getByLabel('Message the orchestrator')
      await composer.fill('plan-goal: ship billing on v2')
      await composer.press('Enter')
      await expect(
        page.getByRole('region', { name: 'Goal chat' }).getByText(/Hello from the fake provider|I created T-1/).first(),
      ).toBeVisible({ timeout: 60_000 })
      await expect(
        page.getByRole('region', { name: 'Goal chat' }).getByText(
          /I created T-1 "Add retry to uploader" and started an agent on it\./,
        ),
      ).toBeVisible({ timeout: 60_000 })
      await expect(
        page.getByRole('region', { name: 'Goal chat' }).getByText(
          /Created T-1 "Add retry to uploader"/,
        ),
      ).toBeVisible()
      await expect(
        page.getByRole('region', { name: 'Goal chat' }).getByText(
          /Started agent/,
        ),
      ).toBeVisible()
      await expect(page.locator('li[data-task-number="1"]')).toContainText(
        'Add retry to uploader',
      )
      await expect
        .poll(async () => {
          const response = await request.get(
            `${cfg.baseURL}/v1/goals/${goalId}/tasks`,
            { headers: authHeaders() },
          )
          const body = (await response.json()) as {
            tasks: Array<{ number: number; status: string }>
          }
          return body.tasks.find((task) => task.number === 1)?.status
        })
        .toBe('in_review')
      const completedTaskRow = page.locator('li[data-task-number="1"]')
      await expect(completedTaskRow).toContainText('in review')
      await completedTaskRow
        .getByRole('button', { name: 'Edit', exact: true })
        .click()
      await expect(completedTaskRow).toContainText(
        'Added retry with backoff to the uploader.',
      )
      await completedTaskRow
        .getByRole('button', { name: 'Close', exact: true })
        .click()
      await saveThreadShots(page, 'thread-board-tools')

      const added = await request.post(
        `${cfg.baseURL}/v1/goals/${goalId}/members`,
        {
          headers: authHeaders(),
          data: { user: memberUserId },
        },
      )
      expect(added.status(), await added.text()).toBe(201)
      const memberMessage = await request.post(
        `${cfg.baseURL}/v1/goals/${goalId}/messages`,
        {
          headers: { Authorization: `Bearer ${memberToken}` },
          data: { text: 'please also cover the EU invoices' },
        },
      )
      expect(memberMessage.status(), await memberMessage.text()).toBe(201)
      const goalChat = page.getByRole('region', { name: 'Goal chat' })
      await expect
        .poll(async () => {
          const response = await request.get(
            `${cfg.baseURL}/v1/goals/${goalId}/thread`,
            { headers: authHeaders() },
          )
          const body = (await response.json()) as {
            pending_messages: unknown[]
          }
          return body.pending_messages.length
        })
        .toBe(0)
      await expect(goalChat.getByText('Thread Member', { exact: true })).toBeVisible({
        timeout: 60_000,
      })
      await expect(
        goalChat.getByText('please also cover the EU invoices'),
      ).toBeVisible({ timeout: 60_000 })
      await expect(goalChat.getByText('waiting', { exact: true })).toHaveCount(0)
      await saveThreadShots(page, 'thread-messages')

      await page.getByRole('tab', { name: 'Tasks' }).click()
      await expect(page.locator('li[data-task-number="1"]')).toContainText(
        'Add retry to uploader',
      )
      await page.getByRole('tab', { name: 'Agents' }).click()
      const agentButton = page
        .getByRole('main')
        .getByRole('button', { name: /Add retry to uploader/ })
        .first()
      await expect(agentButton).toBeVisible({ timeout: 30_000 })
      await agentButton.click()
      await expect(page).toHaveURL(/agent=ses_/)
      const agentChat = page.getByRole('region', { name: 'Agent chat' })
      await expect(agentChat).toBeVisible()
      await saveThreadShots(page, 'agent-open')
      await agentChat.getByRole('button', { name: 'Back to thread' }).click()
      await expect(page).not.toHaveURL(/agent=/)
      await expect(
        page.getByRole('region', { name: 'Goal chat' }).getByText(
          'Thread Member',
        ),
      ).toBeVisible()

      await composer.fill('reply: working on the invoices')
      await composer.press('Enter')
      await expect(
        page.getByRole('region', { name: 'Goal chat' }).getByText(
          'working on the invoices',
          { exact: true },
        ),
      ).toBeVisible({ timeout: 60_000 })
      await expect
        .poll(async () => {
          const response = await request.get(
            `${cfg.baseURL}/v1/goals/${goalId}/thread`,
            { headers: authHeaders() },
          )
          const body = (await response.json()) as {
            pending_messages: unknown[]
          }
          return body.pending_messages.length
        })
        .toBe(0)

      await composer.fill('slow-response keep thinking')
      await composer.press('Enter')
      await expect(strip).toContainText('Orchestrator working', {
        timeout: 60_000,
      })
      await strip.getByRole('button', { name: 'Stop' }).click()
      await expect(strip).toContainText('Orchestrator idle', {
        timeout: 60_000,
      })
      const orchestratorStatus = await request.get(
        `${cfg.baseURL}/v1/goals/${goalId}/thread`,
        { headers: authHeaders() },
      )
      expect(orchestratorStatus.status(), await orchestratorStatus.text()).toBe(
        200,
      )
      const threadBody = (await orchestratorStatus.json()) as {
        sessions: Array<{ id: string; status: string }>
      }
      expect(threadBody.sessions.length).toBe(1)
      expect(threadBody.sessions[0]?.status).toBe('idle')

      await page.setViewportSize({ width: 380, height: 800 })
      await expectNoHorizontalScroll(page)
      await strip.getByRole('button', { name: 'Goal panel' }).click()
      await expect(
        page.getByRole('dialog', { name: 'Goal panel' }),
      ).toBeVisible()
      await saveThreadShots(page, 'phone', [380])
      await page
        .getByRole('dialog', { name: 'Goal panel' })
        .getByRole('button', { name: 'Close' })
        .click()
      await expect(
        page.getByRole('heading', { name: 'What should this goal reach?' }),
      ).toHaveCount(0)
      await expect(
        page.getByLabel('Message the orchestrator'),
      ).toBeVisible()
      await expectNoHorizontalScroll(page)
      await page.setViewportSize({ width: 1280, height: 900 })
    } finally {
      if (goalId) {
        await cleanupGoalAgents(request, goalId)
      }
      const membersResponse = await request.get(`${cfg.baseURL}/v1/members`, {
        headers: authHeaders(),
      })
      if (membersResponse.ok()) {
        const body = (await membersResponse.json()) as {
          members: Array<{ user: string; email: string }>
        }
        const member = body.members.find((entry) => entry.email === email)
        if (member) {
          await request.delete(
            `${cfg.baseURL}/v1/members/${member.user || memberUserId}`,
            { headers: authHeaders() },
          )
        }
      }
    }
  })


  test('goal files: upload, folders, move by link, preview, download, delete and quota refusal', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await signInWithApiKey(page)
    const created = await request.post(
      `${cfg.baseURL}/v1/projects/default/goals`,
      {
        headers: authHeaders(),
        data: { name: 'Files goal', visibility: 'private' },
      },
    )
    expect(created.status(), await created.text()).toBe(201)
    const goalId = ((await created.json()) as { id: string }).id

    await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
    await expect(
      page.getByRole('heading', { name: 'Files goal', exact: true }),
    ).toBeVisible()
    await page.getByRole('tab', { name: 'Files', exact: true }).click()
    await expect(
      page.getByText('This folder is empty. Upload files or drag them here.'),
    ).toBeVisible()
    await expect(
      page.getByText(/Files here are shared by every agent on the goal at/),
    ).toBeVisible()
    await saveFileShots(page, 'empty', [1280])

    const uploadInput = page.getByLabel('Upload files')
    await uploadInput.setInputFiles([
      {
        name: 'notes.txt',
        mimeType: 'text/plain',
        buffer: Buffer.from('alpha\nbeta\n'),
      },
      {
        name: 'data.json',
        mimeType: 'application/json',
        buffer: Buffer.from('{"ok":true}\n'),
      },
    ])
    await expect(page.locator('[data-file-path="/notes.txt"]')).toBeVisible()
    await expect(page.locator('[data-file-path="/data.json"]')).toBeVisible()

    const releaseUploads: Array<() => void> = []
    const uploadRoute = '**/v1/goals/*/files/content*'
    await page.route(uploadRoute, async (route) => {
      if (!route.request().url().includes('progress.txt')) {
        await route.continue()
        return
      }
      await new Promise<void>((resolve) => {
        releaseUploads.push(resolve)
      })
      await route.continue()
    })
    await uploadInput.setInputFiles({
      name: 'progress.txt',
      mimeType: 'text/plain',
      buffer: Buffer.from('progress\n'),
    })
    await expect(
      page.getByText(/Uploading progress\.txt/),
    ).toBeVisible({ timeout: 10_000 })
    await expect.poll(() => releaseUploads.length > 0).toBe(true)
    await saveFileShots(page, 'upload-progress', [1280])
    for (const release of releaseUploads) release()
    await expect(
      page.locator('[data-file-path="/progress.txt"]'),
    ).toBeVisible()
    await page.unroute(uploadRoute)

    await page.getByRole('button', { name: 'New folder' }).click()
    const folderDialog = page.getByRole('dialog', { name: 'New folder' })
    await expect(folderDialog).toBeVisible()
    await folderDialog.getByLabel('Folder name').fill('archive')
    await folderDialog.getByRole('button', { name: 'Create folder' }).click()
    await expect(folderDialog).toHaveCount(0)
    await expect(page.locator('[data-file-path="/archive"]')).toBeVisible()

    const notesRow = page.locator('[data-file-path="/notes.txt"]')
    await notesRow.getByRole('button', { name: 'Rename notes.txt' }).click()
    const renameDialog = page.getByRole('dialog', { name: 'Rename or move' })
    await expect(renameDialog).toBeVisible()
    await renameDialog.getByLabel('New path').fill('/archive/notes.txt')
    await renameDialog.getByRole('button', { name: 'Save' }).click()
    await expect(renameDialog).toHaveCount(0)
    await expect(page.locator('[data-file-path="/notes.txt"]')).toHaveCount(0)
    await expect(page.locator('[data-file-path="/archive"]')).toBeVisible()

    const rootOrder = await page
      .locator('[data-file-path]')
      .evaluateAll((elements) =>
        elements.map((element) => element.getAttribute('data-file-path')),
      )
    expect(rootOrder).toEqual(['/archive', '/data.json', '/progress.txt'])
    await saveFileShots(page, 'listing', [1280])

    await page
      .locator('[data-file-path="/archive"]')
      .getByRole('button', { name: 'archive', exact: true })
      .click()
    await expect(page.locator('[data-file-path="/archive/notes.txt"]')).toBeVisible()
    await page
      .locator('[data-file-path="/archive/notes.txt"]')
      .getByRole('button', { name: 'notes.txt', exact: true })
      .click()
    await expect
      .poll(() => {
        const url = new URL(page.url())
        return {
          dir: url.searchParams.get('dir'),
          file: url.searchParams.get('file'),
        }
      })
      .toEqual({ dir: '/archive', file: '/archive/notes.txt' })
    await expect(page.getByText('alpha', { exact: true })).toBeVisible()
    await expect(page.getByText('beta', { exact: true })).toBeVisible()
    await saveFileShots(page, 'preview', [1280])

    const fileLink = page.url()
    await page.goto(fileLink)
    await expect(
      page.getByRole('heading', { name: 'Files goal', exact: true }),
    ).toBeVisible()
    await expect(page.getByText('alpha', { exact: true })).toBeVisible()
    await expect(
      page.getByRole('button', { name: 'Download' }),
    ).toBeVisible()
    const [download] = await Promise.all([
      page.waitForEvent('download'),
      page.getByRole('button', { name: 'Download' }).click(),
    ])
    const downloadPath = await download.path()
    expect(downloadPath).toBeTruthy()
    const downloaded = await readFile(downloadPath ?? '')
    expect(downloaded.equals(Buffer.from('alpha\nbeta\n'))).toBe(true)
    await page.getByRole('button', { name: 'Close' }).click()
    await expect(page.locator('[data-file-path="/archive/notes.txt"]')).toBeVisible()

    const directoryNav = page.getByRole('navigation', {
      name: 'Current directory',
    })
    await directoryNav.getByRole('button', { name: '/', exact: true }).click()
    await expect(page.locator('[data-file-path="/archive"]')).toBeVisible()
    await page
      .locator('[data-file-path="/archive"]')
      .getByRole('button', { name: 'Delete archive' })
      .click()
    const blockedDelete = page.getByRole('dialog', {
      name: 'Delete directory?',
    })
    await expect(blockedDelete).toBeVisible()
    await blockedDelete.getByRole('button', { name: 'Delete', exact: true }).click()
    await expect(blockedDelete.getByRole('alert')).toContainText(
      'directory is not empty',
    )
    await blockedDelete.getByRole('button', { name: 'Cancel' }).click()
    await expect(blockedDelete).toHaveCount(0)

    await page
      .locator('[data-file-path="/archive"]')
      .getByRole('button', { name: 'archive', exact: true })
      .click()
    await page
      .locator('[data-file-path="/archive/notes.txt"]')
      .getByRole('button', { name: 'Delete notes.txt' })
      .click()
    const deleteFileDialog = page.getByRole('dialog', { name: 'Delete file?' })
    await deleteFileDialog
      .getByRole('button', { name: 'Delete', exact: true })
      .click()
    await expect(deleteFileDialog).toHaveCount(0)
    await expect(
      page.getByText('This folder is empty. Upload files or drag them here.'),
    ).toBeVisible()
    await directoryNav.getByRole('button', { name: '/', exact: true }).click()
    await page
      .locator('[data-file-path="/archive"]')
      .getByRole('button', { name: 'Delete archive' })
      .click()
    const deleteEmptyDialog = page.getByRole('dialog', {
      name: 'Delete directory?',
    })
    await deleteEmptyDialog
      .getByRole('button', { name: 'Delete', exact: true })
      .click()
    await expect(deleteEmptyDialog).toHaveCount(0)
    await expect(page.locator('[data-file-path="/archive"]')).toHaveCount(0)

    const listed = await request.get(
      `${cfg.baseURL}/v1/goals/${goalId}/files?dir=/`,
      { headers: authHeaders() },
    )
    expect(listed.status(), await listed.text()).toBe(200)
    const usage = ((await listed.json()) as {
      usage: { used_entries: number }
    }).usage
    const patched = await request.patch(`${cfg.baseURL}/v1/goals/${goalId}`, {
      headers: authHeaders(),
      data: { quota_entries: usage.used_entries },
    })
    expect(patched.status(), await patched.text()).toBe(200)

    await uploadInput.setInputFiles({
      name: 'blocked.txt',
      mimeType: 'text/plain',
      buffer: Buffer.from('too many entries\n'),
    })
    await expect(page.getByRole('alert')).toContainText('quota exceeded')
    await expect(
      page.getByRole('meter', { name: 'Entries usage' }),
    ).toHaveAttribute('aria-valuemax', String(usage.used_entries))
    await saveFileShots(page, 'refusal', [1280])

    const restored = await request.patch(`${cfg.baseURL}/v1/goals/${goalId}`, {
      headers: authHeaders(),
      data: { quota_entries: 50_000 },
    })
    expect(restored.status(), await restored.text()).toBe(200)

    await page.setViewportSize({ width: 380, height: 800 })
    await expectNoHorizontalScroll(page)
    await page
      .locator('header[aria-label="Goal status"]')
      .getByRole('button', { name: 'Goal panel' })
      .click()
    const panelDialog = page.getByRole('dialog', { name: 'Goal panel' })
    await expect(panelDialog).toBeVisible()
    await expect(
      panelDialog.locator('[data-file-path="/data.json"]'),
    ).toBeVisible()
    await saveFileShots(page, 'phone', [380])
    await panelDialog
      .locator('[data-file-path="/data.json"]')
      .getByRole('button', { name: 'data.json', exact: true })
      .click()
    await expect(
      panelDialog.getByText('{"ok":true}', { exact: true }),
    ).toBeVisible()
    await expect(panelDialog.getByRole('button', { name: 'Back' })).toBeVisible()
    await saveFileShots(page, 'phone-preview', [380])
    await panelDialog.getByRole('button', { name: 'Back' }).click()
    await expect(
      panelDialog.locator('[data-file-path="/data.json"]'),
    ).toBeVisible()
    await panelDialog.getByRole('button', { name: 'Close' }).click()
    await expect(panelDialog).toHaveCount(0)
  })

  test('goal files: agent-authored file and read-only viewer', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await waitForSetupNode(request)
    await ensureProvider(request)
    await signInWithApiKey(page)
    const minion = await defaultMinion(request)
    const email = `e2e-files-viewer-${Date.now()}@example.com`
    const password = 'e2e-files-viewer-password'
    let goalId = ''
    let memberUserId = ''
    try {
      const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
        headers: authHeaders(),
        data: { email, role: 'viewer' },
      })
      expect(invited.status(), await invited.text()).toBe(201)
      const invite = (await invited.json()) as { token: string }
      const accepted = await request.post(`${cfg.baseURL}/v1/invites/accept`, {
        data: {
          token: invite.token,
          display_name: 'Files Viewer',
          password,
        },
      })
      expect(accepted.status(), await accepted.text()).toBe(200)
      memberUserId = (
        (await accepted.json()) as { user: { id: string } }
      ).user.id
      const loggedIn = await request.post(`${cfg.baseURL}/v1/auth/login`, {
        data: { email, password },
      })
      expect(loggedIn.status(), await loggedIn.text()).toBe(200)
      const viewerToken = ((await loggedIn.json()) as { token: string }).token

      const created = await request.post(
        `${cfg.baseURL}/v1/projects/default/goals`,
        {
          headers: authHeaders(),
          data: {
            name: 'Shared files goal',
            visibility: 'shared',
            minion: minion.id,
          },
        },
      )
      expect(created.status(), await created.text()).toBe(201)
      goalId = ((await created.json()) as { id: string }).id
      const task = await request.post(
        `${cfg.baseURL}/v1/goals/${goalId}/tasks`,
        {
          headers: authHeaders(),
          data: { title: 'Write agent note' },
        },
      )
      expect(task.status(), await task.text()).toBe(201)
      const started = await request.post(
        `${cfg.baseURL}/v1/goals/${goalId}/agents`,
        {
          headers: authHeaders(),
          data: {
            task: 1,
            prompt: "run-shell: printf 'from agent\\n' > /goal/agent-note.txt",
            title: 'Note agent',
            placement: 'shared',
            model: cfg.model,
          },
        },
      )
      expect(started.status(), await started.text()).toBe(201)
      await expect
        .poll(
          async () => {
            const response = await request.get(
              `${cfg.baseURL}/v1/goals/${goalId}/files?dir=/`,
              { headers: authHeaders() },
            )
            if (!response.ok()) return null
            const body = (await response.json()) as {
              entries: Array<{
                path: string
                modified_by: {
                  kind: string
                  task_number?: number
                } | null
              }>
            }
            const entry = body.entries.find(
              (item) => item.path === '/agent-note.txt',
            )
            if (!entry) return null
            return {
              kind: entry.modified_by?.kind ?? null,
              task_number: entry.modified_by?.task_number ?? null,
            }
          },
          { timeout: 90_000 },
        )
        .toEqual({ kind: 'agent', task_number: 1 })

      await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}?dir=/`)
      await expect(
        page.getByRole('heading', {
          name: 'Shared files goal',
          exact: true,
        }),
      ).toBeVisible()
      const agentRow = page.locator('[data-file-path="/agent-note.txt"]')
      await expect(agentRow).toBeVisible({ timeout: 30_000 })
      await expect(agentRow).toContainText('Note agent')
      await expect(agentRow).toContainText('T-1')
      await agentRow.getByRole('button', { name: /Note agent/ }).click()
      await expect(page).toHaveURL(/agent=ses_/)
      await expect(
        page.getByRole('region', { name: 'Agent chat' }),
      ).toBeVisible()

      await page.evaluate(() => window.localStorage.clear())
      await page.goto(cfg.baseURL)
      await page
        .getByRole('button', { name: 'Use an API key instead' })
        .click()
      await page.getByLabel('API key').fill(viewerToken)
      await page.getByRole('button', { name: 'Sign in' }).click()
      await expect(page).toHaveURL(/\/p\/default$/)
      await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}?dir=/`)
      await expect(
        page.getByRole('heading', {
          name: 'Shared files goal',
          exact: true,
        }),
      ).toBeVisible()
      const viewerRow = page.locator('[data-file-path="/agent-note.txt"]')
      await expect(viewerRow).toBeVisible()
      await expect(
        page.getByRole('button', { name: 'Upload' }),
      ).toHaveCount(0)
      await expect(
        page.getByRole('button', { name: 'New folder' }),
      ).toHaveCount(0)
      await expect(
        page.getByRole('button', { name: /^Rename / }),
      ).toHaveCount(0)
      await expect(
        page.getByRole('button', { name: /^Delete / }),
      ).toHaveCount(0)
      await viewerRow
        .getByRole('button', { name: 'agent-note.txt', exact: true })
        .click()
      await expect(page.getByText('from agent', { exact: true })).toBeVisible()
      await expect(
        page.getByRole('button', { name: 'Download' }),
      ).toBeVisible()
    } finally {
      if (goalId) {
        await cleanupGoalAgents(request, goalId)
      }
      const membersResponse = await request.get(`${cfg.baseURL}/v1/members`, {
        headers: authHeaders(),
      })
      if (membersResponse.ok()) {
        const body = (await membersResponse.json()) as {
          members: Array<{ user: string; email: string }>
        }
        const member = body.members.find((entry) => entry.email === email)
        if (member || memberUserId) {
          await request.delete(
            `${cfg.baseURL}/v1/members/${member?.user || memberUserId}`,
            { headers: authHeaders() },
          )
        }
      }
    }
  })

  test('goal schedules: create, run, pause, resume, edit, delete and viewer read-only', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await waitForSetupNode(request)
    await ensureProvider(request)
    await signInWithApiKey(page)
    const minion = await defaultMinion(request)
    const email = `e2e-schedule-viewer-${Date.now()}@example.com`
    const password = 'e2e-schedule-viewer-password'
    let goalId = ''
    let viewerUserId = ''
    try {
      const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
        headers: authHeaders(),
        data: { email, role: 'viewer' },
      })
      expect(invited.status(), await invited.text()).toBe(201)
      const invite = (await invited.json()) as { token: string }
      const accepted = await request.post(`${cfg.baseURL}/v1/invites/accept`, {
        data: {
          token: invite.token,
          display_name: 'Schedule Viewer',
          password,
        },
      })
      expect(accepted.status(), await accepted.text()).toBe(200)
      viewerUserId = ((await accepted.json()) as { user: { id: string } }).user.id
      const loggedIn = await request.post(`${cfg.baseURL}/v1/auth/login`, {
        data: { email, password },
      })
      expect(loggedIn.status(), await loggedIn.text()).toBe(200)
      const viewerToken = ((await loggedIn.json()) as { token: string }).token

      const created = await request.post(
        `${cfg.baseURL}/v1/projects/default/goals`,
        {
          headers: authHeaders(),
          data: {
            name: 'Scheduled release goal',
            visibility: 'shared',
            minion: minion.id,
            orchestrator_model: cfg.model,
          },
        },
      )
      expect(created.status(), await created.text()).toBe(201)
      goalId = ((await created.json()) as { id: string }).id

      await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
      await expect(
        page.getByRole('heading', {
          name: 'Scheduled release goal',
          exact: true,
        }),
      ).toBeVisible()
      await page.getByRole('tab', { name: 'Schedules' }).click()
      await expect(
        page.getByText(
          "A schedule wakes this goal's orchestrator with a saved prompt at the times you choose.",
        ),
      ).toBeVisible()
      await expect(
        page.getByText('You can also ask the orchestrator in the chat.'),
      ).toBeVisible()
      await page.getByRole('button', { name: 'New schedule' }).click()
      await expect(
        page.getByText('Times are evaluated in UTC with no daylight saving time.'),
      ).toBeVisible()
      await expect(
        page.getByText('At least 5 minutes apart · up to 10 schedules per goal.'),
      ).toBeVisible()
      await page.getByLabel('Title', { exact: true }).fill('Hourly check')
      await page.getByLabel('Schedule', { exact: true }).selectOption('custom')
      await page.getByLabel('Cron expression').fill('*/1 * * * *')
      await page.getByLabel('Prompt', { exact: true }).fill('Check the CI board')
      await page.getByRole('button', { name: 'Create schedule' }).click()
      await expect(page.getByRole('alert')).toContainText(
        'at least 5 minutes apart',
      )
      await page.getByLabel('Schedule', { exact: true }).selectOption('hourly')
      await page.getByRole('button', { name: 'Create schedule' }).click()
      const row = page
        .locator('li[data-schedule-id]')
        .filter({ hasText: 'Hourly check' })
      await expect(row).toBeVisible()
      await expect(row).toContainText('Every hour · 0 * * * *')
      await expect(row).toContainText('Next run')
      await expect(row).toContainText('Never run')
      await expect(row).toContainText('by you')
      await expect(
        page.locator('header[aria-label="Goal status"]'),
      ).toContainText('Next run')
      await saveGoalShots(page, 'goal-schedules')

      await row.getByRole('button', { name: 'Run now' }).click()
      await expect(row).toContainText('Sent to the orchestrator', {
        timeout: 60_000,
      })
      const goalChat = page.getByRole('region', { name: 'Goal chat' })
      await expect(
        goalChat.getByText('Scheduled · Hourly check').first(),
      ).toBeVisible({ timeout: 60_000 })
      await expect(
        goalChat.getByText('Check the CI board').first(),
      ).toBeVisible({ timeout: 60_000 })

      const toggle = row.getByRole('switch')
      await expect(toggle).toHaveAttribute('aria-checked', 'true')
      await toggle.click()
      await expect(toggle).toHaveAttribute('aria-checked', 'false')
      await expect(row).toContainText('Paused')
      await expect(row).not.toContainText('Next run')
      await toggle.click()
      await expect(toggle).toHaveAttribute('aria-checked', 'true')
      await expect(row).toContainText('Next run')

      await row.getByRole('button', { name: 'Edit', exact: true }).click()
      await row.getByLabel('Title', { exact: true }).fill('Hourly audit')
      await row
        .getByLabel('Prompt', { exact: true })
        .fill('Check the CI board again')
      await row.getByRole('button', { name: 'Save schedule' }).click()
      const editedRow = page
        .locator('li[data-schedule-id]')
        .filter({ hasText: 'Hourly audit' })
      await expect(editedRow).toBeVisible()
      await editedRow
        .getByRole('button', { name: 'Hourly audit', exact: true })
        .click()
      await expect(editedRow).toContainText('Check the CI board again')
      await expect(editedRow).toContainText('Manual')
      await expect(editedRow).toContainText('Sent to the orchestrator')
      await saveGoalShots(page, 'goal-schedules-detail')

      await page.setViewportSize({ width: 380, height: 800 })
      await expectNoHorizontalScroll(page)
      await page
        .locator('header[aria-label="Goal status"]')
        .getByRole('button', { name: 'Goal panel' })
        .click()
      const panelDialog = page.getByRole('dialog', { name: 'Goal panel' })
      await expect(panelDialog).toBeVisible()
      await expect(
        panelDialog.locator('li[data-schedule-id]'),
      ).toBeVisible()
      await panelDialog.getByRole('button', { name: 'New schedule' }).click()
      await expect(panelDialog.getByLabel('Title', { exact: true })).toBeVisible()
      await expectNoHorizontalScroll(page)
      await panelDialog.getByRole('button', { name: 'Cancel' }).click()
      await panelDialog.getByRole('button', { name: 'Close' }).click()
      await expect(panelDialog).toHaveCount(0)
      await page.setViewportSize({ width: 1280, height: 900 })

      await page.evaluate(() => window.localStorage.clear())
      await page.goto(cfg.baseURL)
      await page.getByRole('button', { name: 'Use an API key instead' }).click()
      await page.getByLabel('API key').fill(viewerToken)
      await page.getByRole('button', { name: 'Sign in' }).click()
      await expect(page).toHaveURL(/\/p\/default$/)
      await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
      await expect(
        page.getByRole('heading', {
          name: 'Scheduled release goal',
          exact: true,
        }),
      ).toBeVisible()
      await page.getByRole('tab', { name: 'Schedules' }).click()
      const viewerRow = page
        .locator('li[data-schedule-id]')
        .filter({ hasText: 'Hourly audit' })
      await expect(viewerRow).toBeVisible()
      await expect(viewerRow.getByRole('switch')).toHaveCount(0)
      await expect(
        page.getByRole('button', { name: 'New schedule' }),
      ).toHaveCount(0)
      await expect(
        viewerRow.getByRole('button', { name: 'Run now' }),
      ).toHaveCount(0)
      await expect(
        viewerRow.getByRole('button', { name: 'Edit', exact: true }),
      ).toHaveCount(0)
      await expect(
        viewerRow.getByRole('button', { name: 'Delete', exact: true }),
      ).toHaveCount(0)
      await viewerRow
        .getByRole('button', { name: 'Hourly audit', exact: true })
        .click()
      await expect(viewerRow).toContainText('Check the CI board again')

      await page.evaluate(() => window.localStorage.clear())
      await page.goto(cfg.baseURL)
      await page.getByRole('button', { name: 'Use an API key instead' }).click()
      await page.getByLabel('API key').fill(cfg.apiKey)
      await page.getByRole('button', { name: 'Sign in' }).click()
      await expect(page).toHaveURL(/\/p\/default$/)
      await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
      await expect(
        page.getByRole('heading', {
          name: 'Scheduled release goal',
          exact: true,
        }),
      ).toBeVisible()
      await page.getByRole('tab', { name: 'Schedules' }).click()
      const deleteRow = page
        .locator('li[data-schedule-id]')
        .filter({ hasText: 'Hourly audit' })
      await expect(deleteRow).toBeVisible()
      await deleteRow
        .getByRole('button', { name: 'Delete', exact: true })
        .click()
      const deleteDialog = page.getByRole('dialog', { name: 'Delete schedule?' })
      await expect(deleteDialog).toBeVisible()
      await deleteDialog
        .getByRole('button', { name: 'Delete', exact: true })
        .click()
      await expect(deleteDialog).toHaveCount(0)
      await expect(page.locator('li[data-schedule-id]')).toHaveCount(0)
      await expect(
        page.getByRole('button', { name: 'New schedule' }),
      ).toBeVisible()
    } finally {
      if (goalId) {
        await cleanupGoalAgents(request, goalId)
      }
      const membersResponse = await request.get(`${cfg.baseURL}/v1/members`, {
        headers: authHeaders(),
      })
      if (membersResponse.ok()) {
        const body = (await membersResponse.json()) as {
          members: Array<{ user: string; email: string }>
        }
        const member = body.members.find((entry) => entry.email === email)
        if (member || viewerUserId) {
          await request.delete(
            `${cfg.baseURL}/v1/members/${member?.user || viewerUserId}`,
            { headers: authHeaders() },
          )
        }
      }
    }
  })

  test('goal schedules: webhook URL dialog, rotation, URL run and Both choice', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await waitForSetupNode(request)
    await ensureProvider(request)
    await signInWithApiKey(page)
    const minion = await defaultMinion(request)
    let goalId = ''
    try {
      const created = await request.post(
        `${cfg.baseURL}/v1/projects/default/goals`,
        {
          headers: authHeaders(),
          data: {
            name: 'Webhook release goal',
            visibility: 'shared',
            minion: minion.id,
            orchestrator_model: cfg.model,
          },
        },
      )
      expect(created.status(), await created.text()).toBe(201)
      goalId = ((await created.json()) as { id: string }).id

      await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
      await expect(
        page.getByRole('heading', {
          name: 'Webhook release goal',
          exact: true,
        }),
      ).toBeVisible()
      await page.getByRole('tab', { name: 'Schedules' }).click()
      await page.getByRole('button', { name: 'New schedule' }).click()
      await page.getByLabel('Title', { exact: true }).fill('Deploy hook')
      await page.getByLabel('On a schedule', { exact: true }).uncheck()
      await page
        .getByLabel('When a URL is called', { exact: true })
        .check()
      await expect(
        page.getByLabel('Schedule', { exact: true }),
      ).toHaveCount(0)
      await expect(
        page.getByText(
          'This instance is not reachable from the internet, so only systems on the same network can call the URL.',
        ),
      ).toBeVisible()
      await page.getByLabel('Prompt', { exact: true }).fill('Deploy the site')
      await page.getByRole('button', { name: 'Create schedule' }).click()

      const urlDialog = page.getByRole('dialog', { name: 'Schedule URL' })
      await expect(urlDialog).toBeVisible()
      const oldUrl = await urlDialog.getByLabel('URL', { exact: true }).inputValue()
      expect(oldUrl.startsWith(`${cfg.baseURL}/v1/hooks/`)).toBe(true)
      await expect(
        urlDialog.getByText(
          `curl -X POST -d '{"text":"hello"}' ${oldUrl}`,
        ),
      ).toBeVisible()
      await expect(
        urlDialog.getByText(
          'This URL is shown once. Anyone who has it can trigger this schedule. If you lose it, generate a new one.',
        ),
      ).toBeVisible()
      await expect(urlDialog.getByRole('button', { name: 'Cancel' })).toHaveCount(0)
      await expect(urlDialog.getByRole('button', { name: 'Close' })).toHaveCount(0)
      await urlDialog.getByRole('button', { name: 'Done' }).click()
      await expect(urlDialog).toHaveCount(0)

      const stored = await page.evaluate(() => JSON.stringify(window.localStorage))
      expect(stored).not.toContain('/v1/hooks/')

      const hookRow = page
        .locator('li[data-schedule-id]')
        .filter({ hasText: 'Deploy hook' })
      await expect(hookRow).toBeVisible()
      await expect(hookRow).toContainText('When its URL is called')
      await expect(hookRow.getByText('URL', { exact: true })).toBeVisible()

      await hookRow.getByRole('button', { name: 'New URL' }).click()
      const rotateConfirm = page.getByRole('dialog', {
        name: 'Generate a new URL?',
      })
      await expect(rotateConfirm).toBeVisible()
      await expect(rotateConfirm).toContainText('The current URL stops working')
      await rotateConfirm.getByRole('button', { name: 'New URL' }).click()
      const newUrlDialog = page.getByRole('dialog', { name: 'Schedule URL' })
      await expect(newUrlDialog).toBeVisible()
      const newUrl = await newUrlDialog
        .getByLabel('URL', { exact: true })
        .inputValue()
      expect(newUrl).not.toBe(oldUrl)
      await newUrlDialog.getByRole('button', { name: 'Done' }).click()
      await expect(newUrlDialog).toHaveCount(0)

      const oldResponse = await request.post(oldUrl, {
        data: { text: 'hello' },
      })
      expect(oldResponse.status(), await oldResponse.text()).toBe(404)
      const newResponse = await request.post(newUrl, {
        data: { text: 'hello' },
      })
      expect(newResponse.status(), await newResponse.text()).toBe(202)

      await page.reload()
      await expect(
        page.getByRole('heading', {
          name: 'Webhook release goal',
          exact: true,
        }),
      ).toBeVisible()
      await page.getByRole('tab', { name: 'Schedules' }).click()
      const refreshedRow = page
        .locator('li[data-schedule-id]')
        .filter({ hasText: 'Deploy hook' })
      await expect(refreshedRow).toBeVisible()
      await refreshedRow
        .getByRole('button', { name: 'Deploy hook', exact: true })
        .click()
      const urlRun = refreshedRow
        .locator('ul li')
        .filter({ hasText: 'Sent to the orchestrator' })
        .first()
      await expect(urlRun).toBeVisible({ timeout: 60_000 })
      await expect(urlRun).toContainText('URL')

      await page.getByRole('button', { name: 'New schedule' }).click()
      await page.getByLabel('Title', { exact: true }).fill('Cron and URL')
      await page.getByLabel('Prompt', { exact: true }).fill('Nightly check')
      await page.getByRole('button', { name: 'Create schedule' }).click()
      await expect(page.getByRole('dialog', { name: 'Schedule URL' })).toHaveCount(0)
      const cronRow = page
        .locator('li[data-schedule-id]')
        .filter({ hasText: 'Cron and URL' })
      await expect(cronRow).toBeVisible()
      await expect(
        cronRow.getByRole('button', { name: 'New URL' }),
      ).toHaveCount(0)

      await cronRow.getByRole('button', { name: 'Edit', exact: true }).click()
      await cronRow
        .getByLabel('When a URL is called', { exact: true })
        .check()
      await expect(cronRow.getByLabel('Schedule', { exact: true })).toBeVisible()
      await cronRow.getByRole('button', { name: 'Save schedule' }).click()
      const bothDialog = page.getByRole('dialog', { name: 'Schedule URL' })
      await expect(bothDialog).toBeVisible()
      await bothDialog.getByRole('button', { name: 'Done' }).click()
      await expect(bothDialog).toHaveCount(0)
      await expect(cronRow.getByText('URL', { exact: true })).toBeVisible()
      await expect(
        cronRow.getByRole('button', { name: 'New URL' }),
      ).toBeVisible()

      await cronRow.getByRole('button', { name: 'Edit', exact: true }).click()
      await expect(
        cronRow.getByLabel('On a schedule', { exact: true }),
      ).toBeChecked()
      await expect(
        cronRow.getByLabel('When a URL is called', { exact: true }),
      ).toBeChecked()
      await cronRow.getByRole('button', { name: 'Save schedule' }).click()
      await expect(
        cronRow.getByRole('button', { name: 'Save schedule' }),
      ).toHaveCount(0)
      await expect(page.getByRole('dialog', { name: 'Schedule URL' })).toHaveCount(0)
    } finally {
      if (goalId) {
        await cleanupGoalAgents(request, goalId)
      }
    }
  })

  test('goal schedules: GitHub event trigger controls and refusals', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await waitForSetupNode(request)
    await ensureProvider(request)
    await signInWithApiKey(page)
    const minion = await defaultMinion(request)
    const fake = await FakeGithubServer.start()
    fake.configureAdmin()
    fake.addRepository('acme/site', 'main')
    let goalId = ''
    try {
      const existingStatus = await request.get(`${cfg.baseURL}/v1/github`, {
        headers: authHeaders(),
      })
      if (existingStatus.ok()) {
        const status = (await existingStatus.json()) as {
          app: unknown
          installation: unknown
        }
        if (status.installation) {
          await request.delete(`${cfg.baseURL}/v1/github/installation`, {
            headers: authHeaders(),
          })
        }
        if (status.app) {
          await request.delete(`${cfg.baseURL}/v1/github/app`, {
            headers: authHeaders(),
          })
        }
      }

      await page.goto(`${cfg.baseURL}/p/default/settings/github`)
      await expect(
        page.getByRole('heading', { name: 'GitHub', exact: true }),
      ).toBeVisible()
      await page.getByLabel('App name').fill('E2E Factory')
      await page
        .getByLabel('GitHub organisation (optional)')
        .fill('acme-github')
      await page.getByLabel('GitHub Enterprise Server').check()
      await page.getByLabel('Host').fill(fake.baseUrl)
      await page
        .getByLabel('Other GitHub organisations may install it')
        .check()
      await page.getByRole('button', { name: 'Create on GitHub' }).click()
      await expect(
        page.getByRole('heading', { name: 'GitHub App created' }),
      ).toBeVisible()
      await page.goto(`${cfg.baseURL}/p/default/settings/integrations`)
      await page.getByRole('button', { name: 'Install on GitHub' }).click()
      await expect(
        page.getByRole('heading', { name: 'GitHub installation linked' }),
      ).toBeVisible()
      const linked = await request.get(`${cfg.baseURL}/v1/github`, {
        headers: authHeaders(),
      })
      expect(linked.status(), await linked.text()).toBe(200)
      const linkedStatus = (await linked.json()) as { installation: unknown }
      expect(linkedStatus.installation).not.toBeNull()

      const created = await request.post(
        `${cfg.baseURL}/v1/projects/default/goals`,
        {
          headers: authHeaders(),
          data: {
            name: 'GitHub trigger goal',
            visibility: 'shared',
            minion: minion.id,
            orchestrator_model: cfg.model,
          },
        },
      )
      expect(created.status(), await created.text()).toBe(201)
      goalId = ((await created.json()) as { id: string }).id

      await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
      await expect(
        page.getByRole('heading', {
          name: 'GitHub trigger goal',
          exact: true,
        }),
      ).toBeVisible()
      await page.getByRole('tab', { name: 'Schedules' }).click()
      await page.getByRole('button', { name: 'New schedule' }).click()
      await page.getByLabel('Title', { exact: true }).fill('Issue watcher')
      await page
        .getByLabel('Prompt', { exact: true })
        .fill('Triage new issues')
      await page.getByLabel('On a schedule', { exact: true }).uncheck()
      await page
        .getByLabel('When something happens on GitHub', { exact: true })
        .check()
      const repositorySelect = page.getByLabel('Repository', {
        exact: true,
      })
      await expect(repositorySelect).toBeEnabled()
      await expect(
        page.getByText(
          'Checked every two minutes. Only things that happen after you save will run this.',
        ),
      ).toBeVisible()
      await repositorySelect.selectOption({ label: 'acme/site' })
      await page.getByLabel('An issue is opened', { exact: true }).check()
      await page
        .getByLabel('CI fails on the default branch', { exact: true })
        .check()
      await page.getByRole('button', { name: 'Create schedule' }).click()

      const row = page
        .locator('li[data-schedule-id]')
        .filter({ hasText: 'Issue watcher' })
      await expect(row).toBeVisible()
      await expect(row.getByText('GitHub', { exact: true })).toBeVisible()
      await expect(row).toContainText('GitHub only')
      await expect(row).toContainText(
        'GitHub: site · issue opened, CI failed',
      )

      await row.getByRole('button', { name: 'Edit', exact: true }).click()
      await expect(
        row.getByLabel('When something happens on GitHub', {
          exact: true,
        }),
      ).toBeChecked()
      await row
        .getByLabel('CI fails on the default branch', { exact: true })
        .uncheck()
      await row.getByRole('button', { name: 'Save schedule' }).click()
      await expect(row).toContainText('GitHub: site · issue opened')
      await expect(row).not.toContainText(
        'GitHub: site · issue opened, CI failed',
      )

      await row.getByRole('button', { name: 'Edit', exact: true }).click()
      await row.getByLabel('On a schedule', { exact: true }).check()
      await expect(
        row.getByLabel('Schedule', { exact: true }),
      ).toBeVisible()
      await row
        .getByLabel('When something happens on GitHub', { exact: true })
        .uncheck()
      await expect(
        row.getByLabel('Repository', { exact: true }),
      ).toHaveCount(0)
      await row.getByRole('button', { name: 'Save schedule' }).click()
      await expect(row).not.toContainText('GitHub only')
      await expect(row.getByText('GitHub', { exact: true })).toHaveCount(0)
      await expect(row).toContainText('Next run')

      await row.getByRole('button', { name: 'Edit', exact: true }).click()
      await row.getByLabel('On a schedule', { exact: true }).uncheck()
      await expect(
        row.getByText('Choose at least one.', { exact: true }),
      ).toBeVisible()
      await expect(
        row.getByRole('button', { name: 'Save schedule' }),
      ).toBeDisabled()
      await row.getByRole('button', { name: 'Cancel' }).click()

      await page.getByRole('button', { name: 'New schedule' }).click()
      await page.getByLabel('Title', { exact: true }).fill('Covered check')
      await page.getByLabel('Prompt', { exact: true }).fill('Track CI')
      await page.getByLabel('On a schedule', { exact: true }).uncheck()
      await page
        .getByLabel('When something happens on GitHub', { exact: true })
        .check()
      const createRepository = page.getByLabel('Repository', {
        exact: true,
      })
      await expect(createRepository).toBeEnabled()
      await createRepository.selectOption({ label: 'acme/site' })
      await page
        .getByLabel('A pull request is opened', { exact: true })
        .check()
      await page.route(
        `${cfg.baseURL}/v1/goals/${goalId}/schedules`,
        async (route) => {
          if (route.request().method() === 'POST') {
            await route.fulfill({
              status: 409,
              contentType: 'application/json',
              body: JSON.stringify({
                error: {
                  code: 'repository_not_covered',
                  message:
                    'the GitHub installation does not cover this repository',
                },
              }),
            })
            return
          }
          await route.continue()
        },
      )
      await page.getByRole('button', { name: 'Create schedule' }).click()
      await expect(
        page.getByText(
          'The GitHub connection does not cover that repository.',
          { exact: true },
        ),
      ).toBeVisible()
    } finally {
      try {
        if (goalId) {
          await cleanupGoalAgents(request, goalId)
        }
        await request.delete(`${cfg.baseURL}/v1/github/app`, {
          headers: authHeaders(),
        })
      } finally {
        await fake.close()
      }
    }
  })

  test('goal runs: rows and badges, run link and report, task filter and done confirmation', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await waitForSetupNode(request)
    await ensureProvider(request)
    await signInWithApiKey(page)
    const stamp = Date.now()
    let goalId = ''
    try {
      const created = await request.post(
        `${cfg.baseURL}/v1/projects/default/goals`,
        {
          headers: authHeaders(),
          data: {
            name: `Runs goal ${stamp}`,
            visibility: 'private',
            orchestrator_model: cfg.model,
          },
        },
      )
      expect(created.status(), await created.text()).toBe(201)
      goalId = ((await created.json()) as { id: string }).id

      async function addSchedule(title: string, prompt: string): Promise<string> {
        const response = await request.post(
          `${cfg.baseURL}/v1/goals/${goalId}/schedules`,
          {
            headers: authHeaders(),
            data: { title, prompt, webhook: true },
          },
        )
        expect(response.status(), await response.text()).toBe(201)
        return ((await response.json()) as { id: string }).id
      }

      async function runScheduleNow(scheduleId: string): Promise<void> {
        const response = await request.post(
          `${cfg.baseURL}/v1/goals/${goalId}/schedules/${scheduleId}/run`,
          { headers: authHeaders() },
        )
        expect(response.status(), await response.text()).toBe(201)
      }

      async function waitRunStatus(
        number: number,
        status: string,
      ): Promise<void> {
        await expect
          .poll(
            async () => {
              const response = await request.get(
                `${cfg.baseURL}/v1/goals/${goalId}/runs/${number}`,
                { headers: authHeaders() },
              )
              if (!response.ok()) return null
              return ((await response.json()) as { status: string }).status
            },
            { timeout: 60_000 },
          )
          .toBe(status)
      }

      const first = await addSchedule(
        'First run',
        'call-run-finish\nrun-finish-task: Old finished task\nrun-finish-summary: Finished first run',
      )
      await runScheduleNow(first)
      await waitRunStatus(1, 'done')
      const doneTask = await request.patch(
        `${cfg.baseURL}/v1/goals/${goalId}/tasks/1`,
        { headers: authHeaders(), data: { status: 'done' } },
      )
      expect(doneTask.status(), await doneTask.text()).toBe(200)

      const second = await addSchedule(
        'Second run',
        'call-run-finish\nrun-finish-needs\nrun-finish-task: Old unfinished task\nrun-finish-summary: Needs a person',
      )
      await runScheduleNow(second)
      await waitRunStatus(2, 'needs_person')

      const third = await addSchedule(
        'Third run',
        'call-run-finish\nrun-finish-task: Latest run task\nrun-finish-summary: Latest run done',
      )
      await runScheduleNow(third)
      await waitRunStatus(3, 'done')

      const unattached = await request.post(
        `${cfg.baseURL}/v1/goals/${goalId}/tasks`,
        { headers: authHeaders(), data: { title: 'Unattached task' } },
      )
      expect(unattached.status(), await unattached.text()).toBe(201)

      await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
      const strip = page.locator('header[aria-label="Goal status"]')
      await expect(
        page.getByRole('heading', {
          name: `Runs goal ${stamp}`,
          exact: true,
        }),
      ).toBeVisible()
      const runsTab = page.getByRole('tab', { name: 'Runs', exact: true })
      await expect(runsTab).toBeVisible()
      await runsTab.click()
      const rows = page.locator('main li[data-run-number]')
      await expect(rows).toHaveCount(3)
      expect(
        await rows.evaluateAll((elements) =>
          elements.map((element) => element.getAttribute('data-run-number')),
        ),
      ).toEqual(['3', '2', '1'])
      const row1 = page.locator('main li[data-run-number="1"]')
      const row2 = page.locator('main li[data-run-number="2"]')
      const row3 = page.locator('main li[data-run-number="3"]')
      await expect(row1).toContainText('Done')
      await expect(row1).toContainText('Finished first run')
      await expect(row2).toContainText('Needs you')
      await expect(row2).toContainText('Needs a person')
      await expect(row3).toContainText('Done')
      await expect(row3).toContainText('Latest run done')
      await expect(row3).toContainText('$')
      await expect(row3).toContainText(/Took \d+ (s|min)/)
      await page.setViewportSize({ width: 1600, height: 900 })

      await row3.getByRole('link').click()
      await expect(page).toHaveURL(/[?&]run=3/)
      const report = page.getByRole('region', { name: 'Run report' })
      await expect(
        report.getByRole('heading', { name: 'Run report' }),
      ).toBeVisible()
      await expect(report.locator('strong')).toHaveText('scheduled')
      const runTask = page.locator('main li[data-run-task-number="3"]')
      await expect(runTask).toContainText('Latest run task')
      await expect(runTask).toContainText('todo')
      await page.setViewportSize({ width: 1280, height: 720 })
      await page.reload()
      await expect(
        page.getByRole('region', { name: 'Run report' }),
      ).toBeVisible()
      await expect(page).toHaveURL(/[?&]run=3/)
      await page.getByRole('button', { name: 'Back to runs' }).click()
      await expect(page).not.toHaveURL(/run=/)
      await expect(rows).toHaveCount(3)

      await page.getByRole('tab', { name: 'Tasks', exact: true }).click()
      const taskRows = page.locator('main li[data-task-number]')
      await expect(taskRows).toHaveCount(3)
      expect(
        await taskRows.evaluateAll((elements) =>
          elements.map((element) => element.getAttribute('data-task-number')),
        ),
      ).toEqual(['2', '3', '4'])
      const oldUnfinished = page.locator('main li[data-task-number="2"]')
      await expect(oldUnfinished).toContainText('Old unfinished task')
      await expect(oldUnfinished).toContainText('Run 2')
      const latestTask = page.locator('main li[data-task-number="3"]')
      await expect(latestTask).toContainText('Latest run task')
      await expect(latestTask).not.toContainText('Run 3')
      await expect(page.locator('main li[data-task-number="1"]')).toHaveCount(
        0,
      )
      const unattachedRow = page.locator('main li[data-task-number="4"]')
      await expect(unattachedRow).toContainText('Unattached task')
      await expect(unattachedRow).not.toContainText('Run 4')
      await expect(strip).toContainText('0 / 1 tasks')

      await page.setViewportSize({ width: 390, height: 800 })
      await page
        .getByRole('region', { name: 'Goal chat' })
        .getByRole('link', { name: '#2', exact: true })
        .click()
      const panel = page.getByRole('dialog', { name: 'Goal panel' })
      await expect(
        panel.getByRole('region', { name: 'Run report' }),
      ).toBeVisible()
      await expectNoHorizontalScroll(page)
      await panel.getByRole('button', { name: 'Close', exact: true }).click()
      await page.setViewportSize({ width: 1280, height: 720 })

      const statusSelect = page.getByRole('combobox', { name: 'Goal status' })
      await statusSelect.selectOption('done')
      const confirm = page.getByRole('dialog', { name: 'Mark goal done?' })
      await expect(confirm).toBeVisible()
      await expect(confirm).toContainText('scheduled runs will be skipped')
      await confirm.getByRole('button', { name: 'Cancel' }).click()
      await expect(confirm).toHaveCount(0)
      await expect(statusSelect).toHaveValue('active')
      await statusSelect.selectOption('done')
      await page
        .getByRole('dialog', { name: 'Mark goal done?' })
        .getByRole('button', { name: 'Mark done' })
        .click()
      await expect(confirm).toHaveCount(0)
      await expect(statusSelect).toHaveValue('done')
      await expect
        .poll(async () => {
          const response = await request.get(
            `${cfg.baseURL}/v1/goals/${goalId}`,
            { headers: authHeaders() },
          )
          if (!response.ok()) return null
          return ((await response.json()) as { status: string }).status
        })
        .toBe('done')
    } finally {
      if (goalId) await cleanupGoalAgents(request, goalId)
    }
  })

  test('goal runs: running and unfinished rows, limit reached, first run due and no runs', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await waitForSetupNode(request)
    await ensureProvider(request)
    await signInWithApiKey(page)
    const stamp = Date.now()
    const goalIds: string[] = []

    async function createGoal(
      name: string,
      extra: Record<string, unknown> = {},
    ): Promise<string> {
      const response = await request.post(
        `${cfg.baseURL}/v1/projects/default/goals`,
        {
          headers: authHeaders(),
          data: {
            name,
            visibility: 'private',
            orchestrator_model: cfg.model,
            ...extra,
          },
        },
      )
      expect(response.status(), await response.text()).toBe(201)
      const id = ((await response.json()) as { id: string }).id
      goalIds.push(id)
      return id
    }

    async function addSchedule(
      goalId: string,
      body: Record<string, unknown>,
    ): Promise<string> {
      const response = await request.post(
        `${cfg.baseURL}/v1/goals/${goalId}/schedules`,
        { headers: authHeaders(), data: body },
      )
      expect(response.status(), await response.text()).toBe(201)
      return ((await response.json()) as { id: string }).id
    }

    async function runNow(goalId: string, scheduleId: string): Promise<void> {
      const response = await request.post(
        `${cfg.baseURL}/v1/goals/${goalId}/schedules/${scheduleId}/run`,
        { headers: authHeaders() },
      )
      expect(response.status(), await response.text()).toBe(201)
    }

    async function runStatus(
      goalId: string,
      number: number,
    ): Promise<string | null> {
      const response = await request.get(
        `${cfg.baseURL}/v1/goals/${goalId}/runs/${number}`,
        { headers: authHeaders() },
      )
      if (!response.ok()) return null
      return ((await response.json()) as { status: string }).status
    }

    try {
      const statesGoal = await createGoal(`Run states ${stamp}`)
      const unfinishedSchedule = await addSchedule(statesGoal, {
        title: 'Unfinished run',
        prompt: 'Just say hello',
        webhook: true,
      })
      await runNow(statesGoal, unfinishedSchedule)
      await expect
        .poll(
          async () => {
            const response = await request.get(
              `${cfg.baseURL}/v1/goals/${statesGoal}/thread`,
              { headers: authHeaders() },
            )
            if (!response.ok()) return null
            const body = (await response.json()) as {
              sessions: Array<{ status: string }>
            }
            return body.sessions[0]?.status ?? null
          },
          { timeout: 60_000 },
        )
        .toBe('idle')
      const runningSchedule = await addSchedule(statesGoal, {
        title: 'Running run',
        prompt: 'Stay open',
        webhook: true,
      })
      await runNow(statesGoal, runningSchedule)
      await expect
        .poll(() => runStatus(statesGoal, 1), { timeout: 60_000 })
        .toBe('unfinished')
      await expect
        .poll(() => runStatus(statesGoal, 2), { timeout: 60_000 })
        .toBe('running')

      await page.goto(`${cfg.baseURL}/p/default/goals/${statesGoal}`)
      await expect(
        page.getByRole('heading', {
          name: `Run states ${stamp}`,
          exact: true,
        }),
      ).toBeVisible()
      await page.getByRole('tab', { name: 'Runs', exact: true }).click()
      const unfinishedRow = page.locator('main li[data-run-number="1"]')
      const runningRow = page.locator('main li[data-run-number="2"]')
      await expect(unfinishedRow).toContainText('Unfinished')
      await expect(unfinishedRow).toContainText('Unfinished run')
      await expect(runningRow).toContainText('Running')
      await expect(runningRow).toContainText('Running run')
      await runningRow.getByRole('link').click()
      await expect(page).toHaveURL(/[?&]run=2/)
      await expect(
        page.getByText('The report will appear when this run ends.'),
      ).toBeVisible()

      const limitGoal = await createGoal(`Limit run ${stamp}`, {
        max_run_cost_micros: 0,
      })
      const limitSchedule = await addSchedule(limitGoal, {
        title: 'Capped run',
        prompt: 'hello',
        webhook: true,
      })
      await runNow(limitGoal, limitSchedule)
      await expect
        .poll(() => runStatus(limitGoal, 1), { timeout: 60_000 })
        .toBe('limit_reached')
      await page.goto(`${cfg.baseURL}/p/default/goals/${limitGoal}`)
      await expect(
        page.getByRole('heading', {
          name: `Limit run ${stamp}`,
          exact: true,
        }),
      ).toBeVisible()
      await page.getByRole('tab', { name: 'Runs', exact: true }).click()
      const limitRow = page.locator('main li[data-run-number="1"]')
      await expect(limitRow).toContainText('Limit reached')
      await expect(limitRow).toContainText('Stopped at the limit')

      const waitingGoal = await createGoal(`Waiting run ${stamp}`)
      await addSchedule(waitingGoal, {
        title: 'New year check',
        prompt: 'Check',
        cron: '0 0 1 1 *',
      })
      await page.goto(`${cfg.baseURL}/p/default/goals/${waitingGoal}`)
      const strip = page.locator('header[aria-label="Goal status"]')
      await expect(
        page.getByRole('heading', {
          name: `Waiting run ${stamp}`,
          exact: true,
        }),
      ).toBeVisible()
      await expect(strip).toContainText('Next run')
      await page.getByRole('tab', { name: 'Runs', exact: true }).click()
      await expect(page.getByText('No runs yet.')).toBeVisible()
      await expect(
        page.getByText(/The first run is due /),
      ).toBeVisible()

      const plainGoal = await createGoal(`Plain goal ${stamp}`)
      await page.goto(`${cfg.baseURL}/p/default/goals/${plainGoal}`)
      await expect(
        page.getByRole('heading', {
          name: `Plain goal ${stamp}`,
          exact: true,
        }),
      ).toBeVisible()
      await expect(
        page.getByRole('tab', { name: 'Runs', exact: true }),
      ).toHaveCount(0)
      await expect(
        page.getByRole('tab', { name: 'Tasks', exact: true }),
      ).toHaveAttribute('aria-selected', 'true')
    } finally {
      for (const goalId of goalIds) {
        await cleanupGoalAgents(request, goalId)
      }
    }
  })

  test('goal split: drag, persist, reset, keyboard and mobile', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await signInWithApiKey(page)
    const created = await request.post(
      `${cfg.baseURL}/v1/projects/default/goals`,
      {
        headers: authHeaders(),
        data: { name: 'Split goal', visibility: 'private' },
      },
    )
    expect(created.status(), await created.text()).toBe(201)
    const goalId = ((await created.json()) as { id: string }).id

    await page.setViewportSize({ width: 1440, height: 900 })
    await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
    const heading = page.getByRole('heading', {
      name: 'Split goal',
      exact: true,
    })
    await expect(heading).toBeVisible()

    const chat = page.getByRole('region', { name: 'Goal chat' })
    const divider = page.getByRole('separator', {
      name: 'Resize chat and panel',
    })
    await expect(divider).toBeVisible()
    const initialBox = await chat.boundingBox()
    const dividerBox = await divider.boundingBox()
    expect(initialBox).not.toBeNull()
    expect(dividerBox).not.toBeNull()
    if (!initialBox || !dividerBox) throw new Error('missing layout boxes')

    const startX = dividerBox.x + dividerBox.width / 2
    const startY = dividerBox.y + dividerBox.height / 2
    await page.mouse.move(startX, startY)
    await page.mouse.down()
    await page.mouse.move(startX - 120, startY, { steps: 5 })
    await page.mouse.up()
    await expect
      .poll(async () => (await chat.boundingBox())?.width ?? 0)
      .toBeLessThan(initialBox.width - 80)
    const draggedBox = await chat.boundingBox()
    expect(draggedBox).not.toBeNull()
    if (!draggedBox) throw new Error('missing dragged box')

    await page.reload()
    await expect(heading).toBeVisible()
    await expect
      .poll(async () => {
        const box = await chat.boundingBox()
        return box ? Math.abs(box.width - draggedBox.width) : Number.POSITIVE_INFINITY
      })
      .toBeLessThan(3)

    const reloadedDividerBox = await divider.boundingBox()
    expect(reloadedDividerBox).not.toBeNull()
    if (!reloadedDividerBox) throw new Error('missing divider box')
    await page.mouse.dblclick(
      reloadedDividerBox.x + reloadedDividerBox.width / 2,
      reloadedDividerBox.y + reloadedDividerBox.height / 2,
    )
    await expect
      .poll(async () => {
        const box = await chat.boundingBox()
        return box
          ? Math.abs(box.width - initialBox.width)
          : Number.POSITIVE_INFINITY
      })
      .toBeLessThan(2)

    const beforeArrow = await chat.boundingBox()
    expect(beforeArrow).not.toBeNull()
    if (!beforeArrow) throw new Error('missing chat box before arrow')
    await divider.focus()
    await divider.press('ArrowLeft')
    await expect
      .poll(async () => {
        const box = await chat.boundingBox()
        return beforeArrow.width - (box?.width ?? beforeArrow.width)
      })
      .toBeGreaterThan(10)

    await page.setViewportSize({ width: 380, height: 800 })
    await expect(divider).toBeHidden()
    await expectNoHorizontalScroll(page)
  })

})
