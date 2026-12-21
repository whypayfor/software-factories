import { describe, expect, it } from 'vitest'
import type { Whoami } from '../types'
import {
  buildGithubManifestForm,
  buildGithubManifestRequest,
  canCreateGithubApp,
  canManageGithub,
  createOnceCallbackGuard,
  githubAccountKindLabel,
  githubInstallationSettingsUrl,
  githubLinkRefusalMessage,
  githubOAuthCallbackOutcome,
  normalizeGithubHost,
  parseGithubCallbackQuery,
  validateGithubAppForm,
} from './github'

function whoami(
  permissions: string[],
  instanceAdmin = false,
): Whoami {
  return {
    principal: { kind: 'user', id: 'usr_1' },
    org: 'org_1',
    org_name: null,
    user: null,
    instance_admin: instanceAdmin,
    permissions,
  }
}

describe('github app form', () => {
  const baseValues = {
    name: 'Factories',
    githubOrg: '',
    enterprise: false,
    host: '',
    publicOrgs: false,
  }

  it('normalizes GitHub Enterprise Server hosts', () => {
    expect(normalizeGithubHost('')).toBe('')
    expect(normalizeGithubHost('  ghe.example.com/  ')).toBe(
      'https://ghe.example.com',
    )
    expect(normalizeGithubHost('http://127.0.0.1:19401/')).toBe(
      'http://127.0.0.1:19401',
    )
    expect(normalizeGithubHost('https://ghe.example.com')).toBe(
      'https://ghe.example.com',
    )
  })

  it('validates the app name and enterprise host', () => {
    expect(validateGithubAppForm(baseValues)).toEqual({})
    expect(validateGithubAppForm({ ...baseValues, name: '   ' })).toEqual({
      name: 'Enter an app name.',
    })
    expect(
      validateGithubAppForm({ ...baseValues, name: 'x'.repeat(101) }),
    ).toEqual({ name: 'App name must be 100 characters or fewer.' })
    expect(
      validateGithubAppForm({ ...baseValues, enterprise: true, host: '' }),
    ).toEqual({ host: 'Enter the GitHub Enterprise Server host.' })
    expect(
      validateGithubAppForm({
        ...baseValues,
        enterprise: true,
        host: 'ghe.example.com/path',
      }),
    ).toHaveProperty('host')
  })

  it('builds the manifest request only with the chosen options', () => {
    expect(buildGithubManifestRequest(baseValues, 'https://sf.example')).toEqual(
      {
        name: 'Factories',
        origin: 'https://sf.example',
        public: false,
      },
    )
    expect(
      buildGithubManifestRequest(
        {
          name: '  Factories  ',
          githubOrg: ' acme ',
          enterprise: true,
          host: 'ghe.example.com',
          publicOrgs: true,
        },
        'https://sf.example',
      ),
    ).toEqual({
      name: 'Factories',
      github_org: 'acme',
      web_url: 'https://ghe.example.com',
      public: true,
      origin: 'https://sf.example',
    })
  })

  it('builds the manifest form action with state in the query and manifest as the field', () => {
    const form = buildGithubManifestForm(
      'https://github.com/organizations/acme/settings/apps/new?existing=1',
      { name: 'Factories', public: false },
      'state-token',
    )
    const action = new URL(form.action)
    expect(action.origin + action.pathname).toBe(
      'https://github.com/organizations/acme/settings/apps/new',
    )
    expect(action.searchParams.get('state')).toBe('state-token')
    expect(action.searchParams.get('existing')).toBe('1')
    expect(JSON.parse(form.manifest)).toEqual({
      name: 'Factories',
      public: false,
    })
  })
})

describe('github installation helpers', () => {
  it('builds the installation settings url on the app web url', () => {
    expect(
      githubInstallationSettingsUrl('https://github.com/', 7001),
    ).toBe('https://github.com/settings/installations/7001')
    expect(
      githubInstallationSettingsUrl('https://ghe.example.com', 9),
    ).toBe('https://ghe.example.com/settings/installations/9')
  })

  it('labels account kinds', () => {
    expect(githubAccountKindLabel('organization')).toBe('Organisation')
    expect(githubAccountKindLabel('user')).toBe('User account')
  })

  it('checks permissions for each action', () => {
    const viewer = whoami([])
    expect(canCreateGithubApp(viewer)).toBe(false)
    expect(canManageGithub(viewer)).toBe(false)

    const instanceAdmin = whoami([], true)
    expect(canCreateGithubApp(instanceAdmin)).toBe(true)
    expect(canManageGithub(instanceAdmin)).toBe(true)

    const orgAdmin = whoami(['github.manage'])
    expect(canCreateGithubApp(orgAdmin)).toBe(false)
    expect(canManageGithub(orgAdmin)).toBe(true)

    const explicitInstance = whoami(['instance.manage'])
    expect(canCreateGithubApp(explicitInstance)).toBe(true)
    expect(canManageGithub(explicitInstance)).toBe(false)
    expect(canCreateGithubApp(null)).toBe(false)
  })
})

describe('github link refusal messages', () => {
  it('gives a plain sentence for every documented reason code', () => {
    const expected: Record<string, string> = {
      not_org_admin:
        'You need to be an admin of the GitHub organisation to link this installation.',
      already_linked: 'This installation is already linked to an organisation.',
      installation_not_visible:
        'That installation is not visible to your GitHub account.',
      wrong_user:
        'This link was started by a different user. Start again from the GitHub settings page.',
      state_expired:
        'The link request expired. Start again from the GitHub settings page.',
      state_used:
        'This link request was already used. Start again from the GitHub settings page.',
      invalid_state:
        'The link request is invalid. Start again from the GitHub settings page.',
      no_installation:
        'No GitHub App installation was found that you administer.',
      multiple_installations:
        'You administer more than one GitHub App installation, so it cannot be linked automatically.',
      not_account_owner:
        'You need to be the owner of the GitHub account to link this installation.',
      oauth_failed: 'GitHub sign-in failed. Try again.',
    }
    for (const [reason, sentence] of Object.entries(expected)) {
      expect(githubLinkRefusalMessage(reason)).toBe(sentence)
    }
    expect(githubLinkRefusalMessage('unknown_reason')).toBe(
      'Could not link the GitHub installation. Try again.',
    )
    expect(githubLinkRefusalMessage(null)).toBe(
      'Could not link the GitHub installation. Try again.',
    )
  })

  it('offers the link flow for a missing state with an installation id', () => {
    expect(githubOAuthCallbackOutcome('missing_state', 7001)).toEqual({
      message:
        'The GitHub App is installed, but it is not linked to this organisation yet.',
      action: 'link',
    })
    expect(githubOAuthCallbackOutcome('missing_state', undefined)).toEqual({
      message: 'Could not link the GitHub installation. Try again.',
      action: null,
    })
    expect(githubOAuthCallbackOutcome('not_org_admin', 7001)).toEqual({
      message:
        'You need to be an admin of the GitHub organisation to link this installation.',
      action: null,
    })
  })
})

describe('github callback handling', () => {
  it('runs the callback body only once', async () => {
    const guard = createOnceCallbackGuard()
    let calls = 0
    const task = async () => {
      calls += 1
      return 'done'
    }
    const first = guard(task)
    const second = guard(task)
    expect(first).not.toBeNull()
    expect(second).toBeNull()
    await expect(first).resolves.toBe('done')
    expect(calls).toBe(1)
  })

  it('parses callback query params and installation id', () => {
    expect(
      parseGithubCallbackQuery(
        '?code=abc&state=xyz&installation_id=7001&setup_action=install',
      ),
    ).toEqual({ code: 'abc', state: 'xyz', installationId: 7001 })
    expect(parseGithubCallbackQuery('?code=abc&state=xyz')).toEqual({
      code: 'abc',
      state: 'xyz',
      installationId: undefined,
    })
    expect(
      parseGithubCallbackQuery('?code=abc&state=xyz&installation_id=nope'),
    ).toEqual({ code: 'abc', state: 'xyz', installationId: undefined })
    expect(parseGithubCallbackQuery('')).toEqual({
      code: '',
      state: '',
      installationId: undefined,
    })
  })
})
