import { describe, expect, it } from 'vitest'
import { instanceLabelFromUrl } from './DesktopConnectPage'

describe('desktop instance labels', () => {
  it('labels a saved instance with its host and port', () => {
    expect(instanceLabelFromUrl('https://factories.example.com/')).toBe(
      'factories.example.com',
    )
    expect(instanceLabelFromUrl('http://127.0.0.1:8080')).toBe(
      '127.0.0.1:8080',
    )
  })

  it('falls back to the trimmed address when it cannot be parsed', () => {
    expect(instanceLabelFromUrl('  factories.example.com  ')).toBe(
      'factories.example.com',
    )
  })
})
