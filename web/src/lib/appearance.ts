/** The colour mode preference. */
export type AppearanceMode = 'system' | 'dark' | 'light'

/** The fixed set of accent tone identifiers. */
export type ToneId = 'oxblood' | 'ember' | 'amber' | 'moss' | 'steel' | 'bone'

/** The dither intensity preference. */
export type DitherLevel = 'off' | 'subtle' | 'medium' | 'bold'

/** A named accent tone with its foreground colour. */
export interface Tone {
  id: ToneId
  name: string
  accent: string
  foreground: string
}

/** The appearance preferences stored for the browser. */
export interface Appearance {
  mode: AppearanceMode
  tone: ToneId
  dither: DitherLevel
}

/** The minimal storage surface used for appearance preferences. */
export interface AppearanceStorage {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
  removeItem(key: string): void
}

/** All accent tones, in the order shown in settings. */
export const TONES: readonly Tone[] = [
  { id: 'oxblood', name: 'Oxblood', accent: '#b3262b', foreground: '#fff4f1' },
  { id: 'ember', name: 'Ember', accent: '#ef6f2e', foreground: '#1d0d04' },
  { id: 'amber', name: 'Amber', accent: '#e2a336', foreground: '#1f1503' },
  { id: 'moss', name: 'Moss', accent: '#6fab78', foreground: '#07170a' },
  { id: 'steel', name: 'Steel', accent: '#6c9bd1', foreground: '#06121f' },
  { id: 'bone', name: 'Bone', accent: '#d6d3d2', foreground: '#1d1a18' },
]

/** All supported colour modes. */
export const APPEARANCE_MODES: readonly AppearanceMode[] = [
  'system',
  'dark',
  'light',
]

/** All supported dither levels. */
export const DITHER_LEVELS: readonly DitherLevel[] = [
  'off',
  'subtle',
  'medium',
  'bold',
]

/** Dither intensity multipliers matching the style mockup. */
export const DITHER_AMOUNT: Record<DitherLevel, number> = {
  off: 0,
  subtle: 0.55,
  medium: 0.8,
  bold: 1.1,
}

/** Local storage keys for appearance preferences. */
export const APPEARANCE_STORAGE_KEYS = {
  mode: 'sf.appearance.mode',
  tone: 'sf.appearance.tone',
  dither: 'sf.appearance.dither',
} as const

/** The default appearance preferences. */
export const DEFAULT_APPEARANCE: Appearance = {
  mode: 'system',
  tone: 'oxblood',
  dither: 'medium',
}

/** The tone ids in display order. */
export const TONE_IDS: readonly ToneId[] = TONES.map((tone) => tone.id)

/** Checks whether a value is a supported colour mode. */
export function isAppearanceMode(value: unknown): value is AppearanceMode {
  return (
    typeof value === 'string' &&
    (APPEARANCE_MODES as readonly string[]).includes(value)
  )
}

/** Checks whether a value is a supported tone id. */
export function isToneId(value: unknown): value is ToneId {
  return (
    typeof value === 'string' && (TONE_IDS as readonly string[]).includes(value)
  )
}

/** Checks whether a value is a supported dither level. */
export function isDitherLevel(value: unknown): value is DitherLevel {
  return (
    typeof value === 'string' &&
    (DITHER_LEVELS as readonly string[]).includes(value)
  )
}

/** Finds a tone by id, falling back to Oxblood. */
export function toneById(id: ToneId): Tone {
  return TONES.find((tone) => tone.id === id) ?? TONES[0]!
}

/** Reads appearance preferences, replacing invalid values with defaults. */
export function readAppearance(storage: AppearanceStorage): Appearance {
  const mode = storage.getItem(APPEARANCE_STORAGE_KEYS.mode)
  const tone = storage.getItem(APPEARANCE_STORAGE_KEYS.tone)
  const dither = storage.getItem(APPEARANCE_STORAGE_KEYS.dither)
  return {
    mode: isAppearanceMode(mode) ? mode : DEFAULT_APPEARANCE.mode,
    tone: isToneId(tone) ? tone : DEFAULT_APPEARANCE.tone,
    dither: isDitherLevel(dither) ? dither : DEFAULT_APPEARANCE.dither,
  }
}

/** Writes appearance preferences to storage. */
export function writeAppearance(
  storage: AppearanceStorage,
  appearance: Appearance,
): void {
  storage.setItem(APPEARANCE_STORAGE_KEYS.mode, appearance.mode)
  storage.setItem(APPEARANCE_STORAGE_KEYS.tone, appearance.tone)
  storage.setItem(APPEARANCE_STORAGE_KEYS.dither, appearance.dither)
}

/** Applies appearance preferences as data attributes on an element. */
export function applyAppearance(
  root: HTMLElement,
  appearance: Appearance,
): void {
  root.dataset.mode = appearance.mode
  root.dataset.tone = appearance.tone
  root.dataset.dither = appearance.dither
}

/** The inline script that applies stored appearance preferences before first paint. */
export const PRE_PAINT_SCRIPT = `(function(){try{var root=document.documentElement;var read=function(key,allowed,fallback){var value=window.localStorage.getItem(key);return allowed.indexOf(value)>=0?value:fallback;};root.dataset.mode=read(${JSON.stringify(
  APPEARANCE_STORAGE_KEYS.mode,
)},${JSON.stringify(APPEARANCE_MODES)},${JSON.stringify(
  DEFAULT_APPEARANCE.mode,
)});root.dataset.tone=read(${JSON.stringify(
  APPEARANCE_STORAGE_KEYS.tone,
)},${JSON.stringify(TONE_IDS)},${JSON.stringify(
  DEFAULT_APPEARANCE.tone,
)});root.dataset.dither=read(${JSON.stringify(
  APPEARANCE_STORAGE_KEYS.dither,
)},${JSON.stringify(DITHER_LEVELS)},${JSON.stringify(
  DEFAULT_APPEARANCE.dither,
)});}catch(error){document.documentElement.dataset.mode=${JSON.stringify(
  DEFAULT_APPEARANCE.mode,
)};document.documentElement.dataset.tone=${JSON.stringify(
  DEFAULT_APPEARANCE.tone,
)};document.documentElement.dataset.dither=${JSON.stringify(
  DEFAULT_APPEARANCE.dither,
)};}})();`
