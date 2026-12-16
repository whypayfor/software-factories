import { useEffect, useRef } from 'react'
import { useAppearance } from '../appearance'
import { DITHER_AMOUNT, toneById } from '../lib/appearance'
import {
  avatarGrid,
  ditherAt,
  dotGrid,
  heroDensity,
  progressDensity,
} from '../lib/dither'
import { cn } from '../lib/utils'

type DitherProps =
  | { kind: 'hero'; className?: string }
  | { kind: 'progress'; value: number; className?: string }
  | { kind: 'avatar'; seed: string; className?: string }
  | { kind: 'dot'; value: number; className?: string }

function clamp(value: number): number {
  return Math.max(0, Math.min(1, value))
}

/** Draws an ordered-dithered canvas in the active accent tone. */
export function Dither(props: DitherProps) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null)
  const { appearance } = useAppearance()
  const kind = props.kind
  const value =
    props.kind === 'progress' || props.kind === 'dot' ? props.value : 0
  const seed = props.kind === 'avatar' ? props.seed : ''

  useEffect(() => {
    const canvas = canvasRef.current
    if (!canvas) return
    const context = canvas.getContext('2d')
    if (!context) return

    const draw = () => {
      const accent = toneById(appearance.tone).accent
      const off = appearance.dither === 'off'
      context.globalAlpha = 1

      if (kind === 'avatar') {
        canvas.width = 8
        canvas.height = 8
        context.clearRect(0, 0, 8, 8)
        context.fillStyle = accent
        if (off) {
          context.fillRect(0, 0, 8, 8)
          return
        }
        const grid = avatarGrid(seed)
        grid.forEach((row, y) => {
          row.forEach((filled, x) => {
            if (filled) context.fillRect(x, y, 1, 1)
          })
        })
        return
      }

      if (kind === 'dot') {
        const size = 5
        canvas.width = size
        canvas.height = size
        context.clearRect(0, 0, size, size)
        context.fillStyle = accent
        if (off) {
          context.globalAlpha = clamp(value)
          context.fillRect(0, 0, size, size)
          return
        }
        const grid = dotGrid(value, size)
        grid.forEach((row, y) => {
          row.forEach((filled, x) => {
            if (filled) context.fillRect(x, y, 1, 1)
          })
        })
        return
      }

      const width = Math.max(1, Math.ceil(canvas.clientWidth / 3))
      const height = Math.max(1, Math.ceil(canvas.clientHeight / 3))
      canvas.width = width
      canvas.height = height
      context.clearRect(0, 0, width, height)
      context.fillStyle = accent

      if (kind === 'progress') {
        if (off) {
          context.fillRect(0, 0, Math.round(width * clamp(value)), height)
          return
        }
        for (let y = 0; y < height; y += 1) {
          for (let x = 0; x < width; x += 1) {
            if (ditherAt(x, y, progressDensity(x / width, value))) {
              context.fillRect(x, y, 1, 1)
            }
          }
        }
        return
      }

      if (off) {
        context.globalAlpha = 0.12
        context.fillRect(0, 0, width, height)
        return
      }
      const amount = DITHER_AMOUNT[appearance.dither]
      for (let y = 0; y < height; y += 1) {
        for (let x = 0; x < width; x += 1) {
          if (ditherAt(x, y, heroDensity(x, y, width, height, amount))) {
            context.fillRect(x, y, 1, 1)
          }
        }
      }
    }

    draw()
    const observer = new ResizeObserver(() => draw())
    observer.observe(canvas)
    window.addEventListener('resize', draw)
    let media: MediaQueryList | null = null
    const handleResolution = () => {
      draw()
      attachResolution()
    }
    const attachResolution = () => {
      media?.removeEventListener('change', handleResolution)
      media = window.matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`)
      media.addEventListener('change', handleResolution)
    }
    attachResolution()
    return () => {
      observer.disconnect()
      window.removeEventListener('resize', draw)
      media?.removeEventListener('change', handleResolution)
    }
  }, [appearance.dither, appearance.mode, appearance.tone, kind, seed, value])

  return (
    <canvas
      ref={canvasRef}
      aria-hidden="true"
      className={cn('dither-canvas block', props.className)}
    />
  )
}
