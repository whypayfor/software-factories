import { mkdir } from 'node:fs/promises'
import { test, expect, type APIRequestContext, type Page } from '@playwright/test'
import { FakeGithubServer } from './fake-github'
import { readStackConfig, skipReason, type StackConfig } from './stack-env'

const skip = skipReason()
const config: StackConfig | null = skip === null ? readStackConfig() : null

function stack(): StackConfig {
  if (!config) throw new Error('e2e stack is skipped')
  return config
}

test.describe('github settings and callbacks', () => {
  test.skip(skip !== null, skip ?? 'end-to-end stack is unavailable')
  test.describe.configure({ mode: 'serial' })

  let fake: FakeGithubServer

  test.beforeAll(async () => {
    fake = await FakeGithubServer.start()
    fake.configureAdmin()
  })

  test.afterAll(async () => {
    await fake.close()
  })

  function authHeaders(): Record<string, string> {
    return { Authorization: `Bearer ${stack().apiKey}` }
  }

  async function getGithubStatus(request: APIRequestContext): Promise<{
    app: { slug: string; web_url: string } | null
    installation: {
      installation_id: number
      account_login: string
      account_kind: string
      suspended: boolean
    } | null
  }> {
    const cfg = stack()
    const response = await request.get(`${cfg.baseURL}/v1/github`, {
      headers: authHeaders(),
    })
    expect(response.status(), await response.text()).toBe(200)
    return (await response.json()) as {
      app: { slug: string; web_url: string } | null
      installation: {
        installation_id: number
        account_login: string
        account_kind: string
        suspended: boolean
      } | null
    }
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

  async function signInWithPassword(page: Page): Promise<void> {
    const cfg = stack()
    await page.goto(cfg.baseURL)
    await page.getByLabel('Email').fill(cfg.email)
    await page.getByLabel('Password').fill(cfg.password)
    await page.getByRole('button', { name: 'Sign in' }).click()
    await expect(page).toHaveURL(/\/p\/default$/)
    await expect(
      page.getByRole('heading', { name: 'What should we work on?' }),
    ).toBeVisible()
  }

  async function save234Shots(page: Page, name: string): Promise<void> {
    await mkdir('/tmp/sf-shots/234', { recursive: true })
    const originalViewport = page.viewportSize() ?? {
      width: 1280,
      height: 900,
    }
    await page.evaluate(() => {
      window.scrollTo(0, 0)
    })
    for (const scheme of ['dark', 'light'] as const) {
      await page.emulateMedia({ colorScheme: scheme })
      for (const width of [1280, 390] as const) {
        await page.setViewportSize({
          width,
          height: width === 390 ? 844 : 900,
        })
        await page.waitForTimeout(120)
        await page.screenshot({
          path: `/tmp/sf-shots/234/${name}-${scheme}-${width}.png`,
          fullPage: true,
        })
      }
    }
    await page.emulateMedia({ colorScheme: null })
    await page.setViewportSize(originalViewport)
  }

  async function deleteMemberByEmail(
    request: APIRequestContext,
    email: string,
  ): Promise<void> {
    const cfg = stack()
    const listed = await request.get(`${cfg.baseURL}/v1/members`, {
      headers: authHeaders(),
    })
    if (!listed.ok()) return
    const body = (await listed.json()) as {
      members: Array<{ user: string; email: string }>
    }
    const member = body.members.find((entry) => entry.email === email)
    if (member) {
      await request.delete(`${cfg.baseURL}/v1/members/${member.user}`, {
        headers: authHeaders(),
      })
    }
  }

  async function saveShots(
    page: Page,
    name: string,
    fullPage = true,
  ): Promise<void> {
    await mkdir('/tmp/sf-shots/github', { recursive: true })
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
          path: `/tmp/sf-shots/github/${name}-${scheme}-${width}.png`,
          fullPage,
        })
      }
    }
    await page.emulateMedia({ colorScheme: null })
    await page.setViewportSize(originalViewport)
  }

  async function holdCallback(
    page: Page,
    path: string,
  ): Promise<() => void> {
    let release: (() => void) | null = null
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    await page.route(`**${path}`, async (route) => {
      await gate
      await route.continue()
    })
    return () => {
      release?.()
    }
  }

  test('a member without instance.manage sees no GitHub App yet and cannot open instance GitHub settings', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const email = `e2e-github-member-${Date.now()}@example.com`
    const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
      headers: authHeaders(),
      data: { email, role: 'member' },
    })
    expect(invited.status(), await invited.text()).toBe(201)
    const invite = (await invited.json()) as { token: string }
    try {
      await page.goto(`${cfg.baseURL}/accept-invite?token=${invite.token}`)
      await page.getByLabel('Name').fill('GitHub Member')
      await page.getByLabel('Password').fill('e2e-github-password')
      await page.getByRole('button', { name: 'Accept invite' }).click()
      await expect(page).toHaveURL(/\/p\/default$/)

      await page
        .getByRole('complementary', { name: 'Sidebar' })
        .getByRole('link', { name: 'Settings', exact: true })
        .click()
      const nav = page.getByRole('complementary', {
        name: 'Settings navigation',
      })
      await expect(
        nav.getByRole('link', { name: 'Integrations', exact: true }),
      ).toBeVisible()
      await expect(
        nav.getByRole('link', { name: 'GitHub', exact: true }),
      ).toHaveCount(0)
      await nav.getByRole('link', { name: 'Integrations', exact: true }).click()
      await expect(page).toHaveURL(/\/settings\/integrations$/)
      await expect(
        page.getByRole('heading', { name: 'Integrations', exact: true }),
      ).toBeVisible()
      await expect(
        page.getByText('An instance admin needs to create the GitHub App first.'),
      ).toBeVisible()
      await expect(
        page.getByRole('link', { name: 'Go to Instance → GitHub' }),
      ).toHaveCount(0)

      await page.goto(`${cfg.baseURL}/settings/github`)
      await expect(
        page.getByRole('heading', { name: 'You do not have access' }),
      ).toBeVisible()
      await expect(
        page.getByRole('button', { name: 'Create on GitHub' }),
      ).toHaveCount(0)
      await saveShots(page, 'no-app-no-permission')
    } finally {
      await deleteMemberByEmail(request, email)
    }
  })

  test('create the app through the GitHub manifest round trip', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await signInWithPassword(page)
    await page.goto(`${cfg.baseURL}/p/default/settings`)
    const nav = page.getByRole('complementary', {
      name: 'Settings navigation',
    })
    await expect(nav.getByText('Only affects your account')).toHaveCount(0)
    await expect(
      nav.getByText('Shared by everyone in default'),
    ).toHaveCount(0)
    await expect(
      nav.getByText(
        'This installation: the machines, models and apps behind every organisation',
      ),
    ).toHaveCount(0)
    await save234Shots(page, 'settings-sidebar')
    await nav.getByRole('link', { name: 'GitHub', exact: true }).click()
    await expect(page).toHaveURL(/\/settings\/github$/)
    await expect(
      page.getByRole('heading', { name: 'GitHub', exact: true }),
    ).toBeVisible()
    await expect(
      page.getByText(
        'GitHub asks you to confirm the App details, then returns here.',
      ),
    ).toBeVisible()
    await saveShots(page, 'create-app-form')

    await page.getByLabel('App name').fill('E2E Factory')
    await page
      .getByLabel('GitHub organisation (optional)')
      .fill('acme-github')
    await page.getByLabel('GitHub Enterprise Server').check()
    await page.getByLabel('Host').fill(fake.baseUrl)
    await page
      .getByLabel('Other GitHub organisations may install it')
      .check()
    await saveShots(page, 'create-app-form-enterprise')

    const release = await holdCallback(page, '/v1/github/app/callback')
    await page.getByRole('button', { name: 'Create on GitHub' }).click()
    await expect(
      page.getByRole('heading', { name: 'Creating GitHub App' }),
    ).toBeVisible()
    await saveShots(page, 'app-callback-progress')
    release()
    await expect(
      page.getByRole('heading', { name: 'GitHub App created' }),
    ).toBeVisible()
    await expect(page).toHaveURL(/\/settings\/github$/)
    await saveShots(page, 'app-callback-result')

    expect(fake.manifests).toHaveLength(1)
    const record = fake.manifests[0]
    expect(record).toBeTruthy()
    if (!record) return
    expect(record.path).toBe(
      '/organizations/acme-github/settings/apps/new',
    )
    expect(record.state).toMatch(/^[0-9a-f]{64}$/)
    expect(record.manifestFields).toHaveLength(1)
    expect(record.otherFields).toEqual([])
    expect(record.manifest).toMatchObject({
      name: 'E2E Factory',
      url: cfg.baseURL,
      public: true,
      redirect_url: `${cfg.baseURL}/settings/github/app-callback`,
      callback_urls: [`${cfg.baseURL}/settings/github/callback`],
      request_oauth_on_install: true,
    })

    await page.getByRole('link', { name: 'Go to GitHub settings' }).click()
    await expect(
      page.getByRole('heading', { name: 'GitHub App', exact: true }),
    ).toBeVisible()
    await expect(page.getByText('E2E Factory')).toHaveCount(0)
    await expect(
      page.getByRole('link', { name: 'View the App on GitHub' }),
    ).toBeVisible()
    await expect(
      page.getByRole('button', { name: 'Install on GitHub' }),
    ).toHaveCount(0)
    await expect(
      page.getByRole('button', { name: 'I already installed it' }),
    ).toHaveCount(0)
    await saveShots(page, 'app-created')
    await page
      .getByRole('link', { name: 'Go to Organisation → Integrations' })
      .click()
    await expect(page).toHaveURL(/\/settings\/integrations$/)
    await expect(
      page.getByRole('heading', { name: 'Integrations', exact: true }),
    ).toBeVisible()
    await expect(page.getByText('Not connected')).toBeVisible()
    await expect(
      page.getByRole('button', { name: 'Install on GitHub' }),
    ).toBeVisible()

    const status = await getGithubStatus(request)
    expect(status.app).toEqual({
      slug: 'software-factory',
      web_url: fake.baseUrl,
    })
    expect(status.installation).toBeNull()
  })

  test('a member without github.manage sees the app but no install actions', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const email = `e2e-github-installer-${Date.now()}@example.com`
    const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
      headers: authHeaders(),
      data: { email, role: 'member' },
    })
    expect(invited.status(), await invited.text()).toBe(201)
    const invite = (await invited.json()) as { token: string }
    try {
      await page.goto(`${cfg.baseURL}/accept-invite?token=${invite.token}`)
      await page.getByLabel('Name').fill('GitHub Installer')
      await page.getByLabel('Password').fill('e2e-github-password')
      await page.getByRole('button', { name: 'Accept invite' }).click()
      await expect(page).toHaveURL(/\/p\/default$/)

      await page.goto(`${cfg.baseURL}/p/default/settings/integrations`)
      await expect(
        page.getByRole('heading', { name: 'Integrations', exact: true }),
      ).toBeVisible()
      await expect(page.getByText('software-factory')).toBeVisible()
      await expect(page.getByText('Not connected')).toBeVisible()
      await expect(
        page.getByRole('button', { name: 'Install on GitHub' }),
      ).toHaveCount(0)
      await expect(
        page.getByRole('button', { name: 'I already installed it' }),
      ).toHaveCount(0)
      await expect(
        page.getByText(
          'Ask an organisation owner or admin to install or link the GitHub App.',
        ),
      ).toBeVisible()
      await saveShots(page, 'app-no-installation-no-permission')
    } finally {
      await deleteMemberByEmail(request, email)
    }
  })

  test('an org admin installs and links the installation', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    fake.configureAdmin()
    fake.installCode = 'install-admin'
    fake.installInstallationId = 7001
    fake.setInstallationSuspended(7001, null)

    const repositories = [
      { full_name: 'acme/site', default_branch: 'main', private: true },
      { full_name: 'acme/docs', default_branch: 'main', private: false },
    ]
    await page.route(/\/v1\/github\/repositories(?:\?|$)/, async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          repositories,
          total_count: repositories.length,
          page: 1,
          per_page: 100,
          next_page: null,
        }),
      })
    })
    await signInWithPassword(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/integrations`)
    await page.getByRole('button', { name: 'Install on GitHub' }).click()
    await expect(
      page.getByRole('heading', { name: 'GitHub installation linked' }),
    ).toBeVisible()
    await expect(page).toHaveURL(/\/settings\/integrations$/)
    await saveShots(page, 'oauth-callback-result')

    await page.getByRole('link', { name: 'Go to Integrations' }).click()
    await expect(
      page.getByRole('heading', { name: 'Integrations', exact: true }),
    ).toBeVisible()
    await expect(
      page.getByRole('heading', { name: 'acme-github' }),
    ).toBeVisible()
    await expect(page.getByText(/installation 7001/)).toBeVisible()
    const manage = page.getByRole('link', {
      name: 'Manage repositories on GitHub',
    })
    await expect(manage).toHaveAttribute(
      'href',
      `${fake.baseUrl}/settings/installations/7001`,
    )
    await expect(page.getByText('Repositories covered')).toBeVisible()
    await expect(page.getByText('acme/site')).toBeVisible()
    await expect(page.getByText('acme/docs')).toBeVisible()
    await expect(
      page.getByText(
        'Agents can push to any branch the App can reach; protect your default branch with a ruleset on GitHub.',
      ),
    ).toBeVisible()
    await expect(page.getByText(/This installation is suspended/)).toHaveCount(
      0,
    )
    await saveShots(page, 'linked')
    await save234Shots(page, 'integrations-connected')

    const status = await getGithubStatus(request)
    expect(status.installation).toEqual({
      installation_id: 7001,
      account_login: 'acme-github',
      account_kind: 'organization',
      suspended: false,
    })
    expect(fake.paths).toContain('POST /login/oauth/access_token')
    expect(fake.paths).toContain('GET /api/v3/user/installations')
  })

  test('a member without github.manage sees the connected installation and no actions', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const email = `e2e-github-connected-member-${Date.now()}@example.com`
    const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
      headers: authHeaders(),
      data: { email, role: 'member' },
    })
    expect(invited.status(), await invited.text()).toBe(201)
    const invite = (await invited.json()) as { token: string }
    try {
      await page.goto(`${cfg.baseURL}/accept-invite?token=${invite.token}`)
      await page.getByLabel('Name').fill('GitHub Connected Member')
      await page.getByLabel('Password').fill('e2e-github-password')
      await page.getByRole('button', { name: 'Accept invite' }).click()
      await expect(page).toHaveURL(/\/p\/default$/)

      await page.goto(`${cfg.baseURL}/p/default/settings/integrations`)
      await expect(
        page.getByRole('heading', { name: 'Integrations', exact: true }),
      ).toBeVisible()
      await expect(
        page.getByRole('heading', { name: 'acme-github' }),
      ).toBeVisible()
      await expect(page.getByText('connected', { exact: true })).toBeVisible()
      await expect(page.getByText('Repositories covered')).toBeVisible()
      await expect(
        page.getByRole('button', { name: 'Disconnect' }),
      ).toHaveCount(0)
      await expect(
        page.getByRole('link', { name: 'Manage repositories on GitHub' }),
      ).toHaveCount(0)
      await expect(
        page.getByRole('button', { name: 'Install on GitHub' }),
      ).toHaveCount(0)
      await expect(
        page.getByRole('button', { name: 'I already installed it' }),
      ).toHaveCount(0)
    } finally {
      await deleteMemberByEmail(request, email)
    }
  })

  test('disconnect asks for confirmation and unlinks the installation', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/integrations`)
    await expect(
      page.getByRole('heading', { name: 'acme-github' }),
    ).toBeVisible()

    await page.getByRole('button', { name: 'Disconnect' }).click()
    const dialog = page.getByRole('dialog', { name: 'Disconnect GitHub?' })
    await expect(dialog).toBeVisible()
    await expect(dialog).toContainText('acme-github')
    await saveShots(page, 'disconnect-confirm', false)
    await dialog.getByRole('button', { name: 'Cancel' }).click()
    await expect(dialog).toHaveCount(0)
    await expect(
      page.getByRole('heading', { name: 'acme-github' }),
    ).toBeVisible()

    await page.getByRole('button', { name: 'Disconnect' }).click()
    await page
      .getByRole('dialog', { name: 'Disconnect GitHub?' })
      .getByRole('button', { name: 'Disconnect' })
      .click()
    await expect(
      page.getByRole('button', { name: 'Install on GitHub' }),
    ).toBeVisible()
    await expect(page.getByText('Not connected')).toBeVisible()
    const status = await getGithubStatus(request)
    expect(status.installation).toBeNull()
  })

  test('a GitHub org member sees a plain refusal sentence', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    fake.configureAdmin()
    fake.setMembership('acme-github', 'octoadmin', 'member')

    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/integrations`)
    await page.getByRole('button', { name: 'Install on GitHub' }).click()
    await expect(
      page.getByRole('heading', { name: 'Could not link GitHub' }),
    ).toBeVisible()
    await expect(page).toHaveURL(/\/settings\/integrations$/)
    await expect(page.getByRole('alert')).toContainText(
      'You need to be an admin of the GitHub organisation to link this installation.',
    )
    await expect(page.getByRole('link', { name: 'Try again' })).toBeVisible()
    await saveShots(page, 'refusal-not-org-admin')

    await page.getByRole('link', { name: 'Try again' }).click()
    await expect(
      page.getByRole('button', { name: 'Install on GitHub' }),
    ).toBeVisible()
    const status = await getGithubStatus(request)
    expect(status.installation).toBeNull()
    fake.setMembership('acme-github', 'octoadmin', 'admin')
  })

  test('i already installed it links the existing installation through oauth', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    fake.configureAdmin()
    fake.setInstallationSuspended(7001, null)

    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/integrations`)
    await page.getByRole('button', { name: 'I already installed it' }).click()
    await expect(
      page.getByRole('heading', { name: 'GitHub installation linked' }),
    ).toBeVisible()
    await page.getByRole('link', { name: 'Go to Integrations' }).click()
    await expect(
      page.getByRole('heading', { name: 'acme-github' }),
    ).toBeVisible()
    expect(fake.paths).toContain('GET /login/oauth/authorize')
    const status = await getGithubStatus(request)
    expect(status.installation?.installation_id).toBe(7001)
  })

  test('a suspended installation shows a warning', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const before = await getGithubStatus(request)
    if (before.installation) {
      const removed = await request.delete(
        `${cfg.baseURL}/v1/github/installation`,
        { headers: authHeaders() },
      )
      expect(removed.status(), await removed.text()).toBe(204)
    }
    fake.configureAdmin()
    fake.setInstallationSuspended(7001, '2026-12-16T00:00:00Z')

    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/integrations`)
    await page.getByRole('button', { name: 'I already installed it' }).click()
    await expect(
      page.getByRole('heading', { name: 'GitHub installation linked' }),
    ).toBeVisible()
    await page.getByRole('link', { name: 'Go to Integrations' }).click()
    await expect(
      page.getByRole('heading', { name: 'acme-github' }),
    ).toBeVisible()
    await expect(
      page.getByText(
        'This installation is suspended on GitHub. Restore it on GitHub before agents can use it.',
      ),
    ).toBeVisible()
    await saveShots(page, 'linked-suspended')
    const status = await getGithubStatus(request)
    expect(status.installation?.suspended).toBe(true)
  })

  test('a signed-out visit to the callback signs in and completes', async ({
    browser,
    request,
  }) => {
    const cfg = stack()
    const before = await getGithubStatus(request)
    if (before.installation) {
      const removed = await request.delete(
        `${cfg.baseURL}/v1/github/installation`,
        { headers: authHeaders() },
      )
      expect(removed.status(), await removed.text()).toBe(204)
    }
    fake.configureAdmin()
    fake.setInstallationSuspended(7001, null)

    const started = await request.post(`${cfg.baseURL}/v1/github/install`, {
      headers: authHeaders(),
    })
    expect(started.status(), await started.text()).toBe(200)
    const { url } = (await started.json()) as { url: string }
    const state = new URL(url).searchParams.get('state')
    expect(state).toBeTruthy()
    const callbackUrl = `${cfg.baseURL}/settings/github/callback?code=install-admin&state=${state}&installation_id=7001`

    const context = await browser.newContext()
    const callbackPage = await context.newPage()
    try {
      await callbackPage.goto(callbackUrl)
      await expect(
        callbackPage.getByRole('heading', { name: 'Sign in' }),
      ).toBeVisible()
      expect(callbackPage.url()).toBe(callbackUrl)

      const release = await holdCallback(
        callbackPage,
        '/v1/github/oauth/callback',
      )
      await callbackPage
        .getByRole('button', { name: 'Use an API key instead' })
        .click()
      await callbackPage.getByLabel('API key').fill(cfg.apiKey)
      await callbackPage.getByRole('button', { name: 'Sign in' }).click()
      await expect(
        callbackPage.getByRole('heading', {
          name: 'Linking GitHub installation',
        }),
      ).toBeVisible()
      await saveShots(callbackPage, 'oauth-callback-progress')
      release()
      await expect(
        callbackPage.getByRole('heading', {
          name: 'GitHub installation linked',
        }),
      ).toBeVisible()
      await expect(callbackPage).toHaveURL(/\/settings\/integrations$/)
      await callbackPage
        .getByRole('link', { name: 'Go to Integrations' })
        .click()
      await expect(
        callbackPage.getByRole('heading', { name: 'acme-github' }),
      ).toBeVisible()
      const status = await getGithubStatus(request)
      expect(status.installation?.installation_id).toBe(7001)
    } finally {
      await context.close()
    }
  })
  test('goal pull requests tab shows opened, refreshed and unknown rows', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    fake.addRepository('acme/site', 'main', ['feature', 'broken'])
    const created = await request.post(
      `${cfg.baseURL}/v1/projects/default/goals`,
      {
        headers: authHeaders(),
        data: { name: 'Pull request goal', visibility: 'private' },
      },
    )
    expect(created.status(), await created.text()).toBe(201)
    const goalId = ((await created.json()) as { id: string }).id
    const task = await request.post(`${cfg.baseURL}/v1/goals/${goalId}/tasks`, {
      headers: authHeaders(),
      data: { title: 'Checkout page' },
    })
    expect(task.status(), await task.text()).toBe(201)
    const opened = await request.post(
      `${cfg.baseURL}/v1/goals/${goalId}/pull-requests`,
      {
        headers: authHeaders(),
        data: {
          repository: 'acme/site',
          head: 'feature',
          title: 'Add checkout page',
          task: 1,
        },
      },
    )
    expect(opened.status(), await opened.text()).toBe(201)
    const record = (await opened.json()) as {
      id: string
      number: number
      url: string
      state: string
    }
    expect(record.state).toBe('open')
    expect(record.number).toBe(1)

    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
    await page.getByRole('tab', { name: 'Pull requests' }).click()
    const row = page.locator(`li[data-pull-request-id="${record.id}"]`)
    await expect(row).toBeVisible()
    const link = row.getByRole('link', { name: 'acme/site#1' })
    await expect(link).toHaveAttribute('target', '_blank')
    await expect(link).toHaveAttribute('rel', 'noopener noreferrer')
    await expect(link).toHaveAttribute('href', record.url)
    await expect(row).toContainText('Add checkout page')
    await expect(row).toContainText('T-1')
    await expect(row).toContainText('opened by a person')
    await expect(row).toContainText('open')
    await expect(row).toContainText('checks none')
    await expect(row).toContainText('review none')

    const pull = fake.pullRequests.find(
      (entry) => entry.repository === 'acme/site' && entry.headRef === 'feature',
    )
    expect(pull).toBeTruthy()
    fake.updatePullRequest(pull!.nodeId, {
      merged: true,
      state: 'closed',
      checksState: 'FAILURE',
      reviewDecision: 'CHANGES_REQUESTED',
    })
    await row.getByRole('button', { name: 'Refresh' }).click()
    await expect(row).toContainText('merged')
    await expect(row).toContainText('checks failed')
    await expect(row).toContainText('changes requested')

    fake.queuePullRequestOutcome('server_error_after_create')
    const unknownResponse = await request.post(
      `${cfg.baseURL}/v1/goals/${goalId}/pull-requests`,
      {
        headers: authHeaders(),
        data: {
          repository: 'acme/site',
          head: 'broken',
          title: 'Broken change',
        },
      },
    )
    expect(unknownResponse.status(), await unknownResponse.text()).toBe(201)
    const unknown = (await unknownResponse.json()) as {
      id: string
      state: string
    }
    expect(unknown.state).toBe('unknown')
    await page.reload()
    await page.getByRole('tab', { name: 'Pull requests' }).click()
    const unknownRow = page.locator(`li[data-pull-request-id="${unknown.id}"]`)
    await expect(unknownRow).toBeVisible()
    await expect(unknownRow).toContainText('Broken change')
    await expect(unknownRow).toContainText('unknown')
    await expect(unknownRow).toContainText('did not clearly confirm')

    await mkdir('/tmp/sf-shots/prs', { recursive: true })
    const originalViewport = page.viewportSize() ?? {
      width: 1280,
      height: 900,
    }
    for (const scheme of ['dark', 'light'] as const) {
      await page.emulateMedia({ colorScheme: scheme })
      await page.setViewportSize({ width: 1280, height: 900 })
      await page.waitForTimeout(150)
      await page.screenshot({
        path: `/tmp/sf-shots/prs/goal-pull-requests-${scheme}-1280.png`,
        fullPage: true,
      })
      await page.setViewportSize({ width: 380, height: 800 })
      const dialog = page.getByRole('dialog', { name: 'Goal panel' })
      if (!(await dialog.isVisible())) {
        const openPanel = page.getByRole('button', { name: 'Goal panel' })
        if (await openPanel.isVisible()) await openPanel.click()
      }
      await expect(dialog).toBeVisible()
      await page.waitForTimeout(150)
      await page.screenshot({
        path: `/tmp/sf-shots/prs/goal-pull-requests-${scheme}-380.png`,
        fullPage: true,
      })
      await dialog.getByRole('button', { name: 'Close' }).click()
    }
    await page.emulateMedia({ colorScheme: null })
    await page.setViewportSize(originalViewport)
  })

  test('protected files are configured and shown on a pull request', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/integrations`)
    await expect(
      page.getByRole('heading', { name: 'Protected files' }),
    ).toBeVisible()
    await expect(page.getByText('recommended rules', { exact: true })).toBeVisible()
    const noChange = page.getByLabel('Any change counts')
    await expect(noChange).toHaveValue(/\.github\/\*\*/)
    const save = page.getByRole('button', { name: 'Save', exact: true })
    await expect(save).toBeDisabled()
    await saveShots(page, 'protected-files')

    await noChange.fill('/absolute')
    await save.click()
    await expect(page.getByRole('alert')).toContainText(
      'must not start with /',
    )
    await noChange.fill('rules.toml')
    await page.getByRole('button', { name: 'Block' }).click()
    await save.click()
    await expect(page.getByText('recommended rules', { exact: true })).toHaveCount(0)
    await page.reload()
    await expect(noChange).toHaveValue('rules.toml')
    await expect(page.getByRole('button', { name: 'Block' })).toHaveAttribute(
      'aria-pressed',
      'true',
    )

    fake.addRepository('acme/guarded', 'main', ['weaker'])
    fake.setChangedFiles('acme/guarded', 'weaker', [
      { filename: 'rules.toml', status: 'modified', additions: 1, deletions: 4 },
      { filename: 'src/lib.rs', status: 'modified', additions: 9, deletions: 0 },
    ])
    const created = await request.post(
      `${cfg.baseURL}/v1/projects/default/goals`,
      {
        headers: authHeaders(),
        data: { name: 'Guarded goal', visibility: 'private' },
      },
    )
    expect(created.status(), await created.text()).toBe(201)
    const goalId = ((await created.json()) as { id: string }).id
    const opened = await request.post(
      `${cfg.baseURL}/v1/goals/${goalId}/pull-requests`,
      {
        headers: authHeaders(),
        data: {
          repository: 'acme/guarded',
          head: 'weaker',
          title: 'Relax the rules',
        },
      },
    )
    expect(opened.status(), await opened.text()).toBe(201)
    await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
    await page.getByRole('tab', { name: 'Pull requests' }).click()
    const row = page.getByRole('listitem').filter({ hasText: 'Relax the rules' })
    await expect(row.getByText('draft', { exact: true })).toBeVisible()
    await row.getByText('Changes a protected file').click()
    await expect(row.getByText('rules.toml, +1 −4')).toBeVisible()
    await expect(row.getByText('src/lib.rs')).toHaveCount(0)
    await saveShots(page, 'protected-pull-request')

    await page.goto(`${cfg.baseURL}/p/default/settings/integrations`)
    await page.getByRole('button', { name: 'Use recommended rules' }).click()
    await expect(page.getByText('recommended rules', { exact: true })).toBeVisible()
    await expect(noChange).toHaveValue(/\.github\/\*\*/)
  })

  test('remove app asks for confirmation and deletes the stored app without calling github', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings`)
    const nav = page.getByRole('complementary', {
      name: 'Settings navigation',
    })
    await nav.getByRole('link', { name: 'GitHub', exact: true }).click()
    await expect(page).toHaveURL(/\/settings\/github$/)
    await expect(
      page.getByRole('heading', { name: 'GitHub App', exact: true }),
    ).toBeVisible()
    await expect(page.getByText('software-factory')).toBeVisible()

    await page.getByRole('button', { name: 'Remove app' }).click()
    const dialog = page.getByRole('dialog', { name: 'Remove GitHub App?' })
    await expect(dialog).toBeVisible()
    await expect(dialog).toContainText('software-factory')
    await expect(dialog).toContainText(
      'Every organisation loses its GitHub link',
    )
    await expect(dialog).toContainText(
      'goals can no longer push or open pull requests',
    )
    await expect(dialog).toContainText('must also be deleted on GitHub')
    await saveShots(page, 'remove-app-confirm', false)
    await dialog.getByRole('button', { name: 'Cancel' }).click()
    await expect(dialog).toHaveCount(0)
    await expect(
      page.getByRole('heading', { name: 'GitHub App', exact: true }),
    ).toBeVisible()

    const pathsBefore = fake.paths.length
    await page.getByRole('button', { name: 'Remove app' }).click()
    const confirmDialog = page.getByRole('dialog', {
      name: 'Remove GitHub App?',
    })
    await confirmDialog.getByRole('button', { name: 'Remove app' }).click()
    await expect(
      page.getByRole('button', { name: 'Create on GitHub' }),
    ).toBeVisible()
    await expect(
      page.getByRole('heading', { name: 'GitHub App', exact: true }),
    ).toHaveCount(0)
    expect(fake.paths.length).toBe(pathsBefore)
    await saveShots(page, 'app-removed')
    const status = await getGithubStatus(request)
    expect(status).toEqual({ app: null, installation: null })
  })

})
