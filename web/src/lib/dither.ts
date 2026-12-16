const BAYER_8: readonly number[] = [
  0, 32, 8, 40, 2, 34, 10, 42, 48, 16, 56, 24, 50, 18, 58, 26, 12, 44, 4, 36,
  14, 46, 6, 38, 60, 28, 52, 20, 62, 30, 54, 22, 3, 35, 11, 43, 1, 33, 9, 41,
  51, 19, 59, 27, 49, 17, 57, 25, 15, 47, 7, 39, 13, 45, 5, 37, 63, 31, 55,
  23, 61, 29, 53, 21,
]

/** Returns the 8x8 Bayer threshold in the range 0..1 for a pixel. */
export function bayerThreshold(x: number, y: number): number {
  const index = ((y & 7) << 3) | (x & 7)
  return ((BAYER_8[index] ?? 0) + 0.5) / 64
}

/** Returns whether a density value should be drawn at a pixel. */
export function ditherAt(x: number, y: number, density: number): boolean {
  return density > bayerThreshold(x, y)
}

/** Returns the hero field density at a pixel. */
export function heroDensity(
  x: number,
  y: number,
  width: number,
  height: number,
  amount: number,
): number {
  const u = width > 0 ? x / width : 0
  const w = height > 0 ? y / height : 0
  const blob =
    Math.exp(
      -((u - 0.82) ** 2 / 0.05 + (w - 0.1) ** 2 / 0.12),
    ) +
    0.55 *
      Math.exp(-((u - 0.45) ** 2 / 0.03 + (w + 0.05) ** 2 / 0.06))
  const wave = 0.08 * Math.sin(u * 9 + w * 5)
  return (blob + wave) * amount * Math.max(0, 1 - w * 1.25)
}

/** Returns the progress-bar density at a horizontal position. */
export function progressDensity(u: number, value: number): number {
  const progress = Math.max(0, Math.min(1, value))
  if (u >= progress) return 0
  const edge = Math.max(0, (u - progress + 0.18) / 0.18)
  return 1 - Math.min(1, edge) * 0.75
}

/** Returns the dithered progress-bar pixel grid. */
export function progressPixels(
  width: number,
  height: number,
  value: number,
): boolean[][] {
  const rows: boolean[][] = []
  for (let y = 0; y < height; y += 1) {
    const row: boolean[] = []
    for (let x = 0; x < width; x += 1) {
      const u = width > 0 ? x / width : 0
      row.push(ditherAt(x, y, progressDensity(u, value)))
    }
    rows.push(row)
  }
  return rows
}

function hashString(value: string): number {
  let hash = 2166136261
  for (let index = 0; index < value.length; index += 1) {
    hash ^= value.charCodeAt(index)
    hash = Math.imul(hash, 16777619)
  }
  return hash >>> 0
}

function hashCell(x: number, y: number, seed: number): number {
  let hash = Math.imul(x, 374761393) + Math.imul(y, 668265263) + seed | 0
  hash = Math.imul(hash ^ (hash >>> 13), 1274126177) | 0
  return ((hash ^ (hash >>> 16)) >>> 0) / 4294967295
}

/** Returns the symmetric 8x8 density grid for an avatar seed. */
export function avatarDensity(seed: string): number[][] {
  const seedHash = hashString(seed)
  const rows: number[][] = []
  for (let y = 0; y < 8; y += 1) {
    const row: number[] = []
    for (let x = 0; x < 8; x += 1) {
      const mirrorX = x < 4 ? x : 7 - x
      row.push(0.25 + 0.75 * hashCell(mirrorX, y, seedHash))
    }
    rows.push(row)
  }
  return rows
}

/** Returns the symmetric 8x8 pixel grid for an avatar seed. */
export function avatarGrid(seed: string): boolean[][] {
  const density = avatarDensity(seed)
  return density.map((row, y) =>
    row.map((value, x) => {
      const mirrorX = x < 4 ? x : 7 - x
      return ditherAt(mirrorX, y, value)
    }),
  )
}

/** Returns the dithered pixel grid for a status dot with density 0..1. */
export function dotGrid(value: number, size = 5): boolean[][] {
  const density = Math.max(0, Math.min(1, value))
  const rows: boolean[][] = []
  for (let y = 0; y < size; y += 1) {
    const row: boolean[] = []
    for (let x = 0; x < size; x += 1) {
      row.push(ditherAt(x, y, density))
    }
    rows.push(row)
  }
  return rows
}
