import { test, expect, type Page } from '@playwright/test'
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

interface VoiceStatusBody {
  enabled: boolean
  installed: boolean
}

function voiceBody(status: VoiceStatusBody) {
  return { ...status, model: voiceModel }
}

test.describe('voice dictation settings', () => {
  test.skip(skip !== null, skip ?? 'end-to-end stack is unavailable')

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

  test('shows the model details and toggles dictation off', async ({ page }) => {
    const cfg = stack()
    let status: VoiceStatusBody = { enabled: true, installed: false }
    const putRequests: Array<{ method: string; body: unknown }> = []
    await page.route('**/v1/voice', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(voiceBody(status)),
      })
    })
    await page.route('**/v1/instance/voice', async (route) => {
      const body = route.request().postDataJSON() as { enabled: boolean }
      putRequests.push({ method: route.request().method(), body })
      status = { ...status, enabled: body.enabled }
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(voiceBody(status)),
      })
    })

    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/voice`)

    await expect(
      page.getByRole('heading', { name: 'Voice dictation' }),
    ).toBeVisible()
    await expect(
      page
        .getByRole('navigation', { name: 'Settings sections' })
        .getByRole('link', { name: 'Voice dictation' }),
    ).toBeVisible()

    const toggle = page.getByRole('switch', { name: 'Voice dictation' })
    await expect(toggle).toBeChecked()
    await expect(
      page.getByText(
        'People can dictate messages with the microphone. Speech is turned into text in their browser; no audio is sent to this server.',
      ),
    ).toBeVisible()
    await expect(
      page.getByText('Parakeet TDT 0.6B v3', { exact: true }),
    ).toBeVisible()
    await expect(page.getByText('660 MB')).toBeVisible()
    await expect(
      page.getByText('CC-BY-4.0', { exact: true }),
    ).toBeVisible()
    await expect(
      page.getByText(
        'NVIDIA Parakeet TDT 0.6B v3, licensed under CC BY 4.0; ONNX export by istupakov',
      ),
    ).toBeVisible()
    await expect(page.getByText('Not installed')).toBeVisible()
    await expect(
      page.getByText(
        'The speech model is not on this server yet. Until it is, the microphone stays hidden.',
      ),
    ).toBeVisible()

    await toggle.click()
    await expect.poll(() => putRequests).toEqual([
      { method: 'PUT', body: { enabled: false } },
    ])
    await expect(toggle).not.toBeChecked()
    await expect(
      page.getByText('The microphone is hidden for everyone.'),
    ).toBeVisible()
  })

  test('restores the switch and shows the error when saving fails', async ({
    page,
  }) => {
    const cfg = stack()
    await page.route('**/v1/voice', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(voiceBody({ enabled: true, installed: false })),
      })
    })
    await page.route('**/v1/instance/voice', async (route) => {
      await route.fulfill({
        status: 500,
        contentType: 'application/json',
        body: JSON.stringify({
          error: {
            code: 'internal',
            message: 'Could not save voice settings',
          },
        }),
      })
    })

    await signInWithApiKey(page)
    await page.goto(`${cfg.baseURL}/p/default/settings/voice`)
    const toggle = page.getByRole('switch', { name: 'Voice dictation' })
    await expect(toggle).toBeChecked()

    await toggle.click()
    await expect(page.getByRole('alert')).toHaveText(
      'Could not save voice settings',
    )
    await expect(toggle).toBeChecked()
    await expect(
      page.getByText('The microphone is hidden for everyone.'),
    ).toHaveCount(0)
  })
})
