import { mkdir, readFile } from 'node:fs/promises'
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

  function authHeaders(): Record<string, string> {
    return { Authorization: `Bearer ${stack().apiKey}` }
  }

  async function deleteSecretsNamed(
    request: APIRequestContext,
    owner: string,
    name: string,
  ): Promise<void> {
    const cfg = stack()
    const listed = await request.get(
      `${cfg.baseURL}/v1/secrets?owner=${encodeURIComponent(owner)}`,
      { headers: authHeaders() },
    )
    if (!listed.ok()) return
    const body = (await listed.json()) as {
      secrets: Array<{ id: string; name: string }>
    }
    for (const secret of body.secrets.filter((item) => item.name === name)) {
      await request.delete(`${cfg.baseURL}/v1/secrets/${secret.id}`, {
        headers: authHeaders(),
      })
    }
  }

  interface MinionApiRecord {
    id: string
    name: string
    service_account_id: string
    is_default: boolean
    locked: boolean
    access: Array<{
      subject_kind: string
      subject_id: string
      display_name: string
    }>
    editors: Array<{ user: string; display_name: string }>
    computer: {
      image?: string
      resources?: { vcpus?: number; memory_mib?: number; disk_gib?: number }
      egress?: { default: string; allow_hosts: string[]; deny_hosts: string[] }
    }
    default_model: string | null
    instructions: string
    can_edit: boolean
  }

  async function createMinionViaApi(
    request: APIRequestContext,
    body: Record<string, unknown>,
  ): Promise<MinionApiRecord> {
    const cfg = stack()
    const response = await request.post(`${cfg.baseURL}/v1/minions`, {
      headers: authHeaders(),
      data: body,
    })
    expect(response.status(), await response.text()).toBe(201)
    return (await response.json()) as MinionApiRecord
  }

  async function getMinionViaApi(
    request: APIRequestContext,
    minionId: string,
  ): Promise<MinionApiRecord> {
    const cfg = stack()
    const response = await request.get(
      `${cfg.baseURL}/v1/minions/${minionId}`,
      { headers: authHeaders() },
    )
    expect(response.status(), await response.text()).toBe(200)
    return (await response.json()) as MinionApiRecord
  }

  async function listMinionsViaApi(
    request: APIRequestContext,
  ): Promise<MinionApiRecord[]> {
    const cfg = stack()
    const response = await request.get(`${cfg.baseURL}/v1/minions`, {
      headers: authHeaders(),
    })
    expect(response.status(), await response.text()).toBe(200)
    const body = (await response.json()) as { minions: MinionApiRecord[] }
    return body.minions
  }

  async function deleteMinionViaApi(
    request: APIRequestContext,
    minionId: string,
  ): Promise<void> {
    const cfg = stack()
    let response = await request.delete(
      `${cfg.baseURL}/v1/minions/${minionId}`,
      { headers: authHeaders() },
    )
    if (response.status() === 409) {
      const deadline = Date.now() + 30_000
      while (Date.now() < deadline && response.status() === 409) {
        await new Promise((resolve) => setTimeout(resolve, 500))
        response = await request.delete(`${cfg.baseURL}/v1/minions/${minionId}`, {
          headers: authHeaders(),
        })
      }
    }
    expect([204, 404]).toContain(response.status())
  }

  async function saveShots(page: Page, name: string): Promise<void> {
    await mkdir('/tmp/sf-shots/minions', { recursive: true })
    const originalViewport = page.viewportSize() ?? {
      width: 1280,
      height: 900,
    }
    await page.evaluate(() => {
      window.scrollTo(0, 0)
    })
    for (const scheme of ['dark', 'light'] as const) {
      await page.emulateMedia({ colorScheme: scheme })
      for (const width of [1280, 380]) {
        await page.setViewportSize({
          width,
          height: width === 380 ? 800 : 900,
        })
        await page.waitForTimeout(120)
        await page.screenshot({
          path: `/tmp/sf-shots/minions/${name}-${scheme}-${width}.png`,
          fullPage: true,
        })
      }
    }
    await page.emulateMedia({ colorScheme: null })
    await page.setViewportSize(originalViewport)
  }

  async function saveActivityShots(page: Page, name: string): Promise<void> {
    await mkdir('/tmp/sf-shots/activity', { recursive: true })
    const originalViewport = page.viewportSize() ?? {
      width: 1280,
      height: 900,
    }
    await page.evaluate(() => {
      window.scrollTo(0, 0)
    })
    for (const scheme of ['dark', 'light'] as const) {
      await page.emulateMedia({ colorScheme: scheme })
      for (const width of [1280, 380]) {
        await page.setViewportSize({
          width,
          height: width === 380 ? 800 : 900,
        })
        await page.waitForTimeout(120)
        await page.screenshot({
          path: `/tmp/sf-shots/activity/${name}-${scheme}-${width}.png`,
          fullPage: true,
        })
      }
    }
    await page.emulateMedia({ colorScheme: null })
    await page.setViewportSize(originalViewport)
  }

  async function saveManifestShots(page: Page, name: string): Promise<void> {
    await mkdir('/tmp/sf-shots/manifest', { recursive: true })
    const originalViewport = page.viewportSize() ?? {
      width: 1280,
      height: 900,
    }
    await page.evaluate(() => {
      window.scrollTo(0, 0)
    })
    for (const scheme of ['dark', 'light'] as const) {
      await page.emulateMedia({ colorScheme: scheme })
      for (const width of [1280, 380]) {
        await page.setViewportSize({
          width,
          height: width === 380 ? 800 : 900,
        })
        await page.waitForTimeout(120)
        await page.screenshot({
          path: `/tmp/sf-shots/manifest/${name}-${scheme}-${width}.png`,
          fullPage: true,
        })
      }
    }
    await page.emulateMedia({ colorScheme: null })
    await page.setViewportSize(originalViewport)
  }

  async function saveNodesShots(page: Page, name: string): Promise<void> {
    await mkdir('/tmp/sf-shots/nodes', { recursive: true })
    const originalViewport = page.viewportSize() ?? {
      width: 1280,
      height: 900,
    }
    await page.evaluate(() => {
      window.scrollTo(0, 0)
    })
    for (const scheme of ['dark', 'light'] as const) {
      await page.emulateMedia({ colorScheme: scheme })
      for (const width of [1280, 380]) {
        await page.setViewportSize({
          width,
          height: width === 380 ? 800 : 900,
        })
        await page.waitForTimeout(120)
        await page.screenshot({
          path: `/tmp/sf-shots/nodes/${name}-${scheme}-${width}.png`,
          fullPage: true,
        })
      }
    }
    await page.emulateMedia({ colorScheme: null })
    await page.setViewportSize(originalViewport)
  }

  async function saveSection(page: Page, buttonName: string): Promise<void> {
    const responsePromise = page.waitForResponse(
      (response) =>
        /\/v1\/minions\/mnn_/.test(response.url()) &&
        response.request().method() === 'PATCH',
    )
    await page.getByRole('button', { name: buttonName }).click()
    const response = await responsePromise
    expect(response.status(), await response.text()).toBe(200)
  }

  async function deleteOwnApiKeysNamed(
    request: APIRequestContext,
    name: string,
  ): Promise<void> {
    const cfg = stack()
    const listed = await request.get(`${cfg.baseURL}/v1/api-keys`, {
      headers: authHeaders(),
    })
    if (!listed.ok()) return
    const body = (await listed.json()) as {
      api_keys: Array<{ id: string; name: string }>
    }
    for (const key of body.api_keys.filter((item) => item.name === name)) {
      await request.delete(`${cfg.baseURL}/v1/api-keys/${key.id}`, {
        headers: authHeaders(),
      })
    }
  }

  async function pageLeaksValue(page: Page, value: string): Promise<boolean> {
    return page.evaluate((needle) => {
      if (document.documentElement.outerHTML.includes(needle)) return true
      return Array.from(
        document.querySelectorAll('input, textarea'),
      ).some((element) =>
        (element as HTMLInputElement | HTMLTextAreaElement).value.includes(
          needle,
        ),
      )
    }, value)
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

  async function defaultOrgId(request: APIRequestContext): Promise<string> {
    const cfg = stack()
    const response = await request.get(`${cfg.baseURL}/v1/whoami`, {
      headers: authHeaders(),
    })
    expect(response.status(), await response.text()).toBe(200)
    const body = (await response.json()) as { org: string }
    return body.org
  }

  async function grantDefaultOrg(
    request: APIRequestContext,
    providerId: string,
  ): Promise<void> {
    const cfg = stack()
    const orgId = await defaultOrgId(request)
    const granted = await request.put(
      `${cfg.baseURL}/v1/instance/providers/${providerId}/access`,
      {
        headers: authHeaders(),
        data: {
          all_orgs: false,
          orgs: [{ org_id: orgId, models: null }],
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

  async function createSessionFromComposer(
    page: Page,
    prompt: string,
    spendCap?: string,
    keepComputer = false,
  ): Promise<void> {
    const cfg = stack()
    await expect(page.getByRole('button', { name: 'Model' })).toContainText(
      cfg.model,
    )
    await page.getByLabel('Prompt').fill(prompt)
    if (spendCap !== undefined || keepComputer) {
      await page.getByRole('button', { name: /Options/ }).click()
    }
    if (spendCap !== undefined) {
      await page
        .getByLabel('Spend cap in dollars (optional)')
        .fill(spendCap)
    }
    if (keepComputer) {
      await page.getByLabel('Keep the computer after the run').check()
    }
    await page.getByRole('button', { name: 'Send' }).click()
    await expect(page).toHaveURL(/\/p\/default\/sessions\/ses_/)
  }

  async function apiSession(
    request: APIRequestContext,
    body: Record<string, unknown>,
  ): Promise<{ id: string; status: string; computer_id: string | null }> {
    const cfg = stack()
    const response = await request.post(
      `${cfg.baseURL}/v1/projects/default/sessions`,
      {
        headers: authHeaders(),
        data: body,
      },
    )
    expect(response.status(), await response.text()).toBe(201)
    return (await response.json()) as {
      id: string
      status: string
      computer_id: string | null
    }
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
        { headers: authHeaders() },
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
        { headers: authHeaders() },
      )
      if (response.ok()) {
        const body = (await response.json()) as { state: string }
        if (body.state === 'running') return
      }
      await new Promise((resolve) => setTimeout(resolve, 1000))
    }
    throw new Error(`computer ${computerId} did not become running`)
  }

  async function deleteComputer(
    request: APIRequestContext,
    computerId: string,
  ): Promise<void> {
    const cfg = stack()
    const response = await request.delete(
      `${cfg.baseURL}/v1/computers/${computerId}`,
      { headers: { Authorization: `Bearer ${cfg.apiKey}` } },
    )
    expect(response.status(), await response.text()).toBe(204)
  }

  async function destroySessionComputer(
    request: APIRequestContext,
    sessionId: string,
  ): Promise<void> {
    const cfg = stack()
    const response = await request.get(
      `${cfg.baseURL}/v1/sessions/${sessionId}`,
      { headers: { Authorization: `Bearer ${cfg.apiKey}` } },
    )
    if (!response.ok()) return
    const session = (await response.json()) as { computer_id: string | null }
    if (session.computer_id) await deleteComputer(request, session.computer_id)
  }


  interface InboxItemResponse {
    kind: 'approval' | 'failed' | 'done'
    session_id: string
    title: string
    summary: string
    seq: number
    ts: string
    approval_id?: string
  }

  interface InboxResponse {
    blocking: number
    items: InboxItemResponse[]
  }

  async function getInbox(request: APIRequestContext): Promise<InboxResponse> {
    const cfg = stack()
    const response = await request.get(
      `${cfg.baseURL}/v1/projects/default/inbox`,
      { headers: authHeaders() },
    )
    expect(response.status(), await response.text()).toBe(200)
    return (await response.json()) as InboxResponse
  }

  async function waitForInboxItem(
    request: APIRequestContext,
    match: (item: InboxItemResponse) => boolean,
    timeout = 120_000,
  ): Promise<InboxItemResponse> {
    const deadline = Date.now() + timeout
    while (Date.now() < deadline) {
      const inbox = await getInbox(request)
      const found = inbox.items.find(match)
      if (found) return found
      await new Promise((resolve) => setTimeout(resolve, 500))
    }
    throw new Error('inbox item did not appear')
  }

  async function waitForInboxGone(
    request: APIRequestContext,
    match: (item: InboxItemResponse) => boolean,
    timeout = 60_000,
  ): Promise<void> {
    const deadline = Date.now() + timeout
    while (Date.now() < deadline) {
      const inbox = await getInbox(request)
      if (!inbox.items.some(match)) return
      await new Promise((resolve) => setTimeout(resolve, 500))
    }
    throw new Error('inbox item did not disappear')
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
    await expect(page).toHaveURL(/\/p\/default$/)
    await expect(
      page.getByRole('heading', { name: 'What should we work on?' }),
    ).toBeVisible()

    await page.reload()
    await expect(
      page.getByRole('heading', { name: 'What should we work on?' }),
    ).toBeVisible()
    const accountMenu = page.getByRole('button', { name: 'Account menu' })
    await expect(accountMenu).toBeVisible()
    await expect(accountMenu).toContainText(cfg.email)
    await expect(accountMenu).toContainText('default')

    await accountMenu.click()
    const menu = page.getByRole('button', { name: 'Sign out' }).locator('..')
    await expect(menu).toContainText(cfg.email)
    await page.getByRole('button', { name: 'Sign out' }).click()
    await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible()
    await expect(page.getByLabel('Email')).toBeVisible()
  })

  test('api key sign in', async ({ page }) => {
    await signInWithApiKey(page)
  })

  test('sidebar shows service account when whoami has no user', async ({
    page,
  }) => {
    await page.route('**/v1/whoami', async (route) => {
      const response = await route.fetch()
      const body = (await response.json()) as Record<string, unknown>
      await route.fulfill({
        status: response.status(),
        contentType: 'application/json',
        body: JSON.stringify({ ...body, user: null }),
      })
    })
    await signInWithApiKey(page)
    const accountMenu = page.getByRole('button', { name: 'Account menu' })
    await expect(accountMenu).toContainText('Service account')
    await expect(accountMenu).toContainText('default')
  })

  test('fresh stack checklist adds a provider and starts a chat from the composer', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await waitForSetupNode(request)
    const listed = await request.get(`${cfg.baseURL}/v1/instance/providers`, {
      headers: authHeaders(),
    })
    expect(listed.status(), await listed.text()).toBe(200)
    const body = (await listed.json()) as {
      providers: Array<{ id: string }>
    }
    for (const provider of body.providers) {
      const deleted = await request.delete(
        `${cfg.baseURL}/v1/instance/providers/${provider.id}`,
        { headers: authHeaders() },
      )
      expect(deleted.status()).toBe(204)
    }

    await signInWithApiKey(page)
    await expect(page.getByText('Finish setting up')).toBeVisible()
    await expect(page.getByText('Connect a model provider')).toBeVisible()
    await expect(page.getByText('Attach a node')).toBeVisible()

    await page.getByRole('link', { name: 'Connect' }).click()
    await expect(page).toHaveURL(/\/p\/default\/settings\/providers$/)
    await page.getByRole('button', { name: 'Add provider' }).click()
    await page.getByLabel('Name').fill('fake')
    await page.getByLabel('Kind').selectOption('openai-compatible')
    await page.getByLabel('Base URL').fill(`${cfg.fakeURL}/v1`)
    await page.getByLabel('API key').fill('fake-key-not-real')
    await page.getByLabel('Model', { exact: true }).fill('fake-model')
    await page.getByLabel('Input price', { exact: true }).fill('1000')
    await page.getByLabel('Cached input price').fill('0')
    await page.getByLabel('Output price').fill('1000')
    await page.getByRole('button', { name: 'Save provider' }).click()
    await expect(page.getByText('fake-model', { exact: true })).toBeVisible()
    const providerCard = page.getByRole('group', {
      name: 'Provider fake',
    })
    await providerCard.getByRole('checkbox', { name: 'Allow default' }).check()
    const accessSaved = page.waitForResponse(
      (response) =>
        response.url().endsWith('/access') &&
        response.request().method() === 'PUT',
    )
    await providerCard.getByRole('button', { name: 'Save access' }).click()
    expect((await accessSaved).status()).toBe(200)
    await expect(
      providerCard.getByRole('checkbox', { name: 'Allow default' }),
    ).toBeChecked()

    await page.getByRole('button', { name: 'Test connection' }).click()
    await expect(
      page.getByText('provider responded successfully', { exact: true }),
    ).toBeVisible()

    await page.getByRole('link', { name: '← Back to Factories' }).click()
    await expect(page).toHaveURL(/\/p\/default$/)
    await expect(page.getByText('Finish setting up')).toHaveCount(0)
    await expect(page.getByRole('button', { name: 'Model' })).toContainText(
      cfg.model,
    )
    await createSessionFromComposer(
      page,
      'Say hello from the composer checklist test',
    )
    await expect(
      page.getByRole('main').getByText('Hello from the fake provider.', {
        exact: true,
      }),
    ).toBeVisible()
  })

  test('an instance admin scopes a provider to one org and its member sees the allowed model', async ({
    page,
    browser,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const providerName = `scoped-${stamp}`
    const allowedModel = 'allowed-model'
    const deniedModel = 'denied-model'
    const email = `e2e-scoped-member-${stamp}@example.com`
    let providerId: string | null = null
    const memberContext = await browser.newContext()
    const memberPage = await memberContext.newPage()
    const saveShots = async (target: Page, name: string): Promise<void> => {
      await mkdir('/tmp/sf-shots/235', { recursive: true })
      const original = target.viewportSize() ?? { width: 1280, height: 900 }
      await target.setViewportSize({ width: 1280, height: 900 })
      for (const scheme of ['dark', 'light'] as const) {
        await target.emulateMedia({ colorScheme: scheme })
        await target.waitForTimeout(120)
        await target.screenshot({
          path: `/tmp/sf-shots/235/${name}-${scheme}-1280.png`,
          fullPage: true,
        })
      }
      await target.emulateMedia({ colorScheme: null })
      await target.setViewportSize(original)
    }
    try {
      const created = await request.post(
        `${cfg.baseURL}/v1/instance/providers`,
        {
          headers: authHeaders(),
          data: {
            name: providerName,
            kind: 'openai-compatible',
            base_url: `${cfg.fakeURL}/v1`,
            api_key: 'fake-key-not-real',
            all_orgs: true,
            models: [allowedModel, deniedModel].map((model) => ({
              model,
              input: 1000,
              cached_input: 0,
              output: 1000,
            })),
          },
        },
      )
      expect(created.status(), await created.text()).toBe(201)
      providerId = ((await created.json()) as { id: string }).id

      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/settings/providers`)
      await expect(
        page.getByRole('heading', { name: 'Model providers' }),
      ).toBeVisible()
      const providerCard = page.getByRole('group', {
        name: `Provider ${providerName}`,
      })
      await expect(providerCard).toBeVisible()
      const everyOrg = providerCard.getByRole('switch', {
        name: 'Every organisation',
      })
      await expect(everyOrg).toBeChecked()
      await everyOrg.uncheck()
      const allowDefault = providerCard.getByRole('checkbox', {
        name: 'Allow default',
      })
      await allowDefault.check()
      const allModels = providerCard.getByRole('checkbox', {
        name: 'All models for default',
      })
      await expect(allModels).toBeChecked()
      await allModels.uncheck()
      await providerCard
        .getByRole('checkbox', { name: `${allowedModel} for default` })
        .check()
      await providerCard.getByRole('button', { name: 'Save access' }).click()
      await expect(
        providerCard.getByRole('checkbox', {
          name: `${allowedModel} for default`,
        }),
      ).toBeChecked()
      const access = await request.get(
        `${cfg.baseURL}/v1/instance/providers/${providerId}/access`,
        { headers: authHeaders() },
      )
      expect(access.status(), await access.text()).toBe(200)
      await expect
        .poll(async () => {
          const response = await request.get(
            `${cfg.baseURL}/v1/instance/providers/${providerId}/access`,
            { headers: authHeaders() },
          )
          if (!response.ok()) return null
          const body = (await response.json()) as {
            all_orgs: boolean
            orgs: Array<{ models: string[] | null }>
          }
          return body.all_orgs || body.orgs.length !== 1
            ? null
            : body.orgs[0]?.models
        })
        .toEqual([allowedModel])
      await saveShots(page, 'model-providers')

      const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
        headers: authHeaders(),
        data: { email, role: 'admin' },
      })
      expect(invited.status(), await invited.text()).toBe(201)
      const invite = (await invited.json()) as { token: string }
      await memberPage.goto(
        `${cfg.baseURL}/accept-invite?token=${invite.token}`,
      )
      await expect(
        memberPage.getByRole('heading', { name: 'Accept invite' }),
      ).toBeVisible()
      await memberPage.getByLabel('Name').fill('E2E Scoped Admin')
      await memberPage
        .getByLabel('Password')
        .fill('e2e-scoped-admin-password')
      await memberPage
        .getByRole('button', { name: 'Accept invite' })
        .click()
      await expect(memberPage).toHaveURL(/\/p\/default$/)
      await expect(
        memberPage.getByRole('heading', { name: 'What should we work on?' }),
      ).toBeVisible()
      await memberPage.getByRole('button', { name: 'Model' }).click()
      await expect(
        memberPage.getByRole('option', {
          name: `${providerName}/${allowedModel}`,
        }),
      ).toBeVisible()
      await expect(
        memberPage.getByRole('option', {
          name: `${providerName}/${deniedModel}`,
        }),
      ).toHaveCount(0)
      await memberPage.keyboard.press('Escape')
      await memberPage.goto(`${cfg.baseURL}/p/default/settings`)
      const nav = memberPage.getByRole('complementary', {
        name: 'Settings navigation',
      })
      await expect(
        nav.getByRole('link', { name: 'Models', exact: true }),
      ).toBeVisible()
      await expect(
        nav.getByRole('link', { name: 'Model providers', exact: true }),
      ).toHaveCount(0)
      await nav.getByRole('link', { name: 'Models', exact: true }).click()
      await expect(memberPage).toHaveURL(/\/p\/default\/settings\/models$/)
      await expect(
        memberPage.getByRole('heading', { name: 'Models', exact: true }),
      ).toBeVisible()
      await expect(
        memberPage.getByText(
          'Model providers are managed by an instance admin.',
          { exact: true },
        ),
      ).toBeVisible()
      const orgProviderCard = memberPage.getByRole('group', {
        name: `Provider ${providerName}`,
      })
      await expect(orgProviderCard).toBeVisible()
      await expect(
        orgProviderCard.getByText(allowedModel, { exact: true }),
      ).toBeVisible()
      await expect(
        orgProviderCard.getByText(deniedModel, { exact: true }),
      ).toHaveCount(0)
      await saveShots(memberPage, 'models')
    } finally {
      await memberContext.close()
      if (providerId) {
        await request.delete(
          `${cfg.baseURL}/v1/instance/providers/${providerId}`,
          { headers: authHeaders() },
        )
      }
      const members = await request.get(`${cfg.baseURL}/v1/members`, {
        headers: authHeaders(),
      })
      if (members.ok()) {
        const body = (await members.json()) as {
          members: Array<{ user: string; email: string }>
        }
        const found = body.members.find((member) => member.email === email)
        if (found) {
          await request.delete(`${cfg.baseURL}/v1/members/${found.user}`, {
            headers: authHeaders(),
          })
        }
      }
    }
  })

  test('an approval appears and is approved from the inbox with the keyboard', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await ensureProvider(request)
    const title = `Inbox approval ${Date.now()}`
    const session = await apiSession(request, {
      model: cfg.model,
      prompt: 'read-env: approve from the inbox',
      title,
    })
    try {
      const item = await waitForInboxItem(
        request,
        (entry) => entry.kind === 'approval' && entry.session_id === session.id,
      )
      expect(item.approval_id).toBeTruthy()

      await signInWithApiKey(page)
      await page
        .getByRole('complementary', { name: 'Sidebar' })
        .getByRole('link', { name: /^Inbox/ })
        .click()
      await expect(page).toHaveURL(/\/p\/default\/inbox$/)
      await expect(
        page.getByRole('heading', { name: 'Inbox', exact: true }),
      ).toBeVisible()

      const selectedRow = page
        .locator('main li[data-selected="true"]:visible')
        .first()
      await expect(selectedRow).toContainText(title)
      await expect(selectedRow).toContainText('Approve')

      await page.keyboard.press('a')
      await waitForInboxGone(
        request,
        (entry) => entry.kind === 'approval' && entry.session_id === session.id,
      )
      await expect(
        page.locator('main li').filter({ hasText: title }),
      ).toHaveCount(0)

      const eventsResponse = await request.get(
        `${cfg.baseURL}/v1/sessions/${session.id}/events`,
        { headers: { Authorization: `Bearer ${cfg.apiKey}` } },
      )
      expect(eventsResponse.ok()).toBe(true)
      const events = (await eventsResponse.json()) as {
        events: Array<{
          type: string
          payload?: { allowed?: boolean; approval_id?: string }
        }>
      }
      expect(
        events.events.some(
          (event) =>
            event.type === 'approval.resolved' &&
            event.payload?.approval_id === item.approval_id &&
            event.payload?.allowed === true,
        ),
      ).toBe(true)
    } finally {
      await destroySessionComputer(request, session.id)
    }
  })

  test('a budget-exhausted chat appears under needs you', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await ensureProvider(request)
    const title = `Inbox budget ${Date.now()}`
    const session = await apiSession(request, {
      model: cfg.model,
      prompt: 'run-shell: echo inbox-budget-check',
      title,
      max_cost_micros: 10_000,
    })
    try {
      const item = await waitForInboxItem(
        request,
        (entry) => entry.kind === 'failed' && entry.session_id === session.id,
      )
      expect(item.summary).toContain('budget exhausted')

      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/inbox`)
      const needsYou = page
        .locator('main section:visible')
        .filter({
          has: page.getByRole('heading', { name: 'Needs you', exact: true }),
        })
        .first()
      const row = needsYou.locator('li').filter({ hasText: title }).first()
      await expect(row).toBeVisible()
      await expect(row).toContainText('Failed')
      await expect(row).toContainText('budget exhausted')

      const dismissed = await request.post(
        `${cfg.baseURL}/v1/sessions/${session.id}/inbox/dismiss`,
        {
          headers: { Authorization: `Bearer ${cfg.apiKey}` },
          data: { upto_seq: item.seq },
        },
      )
      expect(dismissed.ok(), await dismissed.text()).toBe(true)
    } finally {
      await destroySessionComputer(request, session.id)
    }
  })

  test('a finished chat appears under updates and disappears after done', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await ensureProvider(request)
    const unique = Date.now()
    const title = `Inbox done ${unique}`
    const reply = `inbox-done-${unique}`
    const session = await apiSession(request, {
      model: cfg.model,
      prompt: `reply: ${reply}`,
      title,
    })
    try {
      await waitForInboxItem(
        request,
        (entry) => entry.kind === 'done' && entry.session_id === session.id,
      )

      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/inbox`)
      const updates = page
        .locator('main section:visible')
        .filter({
          has: page.getByRole('heading', { name: 'Updates', exact: true }),
        })
        .first()
      const row = updates.locator('li').filter({ hasText: title }).first()
      await expect(row).toBeVisible()
      await expect(row).toContainText('Done')
      await expect(row).toContainText(reply)

      await row.getByRole('button', { name: 'Done', exact: true }).click()
      await waitForInboxGone(
        request,
        (entry) => entry.kind === 'done' && entry.session_id === session.id,
      )
      await expect(
        updates.locator('li').filter({ hasText: title }),
      ).toHaveCount(0)
    } finally {
      await destroySessionComputer(request, session.id)
    }
  })

  test('sidebar inbox count, title and chat dot match the inbox', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await ensureProvider(request)
    const title = `Inbox count ${Date.now()}`
    const session = await apiSession(request, {
      model: cfg.model,
      prompt: 'read-env: sidebar count',
      title,
    })
    try {
      const item = await waitForInboxItem(
        request,
        (entry) => entry.kind === 'approval' && entry.session_id === session.id,
      )

      await signInWithApiKey(page)
      const inbox = await getInbox(request)
      expect(inbox.blocking).toBeGreaterThan(0)
      const sidebar = page.getByRole('complementary', { name: 'Sidebar' })
      const inboxLink = sidebar.getByRole('link', { name: /^Inbox/ })
      await expect(
        inboxLink.getByText(String(inbox.blocking), { exact: true }),
      ).toBeVisible()
      await expect(page).toHaveTitle(`(${inbox.blocking}) Factories`)
      const chatRow = sidebar.locator('a').filter({ hasText: title }).first()
      await expect(chatRow).toBeVisible()
      await expect(chatRow.locator('[aria-label="Needs you"]')).toBeVisible()

      if (item.approval_id) {
        const response = await request.post(
          `${cfg.baseURL}/v1/sessions/${session.id}/approvals/${item.approval_id}`,
          {
            headers: { Authorization: `Bearer ${cfg.apiKey}` },
            data: { allowed: false },
          },
        )
        expect(response.ok(), await response.text()).toBe(true)
      }
    } finally {
      await destroySessionComputer(request, session.id)
    }
  })

  test('a model typed by hand in the picker starts a chat', async ({
    page,
    request,
  }) => {
    await ensureProvider(request)
    await signInWithApiKey(page)
    await page.getByRole('button', { name: 'Model' }).click()
    await page.getByLabel('Model name').fill('sf/fake/fake-model#low')
    await page
      .getByRole('option', { name: 'Use sf/fake/fake-model#low' })
      .click()
    await expect(page.getByRole('button', { name: 'Model' })).toContainText(
      'sf/fake/fake-model#low',
    )
    await page.getByLabel('Prompt').fill('Say hello for the typed model test')
    await page.getByRole('button', { name: 'Send' }).click()
    await expect(page).toHaveURL(/\/p\/default\/sessions\/ses_/)
    await expect(
      page
        .getByRole('main')
        .getByText('Hello from the fake provider.', { exact: true }),
    ).toBeVisible()
  })

  test('new chat streams a reply and shows a cost line', async ({
    page,
    request,
  }) => {
    await ensureProvider(request)
    await signInWithApiKey(page)
    const prompt = 'Say hello for the e2e plain reply test'
    await createSessionFromComposer(page, prompt)

    await expect(
      page.getByRole('main').getByText(prompt, { exact: true }),
    ).toBeVisible()
    await expect(
      page
        .getByRole('main')
        .getByText('Hello from the fake provider.', { exact: true }),
    ).toBeVisible()
    const usageLine = page
      .getByRole('main')
      .getByText(/Model fake\/fake-model/)
      .first()
    await expect(usageLine).toBeVisible()
    await expect(usageLine).toContainText(/\$[0-9]+\.[0-9]{2}/)
    await expect(usageLine).not.toContainText('$0.00')

    await page
      .getByRole('complementary', { name: 'Sidebar' })
      .getByRole('link', { name: 'Chats' })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/chats$/)
    await expect(page.getByRole('heading', { name: 'Chats' })).toBeVisible()
    const row = page.getByRole('main').locator('a', { hasText: prompt })
    await expect(row).toBeVisible()
    await expect(row.getByText(/^(idle|completed)$/)).toBeVisible()
  })

  test('run details show the manifest and the audit page verifies the chain', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await ensureProvider(request)
    await signInWithApiKey(page)
    await createSessionFromComposer(
      page,
      'Say hello for the run details manifest test',
    )
    await expect(
      page
        .getByRole('main')
        .getByText('Hello from the fake provider.', { exact: true }),
    ).toBeVisible()
    const panel = page.getByRole('complementary', { name: 'Workspace panel' })
    const showPanel = page.getByRole('button', { name: 'Show panel' })
    if (await showPanel.isVisible()) await showPanel.click()
    await expect(panel).toBeVisible()
    await panel.getByRole('tab', { name: 'Run details' }).click()
    await expect(panel.getByRole('heading', { name: 'Requested' })).toBeVisible()
    await expect(panel.getByText('control plane version')).toBeVisible()
    await expect(panel.getByText('kernel sha256')).toBeVisible({
      timeout: 120_000,
    })
    await expect(
      panel.getByText(/^[0-9a-f]{64}$/).first(),
    ).toBeVisible()
    await saveManifestShots(page, 'run-details')

    await page.goto(`${cfg.baseURL}/p/default/settings/audit`)
    await expect(
      page.getByRole('heading', { name: 'Audit log', exact: true }),
    ).toBeVisible()
    await page.getByRole('button', { name: 'Verify', exact: true }).click()
    const result = page.getByRole('status', {
      name: 'Chain verification result',
    })
    await expect(result).toBeVisible()
    await expect(result).toContainText('events')
    await expect(result).toContainText('sealed')
    await expect(result).toContainText('unsealed')
    await expect(result.getByText('Broken')).toHaveCount(0)
    await saveManifestShots(page, 'audit-verify')
  })

  test('a shell tool call folds into a group and expands to its output', async ({
    page,
    request,
  }) => {
    await ensureProvider(request)
    await signInWithApiKey(page)
    const prompt = 'run-shell: echo e2e-shell-42'
    await createSessionFromComposer(page, prompt)

    await expect(page.getByRole('main').getByText(prompt, { exact: true })).toBeVisible()
    await expect(
      page.getByText('The shell command finished.', { exact: true }),
    ).toBeVisible()
    await expect(page.getByPlaceholder('Chat ended')).toBeVisible()
    const group = page.getByRole('button', { name: /Ran 1 command/ })
    await expect(group).toBeVisible()
    await group.click()
    await expect(group).toHaveAttribute('aria-expanded', 'true')

    const commandRow = page.getByRole('button', { name: /echo e2e-shell-42/ })
    await expect(commandRow).toBeVisible()
    await commandRow.click()

    const output = page.locator('pre').filter({ hasText: 'e2e-shell-42' })
    await expect(output).toBeVisible()
    await expect(output).toHaveText(/^e2e-shell-42\s*$/)
    await expect(
      page.getByText('The shell command finished.', { exact: true }),
    ).toBeVisible()
  })

  test('changes tab lists an edited file, shows its diff and reveals it in chat', async ({
    page,
    request,
  }) => {
    await ensureProvider(request)
    await signInWithApiKey(page)
    const prompt = 'edit-file: change beta to BETA'
    await createSessionFromComposer(page, prompt)

    await expect(
      page.getByText('The file was edited.', { exact: true }),
    ).toBeVisible()
    const panel = page.getByRole('complementary', { name: 'Workspace panel' })
    const showPanel = page.getByRole('button', { name: 'Show panel' })
    if (await showPanel.isVisible()) await showPanel.click()
    await expect(panel).toBeVisible()
    const changesTab = panel.getByRole('tab', { name: /Changes/ })
    await expect(changesTab).toContainText('1')
    await changesTab.click()

    await expect(
      panel.getByRole('button', { name: /notes\.txt/ }).first(),
    ).toBeVisible()
    await expect(panel.getByText('+1', { exact: true }).first()).toBeVisible()
    await expect(panel.getByText('−1', { exact: true }).first()).toBeVisible()
    await expect(panel.getByText('+BETA', { exact: true })).toBeVisible()
    await expect(
      panel.getByText('edited', { exact: true }).first(),
    ).toBeVisible()
    await expect(panel.getByText('Written (no diff available)')).toHaveCount(1)

    const stepGroup = page.getByRole('button', {
      name: /Worked for .* · 2 steps/,
    })
    await expect(stepGroup).toHaveAttribute('aria-expanded', 'false')
    await panel.getByRole('button', { name: 'Show in chat' }).first().click()
    await expect(stepGroup).toHaveAttribute('aria-expanded', 'true')
    const group = page.getByRole('button', { name: /Edited 1 file/ })
    await expect(group).toHaveAttribute('aria-expanded', 'true')
    await expect(
      page.getByRole('button', { name: 'write notes.txt', exact: true }),
    ).toBeVisible()
  })

  test('a session with several steps collapses into one group and URLs in answers are links', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await ensureProvider(request)
    await signInWithApiKey(page)
    await createSessionFromComposer(page, 'edit-file: change beta to BETA')
    await expect(
      page.getByText('The file was edited.', { exact: true }),
    ).toBeVisible()

    const stepGroup = page.getByRole('button', {
      name: /Worked for .* · 2 steps/,
    })
    await expect(stepGroup).toHaveCount(1)
    await expect(stepGroup).toHaveAttribute('aria-expanded', 'false')
    await expect(
      page.getByRole('button', { name: /Edited 1 file/ }),
    ).toHaveCount(0)

    await stepGroup.click()
    await expect(stepGroup).toHaveAttribute('aria-expanded', 'true')
    const stepRow = page.getByRole('button', { name: /Edited 1 file/ })
    await expect(stepRow).toBeVisible()
    await expect(stepRow).toHaveAttribute('aria-expanded', 'false')
    await expect(
      page.getByRole('main').getByText('notes.txt', { exact: true }).first(),
    ).toBeVisible()
    await stepRow.click()
    await expect(
      page.getByRole('button', { name: 'write notes.txt', exact: true }),
    ).toBeVisible()

    const url =
      'https://github.com/whypayfor/software-factories/compare/main...docs/contributing?expand=1'
    const urlSession = await apiSession(request, {
      model: cfg.model,
      prompt: `reply: ${url}`,
      title: `Link answer ${Date.now()}`,
    })
    try {
      await waitForRunCompleted(request, urlSession.id)
      await page.goto(`${cfg.baseURL}/p/default/sessions/${urlSession.id}`)
      const link = page
        .getByRole('main')
        .getByRole('link', { name: url })
        .last()
      await expect(link).toBeVisible()
      await expect(link).toHaveAttribute('href', url)
      await expect(link).toHaveAttribute('target', '_blank')
      await expect(link).toHaveAttribute('rel', 'noopener noreferrer')
    } finally {
      await destroySessionComputer(request, urlSession.id)
    }
  })

  test('expanding a tool group while a slow run streams keeps it expanded', async ({
    page,
    request,
  }) => {
    await ensureProvider(request)
    await signInWithApiKey(page)
    const prompt = `run-shell: echo e2e-scroll-click\nslow-response ${'filler '.repeat(400)}`
    await createSessionFromComposer(page, prompt)
    const group = page.getByRole('button', { name: /Ran 1 command/ })
    await expect(group).toBeVisible()
    await expect(
      page.getByRole('main').getByText(/Slow response from the fake provider/),
    ).toBeVisible()
    const box = await group.boundingBox()
    expect(box).toBeTruthy()
    if (!box) return
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2)
    await page.mouse.down()
    await page.waitForTimeout(1500)
    await page.mouse.up()
    await expect(group).toHaveAttribute('aria-expanded', 'true')
    await expect(
      page.getByRole('button', { name: /echo e2e-scroll-click/ }),
    ).toBeVisible()
    await page.waitForTimeout(500)
    await expect(group).toHaveAttribute('aria-expanded', 'true')
  })

  test('workspace terminal tab runs a command in the chat computer', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await signInWithApiKey(page)
    const prompt = 'run-shell: echo e2e-terminal-42'
    await createSessionFromComposer(page, prompt, undefined, true)
    await expect(
      page.getByText('The shell command finished.', { exact: true }),
    ).toBeVisible()

    const sessionId = /\/sessions\/([^/]+)$/.exec(page.url())?.[1]
    expect(sessionId).toBeTruthy()
    const sessionResponse = await request.get(
      `${cfg.baseURL}/v1/sessions/${sessionId}`,
      { headers: { Authorization: `Bearer ${cfg.apiKey}` } },
    )
    expect(sessionResponse.status(), await sessionResponse.text()).toBe(200)
    const session = (await sessionResponse.json()) as {
      computer_id: string | null
    }
    expect(session.computer_id).toBeTruthy()
    const computerId = session.computer_id
    if (!computerId) throw new Error('session has no computer')
    await waitForComputerRunning(request, computerId)

    const showPanel = page.getByRole('button', { name: 'Show panel' })
    if (await showPanel.isVisible()) await showPanel.click()
    const panel = page.getByRole('complementary', { name: 'Workspace panel' })
    await expect(panel).toBeVisible()
    await panel.getByRole('tab', { name: 'Terminal' }).click()

    const rows = panel.locator('.xterm-rows')
    await expect(rows).toBeVisible()
    await expect(rows).toContainText(/[$#]/, { timeout: 30_000 })
    await panel.locator('.xterm-screen').click()
    await page.keyboard.type('echo e2e-$((6*7))')
    await page.keyboard.press('Enter')
    await expect(rows).toContainText('e2e-42', { timeout: 30_000 })
    await deleteComputer(request, computerId)
  })

  test('files tab browses, uploads, downloads and deletes files on the chat computer', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await ensureProvider(request)
    await signInWithApiKey(page)
    const prompt = 'edit-file: change beta to BETA'
    await createSessionFromComposer(page, prompt, undefined, true)
    await expect(
      page.getByText('The file was edited.', { exact: true }),
    ).toBeVisible()

    const sessionId = /\/sessions\/([^/]+)$/.exec(page.url())?.[1]
    expect(sessionId).toBeTruthy()
    const sessionResponse = await request.get(
      `${cfg.baseURL}/v1/sessions/${sessionId}`,
      { headers: authHeaders() },
    )
    expect(sessionResponse.status(), await sessionResponse.text()).toBe(200)
    const session = (await sessionResponse.json()) as {
      computer_id: string | null
    }
    const computerId = session.computer_id
    if (!computerId) throw new Error('session has no computer')
    await waitForComputerRunning(request, computerId)

    try {
      const showPanel = page.getByRole('button', { name: 'Show panel' })
      if (await showPanel.isVisible()) await showPanel.click()
      const panel = page.getByRole('complementary', {
        name: 'Workspace panel',
      })
      await expect(panel).toBeVisible()
      await panel.getByRole('tab', { name: 'Files' }).click()

      await expect(
        panel.getByText('notes.txt', { exact: true }),
      ).toBeVisible({ timeout: 30_000 })
      await panel.getByText('notes.txt', { exact: true }).click()
      await expect(panel.getByText('BETA', { exact: true })).toBeVisible()
      await expect(
        panel.getByRole('button', { name: 'Show changes' }),
      ).toBeVisible()

      const uploadBytes = Buffer.from('e2e upload bytes\nsecond line\n')
      await panel.getByLabel('Upload file').setInputFiles({
        name: 'e2e-upload.txt',
        mimeType: 'text/plain',
        buffer: uploadBytes,
      })
      await expect(
        panel.getByText(/Uploaded e2e-upload\.txt · 29 B · sha256 [0-9a-f]{12}…/),
      ).toBeVisible()
      await expect(
        panel.getByText('e2e-upload.txt', { exact: true }),
      ).toBeVisible()
      await panel.getByText('e2e-upload.txt', { exact: true }).click()
      await expect(
        panel.getByText('e2e upload bytes', { exact: true }),
      ).toBeVisible()

      const downloadPromise = page.waitForEvent('download')
      await panel.getByRole('button', { name: 'Download' }).click()
      const download = await downloadPromise
      expect(download.suggestedFilename()).toBe('e2e-upload.txt')
      const downloadPath = await download.path()
      if (!downloadPath) throw new Error('download has no path')
      expect(await readFile(downloadPath)).toEqual(uploadBytes)

      await panel
        .getByRole('button', { name: 'Delete e2e-upload.txt' })
        .click()
      const dialog = page.getByRole('dialog')
      await expect(dialog).toContainText('e2e-upload.txt')
      await dialog.getByRole('button', { name: 'Delete' }).click()
      await expect(
        panel.getByText('e2e-upload.txt', { exact: true }),
      ).toHaveCount(0)
    } finally {
      await deleteComputer(request, computerId)
    }
  })

  test('a chat without keep computer shows the computer-gone state in terminal and files', async ({
    page,
    request,
  }) => {
    await ensureProvider(request)
    await signInWithApiKey(page)
    const prompt = 'Say hello without keeping the computer'
    await createSessionFromComposer(page, prompt)
    await expect(
      page
        .getByRole('main')
        .getByText('Hello from the fake provider.', { exact: true }),
    ).toBeVisible()
    const sessionId = /\/sessions\/([^/]+)$/.exec(page.url())?.[1]
    expect(sessionId).toBeTruthy()

    try {
      const showPanel = page.getByRole('button', { name: 'Show panel' })
      if (await showPanel.isVisible()) await showPanel.click()
      const panel = page.getByRole('complementary', {
        name: 'Workspace panel',
      })
      await expect(panel).toBeVisible()
      await panel.getByRole('tab', { name: 'Terminal' }).click()
      await expect(
        panel.getByText(
          "This chat's computer was removed when the chat ended",
        ),
      ).toBeVisible({ timeout: 60_000 })
      await expect(
        panel.getByText(
          'Start a new chat with Options → Keep the computer after the run to keep its files and terminal',
        ),
      ).toBeVisible()

      await panel.getByRole('tab', { name: 'Files' }).click()
      await expect(
        panel.getByText(
          "This chat's computer was removed when the chat ended",
        ),
      ).toBeVisible()
      await expect(
        panel.getByText(
          'Start a new chat with Options → Keep the computer after the run to keep its files and terminal',
        ),
      ).toBeVisible()
    } finally {
      if (sessionId) await destroySessionComputer(request, sessionId)
    }
  })

  test('cancel stops an active run', async ({ page, request }) => {
    await ensureProvider(request)
    await signInWithApiKey(page)
    await createSessionFromComposer(page, 'slow-response please keep streaming')
    const sessionId = /\/sessions\/([^/]+)$/.exec(page.url())?.[1]

    await expect(
      page.getByRole('main').getByText(/Slow response from the fake provider/),
    ).toBeVisible()
    await page.getByRole('button', { name: 'Cancel' }).last().click()
    await expect(
      page.getByRole('main').getByText('Run cancelled', { exact: true }),
    ).toBeVisible()
    await expect(page.getByRole('button', { name: 'Cancel' })).toHaveCount(0)
    if (sessionId) await destroySessionComputer(request, sessionId)
  })

  test('a session over its spend cap ends with the budget exhausted notice', async ({
    page,
    request,
  }) => {
    await ensureProvider(request)
    await signInWithApiKey(page)
    const prompt = 'run-shell: echo budget-check'
    await createSessionFromComposer(page, prompt, '0.01')

    await expect(
      page.getByRole('main').getByText(prompt, { exact: true }),
    ).toBeVisible()
    await expect(
      page.getByRole('main').getByText('Budget exhausted', { exact: true }),
    ).toBeVisible()
  })

  test('computers page manages a persistent computer and its terminal', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const created = await request.post(
      `${cfg.baseURL}/v1/projects/default/computers`,
      {
        headers: authHeaders(),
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
    await page
      .getByRole('complementary', { name: 'Sidebar' })
      .getByRole('link', { name: 'Computers' })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/computers$/)

    const row = page
      .getByRole('main')
      .getByRole('row')
      .filter({ hasText: 'e2e-persistent-computer' })
    await expect(row).toBeVisible()
    await expect(
      page.getByRole('columnheader', { name: 'Running time' }),
    ).toBeVisible()
    await expect(
      row.getByRole('cell', { name: /^\d+ (s|min)$/ }),
    ).toBeVisible()
    await expect(row.getByText('running', { exact: true })).toBeVisible()
    await expect(row.getByText('Persistent', { exact: true })).toBeVisible()

    await row.getByRole('button', { name: 'Stop' }).click()
    await expect(row.getByText('stopped', { exact: true })).toBeVisible({
      timeout: 30_000,
    })

    await row.getByRole('button', { name: 'Start' }).click()
    await expect(row.getByText('running', { exact: true })).toBeVisible({
      timeout: 60_000,
    })
    await waitForComputerRunning(request, computer.id)

    await row.getByRole('link', { name: 'Terminal' }).click()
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

  test('create a computer from the form, use its terminal, stop, start and delete it', async ({
    page,
  }) => {
    await signInWithApiKey(page)
    await page
      .getByRole('complementary', { name: 'Sidebar' })
      .getByRole('link', { name: 'Computers' })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/computers$/)

    await page.getByRole('button', { name: 'New computer' }).click()
    const name = `e2e-form-${Date.now()}`
    await page.getByLabel('Name').fill(name)
    await page.getByLabel('Lifetime (seconds)').fill('7200')
    await page.getByRole('button', { name: 'Add variable' }).click()
    await page.getByLabel('Environment variable 1 name').fill('E2E_GREETING')
    await page.getByLabel('Environment variable 1 value').fill('e2e-env-42')
    const createRequestPromise = page.waitForRequest(
      (request) =>
        request.method() === 'POST' &&
        request.url().endsWith('/v1/projects/default/computers'),
    )
    await page.getByRole('button', { name: 'Create computer' }).click()
    const createRequest = await createRequestPromise
    const createBody = createRequest.postDataJSON() as {
      ttl_secs?: number
      persistent?: boolean
      env?: Record<string, string>
    }
    expect(createBody.ttl_secs).toBe(7200)
    expect(createBody.persistent).toBe(false)
    expect(createBody.env).toEqual({ E2E_GREETING: 'e2e-env-42' })

    const row = page
      .getByRole('main')
      .getByRole('row')
      .filter({ hasText: name })
    await expect(row).toBeVisible()
    await expect(row.getByText('running', { exact: true })).toBeVisible({
      timeout: 120_000,
    })
    await expect(row).toContainText(/[0-9]+h/)
    await expect(row.getByText('Persistent', { exact: true })).toHaveCount(0)

    await row.getByRole('link', { name: 'Terminal' }).click()
    await expect(page).toHaveURL(
      /\/p\/default\/computers\/.*\/terminal$/,
    )
    const terminalRows = page.locator('.xterm-rows')
    await expect(terminalRows).toBeVisible()
    await expect(terminalRows).toContainText(/[$#]/, { timeout: 30_000 })
    await page.locator('.xterm-screen').click()
    await page.keyboard.type('echo e2e-terminal-ok')
    await page.keyboard.press('Enter')
    await expect(terminalRows).toContainText('e2e-terminal-ok', {
      timeout: 30_000,
    })

    await page
      .getByRole('main')
      .getByRole('link', { name: 'Computers' })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/computers$/)
    const backRow = page
      .getByRole('main')
      .getByRole('row')
      .filter({ hasText: name })
    await expect(backRow).toBeVisible()
    await backRow.getByRole('button', { name: 'Stop' }).click()
    await expect(backRow.getByText('stopped', { exact: true })).toBeVisible({
      timeout: 30_000,
    })
    await backRow.getByRole('button', { name: 'Start' }).click()
    await expect(backRow.getByText('running', { exact: true })).toBeVisible({
      timeout: 60_000,
    })

    await backRow.getByRole('button', { name: 'Delete' }).click()
    const dialog = page.getByRole('dialog')
    await expect(dialog).toContainText(name)
    await dialog.getByRole('button', { name: 'Delete' }).click()
    await expect(
      page.getByRole('main').getByRole('row').filter({ hasText: name }),
    ).toHaveCount(0)
  })

  test('chats page lists costs and filters by status and title', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await ensureProvider(request)
    const prompt = `chats-page-${Date.now()} say hello`
    const session = await apiSession(request, {
      model: cfg.model,
      prompt,
    })
    await waitForRunCompleted(request, session.id)

    await signInWithApiKey(page)
    await page
      .getByRole('complementary', { name: 'Sidebar' })
      .getByRole('link', { name: 'Chats', exact: true })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/chats$/)
    await expect(page.getByRole('heading', { name: 'Chats' })).toBeVisible()

    const row = page.getByRole('main').locator('a', { hasText: prompt })
    await expect(row).toBeVisible()
    await expect(row).toContainText(cfg.model)
    await expect(row).toContainText(/\$[0-9]+\.[0-9]{2}/)
    await expect(row).not.toContainText('$0.00')

    await page.getByLabel('Search by title').fill('no-such-chat-title')
    await expect(row).toHaveCount(0)
    await page.getByLabel('Search by title').fill(prompt)
    await expect(row).toBeVisible()

    await page.getByLabel('Status').selectOption('failed')
    await expect(row).toHaveCount(0)
    await page.getByLabel('Status').selectOption('all')
    await expect(row).toBeVisible()

    if (session.computer_id) {
      const deleted = await request.delete(
        `${cfg.baseURL}/v1/computers/${session.computer_id}`,
        { headers: { Authorization: `Bearer ${cfg.apiKey}` } },
      )
      expect(deleted.status()).toBe(204)
    }
  })

  test('sessions list and session page fit a 380 px viewport', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await ensureProvider(request)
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
    await expect(
      page
        .getByRole('main')
        .getByText('Hello from the fake provider.', { exact: true }),
    ).toBeVisible()
    await expectNoHorizontalScroll(page)
  })

  function parseRgb(value: string): [number, number, number] {
    const match = value.match(/rgba?\(([^)]+)\)/)
    if (!match) throw new Error(`unexpected colour: ${value}`)
    const parts = match[1]!
      .split(/[,\s/]+/)
      .filter(Boolean)
      .map(Number)
    return [parts[0]!, parts[1]!, parts[2]!]
  }

  function relativeLuminance(value: string): number {
    const [r, g, b] = parseRgb(value).map((channel) => {
      const scaled = channel / 255
      return scaled <= 0.03928
        ? scaled / 12.92
        : ((scaled + 0.055) / 1.055) ** 2.4
    }) as [number, number, number]
    return 0.2126 * r + 0.7152 * g + 0.0722 * b
  }

  function contrastRatio(foreground: string, background: string): number {
    const lighter = Math.max(
      relativeLuminance(foreground),
      relativeLuminance(background),
    )
    const darker = Math.min(
      relativeLuminance(foreground),
      relativeLuminance(background),
    )
    return (lighter + 0.05) / (darker + 0.05)
  }

  test('appearance tone changes the accent and persists across reload', async ({
    page,
  }) => {
    await signInWithApiKey(page)
    await page
      .getByRole('complementary', { name: 'Sidebar' })
      .getByRole('link', { name: 'Settings' })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/settings$/)

    const accent = () =>
      page.evaluate(() =>
        getComputedStyle(document.documentElement)
          .getPropertyValue('--acc')
          .trim(),
      )
    expect(await accent()).toBe('#b3262b')

    await page.getByRole('button', { name: 'Steel' }).click()
    expect(await accent()).toBe('#6c9bd1')
    await page.reload()
    expect(await accent()).toBe('#6c9bd1')
    await expect(page.getByRole('button', { name: 'Steel' })).toHaveAttribute(
      'aria-pressed',
      'true',
    )
  })

  test('sign-in body text has contrast in light and dark', async ({ page }) => {
    const cfg = stack()
    for (const scheme of ['dark', 'light'] as const) {
      await page.emulateMedia({ colorScheme: scheme })
      await page.goto(cfg.baseURL)
      await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible()
      const styles = await page.evaluate(() => {
        const body = getComputedStyle(document.body)
        return { color: body.color, background: body.backgroundColor }
      })
      expect(
        contrastRatio(styles.color, styles.background),
        `${scheme} sign-in body contrast`,
      ).toBeGreaterThanOrEqual(4.5)
    }
  })

  test('phone layout shows bottom tabs and hides the sidebar', async ({
    page,
  }) => {
    await page.setViewportSize({ width: 380, height: 800 })
    await signInWithApiKey(page)
    await expect(
      page.getByRole('complementary', { name: 'Sidebar' }),
    ).toBeHidden()
    const phoneNav = page.getByRole('navigation', { name: 'Phone navigation' })
    await expect(phoneNav).toBeVisible()
    for (const name of ['Chat', 'Inbox', 'Goals', 'More']) {
      await expect(
        phoneNav.getByRole('link', { name: new RegExp(`^${name}`) }),
      ).toBeVisible()
    }
  })
  test('settings shell replaces the sidebar and keeps old links working', async ({
    page,
  }) => {
    const cfg = stack()
    await signInWithApiKey(page)
    await page
      .getByRole('complementary', { name: 'Sidebar' })
      .getByRole('link', { name: 'Chats', exact: true })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/chats$/)
    await page
      .getByRole('complementary', { name: 'Sidebar' })
      .getByRole('link', { name: 'Settings', exact: true })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/settings$/)
    await expect(
      page.getByRole('complementary', { name: 'Sidebar' }),
    ).toHaveCount(0)
    const nav = page.getByRole('complementary', {
      name: 'Settings navigation',
    })
    for (const label of [
      'Appearance',
      'API keys',
      'People',
      'Minions',
      'Secrets',
      'Models',
      'Integrations',
      'Audit log',
      'Model providers',
      'Nodes',
      'GitHub',
    ]) {
      await expect(
        nav.getByRole('link', { name: label, exact: true }),
      ).toBeVisible()
    }
    for (const group of ['You', 'Organisation', 'Instance']) {
      await expect(nav.getByText(group, { exact: true })).toBeVisible()
    }
    await expect(nav.getByText('Identity', { exact: true })).toHaveCount(0)
    await expect(nav.getByText('Only affects your account')).toHaveCount(0)
    await expect(
      nav.getByText('Shared by everyone in default'),
    ).toHaveCount(0)
    await expect(
      nav.getByText(
        'This installation: the machines, models and apps behind every organisation',
      ),
    ).toHaveCount(0)

    await page.getByRole('link', { name: '← Back to Factories' }).click()
    await expect(page).toHaveURL(/\/p\/default\/chats$/)

    await page.goto(`${cfg.baseURL}/p/default/settings/providers`)
    await expect(
      page.getByRole('heading', { name: 'Model providers' }),
    ).toBeVisible()
    await expect(
      page.getByRole('button', { name: 'Add provider' }),
    ).toBeVisible()

    await nav.getByRole('link', { name: 'Appearance', exact: true }).click()
    await expect(page).toHaveURL(/\/p\/default\/settings\/appearance$/)
    await expect(page.getByRole('button', { name: 'Steel' })).toBeVisible()

    await nav.getByRole('link', { name: 'API keys', exact: true }).click()
    await expect(
      page.getByRole('heading', { name: 'API keys' }),
    ).toBeVisible()
    await expect(
      page.getByRole('button', { name: 'New API key' }),
    ).toBeVisible()

    await nav.getByRole('link', { name: 'Secrets', exact: true }).click()
    await expect(
      page.getByRole('heading', { name: 'Secrets', exact: true }),
    ).toBeVisible()
    await expect(page.getByText(/Secrets never enter a computer/)).toBeVisible()

    await nav.getByRole('link', { name: 'Nodes', exact: true }).click()
    await expect(
      page.getByRole('heading', { name: 'Nodes', exact: true }),
    ).toBeVisible()
    await expect(
      page.getByRole('button', { name: 'Add a node' }),
    ).toBeVisible()

    await nav.getByRole('link', { name: 'Minions', exact: true }).click()
    await expect(page).toHaveURL(/\/p\/default\/settings\/minions$/)
    await expect(
      page.getByRole('heading', { name: 'Minions', exact: true }),
    ).toBeVisible()
    await expect(
      page.getByRole('button', { name: 'New minion' }),
    ).toBeVisible()

    await page.goto(`${cfg.baseURL}/p/default/minions`)
    await expect(page).toHaveURL(/\/p\/default\/settings\/minions$/)
    await expect(
      page.getByRole('heading', { name: 'Minions', exact: true }),
    ).toBeVisible()
  })

  test('people invite, accept, role change, team membership and removal', async ({
    page,
    browser,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const teamName = `e2e-team-${stamp}`
    const renamedTeam = `e2e-team-renamed-${stamp}`
    const email = `e2e-invitee-${stamp}@example.com`
    await signInWithApiKey(page)
    await page
      .getByRole('complementary', { name: 'Sidebar' })
      .getByRole('link', { name: 'Settings', exact: true })
      .click()
    const nav = page.getByRole('complementary', {
      name: 'Settings navigation',
    })
    await nav.getByRole('link', { name: 'People', exact: true }).click()
    await expect(page).toHaveURL(/\/p\/default\/settings\/people$/)
    await expect(page.getByRole('heading', { name: 'People' })).toBeVisible()

    const inviteeContext = await browser.newContext()
    const inviteePage = await inviteeContext.newPage()
    try {
      await page.getByRole('tab', { name: /^Teams/ }).click()
      await page.getByRole('button', { name: 'New team' }).click()
      await page.getByLabel('Team name').fill(teamName)
      await page.getByRole('button', { name: 'Create team' }).click()
      const teamCard = page.getByRole('group', { name: `Team ${teamName}` })
      await expect(
        teamCard.getByRole('heading', { name: teamName }),
      ).toBeVisible()
      await teamCard.getByRole('button', { name: 'Rename' }).click()
      await page.getByLabel('Rename team').fill(renamedTeam)
      await page.getByRole('button', { name: 'Save name' }).click()
      const renamedCard = page.getByRole('group', {
        name: `Team ${renamedTeam}`,
      })
      await expect(
        renamedCard.getByRole('heading', { name: renamedTeam }),
      ).toBeVisible()

      await page.getByRole('tab', { name: /^Invites/ }).click()
      await page.getByRole('button', { name: 'Invite', exact: true }).click()
      await page.getByLabel('Email').fill(email)
      await page.getByLabel('Role').selectOption('member')
      await page.getByRole('button', { name: 'Create invite' }).click()
      await expect(page.getByText(/No email is sent/)).toBeVisible()
      const acceptLinkInput = page.getByLabel('Accept link')
      const acceptUrl = await acceptLinkInput.inputValue()
      expect(acceptUrl).toContain('/accept-invite?token=')
      await expect(
        page.getByRole('row').filter({ hasText: email }),
      ).toBeVisible()

      await inviteePage.goto(acceptUrl)
      await expect(
        inviteePage.getByRole('heading', { name: 'Accept invite' }),
      ).toBeVisible()
      await inviteePage.getByLabel('Name').fill('E2E Invitee')
      await inviteePage.getByLabel('Password').fill('e2e-invitee-password')
      await inviteePage
        .getByRole('button', { name: 'Accept invite' })
        .click()
      await expect(inviteePage).toHaveURL(/\/p\/default$/)
      await expect(
        inviteePage.getByRole('heading', { name: 'What should we work on?' }),
      ).toBeVisible()

      await inviteePage.goto(`${cfg.baseURL}/p/default/settings`)
      const inviteeNav = inviteePage.getByRole('complementary', {
        name: 'Settings navigation',
      })
      await expect(
        inviteeNav.getByRole('link', { name: 'Appearance', exact: true }),
      ).toBeVisible()
      await expect(
        inviteeNav.getByRole('link', { name: 'People', exact: true }),
      ).toHaveCount(0)
      await expect(
        inviteeNav.getByRole('link', { name: 'Integrations', exact: true }),
      ).toBeVisible()
      await expect(
        inviteeNav.getByText('Organisation', { exact: true }),
      ).toBeVisible()
      await expect(
        inviteeNav.getByText('Shared by everyone in default'),
      ).toHaveCount(0)
      await expect(
        inviteeNav.getByRole('link', { name: 'GitHub', exact: true }),
      ).toHaveCount(0)
      await inviteePage.goto(`${cfg.baseURL}/p/default/settings/people`)
      await expect(
        inviteePage.getByRole('heading', { name: 'You do not have access' }),
      ).toBeVisible()

      await page.getByRole('tab', { name: /^Members/ }).click()
      const memberRow = page.getByRole('row').filter({ hasText: email })
      await expect(memberRow).toBeVisible()
      const roleSelect = page.getByLabel(`Organisation role for ${email}`)
      await expect(roleSelect).toHaveValue('member')
      await roleSelect.selectOption('admin')
      await expect(roleSelect).toHaveValue('admin')

      await inviteePage.goto(`${cfg.baseURL}/p/default/settings`)
      await expect(
        inviteeNav.getByRole('link', { name: 'People', exact: true }),
      ).toBeVisible()
      await inviteePage.goto(`${cfg.baseURL}/p/default/settings/people`)
      await expect(
        inviteePage.getByRole('heading', { name: 'People' }),
      ).toBeVisible()

      await page.getByRole('tab', { name: /^Teams/ }).click()
      const card = page.getByRole('group', { name: `Team ${renamedTeam}` })
      await card
        .getByLabel(`Add member to ${renamedTeam}`)
        .selectOption({ label: email })
      await card.getByRole('button', { name: 'Add member' }).click()
      await expect(card.getByText(email, { exact: true })).toBeVisible()

      await page.getByRole('tab', { name: /^Members/ }).click()
      await page.getByRole('button', { name: email, exact: true }).click()
      const drawer = page.getByRole('dialog', { name: 'E2E Invitee' })
      await expect(drawer.getByText(renamedTeam)).toBeVisible()
      await expect(drawer.getByText('inherits Admin')).toBeVisible()
      await drawer
        .getByRole('button', { name: 'Remove from organisation' })
        .click()
      const confirm = page.getByRole('dialog', {
        name: 'Remove from organisation?',
      })
      await expect(confirm).toContainText(email)
      await confirm.getByRole('button', { name: 'Remove', exact: true }).click()
      await expect(
        page.getByRole('row').filter({ hasText: email }),
      ).toHaveCount(0)

      await page.getByRole('tab', { name: /^Teams/ }).click()
      const finalCard = page.getByRole('group', {
        name: `Team ${renamedTeam}`,
      })
      await finalCard.getByRole('button', { name: 'Delete' }).click()
      const deleteDialog = page.getByRole('dialog', { name: 'Delete team?' })
      await deleteDialog
        .getByRole('button', { name: 'Delete team' })
        .click()
      await expect(
        page.getByRole('group', { name: `Team ${renamedTeam}` }),
      ).toHaveCount(0)
    } finally {
      await inviteeContext.close()
      const membersResponse = await request.get(`${cfg.baseURL}/v1/members`, {
        headers: authHeaders(),
      })
      if (membersResponse.ok()) {
        const body = (await membersResponse.json()) as {
          members: Array<{ user: string; email: string }>
        }
        const found = body.members.find((member) => member.email === email)
        if (found) {
          await request.delete(`${cfg.baseURL}/v1/members/${found.user}`, {
            headers: authHeaders(),
          })
        }
      }
      const teamsResponse = await request.get(`${cfg.baseURL}/v1/teams`, {
        headers: authHeaders(),
      })
      if (teamsResponse.ok()) {
        const body = (await teamsResponse.json()) as {
          teams: Array<{ id: string; name: string }>
        }
        for (const team of body.teams.filter(
          (item) => item.name === teamName || item.name === renamedTeam,
        )) {
          await request.delete(`${cfg.baseURL}/v1/teams/${team.id}`, {
            headers: authHeaders(),
          })
        }
      }
    }
  })

  test('people teams roles and invite validation and revoke', async ({
    page,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const teamName = `e2e-roles-${stamp}`
    const email = `e2e-pending-${stamp}@example.com`
    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/people`)
    await page.getByRole('tab', { name: /^Teams/ }).click()
    await page.getByRole('button', { name: 'New team' }).click()
    await page.getByLabel('Team name').fill(teamName)
    await page.getByRole('button', { name: 'Create team' }).click()
    const card = page.getByRole('group', { name: `Team ${teamName}` })
    await expect(card).toBeVisible()
    await card.getByLabel(`Role for ${teamName}`).selectOption('viewer')
    await card.getByRole('button', { name: 'Add role' }).click()
    await expect(
      card.getByRole('button', { name: /^Remove Viewer on / }),
    ).toBeVisible()
    await card.getByRole('button', { name: /^Remove Viewer on / }).click()
    await expect(card.getByText('No role for this team.')).toBeVisible()
    await card.getByRole('button', { name: 'Delete' }).click()
    await page
      .getByRole('dialog', { name: 'Delete team?' })
      .getByRole('button', { name: 'Delete team' })
      .click()
    await expect(page.getByRole('group', { name: `Team ${teamName}` })).toHaveCount(
      0,
    )

    await page.getByRole('tab', { name: /^Invites/ }).click()
    await page.getByRole('button', { name: 'Invite', exact: true }).click()
    await page.getByRole('button', { name: 'Create invite' }).click()
    await expect(page.getByText('Enter an email address.')).toBeVisible()
    await page.getByLabel('Email').fill('not-an-email')
    await page.getByRole('button', { name: 'Create invite' }).click()
    await expect(page.getByText('Enter a valid email address.')).toBeVisible()
    await page.getByLabel('Email').fill(email)
    await page.getByRole('button', { name: 'Create invite' }).click()
    await expect(page.getByText(/No email is sent/)).toBeVisible()
    const row = page.getByRole('row').filter({ hasText: email })
    await expect(row).toBeVisible()
    await row.getByRole('button', { name: 'Revoke' }).click()
    await expect(
      page.getByRole('row').filter({ hasText: email }),
    ).toHaveCount(0)
  })

  test('people service accounts and API keys', async ({ page }) => {
    const cfg = stack()
    const stamp = Date.now()
    const name = `e2e-bot-${stamp}`
    const renamed = `e2e-bot-renamed-${stamp}`
    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/people`)
    await page.getByRole('tab', { name: /^Service accounts/ }).click()
    await page.getByRole('button', { name: 'New service account' }).click()
    await page.getByLabel('Service account name').fill(name)
    await page.getByRole('button', { name: 'Create account' }).click()
    const card = page.getByRole('group', {
      name: `Service account ${name}`,
    })
    await expect(card).toBeVisible()
    await card.getByRole('button', { name: 'Rename' }).click()
    await page.getByLabel('Rename service account').fill(renamed)
    await page.getByRole('button', { name: 'Save name' }).click()
    const renamedCard = page.getByRole('group', {
      name: `Service account ${renamed}`,
    })
    await expect(renamedCard).toBeVisible()
    await renamedCard.getByRole('button', { name: 'API keys' }).click()
    const drawer = page.getByRole('dialog', { name: renamed })
    await expect(drawer.getByText('No active keys.')).toBeVisible()
    await drawer.getByLabel('Key name').fill('ci')
    await drawer.getByRole('button', { name: 'Create key' }).click()
    const keyInput = drawer.getByLabel('New API key')
    await expect(keyInput).toBeVisible()
    const key = await keyInput.inputValue()
    expect(key).toMatch(/^sf_/)
    await expect(drawer.getByText(/shown once/)).toBeVisible()
    await expect(drawer.getByText('ci', { exact: true })).toBeVisible()
    await drawer.getByRole('button', { name: 'Revoke' }).click()
    await expect(drawer.getByText('No active keys.')).toBeVisible()
    await expect(drawer.getByLabel('New API key')).toHaveCount(0)
    await drawer.getByRole('button', { name: 'Close' }).click()
    await renamedCard.getByRole('button', { name: 'Delete' }).click()
    const dialog = page.getByRole('dialog', {
      name: 'Delete service account?',
    })
    await dialog
      .getByRole('button', { name: 'Delete service account' })
      .click()
    await expect(
      page.getByRole('group', { name: `Service account ${renamed}` }),
    ).toHaveCount(0)
  })

  test('settings audit log filters and expands events', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const email = `e2e-audit-${Date.now()}@example.com`
    const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
      headers: authHeaders(),
      data: { email, role: 'viewer' },
    })
    expect(invited.status(), await invited.text()).toBe(201)
    const invite = (await invited.json()) as { id: string }
    try {
      await signInWithApiKey(page)
      await page
        .getByRole('complementary', { name: 'Sidebar' })
        .getByRole('link', { name: 'Settings', exact: true })
        .click()
      const nav = page.getByRole('complementary', {
        name: 'Settings navigation',
      })
      await nav.getByRole('link', { name: 'Audit log', exact: true }).click()
      await expect(page).toHaveURL(/\/p\/default\/settings\/audit$/)
      await expect(
        page.getByRole('heading', { name: 'Audit log', exact: true }),
      ).toBeVisible()
      const row = page
        .getByRole('row')
        .filter({ hasText: 'member.invited' })
        .filter({ hasText: invite.id })
        .first()
      await expect(row).toBeVisible()
      await row.click()
      await expect(page.getByText('Event id')).toBeVisible()
      await expect(page.locator('pre').filter({ hasText: email })).toBeVisible()
      await page.getByLabel('Action').fill('member.invited')
      await page.getByRole('button', { name: 'Apply filters' }).click()
      await expect(
        page.getByRole('row').filter({ hasText: invite.id }),
      ).toBeVisible()
    } finally {
      await request.delete(`${cfg.baseURL}/v1/invites/${invite.id}`, {
        headers: authHeaders(),
      })
    }
  })

  test('settings on a phone drills in from More', async ({ page }) => {
    await page.setViewportSize({ width: 380, height: 800 })
    await signInWithApiKey(page)
    const phoneNav = page.getByRole('navigation', { name: 'Phone navigation' })
    await phoneNav.getByRole('link', { name: 'More' }).click()
    await expect(page).toHaveURL(/\/p\/default\/more$/)
    await page.getByRole('link', { name: 'Settings', exact: true }).click()
    await expect(page).toHaveURL(/\/p\/default\/settings$/)
    await expect(
      page.getByRole('heading', { name: 'Settings', exact: true }),
    ).toBeVisible()
    await expect(
      page.getByRole('complementary', { name: 'Settings navigation' }),
    ).toBeHidden()
    await page.getByRole('link', { name: 'People', exact: true }).click()
    await expect(page).toHaveURL(/\/p\/default\/settings\/people$/)
    await expect(page.getByRole('link', { name: '← Settings' })).toBeVisible()
    await expect(page.getByRole('heading', { name: 'People' })).toBeVisible()
    await expectNoHorizontalScroll(page)
    await page.getByRole('link', { name: '← Settings' }).click()
    await expect(page).toHaveURL(/\/p\/default\/settings$/)
    await expect(
      page.getByRole('link', { name: 'Appearance', exact: true }),
    ).toBeVisible()
  })

  test('secrets personal create, edit and delete never show the value', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const name = `E2E_PERSONAL_${stamp}`
    const marker = `MARKER-e2e-personal-secret-${stamp}`
    const updatedHost = `updated${stamp}.example.com`
    try {
      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/settings/secrets`)
      await expect(
        page.getByRole('heading', { name: 'Secrets', exact: true }),
      ).toBeVisible()
      await expect(page.getByText(/Secrets never enter a computer/)).toBeVisible()

      await page.getByRole('button', { name: 'New secret' }).click()
      await page.getByLabel('Name', { exact: true }).fill(name)
      await page.getByLabel('Value', { exact: true }).fill(marker)
      await page.getByLabel('Hosts', { exact: true }).fill('api.example.com')
      await page.getByRole('button', { name: 'Create secret' }).click()

      const card = page.getByRole('group', { name: `Secret ${name}` })
      await expect(card).toBeVisible()
      await expect(card.getByText('api.example.com', { exact: true })).toBeVisible()
      await expect(card.getByText('Bearer', { exact: true })).toBeVisible()
      await expect(card.getByText('never', { exact: true })).toBeVisible()
      await expect(page.getByLabel('Value', { exact: true })).toHaveCount(0)
      expect(await pageLeaksValue(page, marker)).toBe(false)

      const listed = await request.get(
        `${cfg.baseURL}/v1/secrets?owner=me`,
        { headers: authHeaders() },
      )
      expect(listed.status(), await listed.text()).toBe(200)
      const listText = await listed.text()
      expect(listText).toContain(name)
      expect(listText).not.toContain(marker)

      await card.getByRole('button', { name: 'Edit' }).click()
      await expect(page.getByLabel('Name', { exact: true })).toBeDisabled()
      await expect(page.getByLabel('Value', { exact: true })).toHaveValue('')
      await expect(
        page.getByText('Leave empty to keep the current value.'),
      ).toBeVisible()
      await page.getByLabel('Hosts', { exact: true }).fill(updatedHost)
      await page.getByRole('button', { name: 'Header' }).click()
      await page.getByLabel('Header name').fill('x-api-key')
      await page.getByLabel('Prefix (optional)').fill('Token ')
      await page.getByRole('button', { name: 'Save changes' }).click()

      await expect(card.getByText(updatedHost, { exact: true })).toBeVisible()
      await expect(
        card.getByText('Header x-api-key with prefix "Token "', {
          exact: true,
        }),
      ).toBeVisible()
      expect(await pageLeaksValue(page, marker)).toBe(false)
      const listedAfterEdit = await request.get(
        `${cfg.baseURL}/v1/secrets?owner=me`,
        { headers: authHeaders() },
      )
      const editText = await listedAfterEdit.text()
      expect(editText).toContain(updatedHost)
      expect(editText).not.toContain(marker)

      await card.getByRole('button', { name: 'Delete' }).click()
      const dialog = page.getByRole('dialog', { name: 'Delete secret?' })
      await expect(dialog).toContainText(name)
      await dialog.getByRole('button', { name: 'Delete secret' }).click()
      await expect(card).toHaveCount(0)
      const listedAfterDelete = await request.get(
        `${cfg.baseURL}/v1/secrets?owner=me`,
        { headers: authHeaders() },
      )
      expect(await listedAfterDelete.text()).not.toContain(name)
    } finally {
      await deleteSecretsNamed(request, 'me', name)
    }
  })

  test('organisation secrets show for an owner and are hidden from members', async ({
    page,
    browser,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const name = `E2E_ORG_${stamp}`
    const marker = `MARKER-e2e-org-secret-${stamp}`
    const personalMarker = `MARKER-e2e-personal-override-${stamp}`
    const email = `e2e-secrets-member-${stamp}@example.com`
    const context = await browser.newContext()
    try {
      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/settings/secrets`)
      await page.getByRole('tab', { name: /^Organisation/ }).click()
      await page.getByRole('button', { name: 'New secret' }).click()
      await page.getByLabel('Name', { exact: true }).fill(name)
      await page.getByLabel('Value', { exact: true }).fill(marker)
      await page.getByLabel('Hosts', { exact: true }).fill('api.example.org')
      await page.getByRole('button', { name: 'Basic auth' }).click()
      await page.getByLabel('Username').fill('git')
      await page.getByRole('button', { name: 'Create secret' }).click()

      const orgCard = page.getByRole('group', { name: `Secret ${name}` })
      await expect(orgCard).toBeVisible()
      await expect(
        orgCard.getByText('Basic auth as git', { exact: true }),
      ).toBeVisible()
      expect(await pageLeaksValue(page, marker)).toBe(false)

      await page.getByRole('tab', { name: /^Personal/ }).click()
      await page.getByRole('button', { name: 'New secret' }).click()
      await page.getByLabel('Name', { exact: true }).fill(name)
      await page.getByLabel('Value', { exact: true }).fill(personalMarker)
      await page.getByLabel('Hosts', { exact: true }).fill('personal.example.org')
      await page.getByRole('button', { name: 'Create secret' }).click()
      await expect(
        page.getByRole('group', { name: `Secret ${name}` }),
      ).toBeVisible()

      await page.getByRole('tab', { name: /^Organisation/ }).click()
      await expect(orgCard).toBeVisible()
      await expect(
        orgCard.getByText('overridden by your personal secret', {
          exact: true,
        }),
      ).toBeVisible()
      const orgListed = await request.get(
        `${cfg.baseURL}/v1/secrets?owner=org`,
        { headers: authHeaders() },
      )
      expect(orgListed.status(), await orgListed.text()).toBe(200)
      const orgListText = await orgListed.text()
      expect(orgListText).not.toContain(marker)
      expect(orgListText).not.toContain(personalMarker)

      const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
        headers: authHeaders(),
        data: { email, role: 'member' },
      })
      expect(invited.status(), await invited.text()).toBe(201)
      const invite = (await invited.json()) as { token: string }
      const memberPage = await context.newPage()
      await memberPage.goto(
        `${cfg.baseURL}/accept-invite?token=${invite.token}`,
      )
      await expect(
        memberPage.getByRole('heading', { name: 'Accept invite' }),
      ).toBeVisible()
      await memberPage.getByLabel('Name').fill('Secret Checker')
      await memberPage
        .getByLabel('Password')
        .fill('e2e-secrets-password')
      await memberPage.getByRole('button', { name: 'Accept invite' }).click()
      await expect(memberPage).toHaveURL(/\/p\/default$/)

      await memberPage.goto(`${cfg.baseURL}/p/default/settings/secrets`)
      await expect(
        memberPage.getByRole('heading', { name: 'Secrets', exact: true }),
      ).toBeVisible()
      await expect(
        memberPage.getByRole('tab', { name: /^Personal/ }),
      ).toBeVisible()
      await expect(
        memberPage.getByRole('tab', { name: /^Organisation/ }),
      ).toHaveCount(0)
      await expect(
        memberPage.getByText('No personal secrets yet.'),
      ).toBeVisible()
      expect(await pageLeaksValue(memberPage, marker)).toBe(false)
    } finally {
      await context.close()
      const membersResponse = await request.get(
        `${cfg.baseURL}/v1/members`,
        { headers: authHeaders() },
      )
      if (membersResponse.ok()) {
        const body = (await membersResponse.json()) as {
          members: Array<{ user: string; email: string }>
        }
        const found = body.members.find((member) => member.email === email)
        if (found) {
          await request.delete(`${cfg.baseURL}/v1/members/${found.user}`, {
            headers: authHeaders(),
          })
        }
      }
      await deleteSecretsNamed(request, 'org', name)
      await deleteSecretsNamed(request, 'me', name)
    }
  })

  test('api keys create with a one-time key and revoke', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const name = `e2e-key-${stamp}`
    try {
      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/settings/api-keys`)
      await expect(
        page.getByRole('heading', { name: 'API keys' }),
      ).toBeVisible()
      const sessionCard = page
        .getByRole('group')
        .filter({ hasText: 'this session' })
      await expect(sessionCard).toHaveCount(1)

      await page.getByRole('button', { name: 'New API key' }).click()
      await page.getByLabel('Key name').fill(name)
      await page.getByRole('button', { name: 'Create key' }).click()
      const newKeyInput = page.getByLabel('New API key')
      await expect(newKeyInput).toBeVisible()
      const key = await newKeyInput.inputValue()
      expect(key).toMatch(/^sf_/)
      await expect(
        page.getByText(
          'This key is shown once. Copy it now; it cannot be viewed again.',
        ),
      ).toBeVisible()

      const card = page.getByRole('group', { name: `API key ${name}` })
      await expect(card).toBeVisible()
      await expect(
        card.getByText('this session', { exact: true }),
      ).toHaveCount(0)
      const listed = await request.get(`${cfg.baseURL}/v1/api-keys`, {
        headers: authHeaders(),
      })
      expect(listed.status(), await listed.text()).toBe(200)
      const listText = await listed.text()
      expect(listText).toContain(`"name":"${name}"`)
      expect(listText).not.toContain(key)

      await card.getByRole('button', { name: 'Revoke' }).click()
      const dialog = page.getByRole('dialog', { name: 'Revoke API key?' })
      await expect(dialog).toContainText(name)
      await dialog.getByRole('button', { name: 'Revoke key' }).click()
      await expect(card).toHaveCount(0)
      const after = await request.get(`${cfg.baseURL}/v1/api-keys`, {
        headers: authHeaders(),
      })
      expect(await after.text()).not.toContain(`"name":"${name}"`)
      const whoami = await request.get(`${cfg.baseURL}/v1/whoami`, {
        headers: { Authorization: `Bearer ${key}` },
      })
      expect(whoami.status()).toBe(401)
    } finally {
      await deleteOwnApiKeysNamed(request, name)
    }
  })

  test('secrets and API keys pages fit a 380 px viewport', async ({ page }) => {
    const cfg = stack()
    await page.setViewportSize({ width: 380, height: 800 })
    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/secrets`)
    await expect(
      page.getByRole('heading', { name: 'Secrets', exact: true }),
    ).toBeVisible()
    await expectNoHorizontalScroll(page)
    await page.getByRole('button', { name: 'New secret' }).click()
    await expectNoHorizontalScroll(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/api-keys`)
    await expect(
      page.getByRole('heading', { name: 'API keys' }),
    ).toBeVisible()
    await expectNoHorizontalScroll(page)
  })

  test('nodes page lists the stack node and an owner creates a join token with command', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const host = new URL(cfg.baseURL).host
    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/nodes`)
    await expect(
      page.getByRole('heading', { name: 'Nodes', exact: true }),
    ).toBeVisible()
    await expect(
      page.getByText(
        "A node is a machine that runs computers for agents. Each session's microVM starts on one of these.",
      ),
    ).toBeVisible()
    await expect(
      page.getByRole('heading', { name: 'default', exact: true }),
    ).toBeVisible()
    await expect(page.getByText('Instance pool', { exact: true })).toBeVisible()
    await expect(page.getByText('online', { exact: true }).first()).toBeVisible()
    await expect(page.getByText(/of 64 vCPUs free/).first()).toBeVisible()
    await expect(page.getByText('different version', { exact: true })).toHaveCount(
      0,
    )
    await saveNodesShots(page, 'nodes-list')

    const listed = await request.get(`${cfg.baseURL}/v1/nodes`, {
      headers: authHeaders(),
    })
    expect(listed.status(), await listed.text()).toBe(200)
    const listedBody = (await listed.json()) as {
      pools: Array<{ id: string; nodes: Array<{ id: string }> }>
    }
    const pool = listedBody.pools[0]
    expect(pool).toBeTruthy()
    expect(await listed.text()).not.toContain('secret_sha256')

    await page.getByRole('button', { name: 'Add a node' }).click()
    const tokenInput = page.getByLabel('Join token')
    await expect(tokenInput).toBeVisible()
    const token = await tokenInput.inputValue()
    expect(token).toMatch(/^[0-9a-f]{64}$/)
    await expect(
      page.getByText(/This token is shown once/),
    ).toBeVisible()
    const command = page.getByLabel('Node join command')
    await expect(command).toContainText(
      `--url ws://${host}/v1/node/connect`,
    )
    await expect(command).toContainText(token)
    await expect(page.getByRole('button', { name: 'Copy token' })).toBeVisible()
    await expect(
      page.getByRole('button', { name: 'Copy command' }),
    ).toBeVisible()

    const tokens = await request.get(
      `${cfg.baseURL}/v1/pools/${pool?.id}/join-tokens`,
      { headers: authHeaders() },
    )
    expect(tokens.status(), await tokens.text()).toBe(200)
    const tokensText = await tokens.text()
    expect(tokensText).not.toContain(token)
    expect(tokensText).toContain('"join_tokens"')

    await page.setViewportSize({ width: 380, height: 800 })
    await expectNoHorizontalScroll(page)
    await page.setViewportSize({ width: 1280, height: 900 })
    await saveNodesShots(page, 'nodes-join-token')
    await page.getByRole('button', { name: 'Done' }).click()
    await expect(page.getByLabel('Join token')).toHaveCount(0)
  })

  test('nodes page hides add a node from a member', async ({
    browser,
    request,
  }) => {
    const cfg = stack()
    const email = `e2e-nodes-member-${Date.now()}@example.com`
    const context = await browser.newContext()
    try {
      const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
        headers: authHeaders(),
        data: { email, role: 'member' },
      })
      expect(invited.status(), await invited.text()).toBe(201)
      const invite = (await invited.json()) as { token: string }
      const memberPage = await context.newPage()
      await memberPage.goto(
        `${cfg.baseURL}/accept-invite?token=${invite.token}`,
      )
      await expect(
        memberPage.getByRole('heading', { name: 'Accept invite' }),
      ).toBeVisible()
      await memberPage.getByLabel('Name').fill('Node Reader')
      await memberPage
        .getByLabel('Password')
        .fill('e2e-nodes-password')
      await memberPage.getByRole('button', { name: 'Accept invite' }).click()
      await expect(memberPage).toHaveURL(/\/p\/default$/)

      await memberPage.goto(`${cfg.baseURL}/p/default/settings/nodes`)
      await expect(
        memberPage.getByRole('heading', { name: 'Nodes', exact: true }),
      ).toBeVisible()
      await expect(
        memberPage.getByRole('heading', { name: 'default', exact: true }),
      ).toBeVisible()
      await expect(
        memberPage.getByText('online', { exact: true }).first(),
      ).toBeVisible()
      await expect(
        memberPage.getByRole('button', { name: 'Add a node' }),
      ).toHaveCount(0)
      await saveNodesShots(memberPage, 'nodes-member')
    } finally {
      await context.close()
      const membersResponse = await request.get(
        `${cfg.baseURL}/v1/members`,
        { headers: authHeaders() },
      )
      if (membersResponse.ok()) {
        const body = (await membersResponse.json()) as {
          members: Array<{ user: string; email: string }>
        }
        const found = body.members.find((member) => member.email === email)
        if (found) {
          await request.delete(`${cfg.baseURL}/v1/members/${found.user}`, {
            headers: authHeaders(),
          })
        }
      }
    }
  })

  test('minions owner creates edits each section adds a secret grants a team and locks', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const teamName = `minions-team-${stamp}`
    const minionName = `minion-${stamp}`
    const secretName = `E2E_MINION_${stamp}`
    const secretMarker = `MARKER-minion-secret-${stamp}`
    const instructions = `Standing instruction ${stamp}`
    let serviceAccountId: string | null = null
    let teamId: string | null = null
    try {
      await ensureProvider(request)
      const teamResponse = await request.post(`${cfg.baseURL}/v1/teams`, {
        headers: authHeaders(),
        data: { name: teamName },
      })
      expect(teamResponse.status(), await teamResponse.text()).toBe(201)
      teamId = ((await teamResponse.json()) as { id: string }).id
      const orgSecretResponse = await request.post(
        `${cfg.baseURL}/v1/secrets?owner=org`,
        {
          headers: authHeaders(),
          data: {
            name: secretName,
            value: `org-${secretMarker}`,
            hosts: ['api.example.com'],
            injection: {
              kind: 'header',
              header: 'authorization',
              prefix: 'Bearer ',
            },
          },
        },
      )
      expect(
        orgSecretResponse.status(),
        await orgSecretResponse.text(),
      ).toBe(201)

      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/settings/minions`)
      await expect(
        page.getByRole('heading', { name: 'Minions', exact: true }),
      ).toBeVisible()
      await expect(
        page.getByRole('group', { name: 'Minion Default' }),
      ).toBeVisible()
      await saveShots(page, 'minions-list')

      await page.getByRole('button', { name: 'New minion' }).click()
      const newForm = page
        .locator('form')
        .filter({ has: page.getByRole('button', { name: 'Create minion' }) })
      await newForm.getByLabel('Name', { exact: true }).fill(minionName)
      await newForm.getByLabel('Description', { exact: true }).fill('Builds releases')
      await page.getByRole('button', { name: 'Default model' }).click()
      await page
        .getByRole('option', { name: cfg.model, exact: true })
        .click()
      await saveShots(page, 'minion-new-form')
      await page.getByRole('button', { name: 'Create minion' }).click()
      await expect(page).toHaveURL(
        /\/p\/default\/settings\/minions\/mnn_[0-9a-f]+$/,
      )
      const minionId = page.url().split('/').pop() ?? ''
      expect(minionId).toBeTruthy()
      const created = await getMinionViaApi(request, minionId)
      serviceAccountId = created.service_account_id
      await expect(
        page.getByRole('heading', { name: minionName, exact: true }),
      ).toBeVisible()

      await page
        .getByLabel('Description', { exact: true })
        .fill('Builds and ships releases')
      await page.getByLabel('Standing instructions').fill(instructions)
      await expect(page.getByText(/\/ 20000/)).toBeVisible()
      await saveSection(page, 'Save general')
      await saveShots(page, 'minion-general')

      const accessSelect = page.getByLabel('Add person or team')
      await accessSelect.selectOption({ label: teamName })
      await page.getByRole('button', { name: 'Add access' }).click()
      await expect(
        page.getByText(teamName, { exact: true }),
      ).toBeVisible()
      await saveShots(page, 'minion-access')

      await page.getByLabel('Image').fill('ghcr.io/acme/dev:1')
      await page.getByLabel('vCPUs').fill('0')
      await page.getByRole('button', { name: 'Save computers' }).click()
      await expect(
        page.getByText('vcpus must be between 1 and 64'),
      ).toBeVisible()
      await page.getByLabel('vCPUs').fill('4')
      await page.getByLabel('Memory (MiB)').fill('1024')
      await page.getByLabel('Disk (GiB)').fill('5')
      await page.getByRole('button', { name: 'Deny all' }).click()
      await page.getByLabel('Allow hosts').fill('example.com')
      await saveSection(page, 'Save computers')
      await saveShots(page, 'minion-computers')

      await page.getByRole('button', { name: 'New secret' }).click()
      const secretForm = page
        .locator('form')
        .filter({ has: page.getByRole('button', { name: 'Create secret' }) })
      await secretForm.getByLabel('Name', { exact: true }).fill(secretName)
      await secretForm.getByLabel('Value', { exact: true }).fill(secretMarker)
      await secretForm
        .getByLabel('Hosts', { exact: true })
        .fill('api.example.com')
      await page.getByRole('button', { name: 'Create secret' }).click()
      const secretCard = page.getByRole('group', {
        name: `Secret ${secretName}`,
      })
      await expect(secretCard).toBeVisible()
      await expect(
        page.getByText("overridden by this minion's secret"),
      ).toBeVisible()
      expect(await pageLeaksValue(page, secretMarker)).toBe(false)
      await saveShots(page, 'minion-secrets')

      await page.getByLabel('Add editor').selectOption({ label: cfg.email })
      await page.getByRole('button', { name: 'Add editor' }).click()
      await expect(
        page.getByRole('button', { name: `Remove editor ${cfg.email}` }),
      ).toBeVisible()
      const lockSwitch = page.getByRole('switch', { name: 'Lock minion' })
      await expect(lockSwitch).toHaveAttribute('aria-checked', 'false')
      await lockSwitch.click()
      await expect(lockSwitch).toHaveAttribute('aria-checked', 'true')
      await saveShots(page, 'minion-locked')

      const saved = await getMinionViaApi(request, minionId)
      expect(saved.locked).toBe(true)
      expect(saved.default_model).toBe(cfg.model)
      expect(saved.instructions).toBe(instructions)
      expect(
        saved.access.some(
          (entry) =>
            entry.subject_kind === 'team' && entry.display_name === teamName,
        ),
      ).toBe(true)
      expect(
        saved.access.some((entry) => entry.subject_kind === 'user'),
      ).toBe(true)
      expect(saved.computer.image).toBe('ghcr.io/acme/dev:1')
      expect(saved.computer.resources).toEqual({
        vcpus: 4,
        memory_mib: 1024,
        disk_gib: 5,
      })
      expect(saved.computer.egress).toEqual({
        default: 'deny',
        allow_hosts: ['example.com'],
        deny_hosts: [],
      })
      expect(
        saved.editors.some((editor) => editor.display_name === cfg.email),
      ).toBe(true)

      const minions = await listMinionsViaApi(request)
      const defaultMinion = minions.find((minion) => minion.is_default)
      expect(defaultMinion).toBeTruthy()
      await page.goto(
        `${cfg.baseURL}/p/default/settings/minions/${defaultMinion?.id}`,
      )
      await expect(
        page.getByRole('heading', { name: 'Default', exact: true }),
      ).toBeVisible()
      await expect(page.getByLabel('Name', { exact: true })).toBeDisabled()
      await expect(
        page.getByText('The Default minion cannot be renamed.'),
      ).toBeVisible()
      await expect(
        page.getByRole('heading', { name: 'Danger' }),
      ).toHaveCount(0)
      await expect(
        page.getByRole('button', { name: 'Delete minion' }),
      ).toHaveCount(0)
      await saveShots(page, 'minion-default')

      await page.goto(
        `${cfg.baseURL}/p/default/settings/minions/${minionId}`,
      )
      await expect(
        page.getByRole('heading', { name: minionName, exact: true }),
      ).toBeVisible()
      await page.getByRole('button', { name: 'Delete minion' }).click()
      const dialog = page.getByRole('dialog', { name: 'Delete minion?' })
      await expect(dialog).toContainText(minionName)
      await saveShots(page, 'minion-delete-dialog')
      await dialog.getByRole('button', { name: 'Delete minion' }).click()
      await expect(page).toHaveURL(
        /\/p\/default\/settings\/minions$/,
      )
      await expect(
        page.getByRole('group', { name: `Minion ${minionName}` }),
      ).toHaveCount(0)
    } finally {
      if (serviceAccountId) {
        await deleteSecretsNamed(
          request,
          `service_account:${serviceAccountId}`,
          secretName,
        ).catch(() => undefined)
      }
      await deleteSecretsNamed(request, 'org', secretName).catch(
        () => undefined,
      )
      for (const minion of await listMinionsViaApi(request).catch(() => [])) {
        if (minion.name === minionName) {
          await deleteMinionViaApi(request, minion.id).catch(() => undefined)
        }
      }
      if (teamId) {
        await request
          .delete(`${cfg.baseURL}/v1/teams/${teamId}`, {
            headers: authHeaders(),
          })
          .catch(() => undefined)
      }
    }
  })

  test('a chat started with Run as a minion shows it and records the minion as creator', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const minionName = `run-as-${stamp}`
    const minion = await createMinionViaApi(request, {
      name: minionName,
      description: 'Runs chats for the test',
      default_model: cfg.model,
    })
    let sessionId: string | null = null
    try {
      await ensureProvider(request)
      await signInWithApiKey(page)
      await page.getByRole('button', { name: /Options/ }).click()
      const runAs = page.getByLabel('Run as')
      await expect(
        runAs.locator('option').filter({ hasText: minionName }),
      ).toHaveCount(1)
      await runAs.selectOption({ label: minionName })
      const modelChip = page.getByRole('button', { name: 'Model' })
      await expect(modelChip).toContainText(cfg.model)
      await page
        .getByLabel('Prompt')
        .fill(`Say hello as ${minionName}`)
      const requestPromise = page.waitForRequest(
        (request) =>
          request.method() === 'POST' &&
          request.url().endsWith('/v1/projects/default/sessions'),
      )
      await page.getByRole('button', { name: 'Send' }).click()
      const sessionRequest = await requestPromise
      const body = sessionRequest.postDataJSON() as {
        minion?: string
        model?: string
      }
      expect(body.minion).toBe(minion.id)
      expect(body.model).toBe(cfg.model)
      await expect(page).toHaveURL(/\/p\/default\/sessions\/ses_/)
      sessionId = /\/sessions\/([^/]+)$/.exec(page.url())?.[1] ?? null
      await expect(
        page.getByRole('main').getByText('Hello from the fake provider.', {
          exact: true,
        }),
      ).toBeVisible()
      await expect(page.getByText(`as ${minionName}`, { exact: true })).toBeVisible()
      await saveShots(page, 'chat-as-minion')
      expect(sessionId).toBeTruthy()
      const sessionResponse = await request.get(
        `${cfg.baseURL}/v1/sessions/${sessionId}`,
        { headers: authHeaders() },
      )
      expect(sessionResponse.status(), await sessionResponse.text()).toBe(200)
      const session = (await sessionResponse.json()) as {
        created_by: { kind: string; id: string }
      }
      expect(session.created_by).toEqual({
        kind: 'service_account',
        id: minion.service_account_id,
      })
      await expect(page.getByPlaceholder('Chat ended')).toBeVisible()
    } finally {
      if (sessionId) await destroySessionComputer(request, sessionId)
      await deleteMinionViaApi(request, minion.id).catch(() => undefined)
    }
  })

  test('a member sees only minions they may use and cannot edit them', async ({
    browser,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const email = `e2e-minion-member-${stamp}@example.com`
    const sharedName = `shared-${stamp}`
    const hiddenName = `hidden-${stamp}`
    const shared = await createMinionViaApi(request, {
      name: sharedName,
      description: 'Shared with one member',
      default_model: cfg.model,
    })
    const hidden = await createMinionViaApi(request, {
      name: hiddenName,
      description: 'Not shared',
      default_model: cfg.model,
    })
    const context = await browser.newContext()
    try {
      await ensureProvider(request)
      const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
        headers: authHeaders(),
        data: { email, role: 'member' },
      })
      expect(invited.status(), await invited.text()).toBe(201)
      const invite = (await invited.json()) as { token: string }
      const memberPage = await context.newPage()
      await memberPage.goto(
        `${cfg.baseURL}/accept-invite?token=${invite.token}`,
      )
      await expect(
        memberPage.getByRole('heading', { name: 'Accept invite' }),
      ).toBeVisible()
      await memberPage.getByLabel('Name').fill('Minion Member')
      await memberPage
        .getByLabel('Password')
        .fill('e2e-minions-password')
      await memberPage
        .getByRole('button', { name: 'Accept invite' })
        .click()
      await expect(memberPage).toHaveURL(/\/p\/default$/)

      const membersResponse = await request.get(`${cfg.baseURL}/v1/members`, {
        headers: authHeaders(),
      })
      expect(membersResponse.status(), await membersResponse.text()).toBe(200)
      const members = (await membersResponse.json()) as {
        members: Array<{ user: string; email: string }>
      }
      const member = members.members.find((entry) => entry.email === email)
      expect(member).toBeTruthy()
      const grant = await request.put(
        `${cfg.baseURL}/v1/minions/${shared.id}/access/user/${member?.user}`,
        { headers: authHeaders() },
      )
      expect(grant.status(), await grant.text()).toBe(204)

      await memberPage.goto(
        `${cfg.baseURL}/p/default/settings/minions`,
      )
      await expect(
        memberPage.getByRole('heading', { name: 'Minions', exact: true }),
      ).toBeVisible()
      await expect(
        memberPage.getByRole('group', { name: 'Minion Default' }),
      ).toBeVisible()
      await expect(
        memberPage.getByRole('group', { name: `Minion ${sharedName}` }),
      ).toBeVisible()
      await expect(
        memberPage.getByRole('group', { name: `Minion ${hiddenName}` }),
      ).toHaveCount(0)
      await saveShots(memberPage, 'minions-member-list')

      await memberPage
        .getByRole('group', { name: `Minion ${sharedName}` })
        .getByRole('link')
        .click()
      await expect(
        memberPage.getByRole('heading', { name: sharedName, exact: true }),
      ).toBeVisible()
      await expect(
        memberPage
          .getByText('You can use this minion but not change it.', {
            exact: true,
          })
          .first(),
      ).toBeVisible()
      await expect(
        memberPage.getByLabel('Name', { exact: true }),
      ).toBeDisabled()
      await expect(
        memberPage.getByRole('button', { name: 'Save general' }),
      ).toHaveCount(0)
      await expect(
        memberPage.getByRole('button', { name: 'Add access' }),
      ).toHaveCount(0)
      await expect(
        memberPage.getByRole('button', { name: 'New secret' }),
      ).toHaveCount(0)
      await expect(
        memberPage.getByRole('switch', { name: 'Lock minion' }),
      ).toBeDisabled()
      await expect(
        memberPage.getByRole('button', { name: 'Delete minion' }),
      ).toBeDisabled()
      await saveShots(memberPage, 'minions-member-readonly')

      await memberPage.goto(`${cfg.baseURL}/p/default`)
      await memberPage.getByRole('button', { name: /Options/ }).click()
      const runAs = memberPage.getByLabel('Run as')
      await expect(
        runAs.locator('option').filter({ hasText: sharedName }),
      ).toHaveCount(1)
      await expect(
        runAs.locator('option').filter({ hasText: hiddenName }),
      ).toHaveCount(0)
      await expect(
        runAs.locator('option').filter({ hasText: 'Default' }),
      ).toHaveCount(1)
      await runAs.selectOption({ label: sharedName })
      const modelChip = memberPage.getByRole('button', { name: 'Model' })
      await expect(modelChip).toContainText(cfg.model)
      await expect(modelChip).toBeDisabled()
      await saveShots(memberPage, 'composer-run-as-member')
      await expectNoHorizontalScroll(memberPage)
    } finally {
      await context.close()
      await deleteMinionViaApi(request, shared.id).catch(() => undefined)
      await deleteMinionViaApi(request, hidden.id).catch(() => undefined)
      const membersResponse = await request.get(`${cfg.baseURL}/v1/members`, {
        headers: authHeaders(),
      })
      if (membersResponse.ok()) {
        const body = (await membersResponse.json()) as {
          members: Array<{ user: string; email: string }>
        }
        const found = body.members.find((entry) => entry.email === email)
        if (found) {
          await request.delete(
            `${cfg.baseURL}/v1/members/${found.user}`,
            { headers: authHeaders() },
          )
        }
      }
    }
  })

  test('a member editor adds access an editor and creates a minion secret', async ({
    browser,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const email = `e2e-minion-editor-${stamp}@example.com`
    const minionName = `editor-${stamp}`
    const secretName = `E2E_EDITOR_MINION_${stamp}`
    const secretMarker = `MARKER-editor-minion-secret-${stamp}`
    const minion = await createMinionViaApi(request, {
      name: minionName,
      description: 'Managed by an editor',
      default_model: cfg.model,
    })
    const context = await browser.newContext()
    let memberUserId: string | null = null
    try {
      const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
        headers: authHeaders(),
        data: { email, role: 'member' },
      })
      expect(invited.status(), await invited.text()).toBe(201)
      const invite = (await invited.json()) as { token: string }
      const memberPage = await context.newPage()
      await memberPage.goto(
        `${cfg.baseURL}/accept-invite?token=${invite.token}`,
      )
      await expect(
        memberPage.getByRole('heading', { name: 'Accept invite' }),
      ).toBeVisible()
      await memberPage.getByLabel('Name').fill('Minion Editor')
      await memberPage
        .getByLabel('Password')
        .fill('e2e-minion-editor-password')
      await memberPage
        .getByRole('button', { name: 'Accept invite' })
        .click()
      await expect(memberPage).toHaveURL(/\/p\/default$/)

      const membersResponse = await request.get(`${cfg.baseURL}/v1/members`, {
        headers: authHeaders(),
      })
      expect(membersResponse.status(), await membersResponse.text()).toBe(200)
      const members = (await membersResponse.json()) as {
        members: Array<{ user: string; email: string }>
      }
      const admin = members.members.find((entry) => entry.email === cfg.email)
      const member = members.members.find((entry) => entry.email === email)
      expect(admin).toBeTruthy()
      expect(member).toBeTruthy()
      memberUserId = member?.user ?? null
      const grant = await request.put(
        `${cfg.baseURL}/v1/minions/${minion.id}/editors/${member?.user}`,
        { headers: authHeaders() },
      )
      expect(grant.status(), await grant.text()).toBe(204)

      await memberPage.goto(
        `${cfg.baseURL}/p/default/settings/minions/${minion.id}`,
      )
      await expect(
        memberPage.getByRole('heading', { name: minionName, exact: true }),
      ).toBeVisible()

      const accessSelect = memberPage.getByLabel('Add person or team')
      await accessSelect.selectOption({ label: 'Minion Editor' })
      await memberPage.getByRole('button', { name: 'Add access' }).click()
      await expect(
        memberPage.getByRole('button', {
          name: 'Remove access for Minion Editor',
        }),
      ).toBeVisible()

      await memberPage.getByLabel('Add editor').selectOption({ label: cfg.email })
      await memberPage.getByRole('button', { name: 'Add editor' }).click()
      await expect(
        memberPage.getByRole('button', {
          name: `Remove editor ${cfg.email}`,
        }),
      ).toBeVisible()

      await memberPage.getByRole('button', { name: 'New secret' }).click()
      const secretForm = memberPage
        .locator('form')
        .filter({ has: memberPage.getByRole('button', { name: 'Create secret' }) })
      await secretForm.getByLabel('Name', { exact: true }).fill(secretName)
      await secretForm
        .getByLabel('Value', { exact: true })
        .fill(secretMarker)
      await secretForm
        .getByLabel('Hosts', { exact: true })
        .fill('api.example.com')
      await memberPage.getByRole('button', { name: 'Create secret' }).click()
      await expect(
        memberPage.getByRole('group', { name: `Secret ${secretName}` }),
      ).toBeVisible()
      expect(await pageLeaksValue(memberPage, secretMarker)).toBe(false)
      await saveShots(memberPage, 'minions-member-editor')

      const saved = await getMinionViaApi(request, minion.id)
      expect(
        saved.access.some(
          (entry) =>
            entry.subject_kind === 'user' &&
            entry.subject_id === member?.user &&
            entry.display_name === 'Minion Editor',
        ),
      ).toBe(true)
      expect(
        saved.editors.some((editor) => editor.user === admin?.user),
      ).toBe(true)
      expect(
        saved.editors.some((editor) => editor.user === member?.user),
      ).toBe(true)
      const secretsResponse = await request.get(
        `${cfg.baseURL}/v1/secrets?owner=service_account:${minion.service_account_id}`,
        { headers: authHeaders() },
      )
      expect(
        secretsResponse.status(),
        await secretsResponse.text(),
      ).toBe(200)
      const secretsBody = (await secretsResponse.json()) as {
        secrets: Array<{ name: string }>
      }
      expect(secretsBody.secrets.some((secret) => secret.name === secretName)).toBe(
        true,
      )
    } finally {
      await context.close()
      await deleteSecretsNamed(
        request,
        `service_account:${minion.service_account_id}`,
        secretName,
      ).catch(() => undefined)
      await deleteMinionViaApi(request, minion.id).catch(() => undefined)
      if (memberUserId) {
        await request.delete(
          `${cfg.baseURL}/v1/members/${memberUserId}`,
          { headers: authHeaders() },
        )
      }
    }
  })

  test('activity sections respect roles and scope to the entity', async ({
    page,
    browser,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const adminEmail = `e2e-activity-admin-${stamp}@example.com`
    const memberEmail = `e2e-activity-member-${stamp}@example.com`
    const adminPassword = 'e2e-activity-admin-password'
    const memberPassword = 'e2e-activity-member-password'
    const minionName = `activity-minion-${stamp}`
    const computerName = `activity-computer-${stamp}`
    const memberName = 'Activity Member'
    const ownerSessionIds: string[] = []
    const memberSessionIds: string[] = []
    let minionId: string | null = null
    let computerId: string | null = null
    const adminContext = await browser.newContext()
    const memberContext = await browser.newContext()
    try {
      await ensureProvider(request)
      const minion = await createMinionViaApi(request, {
        name: minionName,
        description: 'Visible in activity',
        default_model: cfg.model,
      })
      minionId = minion.id
      const computerResponse = await request.post(
        `${cfg.baseURL}/v1/projects/default/computers`,
        {
          headers: authHeaders(),
          data: {
            name: computerName,
            resources: { vcpus: 2, memory_mib: 1024, disk_gib: 10 },
            persistent: true,
          },
        },
      )
      expect(
        computerResponse.status(),
        await computerResponse.text(),
      ).toBe(201)
      const computer = (await computerResponse.json()) as { id: string }
      computerId = computer.id

      const adminInviteResponse = await request.post(
        `${cfg.baseURL}/v1/invites`,
        {
          headers: authHeaders(),
          data: { email: adminEmail, role: 'admin' },
        },
      )
      expect(
        adminInviteResponse.status(),
        await adminInviteResponse.text(),
      ).toBe(201)
      const adminInvite = (await adminInviteResponse.json()) as {
        token: string
      }
      const memberInviteResponse = await request.post(
        `${cfg.baseURL}/v1/invites`,
        {
          headers: authHeaders(),
          data: { email: memberEmail, role: 'member' },
        },
      )
      expect(
        memberInviteResponse.status(),
        await memberInviteResponse.text(),
      ).toBe(201)
      const memberInvite = (await memberInviteResponse.json()) as {
        token: string
      }

      const adminPage = await adminContext.newPage()
      await adminPage.goto(
        `${cfg.baseURL}/accept-invite?token=${adminInvite.token}`,
      )
      await adminPage.getByLabel('Name').fill('Activity Admin')
      await adminPage.getByLabel('Password').fill(adminPassword)
      await adminPage.getByRole('button', { name: 'Accept invite' }).click()
      await expect(adminPage).toHaveURL(/\/p\/default$/)

      const memberPage = await memberContext.newPage()
      await memberPage.goto(
        `${cfg.baseURL}/accept-invite?token=${memberInvite.token}`,
      )
      await memberPage.getByLabel('Name').fill(memberName)
      await memberPage.getByLabel('Password').fill(memberPassword)
      await memberPage
        .getByRole('button', { name: 'Accept invite' })
        .click()
      await expect(memberPage).toHaveURL(/\/p\/default$/)

      const membersResponse = await request.get(
        `${cfg.baseURL}/v1/members`,
        { headers: authHeaders() },
      )
      expect(membersResponse.status(), await membersResponse.text()).toBe(200)
      const membersBody = (await membersResponse.json()) as {
        members: Array<{ user: string; email: string }>
      }
      const adminMember = membersBody.members.find(
        (entry) => entry.email === adminEmail,
      )
      const memberMember = membersBody.members.find(
        (entry) => entry.email === memberEmail,
      )
      expect(adminMember).toBeTruthy()
      expect(memberMember).toBeTruthy()
      const changeRole = await request.patch(
        `${cfg.baseURL}/v1/members/${memberMember?.user}`,
        { headers: authHeaders(), data: { role: 'member' } },
      )
      expect(changeRole.status(), await changeRole.text()).toBe(200)

      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/settings/audit`)
      await expect(
        page.getByRole('heading', { name: 'Audit log', exact: true }),
      ).toBeVisible()
      const auditRow = page
        .getByRole('row')
        .filter({ hasText: 'minion.created' })
        .filter({ hasText: minion.id })
        .first()
      await expect(auditRow).toBeVisible()
      await saveActivityShots(page, 'owner-audit-page')

      await page.goto(`${cfg.baseURL}/p/default/settings/people`)
      await expect(
        page.getByRole('heading', { name: 'People' }),
      ).toBeVisible()
      await page
        .getByRole('button', { name: memberEmail, exact: true })
        .click()
      const memberDrawer = page.getByRole('dialog', { name: memberName })
      await expect(memberDrawer).toBeVisible()
      const memberActivity = memberDrawer.getByRole('region', {
        name: new RegExp(`Activity for user:`),
      })
      await expect(memberActivity).toBeVisible()
      await expect(memberActivity.getByText('member.joined')).toBeVisible()
      await saveActivityShots(page, 'owner-member-activity')
      await memberDrawer.getByRole('button', { name: 'Close' }).click()

      await page.goto(
        `${cfg.baseURL}/p/default/settings/minions/${minion.id}`,
      )
      await expect(
        page.getByRole('heading', { name: minionName, exact: true }),
      ).toBeVisible()
      const minionActivity = page.getByRole('region', {
        name: new RegExp(`Activity for minion:${minion.id}`),
      })
      await expect(minionActivity).toBeVisible()
      await expect(minionActivity.getByText('minion.created')).toBeVisible()
      await saveActivityShots(page, 'owner-minion-activity')

      await page.goto(`${cfg.baseURL}/p/default/computers`)
      await expect(
        page.getByRole('heading', { name: 'Computers', exact: true }),
      ).toBeVisible()
      const computerRow = page
        .getByRole('row')
        .filter({ hasText: computer.id })
        .first()
      await computerRow
        .getByRole('button', {
          name: new RegExp(`Show details for ${computerName}`),
        })
        .click()
      const computerActivity = page.getByRole('region', {
        name: new RegExp(`Activity for computer:${computerId}`),
      })
      await expect(computerActivity).toBeVisible()
      await expect(
        computerActivity.getByText('computer.created'),
      ).toBeVisible()
      await saveActivityShots(page, 'owner-computer-activity')

      await page.goto(`${cfg.baseURL}/p/default`)
      await expect(
        page.getByRole('heading', { name: 'What should we work on?' }),
      ).toBeVisible()
      await createSessionFromComposer(
        page,
        'Say hello from the activity owner chat',
      )
      const ownerSessionId = /\/sessions\/([^/]+)$/.exec(page.url())?.[1] ?? ''
      expect(ownerSessionId).toBeTruthy()
      ownerSessionIds.push(ownerSessionId)
      await expect(
        page.getByRole('main').getByText('Hello from the fake provider.', {
          exact: true,
        }),
      ).toBeVisible()
      const ownerPanel = page.getByRole('complementary', {
        name: 'Workspace panel',
      })
      const showOwnerPanel = page.getByRole('button', { name: 'Show panel' })
      if (await showOwnerPanel.isVisible()) await showOwnerPanel.click()
      await ownerPanel.getByRole('tab', { name: 'Activity' }).click()
      const ownerChatActivity = ownerPanel.getByRole('region', {
        name: new RegExp(`Activity for session:${ownerSessionId}`),
      })
      await expect(ownerChatActivity).toBeVisible()
      await expect(ownerChatActivity.getByText('session.created')).toBeVisible()
      await saveActivityShots(page, 'owner-chat-activity')

      await adminPage.goto(`${cfg.baseURL}/p/default/settings`)
      const adminNav = adminPage.getByRole('complementary', {
        name: 'Settings navigation',
      })
      await expect(
        adminNav.getByRole('link', { name: 'People', exact: true }),
      ).toBeVisible()
      await expect(
        adminNav.getByRole('link', { name: 'Audit log', exact: true }),
      ).toHaveCount(0)
      await adminPage.goto(`${cfg.baseURL}/p/default/settings/audit`)
      await expect(
        adminPage.getByRole('heading', { name: 'You do not have access' }),
      ).toBeVisible()
      await adminPage.goto(`${cfg.baseURL}/p/default/settings/people`)
      await expect(
        adminPage.getByRole('heading', { name: 'People' }),
      ).toBeVisible()
      await adminPage
        .getByRole('button', { name: memberEmail, exact: true })
        .click()
      const adminDrawer = adminPage.getByRole('dialog', { name: memberName })
      const adminMemberActivity = adminDrawer.getByRole('region', {
        name: new RegExp('Activity for user:'),
      })
      await expect(adminMemberActivity).toBeVisible()
      await expect(
        adminMemberActivity.getByText('member.joined'),
      ).toBeVisible()
      await saveActivityShots(adminPage, 'admin-member-activity')
      await adminDrawer.getByRole('button', { name: 'Close' }).click()
      await adminPage.goto(
        `${cfg.baseURL}/p/default/settings/minions/${minion.id}`,
      )
      const adminMinionActivity = adminPage.getByRole('region', {
        name: new RegExp(`Activity for minion:${minion.id}`),
      })
      await expect(adminMinionActivity).toBeVisible()
      await expect(
        adminMinionActivity.getByText('minion.created'),
      ).toBeVisible()
      await saveActivityShots(adminPage, 'admin-minion-activity')
      await adminPage
        .getByRole('link', { name: '← Minions' })
        .click()
      await expect(adminPage).toHaveURL(
        /\/p\/default\/settings\/minions$/,
      )

      await memberPage.goto(`${cfg.baseURL}/p/default`)
      await expect(
        memberPage.getByRole('heading', { name: 'What should we work on?' }),
      ).toBeVisible()
      await createSessionFromComposer(
        memberPage,
        'Say hello from the activity member chat',
      )
      const memberSessionId =
        /\/sessions\/([^/]+)$/.exec(memberPage.url())?.[1] ?? ''
      expect(memberSessionId).toBeTruthy()
      memberSessionIds.push(memberSessionId)
      await expect(
        memberPage
          .getByRole('main')
          .getByText('Hello from the fake provider.', { exact: true }),
      ).toBeVisible()
      const memberPanel = memberPage.getByRole('complementary', {
        name: 'Workspace panel',
      })
      const showMemberPanel = memberPage.getByRole('button', {
        name: 'Show panel',
      })
      if (await showMemberPanel.isVisible()) await showMemberPanel.click()
      await expect(
        memberPanel.getByRole('tab', { name: 'Activity' }),
      ).toBeVisible()
      await memberPanel.getByRole('tab', { name: 'Activity' }).click()
      const memberChatActivity = memberPanel.getByRole('region', {
        name: new RegExp(`Activity for session:${memberSessionId}`),
      })
      await expect(memberChatActivity).toBeVisible()
      await expect(
        memberChatActivity.getByText('session.created'),
      ).toBeVisible()
      await saveActivityShots(memberPage, 'member-chat-activity')

      await memberPage.goto(
        `${cfg.baseURL}/p/default/sessions/${ownerSessionId}`,
      )
      await expect(memberPage.getByRole('alert')).toContainText('not found')
      const memberForeignPanel = memberPage.getByRole('complementary', {
        name: 'Workspace panel',
      })
      if (await memberForeignPanel.isVisible()) {
        await expect(
          memberForeignPanel.getByRole('tab', { name: 'Activity' }),
        ).toHaveCount(0)
      } else {
        await expect(
          memberPage.getByRole('button', { name: 'Show panel' }),
        ).toBeVisible()
        await memberPage.getByRole('button', { name: 'Show panel' }).click()
        await expect(
          memberPage
            .getByRole('complementary', { name: 'Workspace panel' })
            .getByRole('tab', { name: 'Activity' }),
        ).toHaveCount(0)
      }
      await memberPage.goto(`${cfg.baseURL}/p/default/settings`)
      const memberNav = memberPage.getByRole('complementary', {
        name: 'Settings navigation',
      })
      await expect(
        memberNav.getByRole('link', { name: 'Audit log', exact: true }),
      ).toHaveCount(0)
    } finally {
      await adminContext.close()
      await memberContext.close()
      for (const sessionId of [...ownerSessionIds, ...memberSessionIds]) {
        await destroySessionComputer(request, sessionId).catch(() => undefined)
      }
      if (minionId) {
        await deleteMinionViaApi(request, minionId).catch(() => undefined)
      }
      if (computerId) {
        await request
          .delete(`${cfg.baseURL}/v1/computers/${computerId}`, {
            headers: authHeaders(),
          })
          .catch(() => undefined)
      }
      const membersResponse = await request.get(`${cfg.baseURL}/v1/members`, {
        headers: authHeaders(),
      })
      if (membersResponse.ok()) {
        const body = (await membersResponse.json()) as {
          members: Array<{ user: string; email: string }>
        }
        for (const email of [adminEmail, memberEmail]) {
          const found = body.members.find((member) => member.email === email)
          if (found) {
            await request
              .delete(`${cfg.baseURL}/v1/members/${found.user}`, {
                headers: authHeaders(),
              })
              .catch(() => undefined)
          }
        }
      }
    }
  })

  test('minions pages fit a 380 px viewport', async ({ page, request }) => {
    const cfg = stack()
    await ensureProvider(request)
    const defaultMinion = (await listMinionsViaApi(request)).find(
      (minion) => minion.is_default,
    )
    expect(defaultMinion).toBeTruthy()
    await page.setViewportSize({ width: 380, height: 800 })
    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/minions`)
    await expect(
      page.getByRole('heading', { name: 'Minions', exact: true }),
    ).toBeVisible()
    await expectNoHorizontalScroll(page)
    await page.getByRole('button', { name: 'New minion' }).click()
    await expect(
      page.getByRole('button', { name: 'Create minion' }),
    ).toBeVisible()
    await expectNoHorizontalScroll(page)
    await page.getByRole('button', { name: 'Cancel' }).click()
    await page.goto(
      `${cfg.baseURL}/p/default/settings/minions/${defaultMinion?.id}`,
    )
    await expect(
      page.getByRole('heading', { name: 'Default', exact: true }),
    ).toBeVisible()
    await expectNoHorizontalScroll(page)
  })

})
