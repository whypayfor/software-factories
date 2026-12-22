import { useEffect, useState } from 'react'
import { useAppearance } from '../appearance'
import { Dither } from '../components/Dither'
import { Brand } from '../components/Logo'
import { Button } from '../components/ui/button'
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
import { isDesktop } from '../lib/desktop'
import { formatModelSize } from '../lib/dictation'
import { cn } from '../lib/utils'
import { modelCached, removeModel } from '../lib/voiceModel'
import {
  ZOOM_LEVELS,
  isZoomLevel,
  setZoom,
  useZoom,
} from '../lib/zoom'
import { useVoiceStatus } from '../hooks/useVoiceStatus'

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
  const { appearance, setMode, setTone, setDither } = useAppearance()
  const desktop = isDesktop()
  const zoom = useZoom()
  const voiceQuery = useVoiceStatus()
  const voice = voiceQuery.data
  const voiceInstalled =
    voice?.enabled === true && voice.installed === true
  const modelKey = voice
    ? `${voice.model.id}:${voice.model.revision}`
    : null
  const [downloadedKey, setDownloadedKey] = useState<string | null>(null)
  const [removing, setRemoving] = useState(false)
  const downloaded =
    voiceInstalled && modelKey !== null && downloadedKey === modelKey

  useEffect(() => {
    if (!voiceInstalled || !voice || modelKey === null) return
    let active = true
    void modelCached(voice.model).then(
      (cached) => {
        if (active) setDownloadedKey(cached ? modelKey : null)
      },
      () => {
        if (active) setDownloadedKey(null)
      },
    )
    return () => {
      active = false
    }
  }, [voice, voiceInstalled, modelKey])

  async function handleRemove(): Promise<void> {
    setRemoving(true)
    try {
      await removeModel()
      setDownloadedKey(null)
    } finally {
      setRemoving(false)
    }
  }

  return (
    <div className="space-y-5">
      <div>
        <div className="label-mono">Settings</div>
        <h1 className="mt-1 text-2xl font-medium tracking-[-0.04em]">
          Appearance
        </h1>
        <p className="mt-1 text-[12px] text-mut">
          Choose how Factories looks on this device.
        </p>
      </div>

      <Card>
        <CardHeader>
          <CardTitle className="text-[13px]">Theme</CardTitle>
          <CardDescription>
            The mode, accent tone and dither intensity for this browser.
          </CardDescription>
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

      {desktop ? (
        <Card>
          <CardHeader>
            <CardTitle className="text-[13px]">Text size</CardTitle>
            <CardDescription>
              Makes everything in the window bigger or smaller. You can also use
              Ctrl +, Ctrl − and Ctrl 0.
            </CardDescription>
          </CardHeader>
          <CardContent>
            <SegmentedControl
              ariaLabel="Text size"
              value={String(zoom)}
              onChange={(value) => {
                const percent = Number(value)
                if (isZoomLevel(percent)) void setZoom(percent)
              }}
              options={ZOOM_LEVELS.map((level) => ({
                value: String(level),
                label: `${level}%`,
              }))}
              className="max-w-full flex-wrap"
            />
          </CardContent>
        </Card>
      ) : null}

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

      {voiceInstalled && voice ? (
        <Card>
          <CardHeader>
            <CardTitle className="text-[13px]">
              Voice dictation on this device
            </CardTitle>
          </CardHeader>
          <CardContent className="flex flex-wrap items-center justify-between gap-3 text-[12px]">
            {downloaded ? (
              <>
                <span>
                  {`Speech model downloaded (${formatModelSize(voice.model.total_bytes)})`}
                </span>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={removing}
                  onClick={() => {
                    void handleRemove()
                  }}
                >
                  Remove
                </Button>
              </>
            ) : (
              <span className="text-mut">Speech model not downloaded</span>
            )}
          </CardContent>
        </Card>
      ) : null}
    </div>
  )
}
