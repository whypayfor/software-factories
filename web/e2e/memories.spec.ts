import { execFileSync } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { readFile } from 'node:fs/promises'
import {
  test,
  expect,
  type APIRequestContext,
  type Browser,
  type Page,
} from '@playwright/test'
import { readStackConfig, skipReason, type StackConfig } from './stack-env'

const skip = skipReason()
const config: StackConfig | null = skip === null ? readStackConfig() : null

function stack(): StackConfig {
  if (!config) throw new Error('e2e stack is skipped')
  return config
}

test.describe('memories settings', () => {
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

  async function inviteMember(
    browser: Browser,
    request: APIRequestContext,
    email: string,
    name: string,
    password: string,
  ): Promise<{ page: Page; close: () => Promise<void> }> {
    const cfg = stack()
    const invited = await request.post(`${cfg.baseURL}/v1/invites`, {
      headers: authHeaders(),
      data: { email, role: 'member' },
    })
    expect(invited.status(), await invited.text()).toBe(201)
    const invite = (await invited.json()) as { token: string }
    const context = await browser.newContext()
    const page = await context.newPage()
    await page.goto(`${cfg.baseURL}/accept-invite?token=${invite.token}`)
    await expect(
      page.getByRole('heading', { name: 'Accept invite' }),
    ).toBeVisible()
    await page.getByLabel('Name').fill(name)
    await page.getByLabel('Password').fill(password)
    await page.getByRole('button', { name: 'Accept invite' }).click()
    await expect(page).toHaveURL(/\/p\/default$/)
    await expect(
      page.getByRole('heading', { name: 'What should we work on?' }),
    ).toBeVisible()
    return { page, close: () => context.close() }
  }

  async function removeMemberByEmail(
    request: APIRequestContext,
    email: string,
  ): Promise<void> {
    const cfg = stack()
    const response = await request.get(`${cfg.baseURL}/v1/members`, {
      headers: authHeaders(),
    })
    if (!response.ok()) return
    const body = (await response.json()) as {
      members: Array<{ user: string; email: string }>
    }
    const found = body.members.find((member) => member.email === email)
    if (found) {
      await request.delete(`${cfg.baseURL}/v1/members/${found.user}`, {
        headers: authHeaders(),
      })
    }
  }

  async function deleteMemoriesMatching(
    request: APIRequestContext,
    path: string,
    needle: string,
  ): Promise<void> {
    const cfg = stack()
    const response = await request.get(`${cfg.baseURL}${path}?limit=200`, {
      headers: authHeaders(),
    })
    if (!response.ok()) return
    const body = (await response.json()) as {
      memories: Array<{ id: string; text: string }>
    }
    for (const memory of body.memories.filter((item) =>
      item.text.includes(needle),
    )) {
      await request.delete(`${cfg.baseURL}${path}/${memory.id}`, {
        headers: authHeaders(),
      })
    }
  }

  async function restoreSwitches(request: APIRequestContext): Promise<void> {
    const cfg = stack()
    await request.put(`${cfg.baseURL}/v1/organisation/memories/settings`, {
      headers: authHeaders(),
      data: { enabled: true },
    })
    await request.put(`${cfg.baseURL}/v1/instance/memories`, {
      headers: authHeaders(),
      data: { enabled: true },
    })
  }

  async function resetDigest(request: APIRequestContext): Promise<void> {
    const cfg = stack()
    await request.put(`${cfg.baseURL}/v1/organisation/memories/digest`, {
      headers: authHeaders(),
      data: { enabled: false, model: null },
    })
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

  function insertGeneratedMemory(
    db: string,
    orgId: string,
    memoryId: string,
    text: string,
  ): void {
    const escaped = text.replace(/'/g, "''")
    execFileSync('psql', [
      '-h',
      '/tmp/sf-pg',
      '-d',
      db,
      '-v',
      'ON_ERROR_STOP=1',
      '-c',
      `INSERT INTO memories (id, org_id, scope, owner_user_id, text, created_by_user_id, kind) VALUES ('${memoryId}', '${orgId}', 'org', NULL, '${escaped}', NULL, 'generated')`,
    ])
  }

  test('adds, searches, edits and deletes a personal memory and explains errors', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const token = `needle${stamp}`
    const original = `Personal memory ${stamp} ${token}`
    const edited = `Personal memory edited ${stamp} ${token}`
    const duplicate = `Duplicate check ${stamp}`

    try {
      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/settings/memories`)
      await expect(
        page.getByRole('heading', { name: 'Your memories' }),
      ).toBeVisible()
      await expect(
        page.getByText(
          'Things you asked to be remembered. Only you and the chats you start can see them.',
        ),
      ).toBeVisible()

      await page.getByLabel('New memory').fill(original)
      await page.getByRole('button', { name: 'Add', exact: true }).click()
      const row = page.getByRole('group', { name: 'Memory' }).filter({
        hasText: token,
      })
      await expect(row).toContainText(original)
      await expect(row).toContainText('Added by you')

      const search = page.getByRole('searchbox', { name: 'Search memories' })
      await search.fill(token)
      await expect(row).toBeVisible()
      await expect(row.getByText('Added by you')).toBeVisible()

      await row.getByRole('button', { name: 'Edit' }).click()
      await page.getByLabel('Edit memory').fill(edited)
      await row.getByRole('button', { name: 'Save' }).click()
      await expect(row).toContainText(edited)
      await expect(row).toContainText('edited')

      await row.getByRole('button', { name: 'Delete' }).click()
      const dialog = page.getByRole('dialog', { name: 'Delete memory?' })
      await expect(dialog).toContainText(
        'Agents will stop seeing this. Chats that already used it keep their copy.',
      )
      await dialog.getByRole('button', { name: 'Delete memory' }).click()
      await expect(row).toHaveCount(0)

      await search.fill('')
      await page.getByLabel('New memory').fill(duplicate)
      await page.getByRole('button', { name: 'Add', exact: true }).click()
      await expect(
        page.getByRole('group', { name: 'Memory' }).filter({
          hasText: duplicate,
        }),
      ).toBeVisible()
      await page.getByLabel('New memory').fill(duplicate)
      await page.getByRole('button', { name: 'Add', exact: true }).click()
      await expect(
        page.getByText('That is already saved.', { exact: true }),
      ).toBeVisible()

      await page.getByLabel('New memory').fill('password=supersecret123')
      await page.getByRole('button', { name: 'Add', exact: true }).click()
      await expect(
        page.getByText(
          'That looks like a password or token, so it was not saved.',
          { exact: true },
        ),
      ).toBeVisible()
    } finally {
      await deleteMemoriesMatching(request, '/v1/memories', `${stamp}`)
      await restoreSwitches(request)
    }
  })

  test('manages organisation memories and shows read-only and disabled states', async ({
    page,
    browser,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const email = `e2e-memories-${stamp}@example.com`
    const memberName = 'E2E Memories Member'
    const orgMemory = `Org convention ${stamp}`
    let member: { page: Page; close: () => Promise<void> } | null = null

    try {
      const whoamiResponse = await request.get(`${cfg.baseURL}/v1/whoami`, {
        headers: authHeaders(),
      })
      expect(whoamiResponse.status(), await whoamiResponse.text()).toBe(200)
      const whoami = (await whoamiResponse.json()) as {
        org_name: string | null
        user: { name: string | null; email: string } | null
      }
      const organisationName = whoami.org_name ?? 'default'
      const adminName = whoami.user?.name ?? whoami.user?.email ?? ''

      member = await inviteMember(
        browser,
        request,
        email,
        memberName,
        'e2e-memories-password',
      )

      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/settings/organisation-memories`)
      await expect(
        page.getByRole('heading', { name: 'Organisation memories' }),
      ).toBeVisible()
      await expect(
        page.getByText(
          `Shared facts and conventions. Everyone in ${organisationName} and their agents can read these.`,
        ),
      ).toBeVisible()
      const orgSwitch = page.getByRole('switch', {
        name: 'Memories for this organisation',
      })
      await expect(orgSwitch).toBeChecked()
      await expect(
        page.getByText(
          'When off, agents and people in this organisation cannot read or save memories. Nothing is deleted.',
        ),
      ).toBeVisible()

      await page.getByLabel('New memory').fill(orgMemory)
      await page.getByRole('button', { name: 'Add', exact: true }).click()
      const orgRow = page.getByRole('group', { name: 'Memory' }).filter({
        hasText: orgMemory,
      })
      await expect(orgRow).toContainText(orgMemory)
      if (adminName) await expect(orgRow).toContainText(adminName)

      await member.page.goto(`${cfg.baseURL}/p/default/settings/organisation-memories`)
      await expect(
        member.page.getByRole('heading', { name: 'Organisation memories' }),
      ).toBeVisible()
      await expect(
        member.page.getByRole('group', { name: 'Memory' }).filter({
          hasText: orgMemory,
        }),
      ).toBeVisible()
      await expect(
        member.page.getByText('Owners and admins manage these.', {
          exact: true,
        }),
      ).toBeVisible()
      await expect(
        member.page.getByText('Your data', { exact: true }),
      ).toHaveCount(0)
      await expect(member.page.getByLabel('New memory')).toHaveCount(0)
      await expect(
        member.page.getByRole('button', { name: 'Edit' }),
      ).toHaveCount(0)
      await expect(
        member.page.getByRole('button', { name: 'Delete' }),
      ).toHaveCount(0)
      await expect(
        member.page.getByRole('switch', {
          name: 'Memories for this organisation',
        }),
      ).toHaveCount(0)

      await orgSwitch.click()
      await expect(orgSwitch).not.toBeChecked()
      await expect(
        page.getByText('Memories are turned off for this organisation.', {
          exact: true,
        }),
      ).toBeVisible()
      await expect(page.getByLabel('New memory')).toHaveCount(0)
      await expect(
        page.getByRole('group', { name: 'Memory' }).filter({
          hasText: orgMemory,
        }),
      ).toHaveCount(0)

      await page.goto(`${cfg.baseURL}/p/default/settings/memories`)
      await expect(
        page.getByText('Memories are turned off for this organisation.', {
          exact: true,
        }),
      ).toBeVisible()
      await expect(page.getByLabel('New memory')).toHaveCount(0)

      await member.page.goto(`${cfg.baseURL}/p/default/settings/memories`)
      await expect(
        member.page.getByText('Memories are turned off for this organisation.', {
          exact: true,
        }),
      ).toBeVisible()

      await page.goto(`${cfg.baseURL}/p/default/settings/organisation-memories`)
      const orgSwitchAgain = page.getByRole('switch', {
        name: 'Memories for this organisation',
      })
      await expect(orgSwitchAgain).not.toBeChecked()
      await orgSwitchAgain.click()
      await expect(orgSwitchAgain).toBeChecked()
      await expect(
        page.getByRole('group', { name: 'Memory' }).filter({
          hasText: orgMemory,
        }),
      ).toBeVisible()

      await member.page.goto(`${cfg.baseURL}/p/default/settings/organisation-memories`)
      await expect(
        member.page.getByRole('group', { name: 'Memory' }).filter({
          hasText: orgMemory,
        }),
      ).toBeVisible()
      await expect(
        member.page.getByText('Owners and admins manage these.', {
          exact: true,
        }),
      ).toBeVisible()
    } finally {
      if (member) await member.close()
      await restoreSwitches(request)
      await deleteMemoriesMatching(request, '/v1/organisation/memories', `${stamp}`)
      await removeMemberByEmail(request, email)
    }
  })

  test('exports and deletes all personal memories', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const first = `Personal export ${stamp} one`
    const second = `Personal export ${stamp} two`

    try {
      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/settings/memories`)
      await expect(
        page.getByRole('heading', { name: 'Your memories' }),
      ).toBeVisible()

      for (const text of [first, second]) {
        await page.getByLabel('New memory').fill(text)
        await page.getByRole('button', { name: 'Add', exact: true }).click()
        await expect(
          page.getByRole('group', { name: 'Memory' }).filter({
            hasText: text,
          }),
        ).toBeVisible()
      }

      await expect(page.getByText('Your data', { exact: true })).toBeVisible()
      const downloadPromise = page.waitForEvent('download')
      await page.getByRole('button', { name: 'Export', exact: true }).click()
      const download = await downloadPromise
      expect(download.suggestedFilename()).toBe('memories.json')
      const downloadPath = await download.path()
      if (!downloadPath) throw new Error('download has no path')
      const exported = JSON.parse(await readFile(downloadPath, 'utf8')) as {
        scope: string
        memories: Array<{ text: string }>
      }
      expect(exported.scope).toBe('user')
      expect(exported.memories).toHaveLength(2)
      expect(
        exported.memories.map((memory) => memory.text).sort(),
      ).toEqual([first, second].sort())

      await page
        .getByRole('button', { name: 'Delete all', exact: true })
        .click()
      const dialog = page.getByRole('dialog', { name: 'Delete all memories?' })
      await expect(dialog).toContainText(
        'Agents will stop seeing them. Chats that already used them keep their copy.',
      )
      await expect(dialog).toContainText('This deletes all 2 memories.')
      const confirm = dialog.getByRole('button', {
        name: 'Delete all',
        exact: true,
      })
      await expect(confirm).toBeDisabled()
      await dialog
        .getByLabel('Type delete all to confirm')
        .fill('delete all')
      await expect(confirm).toBeEnabled()
      await confirm.click()
      await expect(dialog).toHaveCount(0)
      await expect(
        page.getByText('Deleted 2 memories.', { exact: true }),
      ).toBeVisible()
      await expect(page.getByRole('group', { name: 'Memory' })).toHaveCount(0)
    } finally {
      await deleteMemoriesMatching(request, '/v1/memories', `${stamp}`)
      await restoreSwitches(request)
    }
  })

  test('exports and deletes all organisation memories as admin and hides the card from members', async ({
    page,
    browser,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const email = `e2e-memories-export-${stamp}@example.com`
    const first = `Org export ${stamp} one`
    const second = `Org export ${stamp} two`
    let member: { page: Page; close: () => Promise<void> } | null = null

    try {
      member = await inviteMember(
        browser,
        request,
        email,
        'E2E Export Member',
        'e2e-memories-password',
      )
      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/settings/organisation-memories`)
      await expect(
        page.getByRole('heading', { name: 'Organisation memories' }),
      ).toBeVisible()

      for (const text of [first, second]) {
        await page.getByLabel('New memory').fill(text)
        await page.getByRole('button', { name: 'Add', exact: true }).click()
        await expect(
          page.getByRole('group', { name: 'Memory' }).filter({
            hasText: text,
          }),
        ).toBeVisible()
      }

      await expect(page.getByText('Your data', { exact: true })).toBeVisible()
      const downloadPromise = page.waitForEvent('download')
      await page.getByRole('button', { name: 'Export', exact: true }).click()
      const download = await downloadPromise
      expect(download.suggestedFilename()).toBe('organisation-memories.json')
      const downloadPath = await download.path()
      if (!downloadPath) throw new Error('download has no path')
      const exported = JSON.parse(await readFile(downloadPath, 'utf8')) as {
        scope: string
        memories: Array<{ text: string; author: { name: string } | null }>
      }
      expect(exported.scope).toBe('organisation')
      expect(exported.memories).toHaveLength(2)
      expect(
        exported.memories.map((memory) => memory.text).sort(),
      ).toEqual([first, second].sort())

      await member.page.goto(
        `${cfg.baseURL}/p/default/settings/organisation-memories`,
      )
      await expect(
        member.page.getByRole('heading', { name: 'Organisation memories' }),
      ).toBeVisible()
      await expect(
        member.page.getByRole('group', { name: 'Memory' }).filter({
          hasText: first,
        }),
      ).toBeVisible()
      await expect(
        member.page.getByText('Your data', { exact: true }),
      ).toHaveCount(0)
      await expect(
        member.page.getByRole('button', { name: 'Export', exact: true }),
      ).toHaveCount(0)
      await expect(
        member.page.getByRole('button', { name: 'Delete all', exact: true }),
      ).toHaveCount(0)

      await page
        .getByRole('button', { name: 'Delete all', exact: true })
        .click()
      const dialog = page.getByRole('dialog', { name: 'Delete all memories?' })
      await expect(dialog).toContainText(
        'Agents will stop seeing them. Chats that already used them keep their copy.',
      )
      await expect(dialog).toContainText('This deletes all 2 memories.')
      const confirm = dialog.getByRole('button', {
        name: 'Delete all',
        exact: true,
      })
      await expect(confirm).toBeDisabled()
      await dialog
        .getByLabel('Type delete all to confirm')
        .fill('delete all')
      await expect(confirm).toBeEnabled()
      await confirm.click()
      await expect(dialog).toHaveCount(0)
      await expect(
        page.getByText('Deleted 2 memories.', { exact: true }),
      ).toBeVisible()
      await expect(page.getByRole('group', { name: 'Memory' })).toHaveCount(0)
    } finally {
      if (member) await member.close()
      await restoreSwitches(request)
      await deleteMemoriesMatching(
        request,
        '/v1/organisation/memories',
        `${stamp}`,
      )
      await removeMemberByEmail(request, email)
    }
  })

  test('manages the digest, runs it and shows generated memories read-only', async ({
    page,
    browser,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const email = `e2e-digest-${stamp}@example.com`
    const generatedId = randomUUID()
    const generatedText = `Generated digest fact ${stamp}`
    let member: { page: Page; close: () => Promise<void> } | null = null

    try {
      await restoreSwitches(request)
      await resetDigest(request)
      await ensureProvider(request)

      const whoamiResponse = await request.get(`${cfg.baseURL}/v1/whoami`, {
        headers: authHeaders(),
      })
      expect(whoamiResponse.status(), await whoamiResponse.text()).toBe(200)
      const whoami = (await whoamiResponse.json()) as {
        org: string | null
        org_name: string | null
      }
      expect(whoami.org).not.toBeNull()
      const orgId = (whoami.org ?? '').replace(/^org_/, '')
      expect(orgId).not.toBe('')
      const organisationName = whoami.org_name ?? 'default'

      const modelsResponse = await request.get(`${cfg.baseURL}/v1/models`, {
        headers: authHeaders(),
      })
      expect(modelsResponse.status(), await modelsResponse.text()).toBe(200)
      const modelsBody = (await modelsResponse.json()) as {
        models: Array<{ id: string }>
      }
      const model = modelsBody.models[0]?.id ?? ''
      expect(model).not.toBe('')

      await signInWithApiKey(page)
      await page.setViewportSize({ width: 390, height: 844 })
      await page.goto(`${cfg.baseURL}/p/default/settings/organisation-memories`)
      await expect(
        page.getByRole('heading', { name: 'Organisation memories' }),
      ).toBeVisible()

      const digestSwitch = page.getByRole('switch', {
        name: 'Digest of shared work',
      })
      await expect(digestSwitch).toBeVisible()
      await expect(digestSwitch).toBeDisabled()
      await expect(
        page.getByText(
          `Once a day, an agent reads the shared goals of the last 14 days and writes short memories about who is working on what and how it relates. Everyone in ${organisationName} can read them, including about shared goals they are not a member of. Private goals, chats and message text are never read. Each run costs at most $0.50.`,
          { exact: true },
        ),
      ).toBeVisible()
      const overflow = await page.evaluate(
        () =>
          document.documentElement.scrollWidth -
          document.documentElement.clientWidth,
      )
      expect(overflow).toBeLessThanOrEqual(0)
      await expect(
        page.getByText('Choose a model first.', { exact: true }),
      ).toBeVisible()
      const runNow = page.getByRole('button', { name: 'Run now' })
      await expect(runNow).toBeDisabled()

      const modelButton = page.getByRole('button', { name: 'Digest model' })
      await modelButton.click()
      await page.getByRole('option', { name: model, exact: true }).click()
      await expect(digestSwitch).toBeEnabled()
      await expect(
        page.getByText('Choose a model first.', { exact: true }),
      ).toHaveCount(0)

      await digestSwitch.click()
      await expect(digestSwitch).toBeChecked()
      await expect(runNow).toBeEnabled()

      let postSeen = false
      let digestPolls = 0
      let listRequests = 0
      await page.route(
        '**/v1/organisation/memories/digest',
        async (route) => {
          if (route.request().method() !== 'GET' || !postSeen) {
            await route.continue()
            return
          }
          digestPolls += 1
          const now = new Date().toISOString()
          const running = digestPolls < 2
          await route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({
              enabled: true,
              model,
              last_run: {
                id: 'mdig_0123456789abcdef0123456789abcdef',
                status: running ? 'running' : 'skipped',
                started_at: now,
                finished_at: running ? null : now,
                memories_written: 0,
                detail: null,
                session_id: null,
              },
            }),
          })
        },
      )
      await page.route(
        '**/v1/organisation/memories?*',
        async (route) => {
          if (route.request().method() === 'GET') listRequests += 1
          await route.continue()
        },
      )
      await page.route(
        '**/v1/organisation/memories/digest/run',
        async (route) => {
          if (route.request().method() !== 'POST') {
            await route.continue()
            return
          }
          postSeen = true
          const now = new Date().toISOString()
          await route.fulfill({
            status: 201,
            contentType: 'application/json',
            body: JSON.stringify({
              id: 'mdig_0123456789abcdef0123456789abcdef',
              status: 'running',
              started_at: now,
              finished_at: null,
              memories_written: 0,
              detail: null,
              session_id: null,
            }),
          })
        },
      )
      const listRequestsBeforeRun = listRequests
      await runNow.click()
      await expect(
        page.getByText(/Last run: Running ·/),
      ).toBeVisible()
      await expect(runNow).toBeDisabled()
      await expect(
        page.getByText(
          /Last run: Skipped: no shared work in the last 14 days/,
        ),
      ).toBeVisible({ timeout: 10000 })
      await expect(
        page.getByText('Wrote 0 memories.', { exact: true }),
      ).toBeVisible()
      await expect.poll(() => listRequests).toBeGreaterThan(listRequestsBeforeRun)
      await page.unroute('**/v1/organisation/memories/digest')
      await page.unroute('**/v1/organisation/memories?*')
      await page.unroute('**/v1/organisation/memories/digest/run')

      await page.reload()
      const reloadedSwitch = page.getByRole('switch', {
        name: 'Digest of shared work',
      })
      await expect(reloadedSwitch).toBeChecked()
      await expect(
        page.getByRole('button', { name: 'Digest model' }),
      ).toContainText(model)
      await reloadedSwitch.click()
      await expect(reloadedSwitch).not.toBeChecked()

      const digestResponse = await request.get(
        `${cfg.baseURL}/v1/organisation/memories/digest`,
        { headers: authHeaders() },
      )
      expect(digestResponse.status(), await digestResponse.text()).toBe(200)
      const digestBody = (await digestResponse.json()) as {
        enabled: boolean
        model: string | null
      }
      expect(digestBody.enabled).toBe(false)
      expect(digestBody.model).toBe(model)

      insertGeneratedMemory(cfg.db, orgId, generatedId, generatedText)
      await page.reload()
      const generatedRow = page
        .getByRole('group', { name: 'Memory' })
        .filter({ hasText: generatedText })
      await expect(generatedRow).toBeVisible()
      await expect(
        generatedRow.getByText('Generated', { exact: true }),
      ).toBeVisible()
      await expect(
        generatedRow.getByText('Generated by an agent', { exact: true }),
      ).toBeVisible()
      await expect(
        generatedRow.getByRole('button', { name: 'Edit' }),
      ).toHaveCount(0)
      await expect(
        generatedRow.getByRole('button', { name: 'Delete' }),
      ).toBeVisible()

      member = await inviteMember(
        browser,
        request,
        email,
        'E2E Digest Member',
        'e2e-memories-password',
      )
      await member.page.goto(
        `${cfg.baseURL}/p/default/settings/organisation-memories`,
      )
      await expect(
        member.page.getByRole('heading', { name: 'Organisation memories' }),
      ).toBeVisible()
      await expect(
        member.page.getByText(
          'Digest of shared work is off. Last run: never.',
          { exact: true },
        ),
      ).toBeVisible()
      await expect(
        member.page.getByRole('switch', { name: 'Digest of shared work' }),
      ).toHaveCount(0)
      await expect(
        member.page.getByRole('button', { name: 'Digest model' }),
      ).toHaveCount(0)
      await expect(
        member.page.getByRole('button', { name: 'Run now' }),
      ).toHaveCount(0)
      const memberGeneratedRow = member.page
        .getByRole('group', { name: 'Memory' })
        .filter({ hasText: generatedText })
      await expect(memberGeneratedRow).toBeVisible()
      await expect(
        memberGeneratedRow.getByText('Generated', { exact: true }),
      ).toBeVisible()
      await expect(
        memberGeneratedRow.getByRole('button', { name: 'Edit' }),
      ).toHaveCount(0)
    } finally {
      if (member) await member.close()
      await restoreSwitches(request)
      await resetDigest(request)
      await deleteMemoriesMatching(
        request,
        '/v1/organisation/memories',
        `${stamp}`,
      )
      await removeMemberByEmail(request, email)
    }
  })

  test('toggles the instance memories switch and restores it', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    try {
      await signInWithApiKey(page)
      await page.goto(`${cfg.baseURL}/p/default/settings/instance-memories`)
      await expect(
        page.getByRole('heading', { name: 'Memories', exact: true }),
      ).toBeVisible()
      const toggle = page.getByRole('switch', { name: 'Memories' })
      await expect(toggle).toBeChecked()
      await expect(
        page.getByText(
          'Lets people and agents save and look up memories. Each organisation can also turn this off for itself.',
        ),
      ).toBeVisible()

      await toggle.click()
      await expect(toggle).not.toBeChecked()
      await page.goto(`${cfg.baseURL}/p/default/settings/memories`)
      await expect(
        page.getByText('Memories are turned off for this installation.', {
          exact: true,
        }),
      ).toBeVisible()

      await page.goto(`${cfg.baseURL}/p/default/settings/instance-memories`)
      const toggleAgain = page.getByRole('switch', { name: 'Memories' })
      await expect(toggleAgain).not.toBeChecked()
      await toggleAgain.click()
      await expect(toggleAgain).toBeChecked()
    } finally {
      await restoreSwitches(request)
    }
  })
})
