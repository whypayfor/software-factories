import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import {
  getDesktopState,
  removeDesktopInstance,
  setDesktopInstance,
} from '../api'
import { Dither } from '../components/Dither'
import { Logo } from '../components/Logo'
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

/** Derives a saved-instance label from the address host. */
export function instanceLabelFromUrl(url: string): string {
  const trimmed = url.trim()
  try {
    return new URL(trimmed).host
  } catch {
    return trimmed
  }
}

function connectErrorMessage(cause: unknown): string {
  if (cause instanceof Error && cause.message) return cause.message
  return 'Could not connect to the instance.'
}

export function DesktopConnectPage() {
  const queryClient = useQueryClient()
  const stateQuery = useQuery({
    queryKey: ['desktop-state'],
    queryFn: getDesktopState,
  })
  const [address, setAddress] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [pending, setPending] = useState(false)
  const [removing, setRemoving] = useState<string | null>(null)

  async function connect(url: string, label: string) {
    setPending(true)
    setError(null)
    try {
      await setDesktopInstance(url, label)
      window.location.reload()
    } catch (cause) {
      setError(connectErrorMessage(cause))
      setPending(false)
    }
  }

  async function remove(url: string) {
    setRemoving(url)
    setError(null)
    try {
      const next = await removeDesktopInstance(url)
      queryClient.setQueryData(['desktop-state'], next)
    } catch (cause) {
      setError(connectErrorMessage(cause))
    } finally {
      setRemoving(null)
    }
  }

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const trimmed = address.trim()
    if (!trimmed) {
      setError('Enter an instance address.')
      return
    }
    void connect(trimmed, instanceLabelFromUrl(trimmed))
  }

  const instances = stateQuery.data?.instances ?? []

  return (
    <main className="relative flex min-h-screen items-center justify-center overflow-hidden bg-bg p-4">
      <Dither
        kind="hero"
        className="signin-dither pointer-events-none absolute inset-0 h-full w-full"
      />
      <div className="relative w-full max-w-sm space-y-5">
        <div className="flex flex-col items-center gap-2 rounded-[6px] bg-bg/80 px-5 py-3 text-center backdrop-blur-[2px]">
          <Logo size={96} className="text-[var(--acc)]" />
          <div>
            <div className="text-xl font-semibold tracking-[-0.04em]">
              Factories
            </div>
            <p className="mt-1 text-[12px] text-mut">
              Software factories for agent work.
            </p>
          </div>
        </div>
        <Card>
          <CardHeader>
            <CardTitle className="text-base">Connect to an instance</CardTitle>
            <CardDescription>
              Enter the address of the Factories instance you want to use.
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-4">
            <form onSubmit={handleSubmit} className="space-y-4">
              <div className="space-y-2">
                <Label htmlFor="instance-address">Instance address</Label>
                <Input
                  id="instance-address"
                  type="text"
                  autoComplete="url"
                  value={address}
                  onChange={(event) => setAddress(event.target.value)}
                  placeholder="https://factories.example.com"
                  autoFocus
                />
                {error ? (
                  <p className="text-[12px] text-bad" role="alert">
                    {error}
                  </p>
                ) : null}
              </div>
              <Button type="submit" className="w-full" disabled={pending}>
                {pending ? 'Connecting...' : 'Connect'}
              </Button>
            </form>

            {instances.length > 0 ? (
              <div className="space-y-2">
                <div className="label-mono">Saved instances</div>
                <ul className="space-y-1.5">
                  {instances.map((instance) => {
                    const title = instance.label || instance.url
                    const busy = removing === instance.url
                    return (
                      <li
                        key={instance.url}
                        className="flex items-center gap-1.5 rounded-[4px] border border-line bg-panel p-1"
                      >
                        <button
                          type="button"
                          disabled={pending || busy}
                          onClick={() =>
                            void connect(instance.url, instance.label)
                          }
                          className="min-w-0 flex-1 rounded-[3px] px-2 py-1.5 text-left outline-none hover:bg-panel2 focus-visible:ring-1 focus-visible:ring-acc disabled:opacity-50"
                        >
                          <span className="block truncate text-[12px] text-fg">
                            {title}
                          </span>
                          {instance.label ? (
                            <span className="block truncate font-mono text-[10px] text-mut">
                              {instance.url}
                            </span>
                          ) : null}
                        </button>
                        <Button
                          type="button"
                          variant="ghost"
                          size="sm"
                          disabled={pending || busy}
                          onClick={() => void remove(instance.url)}
                          className="h-6 px-2 text-[10.5px] text-mut hover:text-bad"
                        >
                          {busy ? 'Removing...' : 'Remove'}
                        </Button>
                      </li>
                    )
                  })}
                </ul>
              </div>
            ) : null}
            {stateQuery.isError ? (
              <p className="text-[12px] text-bad" role="alert">
                Could not load saved instances.
              </p>
            ) : null}
          </CardContent>
        </Card>
      </div>
    </main>
  )
}
