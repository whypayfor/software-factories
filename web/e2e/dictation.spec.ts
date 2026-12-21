import { test, expect, type APIRequestContext, type Page } from '@playwright/test'
import { readStackConfig, skipReason, type StackConfig } from './stack-env'

const skip = skipReason()
const config: StackConfig | null = skip === null ? readStackConfig() : null

function stack(): StackConfig {
  if (!config) throw new Error('e2e stack is skipped')
  return config
}

const voiceModel = {
  id: 'parakeet-tdt-0.6b-v3-int8',
  name: 'Parakeet TDT 0.6B v3',
  revision: '2b137ccbd5ba5421c1e1391a227af0ab94a9beb5',
  license: 'CC-BY-4.0',
  attribution:
    'NVIDIA Parakeet TDT 0.6B v3, licensed under CC BY 4.0; ONNX export by istupakov',
  total_bytes: 660024212,
  files: [
    {
      name: 'encoder-model.int8.onnx',
      bytes: 636386400,
      sha256: 'f'.repeat(64),
      path: '/v1/voice/model/2b137ccbd5ba5421c1e1391a227af0ab94a9beb5/encoder-model.int8.onnx',
    },
  ],
}

async function mockVoiceStatus(
  page: Page,
  status: { enabled: boolean; installed: boolean },
): Promise<void> {
  await page.route('**/v1/voice', async (route) => {
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({ ...status, model: voiceModel }),
    })
  })
}

interface DictationWindow extends Window {
  __SF_DICTATION__?: {
    transcribe: (
      samples: Float32Array,
      sampleRate: number,
    ) => Promise<string>
  }
  __dictationTranscribeCalls?: () => number
}

test.use({
  launchOptions: {
    args: [
      '--use-fake-ui-for-media-stream',
      '--use-fake-device-for-media-stream',
    ],
  },
})

test.describe('dictation in the web UI', () => {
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

  async function createGoal(
    request: APIRequestContext,
    name: string,
  ): Promise<string> {
    const cfg = stack()
    const created = await request.post(
      `${cfg.baseURL}/v1/projects/default/goals`,
      {
        headers: authHeaders(),
        data: { name, visibility: 'private' },
      },
    )
    expect(created.status(), await created.text()).toBe(201)
    return ((await created.json()) as { id: string }).id
  }

  async function createSession(
    request: APIRequestContext,
    title: string,
  ): Promise<string> {
    const cfg = stack()
    const created = await request.post(
      `${cfg.baseURL}/v1/projects/default/sessions`,
      {
        headers: authHeaders(),
        data: { model: cfg.model, title },
      },
    )
    expect(created.status(), await created.text()).toBe(201)
    return ((await created.json()) as { id: string }).id
  }

  async function installStub(page: Page, sentence: string): Promise<void> {
    await page.addInitScript((text) => {
      let calls = 0
      const target = window as DictationWindow
      target.__SF_DICTATION__ = {
        transcribe: async (_samples, sampleRate) => {
          calls += 1
          if (sampleRate !== 16000) {
            throw new Error('unexpected sample rate')
          }
          return text
        },
      }
      target.__dictationTranscribeCalls = () => calls
    }, sentence)
  }

  async function dictateInto(page: Page, composer: ReturnType<Page['getByLabel']>, expected: string): Promise<void> {
    await page.getByRole('button', { name: 'Dictate' }).click()
    await expect(
      page.getByRole('button', { name: 'Stop dictation' }),
    ).toBeVisible()
    await page.waitForTimeout(100)
    await page.getByRole('button', { name: 'Stop dictation' }).click()
    await expect(composer).toHaveValue(expected)
    await expect(composer).toBeFocused()
    await expect(page.getByRole('button', { name: 'Dictate' })).toBeVisible()
  }

  test('dictates into both composers, keeps drafts, sends nothing and hides without a transcriber', async ({
    page,
    browser,
    request,
  }) => {
    const cfg = stack()
    await ensureProvider(request)
    const sentence = 'dictated sentence from the browser test'
    const stamp = Date.now()
    const sessionId = await createSession(request, `Dictation session ${stamp}`)
    const goalId = await createGoal(request, `Dictation goal ${stamp}`)
    await mockVoiceStatus(page, { enabled: true, installed: true })
    await installStub(page, sentence)
    await signInWithApiKey(page)

    const requests: Array<{ url: string; method: string }> = []
    page.on('request', (captured) => {
      requests.push({ url: captured.url(), method: captured.method() })
    })

    await page.goto(`${cfg.baseURL}/p/default/sessions/${sessionId}`)
    const prompt = page.getByLabel('Prompt')
    await expect(prompt).toBeEnabled()
    const draft = 'Existing session draft: '
    await prompt.fill(draft)
    await expect(prompt).toBeFocused()
    await page.waitForTimeout(500)
    requests.length = 0
    await dictateInto(page, prompt, `${draft}${sentence}`)
    const sessionUrl = page.url()
    expect(sessionUrl).toContain(`/sessions/${sessionId}`)
    const cursor = await prompt.evaluate(
      (element) => (element as HTMLTextAreaElement).selectionStart,
    )
    expect(cursor).toBe(draft.length + sentence.length)
    expect(requests.some((entry) => entry.method !== 'GET')).toBe(false)
    expect(requests.some((entry) => entry.url.includes('/prompts'))).toBe(false)
    for (const entry of requests) {
      expect(new URL(entry.url).origin).toBe(new URL(cfg.baseURL).origin)
      expect(entry.url).not.toMatch(/transcrib|audio|voice/i)
    }

    requests.length = 0
    await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
    const composer = page.getByLabel('Message the orchestrator')
    await expect(composer).toBeEnabled()
    const goalDraft = 'Existing goal draft: '
    await composer.fill(goalDraft)
    await expect(composer).toBeFocused()
    await page.waitForTimeout(500)
    requests.length = 0
    await dictateInto(page, composer, `${goalDraft}${sentence}`)
    expect(page.url()).toContain(`/goals/${goalId}`)
    expect(requests.some((entry) => entry.method !== 'GET')).toBe(false)
    expect(requests.some((entry) => entry.url.includes('/messages'))).toBe(false)
    for (const entry of requests) {
      expect(new URL(entry.url).origin).toBe(new URL(cfg.baseURL).origin)
      expect(entry.url).not.toMatch(/transcrib|audio|voice/i)
    }

    const plainContext = await browser.newContext()
    try {
      const plainPage = await plainContext.newPage()
      await mockVoiceStatus(plainPage, { enabled: true, installed: true })
      await signInWithApiKey(plainPage)
      await plainPage.goto(`${cfg.baseURL}/p/default/sessions/${sessionId}`)
      const plainPrompt = plainPage.getByLabel('Prompt')
      await expect(plainPrompt).toBeEnabled()
      await expect(
        plainPage.getByRole('button', { name: 'Dictate' }),
      ).toHaveCount(0)
      await plainPage.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
      const plainComposer = plainPage.getByLabel('Message the orchestrator')
      await expect(plainComposer).toBeEnabled()
      await expect(
        plainPage.getByRole('button', { name: 'Dictate' }),
      ).toHaveCount(0)
    } finally {
      await plainContext.close()
    }
  })

  test('cancel discards the recording without inserting text', async ({
    page,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const goalId = await createGoal(request, `Cancel goal ${stamp}`)
    await mockVoiceStatus(page, { enabled: true, installed: true })
    await installStub(page, 'this text must not be inserted')
    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
    const composer = page.getByLabel('Message the orchestrator')
    await expect(composer).toBeEnabled()
    await composer.fill('Keep this draft')
    await page.getByRole('button', { name: 'Dictate' }).click()
    await expect(
      page.getByRole('button', { name: 'Stop dictation' }),
    ).toBeVisible()
    await page.getByRole('button', { name: 'Cancel' }).click()
    await expect(
      page.getByRole('button', { name: 'Stop dictation' }),
    ).toHaveCount(0)
    await expect(composer).toHaveValue('Keep this draft')
    await page.waitForTimeout(200)
    await expect(composer).toHaveValue('Keep this draft')
    const calls = await page.evaluate(() => {
      const target = window as DictationWindow
      return target.__dictationTranscribeCalls?.() ?? 0
    })
    expect(calls).toBe(0)
  })

  test('hides the microphone when the server reports not installed or disabled', async ({
    browser,
    request,
  }) => {
    const cfg = stack()
    const stamp = Date.now()
    const goalId = await createGoal(request, `Voice visibility goal ${stamp}`)
    const cases = [
      { enabled: true, installed: false },
      { enabled: false, installed: true },
    ]
    for (const status of cases) {
      const context = await browser.newContext()
      try {
        const casePage = await context.newPage()
        await installStub(casePage, 'this text must not be inserted')
        await mockVoiceStatus(casePage, status)
        await signInWithApiKey(casePage)
        const voiceResponse = casePage.waitForResponse((response) => {
          return new URL(response.url()).pathname === '/v1/voice'
        })
        await casePage.goto(`${cfg.baseURL}/p/default/goals/${goalId}`)
        await voiceResponse
        const composer = casePage.getByLabel('Message the orchestrator')
        await expect(composer).toBeEnabled()
        await expect(
          casePage.getByRole('button', { name: 'Dictate' }),
        ).toHaveCount(0)
      } finally {
        await context.close()
      }
    }
  })
})
