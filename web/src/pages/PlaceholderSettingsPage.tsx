import { Card, CardContent } from '../components/ui/card'

interface PlaceholderSettingsPageProps {
  title: string
  description: string
}

export function PlaceholderSettingsPage({
  title,
  description,
}: PlaceholderSettingsPageProps) {
  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Settings</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          {title}
        </h1>
      </div>
      <Card>
        <CardContent className="space-y-2 p-4">
          <p className="text-[12px] text-mut">{description}</p>
          <p className="text-[11px] text-mut">Not available yet.</p>
        </CardContent>
      </Card>
    </div>
  )
}
