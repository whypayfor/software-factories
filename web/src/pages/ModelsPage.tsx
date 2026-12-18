import { useQuery } from '@tanstack/react-query'
import { listOrgProviders } from '../api'
import { useAuth } from '../auth'
import { Badge } from '../components/ui/badge'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '../components/ui/card'

function formatPrice(value: number): string {
  if (Number.isInteger(value)) return value.toFixed(2)
  return value.toFixed(6).replace(/0+$/, '').replace(/\.$/, '')
}

export function ModelsPage() {
  const { apiKey } = useAuth()
  const providersQuery = useQuery({
    queryKey: ['org-providers', apiKey],
    queryFn: () => listOrgProviders(apiKey ?? ''),
    enabled: apiKey !== null,
  })
  const providers = providersQuery.data ?? []

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Organisation</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Models
        </h1>
        <p className="mt-1 max-w-3xl text-[12px] text-mut">
          Model providers are managed by an instance admin.
        </p>
      </div>

      {providersQuery.isPending ? (
        <p className="text-[12px] text-mut">Loading models...</p>
      ) : null}
      {providersQuery.isError ? (
        <p className="text-[12px] text-bad" role="alert">
          {providersQuery.error instanceof Error
            ? providersQuery.error.message
            : 'failed to load models'}
        </p>
      ) : null}
      {providersQuery.isSuccess && providers.length === 0 ? (
        <Card>
          <CardContent className="p-4 text-[12px] text-mut">
            No model providers are available to this organisation yet.
          </CardContent>
        </Card>
      ) : null}

      <div className="space-y-3">
        {providers.map((provider) => (
          <Card
            key={provider.id}
            role="group"
            aria-label={`Provider ${provider.name}`}
          >
            <CardHeader>
              <div className="flex flex-wrap items-center gap-2">
                <CardTitle className="min-w-0 flex-1 break-all text-[13px]">
                  {provider.name}
                </CardTitle>
                <Badge variant="outline">{provider.kind}</Badge>
              </div>
              <CardDescription>
                Models this organisation may use from this provider.
              </CardDescription>
            </CardHeader>
            <CardContent className="space-y-1">
              {provider.models.length === 0 ? (
                <p className="text-[11px] text-mut">
                  No models are allowed for this organisation.
                </p>
              ) : (
                provider.models.map((model) => (
                  <div
                    key={model.model}
                    className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-0.5 rounded-[3px] bg-panel2 px-2 py-1 font-mono text-[10.5px]"
                  >
                    <span className="break-all">{model.model}</span>
                    <span className="text-mut">
                      in ${formatPrice(model.input)} · cached $
                      {formatPrice(model.cached_input)} · out $
                      {formatPrice(model.output)} /M
                    </span>
                  </div>
                ))
              )}
            </CardContent>
          </Card>
        ))}
      </div>
    </div>
  )
}
