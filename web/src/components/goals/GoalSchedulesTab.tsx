import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useId, useState, type FormEvent } from 'react'
import {
  createGoalSchedule,
  deleteGoalSchedule,
  listGoalSchedules,
  rotateGoalScheduleWebhook,
  runGoalSchedule,
  updateGoalSchedule,
} from '../../api'
import { useWhoami } from '../../hooks/useWhoami'
import { formatDateTime, formatRelativeTime } from '../../lib/format'
import { updateGoalErrorMessage } from '../../lib/goals'
import {
  PRIVATE_ORIGIN_NOTE,
  SCHEDULE_PRESET_OPTIONS,
  SCHEDULE_WEEKDAYS,
  SCHEDULE_WHEN_OPTIONS,
  canChangeGoalSchedules,
  cronInWords,
  formatUtcDateTime,
  isPrivateOrigin,
  parseScheduleTime,
  scheduleCreatorLabel,
  scheduleDisabledReasonLabel,
  scheduleOutcomeText,
  schedulePresetCron,
  schedulePresetFromCron,
  scheduleRecurrenceLabel,
  scheduleTriggerLabel,
  scheduleWebhookCurlExample,
  scheduleWebhookUrl,
  scheduleWhenFromSchedule,
  scheduleWhenRequest,
  type SchedulePresetKind,
  type SchedulePresetState,
  type ScheduleWhen,
} from '../../lib/schedules'
import { cn } from '../../lib/utils'
import type { Goal, GoalSchedule } from '../../types'
import { ConfirmDialog, CopyButton } from '../people/peopleUi'
import { Badge } from '../ui/badge'
import { Button } from '../ui/button'
import { Input } from '../ui/input'
import { Label } from '../ui/label'
import { Textarea } from '../ui/textarea'

const SELECT_CLASS =
  'h-8 w-full min-w-0 rounded-[4px] border border-line bg-panel px-2 font-mono text-[11px] text-fg outline-none focus-visible:ring-1 focus-visible:ring-acc'

const WEBHOOK_URL_ONCE_NOTE =
  'This URL is shown once. Anyone who has it can trigger this schedule. If you lose it, generate a new one.'

interface ScheduleUrlDialogProps {
  url: string
  onDone: () => void
}

function ScheduleUrlDialog({ url, onDone }: ScheduleUrlDialogProps) {
  const idPrefix = useId()
  const curlExample = scheduleWebhookCurlExample(url)
  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-bg/80 p-4">
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby={`${idPrefix}-title`}
        className="w-full max-w-lg rounded-[6px] border border-line bg-panel p-4"
      >
        <h2
          id={`${idPrefix}-title`}
          className="text-[15px] font-semibold tracking-[-0.03em]"
        >
          Schedule URL
        </h2>
        <div className="mt-3 space-y-3">
          <div className="space-y-1.5">
            <Label htmlFor={`${idPrefix}-url`}>URL</Label>
            <div className="flex flex-wrap items-start gap-2">
              <Input
                id={`${idPrefix}-url`}
                readOnly
                value={url}
                onFocus={(event) => event.currentTarget.select()}
                className="min-w-0 flex-1 font-mono text-[11px]"
              />
              <CopyButton value={url} />
            </div>
          </div>
          <div className="space-y-1.5">
            <div className="label-mono">Example</div>
            <pre className="overflow-x-auto rounded-[4px] border border-line bg-bg px-2.5 py-2 font-mono text-[10.5px] break-all whitespace-pre-wrap text-fg">
              <code>{curlExample}</code>
            </pre>
          </div>
          <p className="text-[11px] text-warn">{WEBHOOK_URL_ONCE_NOTE}</p>
        </div>
        <div className="mt-4 flex justify-end">
          <Button type="button" size="sm" onClick={onDone}>
            Done
          </Button>
        </div>
      </div>
    </div>
  )
}

interface GoalSchedulesTabProps {
  apiKey: string | null
  goal: Goal
  pollInterval: number | false
}

interface ScheduleFormProps {
  apiKey: string | null
  goal: Goal
  schedule: GoalSchedule | null
  onDone: () => void
}

type ScheduleErrorField = 'title' | 'cron' | 'prompt' | 'form'

function scheduleErrorField(message: string): ScheduleErrorField {
  const lower = message.toLowerCase()
  if (lower.includes('title')) return 'title'
  if (
    lower.includes('cron') ||
    lower.includes('five-field') ||
    lower.includes('5 minutes') ||
    lower.includes('minutes apart')
  ) {
    return 'cron'
  }
  if (lower.includes('prompt')) return 'prompt'
  return 'form'
}

function timeInputValue(hour: number, minute: number): string {
  return `${String(hour).padStart(2, '0')}:${String(minute).padStart(2, '0')}`
}

function initialPresetState(
  schedule: GoalSchedule | null,
  offsetMinutesEast: number,
): SchedulePresetState {
  if (schedule?.cron) {
    return schedulePresetFromCron(schedule.cron, offsetMinutesEast)
  }
  return {
    preset: 'daily',
    hour: 9,
    minute: 0,
    weekday: 1,
    customCron: '0 9 * * *',
  }
}

function ScheduleForm({
  apiKey,
  goal,
  schedule,
  onDone,
}: ScheduleFormProps) {
  const queryClient = useQueryClient()
  const idPrefix = useId()
  const offsetMinutesEast = -new Date().getTimezoneOffset()
  const initial = initialPresetState(schedule, offsetMinutesEast)
  const [title, setTitle] = useState(schedule?.title ?? '')
  const [when, setWhen] = useState<ScheduleWhen>(() =>
    scheduleWhenFromSchedule(schedule),
  )
  const [preset, setPreset] = useState<SchedulePresetKind>(initial.preset)
  const [time, setTime] = useState(
    timeInputValue(initial.hour, initial.minute),
  )
  const [weekday, setWeekday] = useState(initial.weekday)
  const [customCron, setCustomCron] = useState(initial.customCron)
  const [prompt, setPrompt] = useState(schedule?.prompt ?? '')
  const [titleError, setTitleError] = useState<string | null>(null)
  const [cronError, setCronError] = useState<string | null>(null)
  const [promptError, setPromptError] = useState<string | null>(null)
  const [formError, setFormError] = useState<string | null>(null)
  const [webhookUrl, setWebhookUrl] = useState<string | null>(null)
  const privateOrigin = isPrivateOrigin(window.location.origin)
  const parsedTime = parseScheduleTime(time) ?? { hour: 9, minute: 0 }
  const presetState: SchedulePresetState = {
    preset,
    hour: parsedTime.hour,
    minute: parsedTime.minute,
    weekday,
    customCron,
  }
  const effectiveCron = schedulePresetCron(presetState, offsetMinutesEast)
  const words = cronInWords(effectiveCron)
  const saveMutation = useMutation({
    mutationFn: () => {
      const body = {
        title: title.trim(),
        ...scheduleWhenRequest(when, effectiveCron),
        prompt,
      }
      return schedule
        ? updateGoalSchedule(apiKey ?? '', goal.id, schedule.id, body)
        : createGoalSchedule(apiKey ?? '', goal.id, body)
    },
    onSuccess: (saved) => {
      setTitleError(null)
      setCronError(null)
      setPromptError(null)
      setFormError(null)
      void queryClient.invalidateQueries({
        queryKey: ['goal-schedules', apiKey, goal.id],
      })
      if (saved.webhook_path) {
        setWebhookUrl(
          scheduleWebhookUrl(window.location.origin, saved.webhook_path),
        )
        return
      }
      onDone()
    },
    onError: (cause) => {
      const message = updateGoalErrorMessage(
        cause,
        schedule
          ? 'Could not save the schedule.'
          : 'Could not create the schedule.',
      )
      setTitleError(null)
      setCronError(null)
      setPromptError(null)
      setFormError(null)
      switch (scheduleErrorField(message)) {
        case 'title':
          setTitleError(message)
          break
        case 'cron':
          setCronError(message)
          break
        case 'prompt':
          setPromptError(message)
          break
        case 'form':
          setFormError(message)
          break
      }
    },
  })

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (saveMutation.isPending) return
    setTitleError(null)
    setCronError(null)
    setPromptError(null)
    setFormError(null)
    saveMutation.mutate()
  }

  return (
    <>
      <form onSubmit={handleSubmit} className="space-y-3">
        <div className="space-y-1.5">
          <Label htmlFor={`${idPrefix}-title`}>Title</Label>
          <Input
            id={`${idPrefix}-title`}
            value={title}
            onChange={(event) => {
              setTitle(event.target.value)
              setTitleError(null)
              setFormError(null)
            }}
            autoComplete="off"
          />
          {titleError ? (
            <p className="text-[11px] text-bad" role="alert">
              {titleError}
            </p>
          ) : null}
        </div>

        <div className="space-y-1.5">
          <Label htmlFor={`${idPrefix}-when`}>When</Label>
          <select
            id={`${idPrefix}-when`}
            value={when}
            onChange={(event) => {
              setWhen(event.target.value as ScheduleWhen)
              setCronError(null)
              setFormError(null)
            }}
            className={SELECT_CLASS}
          >
            {SCHEDULE_WHEN_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
          {privateOrigin ? (
            <p className="text-[11px] text-mut">{PRIVATE_ORIGIN_NOTE}</p>
          ) : null}
        </div>

        {when !== 'webhook' ? (
          <div className="space-y-1.5">
            <Label htmlFor={`${idPrefix}-preset`}>Schedule</Label>
            <select
              id={`${idPrefix}-preset`}
              value={preset}
              onChange={(event) => {
                setPreset(event.target.value as SchedulePresetKind)
                setCronError(null)
                setFormError(null)
              }}
              className={SELECT_CLASS}
            >
              {SCHEDULE_PRESET_OPTIONS.map((option) => (
                <option key={option.value} value={option.value}>
                  {option.label}
                </option>
              ))}
            </select>
            {preset !== 'hourly' ? (
              <div className="flex flex-wrap items-end gap-2 pt-0.5">
                {preset === 'weekly' ? (
                  <div className="min-w-[140px] flex-1 space-y-1.5">
                    <Label htmlFor={`${idPrefix}-weekday`}>Day</Label>
                    <select
                      id={`${idPrefix}-weekday`}
                      value={weekday}
                      onChange={(event) => {
                        setWeekday(Number(event.target.value))
                        setCronError(null)
                        setFormError(null)
                      }}
                      className={SELECT_CLASS}
                    >
                      {SCHEDULE_WEEKDAYS.map((label, index) => (
                        <option key={label} value={index}>
                          {label}
                        </option>
                      ))}
                    </select>
                  </div>
                ) : null}
                {preset !== 'custom' ? (
                  <div className="min-w-[120px] flex-1 space-y-1.5">
                    <Label htmlFor={`${idPrefix}-time`}>Time (local)</Label>
                    <Input
                      id={`${idPrefix}-time`}
                      type="time"
                      value={time}
                      onChange={(event) => {
                        setTime(event.target.value)
                        setCronError(null)
                        setFormError(null)
                      }}
                    />
                  </div>
                ) : null}
              </div>
            ) : null}
            {preset === 'custom' ? (
              <div className="space-y-1.5">
                <Label htmlFor={`${idPrefix}-cron`}>Cron expression</Label>
                <Input
                  id={`${idPrefix}-cron`}
                  value={customCron}
                  onChange={(event) => {
                    setCustomCron(event.target.value)
                    setCronError(null)
                    setFormError(null)
                  }}
                  placeholder="0 9 * * 1-5"
                  autoComplete="off"
                  className="font-mono text-[11px]"
                />
              </div>
            ) : null}
            {cronError ? (
              <p className="text-[11px] text-bad" role="alert">
                {cronError}
              </p>
            ) : null}
            <div className="space-y-0.5 text-[11px] text-mut">
              <p className="text-fg" role="status">
                {words ?? effectiveCron}
              </p>
              {words ? (
                <p className="font-mono text-[10px]">{effectiveCron}</p>
              ) : null}
              <p>Times are evaluated in UTC with no daylight saving time.</p>
              <p>At least 5 minutes apart · up to 10 schedules per goal.</p>
            </div>
          </div>
        ) : null}

        <div className="space-y-1.5">
          <Label htmlFor={`${idPrefix}-prompt`}>Prompt</Label>
          <Textarea
            id={`${idPrefix}-prompt`}
            rows={3}
            value={prompt}
            onChange={(event) => {
              setPrompt(event.target.value)
              setPromptError(null)
              setFormError(null)
            }}
            placeholder="What should the orchestrator do when this runs?"
          />
          {promptError ? (
            <p className="text-[11px] text-bad" role="alert">
              {promptError}
            </p>
          ) : null}
        </div>

        {formError ? (
          <p className="text-[11px] text-bad" role="alert">
            {formError}
          </p>
        ) : null}

        <div className="flex flex-wrap gap-2">
          <Button type="submit" size="sm" disabled={saveMutation.isPending}>
            {saveMutation.isPending
              ? schedule
                ? 'Saving...'
                : 'Creating...'
              : schedule
                ? 'Save schedule'
                : 'Create schedule'}
          </Button>
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={saveMutation.isPending}
            onClick={onDone}
          >
            Cancel
          </Button>
        </div>
      </form>
      {webhookUrl ? (
        <ScheduleUrlDialog
          url={webhookUrl}
          onDone={() => {
            saveMutation.reset()
            setWebhookUrl(null)
            onDone()
          }}
        />
      ) : null}
    </>
  )
}

export function GoalSchedulesTab({
  apiKey,
  goal,
  pollInterval,
}: GoalSchedulesTabProps) {
  const queryClient = useQueryClient()
  const whoami = useWhoami().data
  const canWrite = canChangeGoalSchedules(goal, whoami)
  const [creating, setCreating] = useState(false)
  const [expandedId, setExpandedId] = useState<string | null>(null)
  const [editingId, setEditingId] = useState<string | null>(null)
  const [deleteTarget, setDeleteTarget] = useState<GoalSchedule | null>(null)
  const [deleteError, setDeleteError] = useState<string | null>(null)
  const [rotateTarget, setRotateTarget] = useState<GoalSchedule | null>(null)
  const [rotateError, setRotateError] = useState<string | null>(null)
  const [webhookUrl, setWebhookUrl] = useState<string | null>(null)
  const [actionError, setActionError] = useState<{
    id: string
    message: string
  } | null>(null)
  const schedulesQuery = useQuery({
    queryKey: ['goal-schedules', apiKey, goal.id],
    queryFn: () => listGoalSchedules(apiKey ?? '', goal.id),
    enabled: apiKey !== null && goal.id !== '',
    refetchInterval: pollInterval,
  })
  const toggleMutation = useMutation({
    mutationFn: (input: { schedule: GoalSchedule; enabled: boolean }) =>
      updateGoalSchedule(apiKey ?? '', goal.id, input.schedule.id, {
        enabled: input.enabled,
      }),
    onMutate: () => {
      setActionError(null)
    },
    onSuccess: (saved) => {
      queryClient.setQueryData<GoalSchedule[]>(
        ['goal-schedules', apiKey, goal.id],
        (current) =>
          current?.map((entry) => (entry.id === saved.id ? saved : entry)),
      )
      void queryClient.invalidateQueries({
        queryKey: ['goal-schedules', apiKey, goal.id],
      })
    },
    onError: (cause, input) => {
      setActionError({
        id: input.schedule.id,
        message: updateGoalErrorMessage(
          cause,
          'Could not update the schedule.',
        ),
      })
    },
  })
  const runMutation = useMutation({
    mutationFn: (schedule: GoalSchedule) =>
      runGoalSchedule(apiKey ?? '', goal.id, schedule.id),
    onMutate: () => {
      setActionError(null)
    },
    onSuccess: (run, schedule) => {
      queryClient.setQueryData<GoalSchedule[]>(
        ['goal-schedules', apiKey, goal.id],
        (current) =>
          current?.map((entry) =>
            entry.id === schedule.id
              ? {
                  ...entry,
                  runs: [
                    run,
                    ...entry.runs.filter((item) => item.id !== run.id),
                  ].slice(0, 10),
                }
              : entry,
          ),
      )
      void queryClient.invalidateQueries({
        queryKey: ['goal-schedules', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-thread', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal-agents', apiKey, goal.id],
      })
      void queryClient.invalidateQueries({
        queryKey: ['goal', apiKey, goal.id],
      })
    },
    onError: (cause, schedule) => {
      setActionError({
        id: schedule.id,
        message: updateGoalErrorMessage(cause, 'Could not run the schedule.'),
      })
    },
  })
  const deleteMutation = useMutation({
    mutationFn: (schedule: GoalSchedule) =>
      deleteGoalSchedule(apiKey ?? '', goal.id, schedule.id),
    onSuccess: (_, schedule) => {
      setDeleteError(null)
      setDeleteTarget(null)
      setExpandedId((current) => (current === schedule.id ? null : current))
      setEditingId((current) => (current === schedule.id ? null : current))
      queryClient.setQueryData<GoalSchedule[]>(
        ['goal-schedules', apiKey, goal.id],
        (current) => current?.filter((entry) => entry.id !== schedule.id),
      )
      void queryClient.invalidateQueries({
        queryKey: ['goal-schedules', apiKey, goal.id],
      })
    },
    onError: (cause) => {
      setDeleteError(
        updateGoalErrorMessage(cause, 'Could not delete the schedule.'),
      )
    },
  })

  const rotateMutation = useMutation({
    mutationFn: (schedule: GoalSchedule) =>
      rotateGoalScheduleWebhook(apiKey ?? '', goal.id, schedule.id),
    onMutate: () => {
      setRotateError(null)
    },
    onSuccess: (saved) => {
      setRotateError(null)
      setRotateTarget(null)
      void queryClient.invalidateQueries({
        queryKey: ['goal-schedules', apiKey, goal.id],
      })
      if (saved.webhook_path) {
        setWebhookUrl(
          scheduleWebhookUrl(window.location.origin, saved.webhook_path),
        )
      }
    },
    onError: (cause) => {
      setRotateError(
        updateGoalErrorMessage(cause, 'Could not generate a new URL.'),
      )
    },
  })

  const schedules = schedulesQuery.data ?? []
  const runningId = runMutation.isPending
    ? (runMutation.variables?.id ?? null)
    : null
  const togglingId = toggleMutation.isPending
    ? (toggleMutation.variables?.schedule.id ?? null)
    : null

  function openCreate() {
    setActionError(null)
    setEditingId(null)
    setExpandedId(null)
    setCreating(true)
  }

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex flex-none items-center justify-between gap-2 border-b border-line px-3 py-2">
        <span className="label-mono">Schedules</span>
        {canWrite && schedules.length > 0 && !creating ? (
          <Button
            type="button"
            size="sm"
            variant="outline"
            className="h-6 px-2 text-[10.5px]"
            onClick={openCreate}
          >
            New schedule
          </Button>
        ) : null}
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-3">
        {schedulesQuery.isPending ? (
          <p className="text-[12px] text-mut">Loading schedules...</p>
        ) : null}
        {schedulesQuery.error ? (
          <p className="text-[12px] text-bad" role="alert">
            {updateGoalErrorMessage(
              schedulesQuery.error,
              'Failed to load schedules.',
            )}
          </p>
        ) : null}

        {creating ? (
          <div className="mb-3 rounded-[5px] border border-line bg-panel">
            <div className="border-b border-line px-3 py-2 text-[12.5px] font-medium">
              New schedule
            </div>
            <div className="px-3 py-3">
              <ScheduleForm
                apiKey={apiKey}
                goal={goal}
                schedule={null}
                onDone={() => setCreating(false)}
              />
            </div>
          </div>
        ) : null}

        {!schedulesQuery.isPending &&
        !schedulesQuery.error &&
        schedules.length === 0 &&
        !creating ? (
          <div className="space-y-2 text-[12px] text-mut">
            <p>
              A schedule wakes this goal's orchestrator with a saved prompt at
              the times you choose.
            </p>
            <p>You can also ask the orchestrator in the chat.</p>
            {canWrite ? (
              <div className="pt-1">
                <Button type="button" size="sm" onClick={openCreate}>
                  New schedule
                </Button>
              </div>
            ) : null}
          </div>
        ) : null}

        <ul className="space-y-2">
          {schedules.map((schedule) => {
            const expanded = expandedId === schedule.id
            const editing = editingId === schedule.id
            const lastRun = schedule.runs[0]
            const disabledLabel = schedule.disabled_reason
              ? scheduleDisabledReasonLabel(schedule.disabled_reason)
              : !schedule.enabled
                ? scheduleDisabledReasonLabel('user')
                : null
            const rowError =
              actionError?.id === schedule.id ? actionError.message : null
            const toggling = togglingId === schedule.id
            const running = runningId === schedule.id
            return (
              <li
                key={schedule.id}
                data-schedule-id={schedule.id}
                className="rounded-[5px] border border-line bg-panel"
              >
                <div className="flex flex-wrap items-start gap-x-2 gap-y-1.5 px-3 py-2">
                  <div className="min-w-0 flex-1 basis-56">
                    <button
                      type="button"
                      aria-expanded={expanded}
                      onClick={() =>
                        setExpandedId(expanded ? null : schedule.id)
                      }
                      className="block w-full text-left text-[12.5px] font-medium break-words outline-none hover:text-acc focus-visible:ring-1 focus-visible:ring-acc"
                    >
                      {schedule.title}
                    </button>
                    <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-1 font-mono text-[10px] text-mut">
                      <span>{scheduleRecurrenceLabel(schedule.cron)}</span>
                      {schedule.webhook_enabled ? (
                        <Badge variant="outline">URL</Badge>
                      ) : null}
                      {disabledLabel ? (
                        <span className="text-warn">{disabledLabel}</span>
                      ) : schedule.cron === null ? (
                        <span>When its URL is called</span>
                      ) : schedule.next_run_at ? (
                        <span title={formatUtcDateTime(schedule.next_run_at)}>
                          Next run {formatDateTime(schedule.next_run_at)}
                        </span>
                      ) : (
                        <span>No upcoming run</span>
                      )}
                      {lastRun ? (
                        <span>
                          Last run:{' '}
                          {`${scheduleOutcomeText(lastRun)} · ${formatRelativeTime(lastRun.fired_at)}`}
                        </span>
                      ) : (
                        <span>Never run</span>
                      )}
                      <span>
                        {scheduleCreatorLabel(schedule, goal, whoami)}
                      </span>
                    </div>
                    {rowError ? (
                      <p className="mt-1.5 text-[11px] text-bad" role="alert">
                        {rowError}
                      </p>
                    ) : null}
                  </div>

                  {canWrite ? (
                    <div className="flex shrink-0 flex-wrap items-center gap-1">
                      <button
                        type="button"
                        role="switch"
                        aria-checked={schedule.enabled}
                        aria-label={`Enable ${schedule.title}`}
                        disabled={toggling}
                        onClick={() =>
                          toggleMutation.mutate({
                            schedule,
                            enabled: !schedule.enabled,
                          })
                        }
                        className={cn(
                          'inline-flex h-5 w-9 shrink-0 items-center rounded-full border p-0.5 transition-colors outline-none focus-visible:ring-1 focus-visible:ring-acc disabled:cursor-not-allowed disabled:opacity-50',
                          schedule.enabled
                            ? 'border-acc bg-acc'
                            : 'border-line bg-panel2',
                        )}
                      >
                        <span
                          aria-hidden="true"
                          className={cn(
                            'size-3.5 rounded-full bg-panel transition-transform',
                            schedule.enabled
                              ? 'translate-x-4'
                              : 'translate-x-0',
                          )}
                        />
                      </button>
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="h-6 px-2 text-[10.5px]"
                        disabled={running}
                        onClick={() => runMutation.mutate(schedule)}
                      >
                        {running ? 'Running...' : 'Run now'}
                      </Button>
                      {schedule.webhook_enabled ? (
                        <Button
                          type="button"
                          size="sm"
                          variant="outline"
                          className="h-6 px-2 text-[10.5px]"
                          onClick={() => {
                            setRotateError(null)
                            setRotateTarget(schedule)
                          }}
                        >
                          New URL
                        </Button>
                      ) : null}
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="h-6 px-2 text-[10.5px]"
                        aria-expanded={editing}
                        onClick={() => {
                          setActionError(null)
                          setEditingId(editing ? null : schedule.id)
                          if (!editing) setExpandedId(null)
                        }}
                      >
                        {editing ? 'Close' : 'Edit'}
                      </Button>
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        className="h-6 px-1 text-[10px] text-mut hover:text-bad"
                        onClick={() => {
                          setDeleteError(null)
                          setDeleteTarget(schedule)
                        }}
                      >
                        Delete
                      </Button>
                    </div>
                  ) : null}
                </div>

                {editing ? (
                  <div className="border-t border-line bg-bg px-3 py-3">
                    <ScheduleForm
                      key={schedule.id}
                      apiKey={apiKey}
                      goal={goal}
                      schedule={schedule}
                      onDone={() => setEditingId(null)}
                    />
                  </div>
                ) : null}

                {expanded && !editing ? (
                  <div className="space-y-3 border-t border-line bg-bg px-3 py-2">
                    <div className="space-y-1">
                      <div className="label-mono">Prompt</div>
                      <p className="text-[12px] break-words whitespace-pre-wrap text-fg">
                        {schedule.prompt}
                      </p>
                    </div>
                    <div className="space-y-1">
                      <div className="label-mono">Runs</div>
                      {schedule.runs.length === 0 ? (
                        <p className="text-[11px] text-mut">No runs yet.</p>
                      ) : (
                        <ul className="space-y-1">
                          {schedule.runs.map((run) => (
                            <li
                              key={run.id}
                              className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5 font-mono text-[10px] text-mut"
                            >
                              <span title={formatUtcDateTime(run.fired_at)}>
                                {formatDateTime(run.fired_at)}
                              </span>
                              <span>{scheduleTriggerLabel(run.trigger)}</span>
                              <span
                                className={
                                  run.outcome === 'failed'
                                    ? 'text-bad'
                                    : undefined
                                }
                              >
                                {scheduleOutcomeText(run)}
                              </span>
                            </li>
                          ))}
                        </ul>
                      )}
                    </div>
                  </div>
                ) : null}
              </li>
            )
          })}
        </ul>
      </div>

      {deleteTarget ? (
        <ConfirmDialog
          title="Delete schedule?"
          description={
            <p>
              Delete{' '}
              <span className="font-medium text-fg">
                {deleteTarget.title}
              </span>
              ? It will no longer wake the orchestrator.
            </p>
          }
          confirmLabel="Delete"
          pendingLabel="Deleting..."
          pending={deleteMutation.isPending}
          error={deleteError}
          onCancel={() => {
            setDeleteTarget(null)
            setDeleteError(null)
          }}
          onConfirm={() => deleteMutation.mutate(deleteTarget)}
        />
      ) : null}

      {rotateTarget ? (
        <ConfirmDialog
          title="Generate a new URL?"
          description={
            <p>
              The current URL stops working. A new URL is shown once after you
              confirm.
            </p>
          }
          confirmLabel="New URL"
          pendingLabel="Generating..."
          pending={rotateMutation.isPending}
          error={rotateError}
          onCancel={() => {
            setRotateTarget(null)
            setRotateError(null)
          }}
          onConfirm={() => rotateMutation.mutate(rotateTarget)}
        />
      ) : null}

      {webhookUrl ? (
        <ScheduleUrlDialog
          url={webhookUrl}
          onDone={() => {
            rotateMutation.reset()
            setWebhookUrl(null)
          }}
        />
      ) : null}
    </div>
  )
}
