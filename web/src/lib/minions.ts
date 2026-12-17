import type {
  EgressDefault,
  MinionComputerDefaults,
  MinionRecord,
  Resources,
  Team,
  Whoami,
} from '../types'
import {
  parseHostList,
  parseOptionalInteger,
  validateComputerForm,
  type ComputerFormValues,
} from './computers'
import { SETTINGS_PERMISSIONS, hasPermission } from './settings'

export const MAX_MINION_NAME_CHARS = 64
export const MAX_MINION_INSTRUCTIONS_CHARS = 20_000

export function describeMinionAccess(
  minion: Pick<MinionRecord, 'is_default' | 'access'>,
): string {
  if (minion.is_default) return 'everyone'
  const people = minion.access.filter(
    (entry) => entry.subject_kind === 'user',
  ).length
  const teams = minion.access.filter(
    (entry) => entry.subject_kind === 'team',
  ).length
  const parts: string[] = []
  if (people > 0) {
    parts.push(people === 1 ? '1 person' : `${people} people`)
  }
  if (teams > 0) {
    parts.push(teams === 1 ? '1 team' : `${teams} teams`)
  }
  return parts.length > 0 ? parts.join(', ') : 'no one'
}

export function isOwner(whoami: Whoami | null | undefined): boolean {
  if (!whoami) return false
  return (
    whoami.instance_admin ||
    whoami.permissions.includes('org.settings.manage')
  )
}

export function isMinionEditor(
  minion: Pick<MinionRecord, 'editors'>,
  whoami: Whoami | null | undefined,
): boolean {
  if (!whoami || whoami.principal.kind !== 'user') return false
  const userId = whoami.principal.id
  return minion.editors.some((editor) => editor.user === userId)
}

export function canLockMinion(
  minion: Pick<MinionRecord, 'can_edit' | 'editors'>,
  whoami: Whoami | null | undefined,
): boolean {
  if (!minion.can_edit) return false
  return isOwner(whoami) || isMinionEditor(minion, whoami)
}

export function canDeleteMinion(
  minion: Pick<MinionRecord, 'is_default' | 'locked' | 'editors'>,
  whoami: Whoami | null | undefined,
): boolean {
  if (!whoami || minion.is_default) return false
  if (!hasPermission(whoami, SETTINGS_PERMISSIONS.serviceAccountsManage)) {
    return false
  }
  if (minion.locked) {
    return isOwner(whoami) || isMinionEditor(minion, whoami)
  }
  return true
}

export function mayUseMinion(
  minion: Pick<MinionRecord, 'is_default' | 'access'>,
  whoami: Whoami | null | undefined,
  teams: readonly Team[] = [],
): boolean {
  if (minion.is_default) return true
  if (!whoami || whoami.principal.kind !== 'user') return false
  const userId = whoami.principal.id
  const teamIds = new Set(
    teams
      .filter((team) => team.members.includes(userId))
      .map((team) => team.id),
  )
  return minion.access.some((entry) =>
    entry.subject_kind === 'user'
      ? entry.subject_id === userId
      : teamIds.has(entry.subject_id),
  )
}

export function minionsForCaller(
  minions: readonly MinionRecord[],
  whoami: Whoami | null | undefined,
  teams: readonly Team[] = [],
): MinionRecord[] {
  if (!whoami) return []
  if (!hasPermission(whoami, SETTINGS_PERMISSIONS.serviceAccountsManage)) {
    return [...minions]
  }
  if (whoami.principal.kind !== 'user') {
    return minions.filter((minion) => minion.is_default)
  }
  return minions.filter((minion) => mayUseMinion(minion, whoami, teams))
}

export interface MinionGeneralFormValues {
  name: string
  description: string
  defaultModel: string
  instructions: string
}

export type MinionGeneralField =
  | 'name'
  | 'description'
  | 'default_model'
  | 'instructions'

export type MinionGeneralFormErrors = Partial<
  Record<MinionGeneralField, string>
>

export function isValidDefaultModel(model: string): boolean {
  const slash = model.indexOf('/')
  if (slash <= 0) return false
  const provider = model.slice(0, slash)
  const name = model.slice(slash + 1)
  if (provider.length > 63) return false
  if (!/^[a-z0-9][a-z0-9-]*$/.test(provider)) return false
  if (name.length === 0 || name.length > 256) return false
  return !/\s/.test(name)
}

export function validateMinionGeneralForm(
  values: MinionGeneralFormValues,
): MinionGeneralFormErrors {
  const errors: MinionGeneralFormErrors = {}
  const name = values.name.trim()
  const nameChars = [...name].length
  if (nameChars < 1 || nameChars > MAX_MINION_NAME_CHARS) {
    errors.name = 'name must be between 1 and 64 characters'
  }
  const instructionsChars = [...values.instructions].length
  if (instructionsChars > MAX_MINION_INSTRUCTIONS_CHARS) {
    errors.instructions = 'instructions must be at most 20000 characters'
  }
  const model = values.defaultModel.trim()
  if (model !== '' && !isValidDefaultModel(model)) {
    errors.default_model = 'default_model must be provider/model'
  }
  return errors
}

export interface MinionComputerFormValues {
  image: string
  vcpus: string
  memoryMib: string
  diskGib: string
  egressDefault: '' | EgressDefault
  allowHosts: string
  denyHosts: string
}

export type MinionComputerField =
  | 'image'
  | 'vcpus'
  | 'memory_mib'
  | 'disk_gib'
  | 'allow_hosts'
  | 'deny_hosts'

export type MinionComputerFormErrors = Partial<
  Record<MinionComputerField, string>
>

export function minionComputerFormValues(
  computer: MinionComputerDefaults,
): MinionComputerFormValues {
  return {
    image: computer.image ?? '',
    vcpus:
      computer.resources?.vcpus === undefined
        ? ''
        : String(computer.resources.vcpus),
    memoryMib:
      computer.resources?.memory_mib === undefined
        ? ''
        : String(computer.resources.memory_mib),
    diskGib:
      computer.resources?.disk_gib === undefined
        ? ''
        : String(computer.resources.disk_gib),
    egressDefault: computer.egress?.default ?? '',
    allowHosts: computer.egress?.allow_hosts.join('\n') ?? '',
    denyHosts: computer.egress?.deny_hosts.join('\n') ?? '',
  }
}

function computerFormValues(
  values: MinionComputerFormValues,
): ComputerFormValues {
  return {
    name: '',
    image: values.image,
    vcpus: values.vcpus,
    memoryMib: values.memoryMib,
    diskGib: values.diskGib,
    persistent: true,
    ttlSecs: '',
    env: [],
    egressDefault: values.egressDefault === 'allow' ? 'allow' : 'deny',
    allowHosts: values.egressDefault === '' ? '' : values.allowHosts,
    denyHosts: values.egressDefault === '' ? '' : values.denyHosts,
  }
}

export function validateMinionComputerForm(
  values: MinionComputerFormValues,
): MinionComputerFormErrors {
  const errors = validateComputerForm(computerFormValues(values))
  return {
    ...(errors.image ? { image: errors.image } : {}),
    ...(errors.vcpus ? { vcpus: errors.vcpus } : {}),
    ...(errors.memory_mib ? { memory_mib: errors.memory_mib } : {}),
    ...(errors.disk_gib ? { disk_gib: errors.disk_gib } : {}),
    ...(errors.allow_hosts ? { allow_hosts: errors.allow_hosts } : {}),
    ...(errors.deny_hosts ? { deny_hosts: errors.deny_hosts } : {}),
  }
}

export function buildMinionComputer(
  values: MinionComputerFormValues,
): MinionComputerDefaults {
  const result: MinionComputerDefaults = {}
  const image = values.image.trim()
  if (image !== '') result.image = image

  const resources: Partial<Resources> = {}
  const vcpus = parseOptionalInteger(values.vcpus)
  if (typeof vcpus === 'number') resources.vcpus = vcpus
  const memory = parseOptionalInteger(values.memoryMib)
  if (typeof memory === 'number') resources.memory_mib = memory
  const disk = parseOptionalInteger(values.diskGib)
  if (typeof disk === 'number') resources.disk_gib = disk
  if (Object.keys(resources).length > 0) result.resources = resources

  if (values.egressDefault !== '') {
    result.egress = {
      default: values.egressDefault,
      allow_hosts: parseHostList(values.allowHosts),
      deny_hosts: parseHostList(values.denyHosts),
    }
  }
  return result
}
