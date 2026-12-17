import { useMutation } from '@tanstack/react-query'
import { useState, type FormEvent } from 'react'
import { updateMinion } from '../../api'
import {
  DEFAULT_DISK_GIB,
  DEFAULT_IMAGE,
  DEFAULT_MEMORY_MIB,
  DEFAULT_VCPUS,
  computerErrorField,
} from '../../lib/computers'
import {
  buildMinionComputer,
  minionComputerFormValues,
  validateMinionComputerForm,
  type MinionComputerField,
  type MinionComputerFormErrors,
  type MinionComputerFormValues,
} from '../../lib/minions'
import type { MinionRecord } from '../../types'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Input } from '../ui/input'
import { Label } from '../ui/label'
import { SegmentedControl } from '../ui/segmented'
import { Textarea } from '../ui/textarea'
import { errorMessage, useMinionCache } from './minionQueries'

const FIELDS: readonly MinionComputerField[] = [
  'image',
  'vcpus',
  'memory_mib',
  'disk_gib',
  'allow_hosts',
  'deny_hosts',
]

function isComputerField(value: string): value is MinionComputerField {
  return (FIELDS as readonly string[]).includes(value)
}

export function MinionComputersSection({ minion }: { minion: MinionRecord }) {
  const cache = useMinionCache(minion.id)
  const [form, setForm] = useState<MinionComputerFormValues>(() =>
    minionComputerFormValues(minion.computer),
  )
  const [fieldErrors, setFieldErrors] = useState<MinionComputerFormErrors>({})
  const [formError, setFormError] = useState<string | null>(null)
  const [saved, setSaved] = useState(false)
  const canEdit = minion.can_edit

  const saveMutation = useMutation({
    mutationFn: (computer: ReturnType<typeof buildMinionComputer>) =>
      updateMinion(cache.apiKey ?? '', minion.id, { computer }),
    onSuccess: (savedRecord) => {
      cache.storeSaved(savedRecord)
      setForm(minionComputerFormValues(savedRecord.computer))
      setFieldErrors({})
      setFormError(null)
      setSaved(true)
    },
    onError: (cause) => {
      const message = errorMessage(
        cause,
        'Could not save the computer defaults.',
      )
      const field = computerErrorField(message)
      if (isComputerField(field)) {
        setFieldErrors({ [field]: message })
        setFormError(null)
      } else {
        setFormError(message)
      }
    },
  })

  function updateForm(patch: Partial<MinionComputerFormValues>) {
    setForm((current) => ({ ...current, ...patch }))
    setFieldErrors({})
    setSaved(false)
  }

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (!canEdit) return
    const errors = validateMinionComputerForm(form)
    if (Object.keys(errors).length > 0) {
      setFieldErrors(errors)
      return
    }
    setFieldErrors({})
    setFormError(null)
    setSaved(false)
    saveMutation.mutate(buildMinionComputer(form))
  }

  return (
    <Card>
      <CardContent className="space-y-4 p-4">
        <div>
          <h2 className="text-[14px] font-medium tracking-[-0.03em]">
            Computers
          </h2>
          <p className="mt-0.5 text-[11px] text-mut">
            Optional defaults for computers started as this minion. Blank
            fields use the service defaults.
          </p>
        </div>
        <form onSubmit={handleSubmit} className="space-y-4">
          <div className="space-y-1.5">
            <Label htmlFor="minion-computer-image">Image</Label>
            <Input
              id="minion-computer-image"
              value={form.image}
              disabled={!canEdit}
              onChange={(event) => updateForm({ image: event.target.value })}
              placeholder={DEFAULT_IMAGE}
              spellCheck={false}
            />
            {fieldErrors.image ? (
              <p className="text-[11px] text-bad" role="alert">
                {fieldErrors.image}
              </p>
            ) : null}
          </div>

          <div className="grid gap-4 sm:grid-cols-3">
            <div className="space-y-1.5">
              <Label htmlFor="minion-vcpus">vCPUs</Label>
              <Input
                id="minion-vcpus"
                inputMode="numeric"
                value={form.vcpus}
                disabled={!canEdit}
                onChange={(event) => updateForm({ vcpus: event.target.value })}
                placeholder={String(DEFAULT_VCPUS)}
              />
              {fieldErrors.vcpus ? (
                <p className="text-[11px] text-bad" role="alert">
                  {fieldErrors.vcpus}
                </p>
              ) : null}
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="minion-memory">Memory (MiB)</Label>
              <Input
                id="minion-memory"
                inputMode="numeric"
                value={form.memoryMib}
                disabled={!canEdit}
                onChange={(event) =>
                  updateForm({ memoryMib: event.target.value })
                }
                placeholder={String(DEFAULT_MEMORY_MIB)}
              />
              {fieldErrors.memory_mib ? (
                <p className="text-[11px] text-bad" role="alert">
                  {fieldErrors.memory_mib}
                </p>
              ) : null}
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="minion-disk">Disk (GiB)</Label>
              <Input
                id="minion-disk"
                inputMode="numeric"
                value={form.diskGib}
                disabled={!canEdit}
                onChange={(event) =>
                  updateForm({ diskGib: event.target.value })
                }
                placeholder={String(DEFAULT_DISK_GIB)}
              />
              {fieldErrors.disk_gib ? (
                <p className="text-[11px] text-bad" role="alert">
                  {fieldErrors.disk_gib}
                </p>
              ) : null}
            </div>
          </div>

          <div className="space-y-2">
            <div className="label-mono">Egress defaults</div>
            <SegmentedControl
              ariaLabel="Egress defaults"
              value={form.egressDefault}
              onChange={(value) => updateForm({ egressDefault: value })}
              options={[
                { value: '', label: 'Default' },
                { value: 'deny', label: 'Deny all' },
                { value: 'allow', label: 'Allow all' },
              ]}
            />
            {form.egressDefault === '' ? (
              <p className="text-[11px] text-mut">
                Computers inherit the service network policy.
              </p>
            ) : (
              <div className="grid gap-3 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label htmlFor="minion-allow-hosts">Allow hosts</Label>
                  <Textarea
                    id="minion-allow-hosts"
                    rows={2}
                    value={form.allowHosts}
                    disabled={!canEdit}
                    onChange={(event) =>
                      updateForm({ allowHosts: event.target.value })
                    }
                    placeholder="example.com, *.github.com"
                    spellCheck={false}
                  />
                  {fieldErrors.allow_hosts ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {fieldErrors.allow_hosts}
                    </p>
                  ) : null}
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="minion-deny-hosts">Deny hosts</Label>
                  <Textarea
                    id="minion-deny-hosts"
                    rows={2}
                    value={form.denyHosts}
                    disabled={!canEdit}
                    onChange={(event) =>
                      updateForm({ denyHosts: event.target.value })
                    }
                    placeholder="telemetry.example"
                    spellCheck={false}
                  />
                  {fieldErrors.deny_hosts ? (
                    <p className="text-[11px] text-bad" role="alert">
                      {fieldErrors.deny_hosts}
                    </p>
                  ) : null}
                </div>
              </div>
            )}
          </div>

          {formError ? (
            <p className="text-[11px] text-bad" role="alert">
              {formError}
            </p>
          ) : null}

          {canEdit ? (
            <div className="flex flex-wrap items-center gap-2">
              <Button type="submit" size="sm" disabled={saveMutation.isPending}>
                {saveMutation.isPending ? 'Saving...' : 'Save computers'}
              </Button>
              {saved ? (
                <span className="text-[11px] text-ok" role="status">
                  Saved.
                </span>
              ) : null}
            </div>
          ) : null}
        </form>
      </CardContent>
    </Card>
  )
}
