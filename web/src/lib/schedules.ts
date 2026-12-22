import type {
  GithubEventKind,
  GithubTrigger,
  Goal,
  GoalSchedule,
  GoalScheduleDisabledReason,
  GoalScheduleOutcome,
  GoalScheduleRun,
  GoalScheduleTrigger,
  Whoami,
} from '../types'

export type SchedulePresetKind =
  | 'hourly'
  | 'daily'
  | 'weekdays'
  | 'weekly'
  | 'custom'

export interface SchedulePresetOption {
  value: SchedulePresetKind
  label: string
}

export const SCHEDULE_PRESET_OPTIONS: readonly SchedulePresetOption[] = [
  { value: 'hourly', label: 'Every hour' },
  { value: 'daily', label: 'Every day at…' },
  { value: 'weekdays', label: 'Weekdays at…' },
  { value: 'weekly', label: 'Weekly on…' },
  { value: 'custom', label: 'Custom cron' },
]

export type ScheduleWhenKind = 'schedule' | 'webhook' | 'github'

export interface ScheduleWhenOption {
  value: ScheduleWhenKind
  label: string
}

export const SCHEDULE_WHEN_OPTIONS: readonly ScheduleWhenOption[] = [
  { value: 'schedule', label: 'On a schedule' },
  { value: 'webhook', label: 'When a URL is called' },
  { value: 'github', label: 'When something happens on GitHub' },
]

export interface ScheduleWhen {
  schedule: boolean
  webhook: boolean
  github: boolean
}

export interface ScheduleWhenRequest {
  cron: string | null
  webhook: boolean
  github: GithubTrigger | null
}

export function scheduleWhenFromSchedule(
  schedule:
    | (Pick<GoalSchedule, 'cron' | 'webhook_enabled'> & {
        github?: GithubTrigger | null
      })
    | null,
): ScheduleWhen {
  if (!schedule) return { schedule: true, webhook: false, github: false }
  return {
    schedule: schedule.cron !== null,
    webhook: schedule.webhook_enabled,
    github: schedule.github !== null && schedule.github !== undefined,
  }
}

export function scheduleWhenRequest(
  when: ScheduleWhen,
  cron: string,
  github: GithubTrigger | null,
): ScheduleWhenRequest {
  return {
    cron: when.schedule ? cron : null,
    webhook: when.webhook,
    github: when.github ? github : null,
  }
}

export interface ScheduleGithubEventOption {
  value: GithubEventKind
  label: string
}

export const SCHEDULE_GITHUB_EVENT_OPTIONS: readonly ScheduleGithubEventOption[] = [
  { value: 'issue_opened', label: 'An issue is opened' },
  { value: 'pull_request_opened', label: 'A pull request is opened' },
  { value: 'ci_failed', label: 'CI fails on the default branch' },
]

export function scheduleGithubEventLabel(event: GithubEventKind): string {
  switch (event) {
    case 'issue_opened':
      return 'issue opened'
    case 'pull_request_opened':
      return 'pull request opened'
    case 'ci_failed':
      return 'CI failed'
  }
}

export function scheduleGithubWhenText(
  github: Pick<GithubTrigger, 'repository' | 'events'>,
): string {
  const events = github.events.map(scheduleGithubEventLabel).join(', ')
  return events
    ? `GitHub: ${github.repository} · ${events}`
    : `GitHub: ${github.repository}`
}

export function scheduleGithubRefusalMessage(code: string): string | null {
  switch (code) {
    case 'no_installation':
      return 'This organisation has not connected GitHub.'
    case 'installation_suspended':
      return 'The GitHub connection is suspended.'
    case 'repository_not_covered':
      return 'The GitHub connection does not cover that repository.'
    default:
      return null
  }
}

export function scheduleWebhookUrl(
  origin: string,
  webhookPath: string,
): string {
  return `${origin.replace(/\/$/, '')}${webhookPath}`
}

export function scheduleWebhookCurlExample(url: string): string {
  return `curl -X POST -d '{"text":"hello"}' ${url}`
}

export const PRIVATE_ORIGIN_NOTE =
  'This instance is not reachable from the internet, so only systems on the same network can call the URL.'

function isPrivateHostname(rawHostname: string): boolean {
  const hostname = rawHostname
    .toLowerCase()
    .replace(/^\[|\]$/g, '')
    .replace(/\.$/, '')
  if (
    hostname === 'localhost' ||
    hostname.endsWith('.localhost') ||
    hostname.endsWith('.local')
  ) {
    return true
  }
  if (hostname === '::' || hostname === '::1') return true
  const ipv4 = hostname.split('.')
  if (
    ipv4.length === 4 &&
    ipv4.every((part) => /^\d{1,3}$/.test(part) && Number(part) <= 255)
  ) {
    const first = Number(ipv4[0])
    const second = Number(ipv4[1])
    if (first === 127 || first === 10 || first === 0) return true
    if (first === 172 && second >= 16 && second <= 31) return true
    if (first === 192 && second === 168) return true
    if (first === 169 && second === 254) return true
    if (first === 100 && second >= 64 && second <= 127) return true
    return false
  }
  if (hostname.includes(':')) {
    const firstGroup = hostname.split(':')[0] ?? ''
    if (/^f[cd][0-9a-f]{0,2}$/.test(firstGroup)) return true
    if (/^fe[89ab][0-9a-f]?$/.test(firstGroup)) return true
  }
  return false
}

export function isPrivateOrigin(origin: string): boolean {
  const trimmed = origin.trim()
  if (trimmed === '') return false
  const candidate = trimmed.includes('://') ? trimmed : `http://${trimmed}`
  let hostname: string
  try {
    hostname = new URL(candidate).hostname
  } catch {
    return false
  }
  return isPrivateHostname(hostname)
}

export const SCHEDULE_WEEKDAYS = [
  'Sunday',
  'Monday',
  'Tuesday',
  'Wednesday',
  'Thursday',
  'Friday',
  'Saturday',
] as const

const SHORT_WEEKDAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'] as const

export interface ParsedScheduledMessage {
  title: string
  runNumber: number | null
  prompt: string
}

function stripRunIntro(rest: string): {
  runNumber: number | null
  prompt: string
} {
  const runMatch = /^Run (\d+)\.(?:\n|$)/.exec(rest)
  if (!runMatch) return { runNumber: null, prompt: rest }
  const runNumber = Number(runMatch[1])
  if (!Number.isSafeInteger(runNumber) || runNumber < 1) {
    return { runNumber: null, prompt: rest }
  }
  let prompt = rest.slice(runMatch[0].length)
  const previous = /^Previous run \(\d+, \d{4}-\d{2}-\d{2}\):[^\n]*(?:\n|$)/.exec(
    prompt,
  )
  if (previous) prompt = prompt.slice(previous[0].length)
  return { runNumber, prompt }
}

export function parseScheduledMessage(
  text: string,
): ParsedScheduledMessage | null {
  const match = /^\[schedule "([^"\n]+)"\] ([\s\S]*)$/.exec(text)
  if (!match) return null
  const title = match[1]
  const rest = match[2]
  if (!title || rest === undefined) return null
  const { runNumber, prompt } = stripRunIntro(rest)
  return { title, runNumber, prompt }
}

function pad2(value: number): string {
  return String(value).padStart(2, '0')
}

function numberField(value: string, min: number, max: number): number | null {
  if (!/^\d{1,2}$/.test(value)) return null
  const number = Number(value)
  return number >= min && number <= max ? number : null
}

function parseDowExpression(field: string): number[] | null {
  if (field === '' || field === '*') return null
  const days = new Set<number>()
  for (const part of field.split(',')) {
    const single = /^(\d+)$/.exec(part)
    if (single) {
      const raw = Number(single[1])
      if (!Number.isInteger(raw) || raw < 0 || raw > 7) return null
      days.add(raw % 7)
      continue
    }
    const range = /^(\d+)-(\d+)$/.exec(part)
    if (range) {
      const start = Number(range[1])
      const end = Number(range[2])
      if (
        !Number.isInteger(start) ||
        !Number.isInteger(end) ||
        start < 0 ||
        end > 7 ||
        start > end
      ) {
        return null
      }
      for (let day = start; day <= end; day += 1) days.add(day % 7)
      continue
    }
    return null
  }
  if (days.size === 0) return null
  return [...days].sort((left, right) => left - right)
}

function formatDowField(days: readonly number[]): string {
  const sorted = [...new Set(days)].sort((left, right) => left - right)
  if (sorted.length === 0) return '*'
  if (sorted.length === 1) return String(sorted[0])
  let contiguous = true
  for (let index = 1; index < sorted.length; index += 1) {
    if (sorted[index] !== (sorted[index - 1] ?? 0) + 1) {
      contiguous = false
      break
    }
  }
  if (contiguous) return `${sorted[0]}-${sorted[sorted.length - 1]}`
  return sorted.join(',')
}

function ordinal(day: number): string {
  const lastTwo = day % 100
  if (lastTwo >= 11 && lastTwo <= 13) return `${day}th`
  switch (day % 10) {
    case 1:
      return `${day}st`
    case 2:
      return `${day}nd`
    case 3:
      return `${day}rd`
    default:
      return `${day}th`
  }
}

function weekdayPhrase(days: readonly number[], timeLabel: string): string {
  if (days.length === 7) return `Daily at ${timeLabel}`
  if (days.length === 5 && days.every((day, index) => day === index + 1)) {
    return `Weekdays at ${timeLabel}`
  }
  if (days.length === 2 && days[0] === 0 && days[1] === 6) {
    return `Weekends at ${timeLabel}`
  }
  if (days.length === 1) {
    const day = days[0] ?? 0
    return `Every ${SCHEDULE_WEEKDAYS[day]} at ${timeLabel}`
  }
  return `${days.map((day) => SHORT_WEEKDAYS[day] ?? '').join(', ')} at ${timeLabel}`
}

export function cronInWords(cron: string): string | null {
  const fields = cron.trim().split(/\s+/)
  if (fields.length !== 5) return null
  const [minuteField = '', hourField = '', dayField = '', monthField = '', weekdayField = ''] =
    fields
  if (monthField !== '*') return null
  const minuteStep = /^\*\/(\d+)$/.exec(minuteField)
  const hourStep = /^\*\/(\d+)$/.exec(hourField)
  if (hourField === '*') {
    if (minuteField === '*') return 'Every minute'
    if (minuteStep) {
      const step = Number(minuteStep[1])
      if (!Number.isInteger(step) || step < 1 || step > 59) return null
      return step === 1 ? 'Every minute' : `Every ${step} minutes`
    }
    const minute = numberField(minuteField, 0, 59)
    if (minute !== null && dayField === '*' && weekdayField === '*') {
      return minute === 0 ? 'Every hour' : `Every hour at :${pad2(minute)}`
    }
    return null
  }
  if (hourStep) {
    const minute = numberField(minuteField, 0, 59)
    const step = Number(hourStep[1])
    if (
      minute === null ||
      !Number.isInteger(step) ||
      step < 1 ||
      step > 23
    ) {
      return null
    }
    if (minute === 0) {
      return step === 1 ? 'Every hour' : `Every ${step} hours`
    }
    return step === 1
      ? `Every hour at :${pad2(minute)}`
      : `Every ${step} hours at :${pad2(minute)}`
  }
  const hour = numberField(hourField, 0, 23)
  const minute = numberField(minuteField, 0, 59)
  if (hour === null || minute === null) return null
  const timeLabel = `${pad2(hour)}:${pad2(minute)} UTC`
  if (dayField === '*') {
    if (weekdayField === '*') return `Daily at ${timeLabel}`
    const days = parseDowExpression(weekdayField)
    if (!days) return null
    return weekdayPhrase(days, timeLabel)
  }
  const day = numberField(dayField, 1, 31)
  if (day !== null && weekdayField === '*') {
    return `Monthly on the ${ordinal(day)} at ${timeLabel}`
  }
  return null
}

export function scheduleRecurrenceLabel(
  cron: string | null,
  webhookEnabled = false,
  githubEnabled = false,
): string {
  if (cron !== null) {
    const trimmed = cron.trim()
    const words = cronInWords(trimmed)
    return words ? `${words} · ${trimmed}` : trimmed
  }
  if (webhookEnabled && githubEnabled) return 'URL and GitHub'
  if (githubEnabled) return 'GitHub only'
  return 'URL only'
}

export interface SchedulePresetState {
  preset: SchedulePresetKind
  hour: number
  minute: number
  weekday: number
  customCron: string
}

function floorDiv(value: number, divisor: number): number {
  return Math.floor(value / divisor)
}

function mod(value: number, divisor: number): number {
  return ((value % divisor) + divisor) % divisor
}

export interface UtcScheduleTime {
  hour: number
  minute: number
  dayShift: number
}

export function localToUtcTime(
  hour: number,
  minute: number,
  offsetMinutesEast: number,
): UtcScheduleTime {
  const utcTotal = hour * 60 + minute - offsetMinutesEast
  const dayShift = floorDiv(utcTotal, 1440)
  const utcMinutes = mod(utcTotal, 1440)
  return {
    hour: Math.floor(utcMinutes / 60),
    minute: utcMinutes % 60,
    dayShift,
  }
}

export function schedulePresetCron(
  state: SchedulePresetState,
  offsetMinutesEast: number,
): string {
  switch (state.preset) {
    case 'hourly':
      return '0 * * * *'
    case 'daily': {
      const utc = localToUtcTime(state.hour, state.minute, offsetMinutesEast)
      return `${utc.minute} ${utc.hour} * * *`
    }
    case 'weekdays': {
      const utc = localToUtcTime(state.hour, state.minute, offsetMinutesEast)
      const days = [1, 2, 3, 4, 5]
        .map((day) => mod(day + utc.dayShift, 7))
        .sort((left, right) => left - right)
      return `${utc.minute} ${utc.hour} * * ${formatDowField(days)}`
    }
    case 'weekly': {
      const utc = localToUtcTime(state.hour, state.minute, offsetMinutesEast)
      const day = mod(state.weekday + utc.dayShift, 7)
      return `${utc.minute} ${utc.hour} * * ${day}`
    }
    case 'custom':
      return state.customCron.trim()
  }
}

export function schedulePresetFromCron(
  cron: string | null,
  offsetMinutesEast: number,
): SchedulePresetState {
  if (cron === null) {
    return {
      preset: 'custom',
      hour: 9,
      minute: 0,
      weekday: 1,
      customCron: '',
    }
  }
  const trimmed = cron.trim()
  const fields = trimmed.split(/\s+/)
  const fallback: SchedulePresetState = {
    preset: 'custom',
    hour: 9,
    minute: 0,
    weekday: 1,
    customCron: trimmed,
  }
  if (fields.length !== 5) return fallback
  const [minuteField = '', hourField = '', dayField = '', monthField = '', weekdayField = ''] =
    fields
  if (monthField !== '*') return fallback
  if (
    minuteField === '0' &&
    hourField === '*' &&
    dayField === '*' &&
    weekdayField === '*'
  ) {
    return { ...fallback, preset: 'hourly' }
  }
  const minute = numberField(minuteField, 0, 59)
  const utcHour = numberField(hourField, 0, 23)
  if (minute === null || utcHour === null) return fallback
  const localTotal = utcHour * 60 + minute + offsetMinutesEast
  const dayShift = floorDiv(localTotal, 1440)
  const localMinutes = mod(localTotal, 1440)
  const hour = Math.floor(localMinutes / 60)
  const localMinute = localMinutes % 60
  if (dayField === '*' && weekdayField === '*') {
    return { ...fallback, preset: 'daily', hour, minute: localMinute }
  }
  if (dayField === '*' && weekdayField !== '*') {
    const days = parseDowExpression(weekdayField)
    if (!days) return fallback
    const localDays = [
      ...new Set(days.map((day) => mod(day + dayShift, 7))),
    ].sort((left, right) => left - right)
    if (
      localDays.length === 5 &&
      localDays.every((day, index) => day === index + 1)
    ) {
      return {
        ...fallback,
        preset: 'weekdays',
        hour,
        minute: localMinute,
      }
    }
    if (localDays.length === 1) {
      const only = localDays[0]
      if (only !== undefined) {
        return {
          ...fallback,
          preset: 'weekly',
          hour,
          minute: localMinute,
          weekday: only,
        }
      }
    }
  }
  return fallback
}

export function parseScheduleTime(
  value: string,
): { hour: number; minute: number } | null {
  const match = /^(\d{1,2}):(\d{2})$/.exec(value.trim())
  if (!match) return null
  const hour = Number(match[1])
  const minute = Number(match[2])
  if (
    !Number.isInteger(hour) ||
    !Number.isInteger(minute) ||
    hour < 0 ||
    hour > 23 ||
    minute < 0 ||
    minute > 59
  ) {
    return null
  }
  return { hour, minute }
}

export function scheduleDisabledReasonLabel(
  reason: GoalScheduleDisabledReason,
): string {
  switch (reason) {
    case 'user':
      return 'Paused'
    case 'repeated_failures':
      return 'Paused after 5 runs in a row could not start'
    case 'goal_archived':
      return 'Goal archived'
    case 'owner_inactive':
      return 'Paused: its creator can no longer act in this organisation'
  }
}

export function scheduleOutcomeLabel(outcome: GoalScheduleOutcome): string {
  switch (outcome) {
    case 'delivered':
      return 'Sent to the orchestrator'
    case 'skipped_pending':
      return 'Skipped: the previous run had not been picked up'
    case 'skipped_budget':
      return 'Skipped: goal budget reached'
    case 'skipped_goal_inactive':
      return 'Skipped: goal was not active'
    case 'skipped_running':
      return 'Skipped: the previous run was still going'
    case 'failed':
      return 'Failed'
  }
}

export function scheduleOutcomeText(
  run: Pick<GoalScheduleRun, 'outcome' | 'detail'>,
): string {
  const label = scheduleOutcomeLabel(run.outcome)
  const detail = run.detail?.trim()
  if (run.outcome === 'failed' && detail) return `${label}: ${detail}`
  return label
}

export function scheduleTriggerLabel(trigger: GoalScheduleTrigger): string {
  switch (trigger) {
    case 'schedule':
      return 'Scheduled'
    case 'manual':
      return 'Manual'
    case 'webhook':
      return 'URL'
    case 'github':
      return 'GitHub'
  }
}

export function formatUtcDateTime(iso: string): string {
  const date = new Date(iso)
  if (Number.isNaN(date.getTime())) return iso
  const year = date.getUTCFullYear()
  const month = pad2(date.getUTCMonth() + 1)
  const day = pad2(date.getUTCDate())
  const hour = pad2(date.getUTCHours())
  const minute = pad2(date.getUTCMinutes())
  return `${year}-${month}-${day} ${hour}:${minute} UTC`
}

export function scheduleCreatorLabel(
  schedule: Pick<GoalSchedule, 'created_by' | 'created_via'>,
  goal: Pick<Goal, 'members'>,
  whoami: Whoami | null | undefined,
): string {
  if (schedule.created_via === 'orchestrator') return 'by the orchestrator'
  const principal = whoami?.principal
  if (principal?.kind === 'user' && principal.id === schedule.created_by) {
    return 'by you'
  }
  const member = goal.members.find(
    (entry) => entry.user === schedule.created_by,
  )
  const name = member
    ? member.display_name.trim() || member.email.trim()
    : ''
  return name ? `by ${name}` : 'by a person'
}

export function canChangeGoalSchedules(
  goal: Pick<Goal, 'members'>,
  whoami: Whoami | null | undefined,
): boolean {
  if (!whoami) return false
  if (whoami.instance_admin) return true
  if (whoami.permissions.includes('goals.manage_all')) return true
  const principal = whoami.principal
  if (principal.kind !== 'user') return false
  return goal.members.some((member) => member.user === principal.id)
}
