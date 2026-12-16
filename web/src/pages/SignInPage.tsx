import { useState, type FormEvent } from 'react'
import { ApiError, login, whoami } from '../api'
import { useAuth } from '../auth'
import { Button } from '../components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '../components/ui/card'
import { Input } from '../components/ui/input'
import { Label } from '../components/ui/label'
import { loginErrorMessage } from '../lib/loginErrors'

type SignInMode = 'password' | 'apiKey'

export function SignInPage() {
  const { signIn, signInWithLoginToken } = useAuth()
  const [mode, setMode] = useState<SignInMode>('password')
  const [email, setEmail] = useState('')
  const [password, setPassword] = useState('')
  const [org, setOrg] = useState('')
  const [showOrg, setShowOrg] = useState(false)
  const [apiKey, setApiKey] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [pending, setPending] = useState(false)

  function switchMode(next: SignInMode) {
    setMode(next)
    setError(null)
  }

  async function handlePasswordSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const trimmedEmail = email.trim()
    const trimmedOrg = org.trim()
    if (!trimmedEmail || !password) {
      setError('Enter your email and password.')
      return
    }
    if (showOrg && !trimmedOrg) {
      setError('Enter your organisation.')
      return
    }
    setPending(true)
    setError(null)
    try {
      const result = await login({
        email: trimmedEmail,
        password,
        ...(showOrg ? { org: trimmedOrg } : {}),
      })
      signInWithLoginToken(result.token, result.org.name)
    } catch (cause) {
      if (cause instanceof ApiError && cause.code === 'org_required') {
        setShowOrg(true)
        setError('Enter your organisation to continue.')
      } else {
        setError(loginErrorMessage(cause))
      }
    } finally {
      setPending(false)
    }
  }

  async function handleApiKeySubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const trimmed = apiKey.trim()
    if (!trimmed) {
      setError('enter an api key')
      return
    }
    setPending(true)
    setError(null)
    try {
      await whoami(trimmed)
      signIn(trimmed)
    } catch (cause) {
      setError(loginErrorMessage(cause))
    } finally {
      setPending(false)
    }
  }

  return (
    <main className="flex min-h-screen items-center justify-center p-4">
      <Card className="w-full max-w-sm">
        <CardHeader>
          <CardTitle>Sign in</CardTitle>
          <CardDescription>
            {mode === 'password'
              ? 'Sign in with your email and password.'
              : 'Paste an API key for this Software Factories instance.'}
          </CardDescription>
        </CardHeader>
        <CardContent>
          {mode === 'password' ? (
            <form onSubmit={handlePasswordSubmit} className="space-y-4">
              <div className="space-y-2">
                <Label htmlFor="email">Email</Label>
                <Input
                  id="email"
                  type="email"
                  autoComplete="email"
                  value={email}
                  onChange={(event) => setEmail(event.target.value)}
                  placeholder="you@example.com"
                  autoFocus
                />
              </div>
              <div className="space-y-2">
                <Label htmlFor="password">Password</Label>
                <Input
                  id="password"
                  type="password"
                  autoComplete="current-password"
                  value={password}
                  onChange={(event) => setPassword(event.target.value)}
                />
              </div>
              {showOrg ? (
                <div className="space-y-2">
                  <Label htmlFor="org">Organisation</Label>
                  <Input
                    id="org"
                    type="text"
                    autoComplete="organization"
                    value={org}
                    onChange={(event) => setOrg(event.target.value)}
                    placeholder="org-slug"
                  />
                </div>
              ) : null}
              {error ? (
                <p className="text-sm text-destructive" role="alert">
                  {error}
                </p>
              ) : null}
              <Button type="submit" className="w-full" disabled={pending}>
                {pending ? 'Signing in...' : 'Sign in'}
              </Button>
              <Button
                type="button"
                variant="link"
                className="w-full"
                onClick={() => switchMode('apiKey')}
              >
                Use an API key instead
              </Button>
            </form>
          ) : (
            <form onSubmit={handleApiKeySubmit} className="space-y-4">
              <div className="space-y-2">
                <Label htmlFor="api-key">API key</Label>
                <Input
                  id="api-key"
                  type="password"
                  autoComplete="off"
                  value={apiKey}
                  onChange={(event) => setApiKey(event.target.value)}
                  placeholder="sf_..."
                  autoFocus
                />
              </div>
              {error ? (
                <p className="text-sm text-destructive" role="alert">
                  {error}
                </p>
              ) : null}
              <Button type="submit" className="w-full" disabled={pending}>
                {pending ? 'Signing in...' : 'Sign in'}
              </Button>
              <Button
                type="button"
                variant="link"
                className="w-full"
                onClick={() => switchMode('password')}
              >
                Use email and password instead
              </Button>
            </form>
          )}
        </CardContent>
      </Card>
    </main>
  )
}
