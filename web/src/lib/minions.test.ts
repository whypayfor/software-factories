import { describe, expect, it } from 'vitest'
import type { MinionRecord, Team, Whoami } from '../types'
import {
  buildMinionComputer,
  canDeleteMinion,
  canLockMinion,
  describeMinionAccess,
  mayUseMinion,
  minionComputerFormValues,
  minionsForCaller,
  validateMinionComputerForm,
  validateMinionGeneralForm,
} from './minions'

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

const owner = whoami('usr_owner', [
  'org.settings.manage',
  'members.manage',
  'secrets.manage',
  'service_accounts.manage',
])

const admin = whoami('usr_admin', [
  'members.manage',
  'members.view',
  'secrets.manage',
  'service_accounts.manage',
])

const member = whoami('usr_member', ['sessions.create'])

function minion(overrides: Partial<MinionRecord> = {}): MinionRecord {
  return {
    id: 'mnn_1',
    org_id: 'org_1',
    service_account_id: 'sa_1',
    name: 'release',
    description: '',
    default_model: 'acme/model',
    instructions: '',
    computer: {},
    locked: false,
    is_default: false,
    created_by: 'usr_owner',
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
    access: [],
    editors: [],
    can_edit: true,
    ...overrides,
  }
}

describe('minion access summary', () => {
  it('shows everyone for the default minion regardless of rows', () => {
    expect(
      describeMinionAccess({ is_default: true, access: [] }),
    ).toBe('everyone')
    expect(
      describeMinionAccess({
        is_default: true,
        access: [
          {
            subject_kind: 'user',
            subject_id: 'usr_1',
            display_name: 'Ada',
          },
        ],
      }),
    ).toBe('everyone')
  })

  it('counts people and teams with singular and plural wording', () => {
    expect(
      describeMinionAccess({
        is_default: false,
        access: [
          {
            subject_kind: 'user',
            subject_id: 'usr_1',
            display_name: 'Ada',
          },
        ],
      }),
    ).toBe('1 person')
    expect(
      describeMinionAccess({
        is_default: false,
        access: [
          {
            subject_kind: 'user',
            subject_id: 'usr_1',
            display_name: 'Ada',
          },
          {
            subject_kind: 'user',
            subject_id: 'usr_2',
            display_name: 'Ben',
          },
          {
            subject_kind: 'user',
            subject_id: 'usr_3',
            display_name: 'Cy',
          },
          {
            subject_kind: 'team',
            subject_id: 'tm_1',
            display_name: 'Platform',
          },
        ],
      }),
    ).toBe('3 people, 1 team')
  })

  it('says no one when a non-default minion has no access rows', () => {
    expect(describeMinionAccess({ is_default: false, access: [] })).toBe(
      'no one',
    )
  })
})

describe('minion permissions and lock gating', () => {
  it('only lets owners and editors toggle the lock', () => {
    const locked = minion({ locked: true })
    expect(canLockMinion(locked, owner)).toBe(true)
    expect(canLockMinion(locked, admin)).toBe(false)
    expect(
      canLockMinion(
        {
          ...locked,
          editors: [{ user: 'usr_admin', display_name: 'Admin' }],
        },
        admin,
      ),
    ).toBe(true)
    expect(
      canLockMinion(
        {
          ...locked,
          can_edit: false,
          editors: [{ user: 'usr_admin', display_name: 'Admin' }],
        },
        admin,
      ),
    ).toBe(false)
  })

  it('requires service_accounts.manage and honour locks for deletion', () => {
    expect(canDeleteMinion(minion(), owner)).toBe(true)
    expect(
      canDeleteMinion(minion({ can_edit: false }), admin),
    ).toBe(true)
    expect(canDeleteMinion(minion(), member)).toBe(false)
    expect(canDeleteMinion(minion({ is_default: true }), owner)).toBe(false)
    expect(
      canDeleteMinion(minion({ locked: true, can_edit: false }), admin),
    ).toBe(false)
    expect(
      canDeleteMinion(
        {
          ...minion({ locked: true, can_edit: false }),
          editors: [{ user: 'usr_admin', display_name: 'Admin' }],
        },
        admin,
      ),
    ).toBe(true)
    expect(
      canDeleteMinion(
        {
          ...minion({ locked: true }),
          editors: [{ user: 'usr_admin', display_name: 'Admin' }],
        },
        admin,
      ),
    ).toBe(true)
  })

  it('lists minions a caller may use for run as', () => {
    const team: Team = {
      id: 'tm_1',
      name: 'Platform',
      created_at: '2026-01-01T00:00:00Z',
      members: ['usr_member'],
    }
    const defaultMinion = minion({
      id: 'mnn_default',
      name: 'Default',
      is_default: true,
      access: [],
    })
    const byUser = minion({
      id: 'mnn_user',
      access: [
        { subject_kind: 'user', subject_id: 'usr_owner', display_name: 'Owner' },
      ],
    })
    const byTeam = minion({
      id: 'mnn_team',
      access: [
        { subject_kind: 'team', subject_id: 'tm_1', display_name: 'Platform' },
      ],
    })
    expect(mayUseMinion(byUser, owner)).toBe(true)
    expect(mayUseMinion(byUser, admin)).toBe(false)
    expect(mayUseMinion(byTeam, member, [team])).toBe(true)
    expect(mayUseMinion(byTeam, member, [])).toBe(false)
    expect(
      minionsForCaller([defaultMinion, byUser, byTeam], member, [team]).map(
        (item) => item.id,
      ),
    ).toEqual(['mnn_default', 'mnn_user', 'mnn_team'])
    expect(
      minionsForCaller(
        [defaultMinion, byUser, byTeam],
        owner,
      ).map((item) => item.id),
    ).toEqual(['mnn_default', 'mnn_user'])
    expect(
      minionsForCaller(
        [defaultMinion, byUser, byTeam],
        admin,
      ).map((item) => item.id),
    ).toEqual(['mnn_default'])
    expect(
      minionsForCaller(
        [defaultMinion, byUser],
        whoami('sa_1', ['service_accounts.manage'], 'service_account'),
      ).map((item) => item.id),
    ).toEqual(['mnn_default'])
  })
})

describe('minion form validation', () => {
  it('validates required names, instruction length and default model shape', () => {
    expect(
      validateMinionGeneralForm({
        name: '  ',
        description: '',
        defaultModel: '',
        instructions: '',
      }),
    ).toEqual({ name: 'name must be between 1 and 64 characters' })
    expect(
      validateMinionGeneralForm({
        name: 'a'.repeat(65),
        description: '',
        defaultModel: '',
        instructions: '',
      }).name,
    ).toBe('name must be between 1 and 64 characters')
    expect(
      validateMinionGeneralForm({
        name: 'release',
        description: '',
        defaultModel: '',
        instructions: 'a'.repeat(20_000),
      }),
    ).toEqual({})
    expect(
      validateMinionGeneralForm({
        name: 'release',
        description: '',
        defaultModel: '',
        instructions: 'a'.repeat(20_001),
      }).instructions,
    ).toBe('instructions must be at most 20000 characters')
    expect(
      validateMinionGeneralForm({
        name: 'release',
        description: '',
        defaultModel: 'no-slash',
        instructions: '',
      }).default_model,
    ).toBe('default_model must be provider/model')
    expect(
      validateMinionGeneralForm({
        name: 'release',
        description: '',
        defaultModel: 'Acme/Model',
        instructions: '',
      }).default_model,
    ).toBe('default_model must be provider/model')
    expect(
      validateMinionGeneralForm({
        name: 'release',
        description: '',
        defaultModel: 'test/model',
        instructions: '',
      }),
    ).toEqual({})
  })

  it('uses the computers form validation messages for minion defaults', () => {
    const base = minionComputerFormValues({})
    expect(
      validateMinionComputerForm({
        ...base,
        image: 'Bad Image',
        vcpus: '0',
        memoryMib: '1',
        diskGib: '0',
      }),
    ).toEqual({
      image: 'invalid image reference: Bad Image',
      vcpus: 'vcpus must be between 1 and 64',
      memory_mib: 'memory_mib must be between 128 and 262144',
      disk_gib: 'disk_gib must be between 1 and 1024',
    })
    expect(
      validateMinionComputerForm({
        ...base,
        egressDefault: 'deny',
        allowHosts: 'bad host',
        denyHosts: 'ok.example, -bad.example',
      }),
    ).toEqual({
      allow_hosts: 'invalid host in allow_hosts: bad host',
      deny_hosts: 'invalid host in deny_hosts: -bad.example',
    })
    expect(
      validateMinionComputerForm({
        ...base,
        egressDefault: '',
        allowHosts: 'ignored while unset',
      }),
    ).toEqual({})
  })

  it('builds optional defaults and omits blank fields', () => {
    expect(
      buildMinionComputer({
        image: '',
        vcpus: '',
        memoryMib: '',
        diskGib: '',
        egressDefault: '',
        allowHosts: 'example.com',
        denyHosts: '',
      }),
    ).toEqual({})
    expect(
      buildMinionComputer({
        image: 'ghcr.io/acme/dev:1',
        vcpus: '4',
        memoryMib: '',
        diskGib: '20',
        egressDefault: 'deny',
        allowHosts: 'example.com, *.github.com',
        denyHosts: 'telemetry.example',
      }),
    ).toEqual({
      image: 'ghcr.io/acme/dev:1',
      resources: { vcpus: 4, disk_gib: 20 },
      egress: {
        default: 'deny',
        allow_hosts: ['example.com', '*.github.com'],
        deny_hosts: ['telemetry.example'],
      },
    })
  })
})
