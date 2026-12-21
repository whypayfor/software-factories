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
