import { describe, expect, it } from 'vitest'
import {
  accountIdentityLabel,
  projectOptionLabel,
  showProjectPicker,
} from './AppShell'

describe('sidebar labels', () => {
  it('labels project options with the name or the slug', () => {
    expect(projectOptionLabel({ name: 'Web App', slug: 'web' })).toBe('Web App')
    expect(projectOptionLabel({ name: '', slug: 'web' })).toBe('web')
  })

  it('shows the user name, email or service account', () => {
    expect(
      accountIdentityLabel({ name: 'Admin', email: 'admin@example.com' }),
    ).toBe('Admin')
    expect(
      accountIdentityLabel({ name: null, email: 'admin@example.com' }),
    ).toBe('admin@example.com')
    expect(accountIdentityLabel(null)).toBe('Service account')
  })

  it('shows the project picker only when there is a choice', () => {
    expect(showProjectPicker([], 'default')).toBe(false)
    expect(showProjectPicker([{ slug: 'default' }], 'default')).toBe(false)
    expect(showProjectPicker([{ slug: 'default' }], 'other')).toBe(true)
    expect(
      showProjectPicker([{ slug: 'default' }, { slug: 'web' }], 'default'),
    ).toBe(true)
  })
})
