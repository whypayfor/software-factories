import { describe, expect, it } from 'vitest'
import { MAX_IMAGE_BYTES } from './files'
import {
  canWriteGoalFiles,
  classifyGoalFile,
  describeGoalFileAuthor,
  isQuotaWarning,
  mayPreviewGoalFileInline,
  quotaRatio,
  sortGoalFileEntries,
} from './goalFiles'
import type {
  GoalAgent,
  GoalFileEntry,
  GoalFileModifiedBy,
  GoalMember,
  Whoami,
} from '../types'

function entry(
  name: string,
  kind: GoalFileEntry['kind'] = 'file',
): Pick<GoalFileEntry, 'kind' | 'name'> {
  return { name, kind }
}

describe('goal file sorting', () => {
  it('puts directories first and sorts each group by name', () => {
    const sorted = sortGoalFileEntries([
      entry('zeta.txt'),
      entry('docs', 'dir'),
      entry('alpha.txt'),
      entry('artifacts', 'dir'),
    ])
    expect(sorted.map((item) => item.name)).toEqual([
      'artifacts',
      'docs',
      'alpha.txt',
      'zeta.txt',
    ])
  })

  it('does not mutate the input list', () => {
    const input = [entry('b'), entry('a')]
    const sorted = sortGoalFileEntries(input)
    expect(sorted.map((item) => item.name)).toEqual(['a', 'b'])
    expect(input.map((item) => item.name)).toEqual(['b', 'a'])
  })
})

describe('goal quota meters', () => {
  it('warns only when usage is above eighty percent', () => {
    expect(isQuotaWarning(800, 1000)).toBe(false)
    expect(isQuotaWarning(801, 1000)).toBe(true)
    expect(isQuotaWarning(80, 100)).toBe(false)
    expect(isQuotaWarning(81, 100)).toBe(true)
    expect(isQuotaWarning(0, 0)).toBe(false)
    expect(isQuotaWarning(1, 0)).toBe(true)
  })

  it('computes a bounded ratio for the meter width', () => {
    expect(quotaRatio(5, 10)).toBe(0.5)
    expect(quotaRatio(5, 0)).toBe(1)
    expect(quotaRatio(0, 0)).toBe(0)
  })
})

describe('goal file inline previews', () => {
  it('previews plain text and safe raster images under the size limit', () => {
    const text = new TextEncoder().encode('hello\n')
    expect(classifyGoalFile('notes.txt', text.length, text)).toBe('text')
    expect(mayPreviewGoalFileInline('notes.txt', text.length, text)).toBe(true)
    expect(classifyGoalFile('photo.png', 1024)).toBe('image')
    expect(classifyGoalFile('diagram.webp', MAX_IMAGE_BYTES - 1)).toBe('image')
    expect(classifyGoalFile('scan.bmp', 1024)).toBe('image')
  })

  it('never previews html or svg inline', () => {
    expect(classifyGoalFile('page.html', 100)).toBe('binary')
    expect(classifyGoalFile('page.htm', 100)).toBe('binary')
    expect(classifyGoalFile('vector.svg', 100)).toBe('binary')
    expect(mayPreviewGoalFileInline('page.html', 100)).toBe(false)
    expect(mayPreviewGoalFileInline('vector.svg', 100)).toBe(false)
  })

  it('treats large images and binary content as download-only', () => {
    expect(classifyGoalFile('photo.png', MAX_IMAGE_BYTES)).toBe('binary')
    expect(
      classifyGoalFile('archive.bin', 4, new Uint8Array([1, 0, 2, 3])),
    ).toBe('binary')
    expect(mayPreviewGoalFileInline('photo.png', MAX_IMAGE_BYTES)).toBe(false)
  })
})

describe('goal file authors', () => {
  const members: Pick<GoalMember, 'user' | 'display_name' | 'email'>[] = [
    { user: 'usr_alice', display_name: 'Alice', email: 'alice@example.com' },
  ]
  const agents: Pick<GoalAgent, 'id' | 'title' | 'task_number'>[] = [
    { id: 'ses_agent', title: 'Note agent', task_number: 4 },
  ]

  it('shows a member display name or email', () => {
    const byId: GoalFileModifiedBy = { kind: 'user', user_id: 'usr_alice' }
    expect(describeGoalFileAuthor(byId, members, agents)).toMatchObject({
      kind: 'user',
      label: 'Alice',
    })
    const byEmail: GoalFileModifiedBy = { kind: 'user', user_id: 'usr_other' }
    expect(describeGoalFileAuthor(byEmail, members, agents).label).toBe(
      'User usr_othe',
    )
  })

  it('links an agent with its task number', () => {
    const byAgent: GoalFileModifiedBy = {
      kind: 'agent',
      session_id: 'ses_agent',
      task_number: 4,
    }
    expect(describeGoalFileAuthor(byAgent, members, agents)).toMatchObject({
      kind: 'agent',
      label: 'Note agent',
      detail: 'T-4',
      taskNumber: 4,
      sessionId: 'ses_agent',
    })
  })

  it('describes a computer author', () => {
    expect(
      describeGoalFileAuthor(
        { kind: 'computer', computer_id: 'cmp_1' },
        members,
        agents,
      ),
    ).toMatchObject({ kind: 'computer', label: 'Goal computer' })
    expect(describeGoalFileAuthor(null, members, agents).kind).toBe('unknown')
  })
})

describe('goal file write access', () => {
  function whoami(
    id: string,
    permissions: string[],
    kind: 'user' | 'service_account' = 'user',
  ): Whoami {
    return {
      principal: { kind, id },
      org: 'org_1',
      org_name: null,
      user: null,
      instance_admin: false,
      permissions,
    }
  }

  const goal = { members: [{ user: 'usr_alice' }] }

  it('allows goal members and managers', () => {
    expect(canWriteGoalFiles(goal, whoami('usr_alice', []))).toBe(true)
    expect(
      canWriteGoalFiles(goal, whoami('usr_other', ['goals.manage_all'])),
    ).toBe(true)
  })

  it('denies viewers and non-member readers', () => {
    expect(
      canWriteGoalFiles(goal, whoami('usr_other', ['goals.view_all'])),
    ).toBe(false)
    expect(canWriteGoalFiles(goal, whoami('usr_alice', [], 'service_account'))).toBe(
      false,
    )
    expect(canWriteGoalFiles(goal, null)).toBe(false)
  })
})
