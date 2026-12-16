import { Card, CardContent } from '../components/ui/card'

export function ApiKeysPage() {
  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Settings</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          API keys
        </h1>
      </div>
      <Card>
        <CardContent className="space-y-2 p-4">
          <p className="text-[12px] text-mut">
            Managing your own API keys is not available yet. There is no API
            for listing or revoking the caller&apos;s keys.
          </p>
          <p className="text-[11px] text-mut">
            Service account keys are managed under Settings → People → Service
            accounts.
          </p>
        </CardContent>
      </Card>
    </div>
  )
}
