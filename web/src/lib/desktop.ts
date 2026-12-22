export interface DesktopInfo {
  instanceUrl: string
  connected: boolean
  zoom: number
}

export function desktopInfo(): DesktopInfo | null {
  if (typeof window === 'undefined') return null
  return window.__SF_DESKTOP__ ?? null
}

export function isDesktop(): boolean {
  return desktopInfo() !== null
}

export function instanceOrigin(): string {
  const info = desktopInfo()
  if (info) return info.instanceUrl
  if (typeof window === 'undefined') return ''
  return window.location.origin
}
