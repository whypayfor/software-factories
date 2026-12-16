import { useQuery } from '@tanstack/react-query'
import { Link, useParams } from '@tanstack/react-router'
import { useAppearance } from '../appearance'
import { getSetup } from '../api'
import { useAuth } from '../auth'
import { Dither } from '../components/Dither'
import { Brand } from '../components/Logo'
import { buttonVariants } from '../components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '../components/ui/card'
import { SegmentedControl } from '../components/ui/segmented'
import {
  APPEARANCE_MODES,
  DITHER_LEVELS,
  TONES,
  type AppearanceMode,
  type DitherLevel,
} from '../lib/appearance'
import { cn } from '../lib/utils'

const MODE_LABELS: Record<AppearanceMode, string> = {
  system: 'System',
  dark: 'Dark',
  light: 'Light',
}

const DITHER_LABELS: Record<DitherLevel, string> = {
  off: 'Off',
  subtle: 'Subtle',
  medium: 'Medium',
  bold: 'Bold',
}

export function SettingsPage() {
  const params = useParams({ strict: false }) as { slug?: string }
  const slug = params.slug ?? ''
  const { apiKey } = useAuth()
  const { appearance, setMode, setTone, setDither } = useAppearance()
  const setupQuery = useQuery({
    queryKey: ['setup', apiKey],
    queryFn: () => getSetup(apiKey ?? ''),
    enabled: apiKey !== null,
  })
  const canManage = setupQuery.data?.can_manage === true

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Settings</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Settings
        </h1>
      </div>

      {canManage ? (
        <Card>
          <CardHeader>
            <CardTitle className="text-[13px]">Model providers</CardTitle>
            <CardDescription>
              Connect model providers, set model prices and test connections.
            </CardDescription>
          </CardHeader>
          <CardContent>
            <Link
              to="/p/$slug/settings/providers"
              params={{ slug }}
              className={buttonVariants({ variant: 'outline', size: 'sm' })}
            >
              Model providers
            </Link>
          </CardContent>
        </Card>
      ) : null}

      <Card>
        <CardHeader>
          <CardTitle className="text-[13px]">Appearance</CardTitle>
        </CardHeader>
        <CardContent className="space-y-5">
          <div className="space-y-2">
            <div className="label-mono">Mode</div>
            <SegmentedControl
              ariaLabel="Mode"
              value={appearance.mode}
              onChange={setMode}
              options={APPEARANCE_MODES.map((mode) => ({
                value: mode,
                label: MODE_LABELS[mode],
              }))}
            />
          </div>

          <div className="space-y-2">
            <div className="label-mono">Accent tone</div>
            <div className="flex flex-wrap gap-2">
              {TONES.map((tone) => {
                const selected = tone.id === appearance.tone
                return (
                  <button
                    key={tone.id}
                    type="button"
                    aria-label={tone.name}
                    aria-pressed={selected}
                    onClick={() => setTone(tone.id)}
                    className={cn(
                      'inline-flex items-center gap-2 rounded-[4px] border px-2 py-1.5 text-[12px] transition-colors outline-none focus-visible:ring-1 focus-visible:ring-acc',
                      selected
                        ? 'border-fg text-fg'
                        : 'border-line text-mut hover:text-fg',
                    )}
                  >
                    <span
                      className="size-4 rounded-[3px] border border-black/10"
                      style={{ backgroundColor: tone.accent }}
                    />
                    {tone.name}
                  </button>
                )
              })}
            </div>
          </div>

          <div className="space-y-2">
            <div className="label-mono">Dither</div>
            <SegmentedControl
              ariaLabel="Dither"
              value={appearance.dither}
              onChange={setDither}
              options={DITHER_LEVELS.map((level) => ({
                value: level,
                label: DITHER_LABELS[level],
              }))}
            />
          </div>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle className="text-[13px]">Preview</CardTitle>
        </CardHeader>
        <CardContent className="space-y-4">
          <div className="relative overflow-hidden rounded-[4px] border border-line bg-bg">
            <Dither kind="hero" className="absolute inset-0 h-full w-full" />
            <div className="relative flex min-h-28 flex-col justify-end gap-1 p-4">
              <Brand size={24} />
              <p className="text-[12px] text-mut">What should we work on?</p>
            </div>
          </div>
          <div className="flex items-center gap-3">
            <Dither
              kind="avatar"
              seed="appearance-preview"
              className="size-7 rounded-[3px]"
            />
            <div className="min-w-0 flex-1 space-y-1.5">
              <div className="flex items-center justify-between gap-2">
                <span className="text-[12px] font-medium">api-agent</span>
                <span className="inline-flex items-center gap-1.5 font-mono text-[10px] text-mut">
                  <Dither kind="dot" value={0.8} className="size-3" />
                  working
                </span>
              </div>
              <div className="h-1.5 overflow-hidden rounded-[1px] bg-panel2">
                <Dither kind="progress" value={0.68} className="h-full w-full" />
              </div>
            </div>
          </div>
        </CardContent>
      </Card>
    </div>
  )
}
