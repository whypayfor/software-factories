import http from 'node:http'
import type { AddressInfo } from 'node:net'

const TEST_PRIVATE_KEY_PEM = `-----BEGIN RSA PRIVATE KEY-----
MIIEowIBAAKCAQEAiA1/wvWkzhtBXqL1h2knITRjVK4ppuuI4qN6e8xPZmOOUEVV
bZr5AIaVMTdM5CeYkBZyiDVB9R/BZABjPoLCWoUT7Wp+mhfUatn8sAenJrh1UfYk
IauR2Ak45bQzTsgB/tqZSdqnV3+gMUZQxB5sL9uri+AeB9ofHsv5E43M++5cZ3cb
7sRIPfKZD+9rufDxadNAxtTlNPHtWMYZT66ssPEg2rIlZ43Exn6tfLW4QEddQRY6
YO2kxy3Trp+oifelQercFNzjN1hMAuiclKykuOyHkYOUllYjCuEBPVCxtFXLVp/S
im6pjWhfrT5W5erbea8rWd3YaxS8UhrriAMfqwIDAQABAoIBADxfkSRYkSuM2LNA
KShPtzd64eE/7+fMeU/pL38kKM/MuehQ/BnJPVnIXwgZ/Br6ny7BZ02eJIi78LuJ
mICy0cANccxXB5slm/NWjFUo8Dm0fQtD6MCwO+XcIc1864+4HXqUUpV9W+juD44O
H+UHgwaxuiw15d2iI1EtPng44o+gjtu8UWscoGi2fHzgmydXVJ4IRFbpiSHjaT0Y
W4EIgPF1TEkYESAG7/BBfELixE1Jy+bz3Gf83ORjRMCCp2rFkNe+9VaUV199bXWH
vRd868JOejOAzQfx9jngDROD7vgIPF8KpghQtmSUjUnLlaRNWoA3oFkhs45mFqFJ
LocxKAECgYEAv5/xkTqaLc/E5TxJ6ggZZkUwRwkUZvvToXnRzm32sH4c5iZDjSh5
li6tIO36ro3gIK/UOncGhelsAHfspEV3UvHt1qlXL3ypDbM5IRtrpKpcJlSuZgc/
lTHVbYGymVAciEQ/F8BOqHfG6z0haG+PyC7r+WmodZtMXQePMKDk6gECgYEAtcJD
z4u9+aMpsgleWGkXnCNO9Zf0SaiSw4NAV6+qn3QklSPn/+N1t1daSRunGR5k1O97
5E9Md5GcxfVw+r+E4n0zZQn5PyXXbZvIdXod0EzeDOPvLipA1zqBmGJv9wMRB7Z3
/pjXSaj/QezN5+WB5+GELi6DejnXON03zowQ0asCgYAbep4zi0nMw/yiOtEGpH6v
8cAIj77DPd2NTGDPz2kOyibuwhHxzhoRdUQScs399g5r4Yr3j1X6Ig0AzDG9JNEF
rffDTqlX//JmKotIuhvnkx5/yKjxrJxrkqfeejjYT2qoB9FcYJFnCzYVScDerxDZ
ThE8xPAJXWnH9WuNN6VcAQKBgQCU1VOzwuk4XvxIllVULhIwP9VrVBesrUYopPRu
GSGtWmyOV42lQvvkurnqvaMR9Yp5tvULWkfybSEkFLyEB4nn8L/CD+2yYOlMDtGS
KQH6zMbTZV44vk7EL1tpjcnDShaK60bNCxjXb3Q95owhRRUf7NHRAzOURYLQRI1r
K9Sl6wKBgDAKA9umxwzIhK96LjKvi2wdZ3UZQpVBSgLd2FtrWCV2Jm0CnzORG9gu
dWUsak6nSUKQctpLqJLvmkOSntcFYsOFsSlMmJuNYvRs7WImRV2Sprp3QuWjztm4
pKqnvHbzoHPJJnUL+SyAwhslJBzL1X63fRwU0AMe1YFR1l+tRen7
-----END RSA PRIVATE KEY-----
`

interface FakeUser {
  id: number
  login: string
}

export interface FakeInstallation {
  id: number
  accountId: number
  accountLogin: string
  kind: 'organization' | 'user'
  suspendedAt: string | null
}

export interface FakePullRequest {
  repository: string
  nodeId: string
  number: number
  url: string
  title: string
  headRef: string
  baseRef: string
  headSha: string
  state: string
  merged: boolean
  draft: boolean
  reviewDecision: string | null
  checksState: string | null
}

type FakePullRequestOutcome =
  | 'success'
  | 'already_exists'
  | 'server_error_after_create'
  | 'hang_after_create'

interface FakeRepository {
  id: number
  defaultBranch: string
  branches: Set<string>
  changedFiles: Map<string, JsonValue[]>
}

export interface RecordedManifest {
  path: string
  state: string
  manifest: Record<string, unknown>
  manifestFields: string[]
  otherFields: string[]
}

type JsonValue =
  | string
  | number
  | boolean
  | null
  | JsonValue[]
  | { [key: string]: JsonValue }

function sendJson(
  res: http.ServerResponse,
  status: number,
  body: unknown,
): void {
  res.writeHead(status, { 'content-type': 'application/json' })
  res.end(JSON.stringify(body))
}

function readBody(req: http.IncomingMessage): Promise<string> {
  return new Promise((resolve, reject) => {
    let raw = ''
    req.setEncoding('utf8')
    req.on('data', (chunk: string) => {
      raw += chunk
    })
    req.on('end', () => resolve(raw))
    req.on('error', reject)
  })
}

function bearerToken(req: http.IncomingMessage): string | null {
  const header = req.headers.authorization
  if (!header) return null
  const match = /^Bearer (.+)$/.exec(header)
  return match ? (match[1] ?? null) : null
}

function isJwt(token: string | null): boolean {
  return token !== null && token.split('.').length === 3
}

function pullRequestJson(pull: FakePullRequest): unknown {
  return {
    id: pull.number,
    node_id: pull.nodeId,
    number: pull.number,
    html_url: pull.url,
    url: pull.url,
    state: pull.state,
    merged: pull.merged,
    draft: pull.draft,
    title: pull.title,
    head: { ref: pull.headRef, sha: pull.headSha },
    base: { ref: pull.baseRef, sha: 'base-sha' },
  }
}

function graphqlNode(pull: FakePullRequest): unknown {
  return {
    id: pull.nodeId,
    number: pull.number,
    url: pull.url,
    state: pull.state === 'open' ? 'OPEN' : 'CLOSED',
    merged: pull.merged,
    isDraft: pull.draft,
    reviewDecision: pull.reviewDecision,
    headRefOid: pull.headSha,
    statusCheckRollup:
      pull.checksState === null ? null : { state: pull.checksState },
  }
}

export class FakeGithubServer {
  private server: http.Server | null = null
  private port = 0
  private usersByToken = new Map<string, FakeUser>()
  private installations = new Map<number, FakeInstallation>()
  private tokenInstallations = new Map<string, number[]>()
  private memberships = new Map<string, string>()
  private oauthCallbackUrl: string | null = null
  private appSlug = 'software-factory'
  private appId = 4242
  private clientId = 'Iv1.e2e-client'
  private clientSecret = 'e2e-client-secret'
  private repositories = new Map<string, FakeRepository>()
  private nextRepositoryId = 1001
  private pullRequestOutcomes: FakePullRequestOutcome[] = []
  private nextPullNumber = 1

  manifestCode = 'manifest-code'
  installCode = 'install-admin'
  installInstallationId = 7001
  linkCode = 'link-admin'
  manifests: RecordedManifest[] = []
  paths: string[] = []
  pullRequests: FakePullRequest[] = []
  lastPullRequestBody: Record<string, unknown> | null = null

  get baseUrl(): string {
    return `http://127.0.0.1:${this.port}`
  }

  static async start(): Promise<FakeGithubServer> {
    const fake = new FakeGithubServer()
    const server = http.createServer((req, res) => {
      void fake.handle(req, res).catch((error: unknown) => {
        sendJson(res, 500, {
          message: error instanceof Error ? error.message : 'fake error',
        })
      })
    })
    await new Promise<void>((resolve) => {
      server.listen(0, '127.0.0.1', resolve)
    })
    const address = server.address() as AddressInfo
    fake.server = server
    fake.port = address.port
    return fake
  }

  async close(): Promise<void> {
    const server = this.server
    this.server = null
    if (!server) return
    await new Promise<void>((resolve) => server.close(() => resolve()))
  }

  addUser(token: string, id: number, login: string): void {
    this.usersByToken.set(token, { id, login })
  }

  addInstallation(installation: FakeInstallation): void {
    this.installations.set(installation.id, installation)
  }

  setInstallationSuspended(id: number, suspendedAt: string | null): void {
    const installation = this.installations.get(id)
    if (installation) installation.suspendedAt = suspendedAt
  }

  setTokenInstallations(token: string, ids: number[]): void {
    this.tokenInstallations.set(token, ids)
  }

  setMembership(org: string, username: string, role: string): void {
    this.memberships.set(`${org}\u0000${username}`, role)
  }

  setCallbackUrl(url: string): void {
    this.oauthCallbackUrl = url
  }

  addRepository(
    fullName: string,
    defaultBranch = 'main',
    branches: string[] = [],
  ): void {
    const set = new Set<string>([defaultBranch, ...branches])
    this.repositories.set(fullName, {
      id: this.nextRepositoryId,
      defaultBranch,
      branches: set,
      changedFiles: new Map(),
    })
    this.nextRepositoryId += 1
  }

  setChangedFiles(fullName: string, branch: string, files: JsonValue[]): void {
    this.repositories.get(fullName)?.changedFiles.set(branch, files)
  }

  queuePullRequestOutcome(outcome: FakePullRequestOutcome): void {
    this.pullRequestOutcomes.push(outcome)
  }

  updatePullRequest(
    nodeId: string,
    patch: Partial<FakePullRequest>,
  ): boolean {
    const pull = this.pullRequests.find((entry) => entry.nodeId === nodeId)
    if (!pull) return false
    Object.assign(pull, patch)
    return true
  }

  private createStoredPullRequest(
    fullName: string,
    body: Record<string, unknown>,
  ): FakePullRequest {
    const number = Math.max(1, this.nextPullNumber)
    this.nextPullNumber = number + 1
    const pull: FakePullRequest = {
      repository: fullName,
      nodeId: `PR_${number}`,
      number,
      url: `${this.baseUrl}/${fullName}/pull/${number}`,
      title: typeof body.title === 'string' ? body.title : '',
      headRef: typeof body.head === 'string' ? body.head : '',
      baseRef: typeof body.base === 'string' ? body.base : '',
      headSha: `sha-${number}`,
      state: 'open',
      merged: false,
      draft: body.draft === true,
      reviewDecision: null,
      checksState: null,
    }
    this.pullRequests.push(pull)
    return pull
  }

  configureAdmin(org = 'acme-github', installationId = 7001): void {
    this.addUser('tok-install-admin', 1001, 'octoadmin')
    this.addUser('tok-link-admin', 1001, 'octoadmin')
    this.addInstallation({
      id: installationId,
      accountId: 501,
      accountLogin: org,
      kind: 'organization',
      suspendedAt: null,
    })
    this.setTokenInstallations('tok-install-admin', [installationId])
    this.setTokenInstallations('tok-link-admin', [installationId])
    this.setMembership(org, 'octoadmin', 'admin')
  }

  private installationJson(installation: FakeInstallation): JsonValue {
    return {
      id: installation.id,
      account: {
        id: installation.accountId,
        login: installation.accountLogin,
      },
      target_type:
        installation.kind === 'organization' ? 'Organization' : 'User',
      suspended_at: installation.suspendedAt,
    }
  }

  private async handle(
    req: http.IncomingMessage,
    res: http.ServerResponse,
  ): Promise<void> {
    const method = req.method ?? 'GET'
    const url = new URL(req.url ?? '/', 'http://127.0.0.1')
    const path = url.pathname
    this.paths.push(`${method} ${path}`)

    if (
      method === 'POST' &&
      (path === '/settings/apps/new' ||
        /^\/organizations\/[^/]+\/settings\/apps\/new$/.test(path))
    ) {
      const raw = await readBody(req)
      const params = new URLSearchParams(raw)
      const manifestFields = params.getAll('manifest')
      const otherFields = [...params.keys()].filter((key) => key !== 'manifest')
      const manifestText = manifestFields[0] ?? '{}'
      const manifest = JSON.parse(manifestText) as Record<string, unknown>
      const state = url.searchParams.get('state') ?? ''
      this.manifests.push({
        path,
        state,
        manifest,
        manifestFields,
        otherFields,
      })
      const redirectUrl = manifest.redirect_url
      const callbackUrls = manifest.callback_urls
      if (typeof redirectUrl !== 'string') {
        sendJson(res, 400, { message: 'manifest missing redirect_url' })
        return
      }
      if (Array.isArray(callbackUrls) && typeof callbackUrls[0] === 'string') {
        this.oauthCallbackUrl = callbackUrls[0]
      }
      const target = new URL(redirectUrl)
      target.searchParams.set('code', this.manifestCode)
      target.searchParams.set('state', state)
      res.writeHead(302, { location: target.toString() })
      res.end()
      return
    }

    if (
      method === 'GET' &&
      path === `/apps/${this.appSlug}/installations/new`
    ) {
      const callbackUrl = this.oauthCallbackUrl
      if (!callbackUrl) {
        sendJson(res, 400, { message: 'app not created' })
        return
      }
      const state = url.searchParams.get('state') ?? ''
      const target = new URL(callbackUrl)
      target.searchParams.set('code', this.installCode)
      target.searchParams.set('state', state)
      target.searchParams.set(
        'installation_id',
        String(this.installInstallationId),
      )
      res.writeHead(302, { location: target.toString() })
      res.end()
      return
    }

    if (method === 'GET' && path === '/login/oauth/authorize') {
      const callbackUrl = this.oauthCallbackUrl
      if (!callbackUrl) {
        sendJson(res, 400, { message: 'app not created' })
        return
      }
      const state = url.searchParams.get('state') ?? ''
      const target = new URL(callbackUrl)
      target.searchParams.set('code', this.linkCode)
      target.searchParams.set('state', state)
      res.writeHead(302, { location: target.toString() })
      res.end()
      return
    }

    if (method === 'POST' && path === '/login/oauth/access_token') {
      const raw = await readBody(req)
      const body = JSON.parse(raw) as { code?: string }
      const code = body.code ?? ''
      if (!code) {
        sendJson(res, 200, { error: 'bad_verification_code' })
        return
      }
      sendJson(res, 200, {
        access_token: `tok-${code}`,
        token_type: 'bearer',
        scope: '',
      })
      return
    }

    const manifestMatch = /^\/api\/v3\/app-manifests\/([^/]+)\/conversions$/.exec(
      path,
    )
    if (method === 'POST' && manifestMatch) {
      sendJson(res, 201, {
        id: this.appId,
        slug: this.appSlug,
        node_id: 'MDM6QXBwNDI0Mg==',
        client_id: this.clientId,
        client_secret: this.clientSecret,
        webhook_secret: 'e2e-webhook-secret',
        pem: TEST_PRIVATE_KEY_PEM,
        name: this.appSlug,
        owner: { id: 1, login: 'octoadmin' },
        html_url: `${this.baseUrl}/apps/${this.appSlug}`,
        created_at: '2026-01-01T00:00:00Z',
        updated_at: '2026-01-01T00:00:00Z',
        permissions: { contents: 'write' },
        events: ['pull_request'],
      })
      return
    }

    const userMatch = /^\/api\/v3\/users\/([^/]+)$/.exec(path)
    if (method === 'GET' && userMatch) {
      const login = decodeURIComponent(userMatch[1] ?? '')
      if (login === `${this.appSlug}[bot]`) {
        sendJson(res, 200, { id: 777, login })
      } else {
        sendJson(res, 404, { message: 'Not Found' })
      }
      return
    }

    if (method === 'GET' && path === '/api/v3/user') {
      const user = this.usersByToken.get(bearerToken(req) ?? '')
      if (!user) {
        sendJson(res, 401, { message: 'Bad credentials' })
        return
      }
      sendJson(res, 200, { id: user.id, login: user.login })
      return
    }

    if (method === 'GET' && path === '/api/v3/user/installations') {
      const token = bearerToken(req) ?? ''
      if (!this.usersByToken.has(token)) {
        sendJson(res, 401, { message: 'Bad credentials' })
        return
      }
      const ids = this.tokenInstallations.get(token) ?? []
      const installations = ids
        .map((id) => this.installations.get(id))
        .filter((item): item is FakeInstallation => item !== undefined)
        .map((item) => this.installationJson(item))
      sendJson(res, 200, {
        total_count: installations.length,
        installations,
      })
      return
    }

    const installationMatch = /^\/api\/v3\/app\/installations\/(\d+)$/.exec(
      path,
    )
    if (method === 'GET' && installationMatch) {
      if (!isJwt(bearerToken(req))) {
        sendJson(res, 401, { message: 'Bad credentials' })
        return
      }
      const id = Number(installationMatch[1])
      const installation = this.installations.get(id)
      if (!installation) {
        sendJson(res, 404, { message: 'Not Found' })
        return
      }
      sendJson(res, 200, this.installationJson(installation))
      return
    }

    const tokenMatch =
      /^\/api\/v3\/app\/installations\/(\d+)\/access_tokens$/.exec(path)
    if (method === 'POST' && tokenMatch) {
      if (!isJwt(bearerToken(req))) {
        sendJson(res, 401, { message: 'Bad credentials' })
        return
      }
      const id = Number(tokenMatch[1])
      if (!this.installations.has(id)) {
        sendJson(res, 404, { message: 'Not Found' })
        return
      }
      await readBody(req)
      sendJson(res, 201, {
        token: 'ghs-e2e-token',
        expires_at: '2026-12-17T02:00:00Z',
      })
      return
    }

    if (method === 'GET' && path === '/api/v3/installation/repositories') {
      if (bearerToken(req) !== 'ghs-e2e-token') {
        sendJson(res, 401, { message: 'Bad credentials' })
        return
      }
      const page = Math.max(1, Number(url.searchParams.get('page') ?? '1') || 1)
      const perPage = Math.max(
        1,
        Number(url.searchParams.get('per_page') ?? '100') || 100,
      )
      const repositories = [...this.repositories.entries()].map(
        ([fullName, repository]) => ({
          id: repository.id,
          full_name: fullName,
          default_branch: repository.defaultBranch,
          private: true,
        }),
      )
      const start = (page - 1) * perPage
      sendJson(res, 200, {
        total_count: repositories.length,
        repositories: repositories.slice(start, start + perPage),
      })
      return
    }

    const repoMatch = /^\/api\/v3\/repos\/([^/]+)\/([^/]+)$/.exec(path)
    if (method === 'GET' && repoMatch) {
      if (bearerToken(req) !== 'ghs-e2e-token') {
        sendJson(res, 401, { message: 'Bad credentials' })
        return
      }
      const owner = decodeURIComponent(repoMatch[1] ?? '')
      const repo = decodeURIComponent(repoMatch[2] ?? '')
      const fullName = `${owner}/${repo}`
      const repository = this.repositories.get(fullName)
      if (!repository) {
        sendJson(res, 404, { message: 'Not Found' })
        return
      }
      sendJson(res, 200, {
        id: repository.id,
        full_name: fullName,
        default_branch: repository.defaultBranch,
      })
      return
    }

    const branchMatch =
      /^\/api\/v3\/repos\/([^/]+)\/([^/]+)\/branches\/(.+)$/.exec(path)
    if (method === 'GET' && branchMatch) {
      if (bearerToken(req) !== 'ghs-e2e-token') {
        sendJson(res, 401, { message: 'Bad credentials' })
        return
      }
      const owner = decodeURIComponent(branchMatch[1] ?? '')
      const repo = decodeURIComponent(branchMatch[2] ?? '')
      const branch = decodeURIComponent(branchMatch[3] ?? '')
      const repository = this.repositories.get(`${owner}/${repo}`)
      if (!repository || !repository.branches.has(branch)) {
        sendJson(res, 404, { message: 'Branch not found' })
        return
      }
      sendJson(res, 200, { name: branch, commit: { sha: 'branch-sha' } })
      return
    }

    const compareMatch =
      /^\/api\/v3\/repos\/([^/]+)\/([^/]+)\/compare\/(.+?)\.\.\.(.+)$/.exec(path)
    if (method === 'GET' && compareMatch) {
      if (bearerToken(req) !== 'ghs-e2e-token') {
        sendJson(res, 401, { message: 'Bad credentials' })
        return
      }
      const [owner, repo, , head] = compareMatch
        .slice(1)
        .map((part) => decodeURIComponent(part))
      const repository = this.repositories.get(`${owner}/${repo}`)
      sendJson(res, repository ? 200 : 404, {
        files: repository?.changedFiles.get(head ?? '') ?? [],
      })
      return
    }

    const pullsMatch =
      /^\/api\/v3\/repos\/([^/]+)\/([^/]+)\/pulls$/.exec(path)
    if (pullsMatch) {
      if (bearerToken(req) !== 'ghs-e2e-token') {
        sendJson(res, 401, { message: 'Bad credentials' })
        return
      }
      const owner = decodeURIComponent(pullsMatch[1] ?? '')
      const repo = decodeURIComponent(pullsMatch[2] ?? '')
      const fullName = `${owner}/${repo}`
      if (method === 'GET') {
        const headQuery = url.searchParams.get('head')
        const headBranch = headQuery?.includes(':')
          ? headQuery.slice(headQuery.indexOf(':') + 1)
          : null
        const stateFilter = url.searchParams.get('state') ?? 'open'
        const pulls = this.pullRequests
          .filter((pull) => pull.repository === fullName)
          .filter((pull) => stateFilter === 'all' || stateFilter === pull.state)
          .filter(
            (pull) => headBranch === null || pull.headRef === headBranch,
          )
          .map(pullRequestJson)
        sendJson(res, 200, pulls)
        return
      }
      if (method === 'POST') {
        const raw = await readBody(req)
        const body = JSON.parse(raw) as Record<string, unknown>
        if (!this.repositories.has(fullName)) {
          sendJson(res, 404, { message: 'Not Found' })
          return
        }
        this.lastPullRequestBody = body
        const outcome = this.pullRequestOutcomes.shift() ?? 'success'
        if (outcome === 'already_exists') {
          sendJson(res, 422, {
            message: 'Validation Failed',
            errors: [
              {
                resource: 'PullRequest',
                code: 'custom',
                field: 'head',
                message: 'A pull request already exists for this head.',
              },
            ],
          })
          return
        }
        if (outcome === 'server_error_after_create') {
          this.createStoredPullRequest(fullName, body)
          sendJson(res, 500, { message: 'Server Error' })
          return
        }
        if (outcome === 'hang_after_create') {
          this.createStoredPullRequest(fullName, body)
          await new Promise((resolve) => setTimeout(resolve, 20_000))
          sendJson(res, 201, { message: 'late' })
          return
        }
        const pull = this.createStoredPullRequest(fullName, body)
        sendJson(res, 201, pullRequestJson(pull))
        return
      }
    }

    if (method === 'POST' && path === '/api/graphql') {
      if (bearerToken(req) !== 'ghs-e2e-token') {
        sendJson(res, 401, { message: 'Bad credentials' })
        return
      }
      const raw = await readBody(req)
      const body = JSON.parse(raw) as {
        variables?: { ids?: unknown }
      }
      const ids = Array.isArray(body.variables?.ids)
        ? body.variables.ids.filter(
            (id): id is string => typeof id === 'string',
          )
        : []
      const nodes = ids.map((id) => {
        const pull = this.pullRequests.find((entry) => entry.nodeId === id)
        return pull ? graphqlNode(pull) : null
      })
      sendJson(res, 200, { data: { nodes } })
      return
    }

    const membershipMatch =
      /^\/api\/v3\/orgs\/([^/]+)\/memberships\/([^/]+)$/.exec(path)
    if (method === 'GET' && membershipMatch) {
      if (bearerToken(req) !== 'ghs-e2e-token') {
        sendJson(res, 401, { message: 'Bad credentials' })
        return
      }
      const org = decodeURIComponent(membershipMatch[1] ?? '')
      const username = decodeURIComponent(membershipMatch[2] ?? '')
      const role = this.memberships.get(`${org}\u0000${username}`)
      if (!role) {
        sendJson(res, 404, { message: 'Not Found' })
        return
      }
      sendJson(res, 200, { state: 'active', role })
      return
    }

    sendJson(res, 404, { message: 'Not Found' })
  }
}
