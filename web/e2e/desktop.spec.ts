import { test, expect, type APIRequestContext, type Page } from '@playwright/test'
import { readStackConfig, skipReason, type StackConfig } from './stack-env'

const skip = skipReason()
const config: StackConfig | null = skip === null ? readStackConfig() : null

function stack(): StackConfig {
  if (!config) throw new Error('e2e stack is skipped')
  return config
}

interface DesktopInfoState {
  instanceUrl: string
  connected: boolean
  zoom: number
}

interface DesktopInstanceState {
  url: string
  label: string
  email: string
}

interface DesktopEmulationState {
  active: string
  instances: DesktopInstanceState[]
  tokens: Set<string>
  version: number
  logoutCalls: number
  leakedApiKey: boolean
}

interface DesktopInitialState {
  instanceUrl: string
  connected: boolean
  instances?: DesktopInstanceState[]
}

function isLocalOrPrivateHost(hostname: string): boolean {
  const host = hostname.toLowerCase().replace(/^\[|\]$/g, '')
  if (host === 'localhost' || host === '::1' || host === '127.0.0.1') {
    return true
  }
  const parts = host.split('.')
  if (
    parts.length === 4 &&
    parts.every((part) => /^\d{1,3}$/.test(part) && Number(part) <= 255)
  ) {
    const first = Number(parts[0])
    const second = Number(parts[1])
    if (first === 127 || first === 10 || first === 0) return true
    if (first === 172 && second >= 16 && second <= 31) return true
    if (first === 192 && second === 168) return true
  }
  return false
}

function instanceRefusal(raw: string): string | null {
  let url: URL
  try {
    url = new URL(raw)
  } catch {
    return 'url could not be parsed'
  }
  if (url.protocol !== 'https:' && url.protocol !== 'http:') {
    return 'url scheme must be https, or http for localhost or a local or private address'
  }
  if (url.username || url.password) {
    return 'url must not contain user information'
  }
  if (
    url.search ||
    url.hash ||
    (url.pathname !== '' && url.pathname !== '/')
  ) {
    return 'url must not contain a path, query or fragment'
  }
  if (url.protocol === 'http:' && !isLocalOrPrivateHost(url.hostname)) {
    return 'http is only allowed for localhost or a local or private address'
  }
  return null
}

function stateResponse(state: DesktopEmulationState) {
  return {
    instances: state.instances,
    active: state.active === '' ? null : state.active,
    connected: state.active !== '' && state.tokens.has(state.active),
  }
}

function injectedInfo(state: DesktopEmulationState): DesktopInfoState {
  return {
    instanceUrl: state.active,
    connected: state.active !== '' && state.tokens.has(state.active),
    zoom: 100,
  }
}

async function registerDesktopState(
  page: Page,
  state: DesktopEmulationState,
): Promise<void> {
  state.version += 1
  const version = state.version
  const info = injectedInfo(state)
  await page.addInitScript(
    (payload: { version: number; info: DesktopInfoState }) => {
      const holder = window as typeof window & {
        __SF_DESKTOP_TEST_VERSION__?: number
      }
      const current = holder.__SF_DESKTOP_TEST_VERSION__ ?? 0
      if (payload.version >= current) {
        window.__SF_DESKTOP__ = payload.info
        holder.__SF_DESKTOP_TEST_VERSION__ = payload.version
      }
    },
    { version, info },
  )
}

async function setupDesktopMode(
  page: Page,
  initial: DesktopInitialState,
): Promise<DesktopEmulationState> {
  const cfg = stack()
  const fallbackLabel = initial.instanceUrl
    ? new URL(initial.instanceUrl).host
    : ''
  const state: DesktopEmulationState = {
    active: initial.instanceUrl,
    instances:
      initial.instances ??
      (initial.instanceUrl
        ? [
            {
              url: initial.instanceUrl,
              label: fallbackLabel,
              email: '',
            },
          ]
        : []),
    tokens: new Set(
      initial.connected && initial.instanceUrl ? [initial.instanceUrl] : [],
    ),
    version: 0,
    logoutCalls: 0,
    leakedApiKey: false,
  }
  await registerDesktopState(page, state)

  await page.route('**/desktop/**', async (route) => {
    const request = route.request()
    const url = new URL(request.url())
    const method = request.method()

    if (url.pathname === '/desktop/state' && method === 'GET') {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(stateResponse(state)),
      })
      return
    }

    if (url.pathname === '/desktop/instance' && method === 'POST') {
      const body = request.postDataJSON() as {
        url?: string
        label?: string
      }
      const raw = body.url ?? ''
      const refusal = instanceRefusal(raw)
      if (refusal !== null) {
        await route.fulfill({
          status: 400,
          contentType: 'text/plain; charset=utf-8',
          body: refusal,
        })
        return
      }
      const existing = state.instances.find((entry) => entry.url === raw)
      const nextEntry: DesktopInstanceState = {
        url: raw,
        label: body.label ?? '',
        email: existing?.email ?? '',
      }
      if (existing) {
        Object.assign(existing, nextEntry)
      } else {
        state.instances.push(nextEntry)
      }
      state.active = raw
      await registerDesktopState(page, state)
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(stateResponse(state)),
      })
      return
    }

    if (url.pathname === '/desktop/instance' && method === 'DELETE') {
      const target = url.searchParams.get('url')
      if (!target) {
        await route.fulfill({
          status: 400,
          contentType: 'text/plain; charset=utf-8',
          body: 'missing url',
        })
        return
      }
      state.instances = state.instances.filter((entry) => entry.url !== target)
      if (state.active === target) state.active = ''
      state.tokens.delete(target)
      await registerDesktopState(page, state)
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(stateResponse(state)),
      })
      return
    }

    if (url.pathname === '/desktop/token' && method === 'POST') {
      const body = request.postDataJSON() as { token?: string }
      if (!state.active) {
        await route.fulfill({
          status: 503,
          contentType: 'application/json',
          body: JSON.stringify({ error: 'not_connected' }),
        })
        return
      }
      if (body.token !== cfg.apiKey) {
        await route.fulfill({
          status: 400,
          contentType: 'application/json',
          body: JSON.stringify({ error: 'invalid_token' }),
        })
        return
      }
      state.tokens.add(state.active)
      await registerDesktopState(page, state)
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(stateResponse(state)),
      })
      return
    }

    await route.fulfill({
      status: 404,
      contentType: 'application/json',
      body: JSON.stringify({ error: 'not_found' }),
    })
  })

  await page.route('**/v1/**', async (route) => {
    const request = route.request()
    const url = new URL(request.url())
    const headers = request.headers()
    const authorization = headers.authorization
    if (authorization && authorization.includes(cfg.apiKey)) {
      state.leakedApiKey = true
    }
    const forwardedHeaders = {
      ...headers,
      authorization: `Bearer ${cfg.apiKey}`,
    }

    if (url.pathname === '/v1/auth/login' && request.method() === 'POST') {
      const response = await route.fetch({ headers: forwardedHeaders })
      if (response.status() >= 200 && response.status() < 300) {
        const body = (await response.json()) as { token?: string }
        if (body.token && state.active) {
          state.tokens.add(state.active)
          await registerDesktopState(page, state)
        }
        body.token = 'desktop'
        await route.fulfill({ response, json: body })
        return
      }
      await route.fulfill({ response })
      return
    }

    if (url.pathname === '/v1/auth/logout' && request.method() === 'POST') {
      state.logoutCalls += 1
      if (state.active) state.tokens.delete(state.active)
      await registerDesktopState(page, state)
      const response = await route.fetch({ headers: forwardedHeaders })
      await route.fulfill({ response })
      return
    }

    const response = await route.fetch({ headers: forwardedHeaders })
    if (response.status() === 401 && state.active) {
      state.tokens.delete(state.active)
      await registerDesktopState(page, state)
    }
    await route.fulfill({ response })
  })

  return state
}

function authHeaders(): Record<string, string> {
  return { Authorization: `Bearer ${stack().apiKey}` }
}

async function expectNoCredentialStorage(page: Page): Promise<void> {
  const stored = await page.evaluate(() => ({
    apiKey: window.localStorage.getItem('sf.apiKey'),
    loginToken: window.localStorage.getItem('sf.loginToken'),
    orgName: window.localStorage.getItem('sf.orgName'),
  }))
  expect(stored).toEqual({
    apiKey: null,
    loginToken: null,
    orgName: null,
  })
}

async function deleteSchedulesGoal(
  request: APIRequestContext,
  goalId: string,
): Promise<void> {
  const cfg = stack()
  const listed = await request.get(
    `${cfg.baseURL}/v1/goals/${goalId}/schedules`,
    { headers: authHeaders() },
  )
  if (!listed.ok()) return
  const body = (await listed.json()) as {
    schedules: Array<{ id: string }>
  }
  for (const schedule of body.schedules) {
    await request.delete(
      `${cfg.baseURL}/v1/goals/${goalId}/schedules/${schedule.id}`,
      { headers: authHeaders() },
    )
  }
}

test.describe('desktop mode', () => {
  test.skip(skip !== null, skip ?? 'end-to-end stack is unavailable')

  test('not connected connects through the proxy after a refusal', async ({
    page,
  }) => {
    const cfg = stack()
    const instanceUrl = 'https://factories.example.com'
    const desktop = await setupDesktopMode(page, {
      instanceUrl: '',
      connected: false,
      instances: [],
    })

    await page.goto(cfg.baseURL)
    await expect(
      page.getByRole('heading', { name: 'Connect to an instance' }),
    ).toBeVisible()
    await expect(page.getByLabel('Instance address')).toHaveAttribute(
      'placeholder',
      'https://factories.example.com',
    )

    await page.getByLabel('Instance address').fill('http://example.com')
    await page.getByRole('button', { name: 'Connect', exact: true }).click()
    await expect(page.getByRole('alert')).toContainText(
      'http is only allowed for localhost or a local or private address',
    )
    await expect(
      page.getByRole('heading', { name: 'Connect to an instance' }),
    ).toBeVisible()

    await page.getByLabel('Instance address').fill(instanceUrl)
    await page.getByRole('button', { name: 'Connect', exact: true }).click()
    await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible()
    await expect(page.getByText(instanceUrl)).toBeVisible()
    await expect(page.getByRole('button', { name: 'Change' })).toBeVisible()

    await page.getByRole('button', { name: 'Change' }).click()
    await expect(
      page.getByRole('heading', { name: 'Connect to an instance' }),
    ).toBeVisible()
    const saved = page
      .getByRole('listitem')
      .filter({ hasText: 'factories.example.com' })
    await expect(saved).toBeVisible()
    await saved.getByRole('button', { name: 'Remove' }).click()
    await expect(page.getByRole('listitem')).toHaveCount(0)

    await expectNoCredentialStorage(page)
    expect(desktop.leakedApiKey).toBe(false)
  })

  test('desktop api key sign in validates through the proxy', async ({
    page,
  }) => {
    const cfg = stack()
    const instanceUrl = 'https://factories.example.com'
    const desktop = await setupDesktopMode(page, {
      instanceUrl,
      connected: false,
    })

    await page.goto(cfg.baseURL)
    await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible()
    await expect(page.getByText(instanceUrl)).toBeVisible()
    await page.getByRole('button', { name: 'Use an API key instead' }).click()
    await page.getByLabel('API key').fill('sf_not_a_real_key')
    await page.getByRole('button', { name: 'Sign in' }).click()
    await expect(page.getByText('That API key was not accepted.')).toBeVisible()

    await page.getByLabel('API key').fill(cfg.apiKey)
    await page.getByRole('button', { name: 'Sign in' }).click()
    await expect(page).toHaveURL(/\/p\/default$/)
    await expect(
      page.getByRole('heading', { name: 'What should we work on?' }),
    ).toBeVisible()

    await expectNoCredentialStorage(page)
    expect(desktop.leakedApiKey).toBe(false)
  })

  test('connected desktop opens signed in and signs out to the sign in screen', async ({
    page,
  }) => {
    const cfg = stack()
    const instanceUrl = 'https://factories.example.com'
    const desktop = await setupDesktopMode(page, {
      instanceUrl,
      connected: true,
    })

    await page.goto(cfg.baseURL)
    await expect(page).toHaveURL(/\/p\/default$/)
    await expect(
      page.getByRole('heading', { name: 'What should we work on?' }),
    ).toBeVisible()
    await expectNoCredentialStorage(page)

    await page.getByRole('button', { name: 'Account menu' }).click()
    const menu = page.getByRole('button', { name: 'Sign out' }).locator('..')
    await expect(menu).toContainText(cfg.email)
    await expect(menu).toContainText('factories.example.com')
    await expect(
      page.getByRole('button', { name: 'Change instance' }),
    ).toBeVisible()

    await page.getByRole('button', { name: 'Sign out' }).click()
    await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible()
    await expect(page.getByText(instanceUrl)).toBeVisible()
    expect(desktop.logoutCalls).toBe(1)
    await expectNoCredentialStorage(page)
    expect(desktop.leakedApiKey).toBe(false)
  })

  test('change instance signs out and returns to the connect screen', async ({
    page,
  }) => {
    const cfg = stack()
    const instanceUrl = 'https://factories.example.com'
    const desktop = await setupDesktopMode(page, {
      instanceUrl,
      connected: true,
      instances: [
        {
          url: instanceUrl,
          label: 'Factories',
          email: cfg.email,
        },
      ],
    })

    await page.goto(cfg.baseURL)
    await expect(
      page.getByRole('heading', { name: 'What should we work on?' }),
    ).toBeVisible()
    await page.getByRole('button', { name: 'Account menu' }).click()
    await page.getByRole('button', { name: 'Change instance' }).click()
    await expect(
      page.getByRole('heading', { name: 'Connect to an instance' }),
    ).toBeVisible()
    const saved = page.getByRole('listitem').filter({ hasText: 'Factories' })
    await expect(saved).toBeVisible()
    await expect(saved).toContainText(instanceUrl)
    expect(desktop.logoutCalls).toBe(1)
    await expectNoCredentialStorage(page)
    expect(desktop.leakedApiKey).toBe(false)
  })

  test('schedule webhook dialog shows the instance address', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const instanceUrl = 'https://factories.example.com'
    const name = `Desktop webhook goal ${Date.now()}`
    const created = await request.post(
      `${cfg.baseURL}/v1/projects/default/goals`,
      {
        headers: authHeaders(),
        data: { name, visibility: 'private' },
      },
    )
    expect(created.status(), await created.text()).toBe(201)
    const goalId = ((await created.json()) as { id: string }).id
    const desktop = await setupDesktopMode(page, {
      instanceUrl,
      connected: true,
    })

    try {
      await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
      await expect(
        page.getByRole('heading', { name, exact: true }),
      ).toBeVisible()
      await page.getByRole('tab', { name: 'Schedules' }).click()
      await page.getByRole('button', { name: 'New schedule' }).click()
      await page.getByLabel('Title', { exact: true }).fill('Desktop hook')
      await page
        .getByLabel('On a schedule', { exact: true })
        .uncheck()
      await page
        .getByLabel('When a URL is called', { exact: true })
        .check()
      await page
        .getByLabel('Prompt', { exact: true })
        .fill('Run the desktop hook')
      await page.getByRole('button', { name: 'Create schedule' }).click()

      const dialog = page.getByRole('dialog', { name: 'Schedule URL' })
      await expect(dialog).toBeVisible()
      const url = await dialog
        .getByLabel('URL', { exact: true })
        .inputValue()
      expect(url.startsWith(`${instanceUrl}/v1/hooks/`)).toBe(true)
      expect(url).not.toContain('127.0.0.1')
      await expect(
        dialog.getByText(`curl -X POST -d '{"text":"hello"}' ${url}`),
      ).toBeVisible()
      await dialog.getByRole('button', { name: 'Done' }).click()
      await expect(dialog).toHaveCount(0)

      await expectNoCredentialStorage(page)
      expect(desktop.leakedApiKey).toBe(false)
    } finally {
      await deleteSchedulesGoal(request, goalId)
    }
  })

  test('node join command shows the instance address', async ({ page }) => {
    const cfg = stack()
    const instanceUrl = 'https://factories.example.com'
    const desktop = await setupDesktopMode(page, {
      instanceUrl,
      connected: true,
    })

    await page.goto(`${cfg.baseURL}/p/default/settings/nodes`)
    await expect(
      page.getByRole('heading', { name: 'Nodes', exact: true }),
    ).toBeVisible()
    await page.getByRole('button', { name: 'Add a node' }).click()
    const command = page.getByLabel('Node join command')
    await expect(command).toContainText(
      '--url wss://factories.example.com/v1/node/connect',
    )
    await expect(command).not.toContainText('127.0.0.1')

    await expectNoCredentialStorage(page)
    expect(desktop.leakedApiKey).toBe(false)
  })

  test('normal browser appearance has no text size control', async ({
    page,
  }) => {
    const cfg = stack()
    await page.goto(cfg.baseURL)
    await page.getByRole('button', { name: 'Use an API key instead' }).click()
    await page.getByLabel('API key').fill(cfg.apiKey)
    await page.getByRole('button', { name: 'Sign in' }).click()
    await expect(page).toHaveURL(/\/p\/default$/)

    await page
      .getByRole('complementary', { name: 'Sidebar' })
      .getByRole('link', { name: 'Settings' })
      .click()
    await expect(page).toHaveURL(/\/p\/default\/settings$/)
    await expect(page.getByRole('group', { name: 'Mode' })).toBeVisible()
    await expect(page.getByRole('group', { name: 'Text size' })).toHaveCount(0)
    await expect(
      page.getByRole('heading', { name: 'Text size' }),
    ).toHaveCount(0)
  })
})
