import { useNavigate } from '@tanstack/react-router'
import { useState, type FormEvent } from 'react'
import { acceptInvite, login } from '../api'
import { useAuth } from '../auth'
import { Brand } from '../components/Logo'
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
import {
  inviteAcceptErrorMessage,
  validateAcceptInviteForm,
  type AcceptInviteFormErrors,
} from '../lib/people'

export function AcceptInvitePage() {
  const { signInWithLoginToken } = useAuth()
  const navigate = useNavigate()
  const [token] = useState(() => {
    const value = new URLSearchParams(window.location.search).get('token')
    return value ?? ''
  })
  const [displayName, setDisplayName] = useState('')
  const [password, setPassword] = useState('')
  const [errors, setErrors] = useState<AcceptInviteFormErrors>({})
  const [error, setError] = useState<string | null>(null)
  const [pending, setPending] = useState(false)

  async function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const validation = validateAcceptInviteForm({
      token,
      displayName,
      password,
    })
    if (!validation.ok) {
      setErrors(validation.errors)
      setError('Fix the highlighted fields.')
      return
    }
    setErrors({})
    setError(null)
    setPending(true)
    try {
      const accepted = await acceptInvite({
        token: validation.token,
        display_name: validation.displayName,
        password: validation.password,
      })
      const session = await login({
        email: accepted.user.email,
        password: validation.password,
      })
      signInWithLoginToken(session.token, session.org.name)
      await navigate({ to: '/' })
    } catch (cause) {
      setError(inviteAcceptErrorMessage(cause))
    } finally {
      setPending(false)
    }
  }

  return (
    <main className="flex min-h-screen items-center justify-center bg-bg p-4 text-fg">
      <div className="w-full max-w-sm space-y-5">
        <div className="flex justify-center">
          <Brand size={24} />
        </div>
        <Card>
          <CardHeader>
            <CardTitle className="text-base">Accept invite</CardTitle>
            <CardDescription>
              Set your name and password to join your organisation.
            </CardDescription>
          </CardHeader>
          <CardContent>
            {token === '' ? (
              <p className="text-[12px] text-bad" role="alert">
                This invite link is missing its token.
              </p>
            ) : (
              <form onSubmit={handleSubmit} className="space-y-4">
                <div className="space-y-2">
                  <Label htmlFor="accept-name">Name</Label>
                  <Input
                    id="accept-name"
                    value={displayName}
                    onChange={(event) => setDisplayName(event.target.value)}
                    autoComplete="name"
                    autoFocus
                  />
                  {errors.displayName ? (
                    <p className="text-[11px] text-bad">{errors.displayName}</p>
                  ) : null}
                </div>
                <div className="space-y-2">
                  <Label htmlFor="accept-password">Password</Label>
                  <Input
                    id="accept-password"
                    type="password"
                    value={password}
                    onChange={(event) => setPassword(event.target.value)}
                    autoComplete="new-password"
                  />
                  {errors.password ? (
                    <p className="text-[11px] text-bad">{errors.password}</p>
                  ) : null}
                </div>
                {error ? (
                  <p className="text-[12px] text-bad" role="alert">
                    {error}
                  </p>
                ) : null}
                <Button type="submit" className="w-full" disabled={pending}>
                  {pending ? 'Accepting...' : 'Accept invite'}
                </Button>
              </form>
            )}
          </CardContent>
        </Card>
      </div>
    </main>
  )
}
