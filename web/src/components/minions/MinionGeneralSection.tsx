import { useMutation, useQuery } from '@tanstack/react-query'
import { useMemo, useState, type FormEvent } from 'react'
import { listModels, updateMinion } from '../../api'
import {
  MAX_MINION_INSTRUCTIONS_CHARS,
  validateMinionGeneralForm,
  type MinionGeneralFormErrors,
} from '../../lib/minions'
import { modelOptionsFromModels } from '../../lib/model'
import type { MinionRecord } from '../../types'
import { ModelPicker } from '../ModelPicker'
import { Button } from '../ui/button'
import { Card, CardContent } from '../ui/card'
import { Input } from '../ui/input'
import { Label } from '../ui/label'
import { Textarea } from '../ui/textarea'
import { errorMessage, useMinionCache } from './minionQueries'

export function MinionGeneralSection({ minion }: { minion: MinionRecord }) {
  const cache = useMinionCache(minion.id)
  const [name, setName] = useState(minion.name)
  const [description, setDescription] = useState(minion.description)
  const [defaultModel, setDefaultModel] = useState(minion.default_model ?? '')
  const [instructions, setInstructions] = useState(minion.instructions)
  const [fieldErrors, setFieldErrors] = useState<MinionGeneralFormErrors>({})
  const [formError, setFormError] = useState<string | null>(null)
  const [saved, setSaved] = useState(false)
  const canEdit = minion.can_edit
  const canRename = canEdit && !minion.is_default

  const modelsQuery = useQuery({
    queryKey: ['models', cache.apiKey],
    queryFn: () => listModels(cache.apiKey ?? ''),
    enabled: cache.apiKey !== null && canEdit,
  })
  const modelOptions = useMemo(
    () => modelOptionsFromModels(modelsQuery.data ?? []),
    [modelsQuery.data],
  )

  const saveMutation = useMutation({
    mutationFn: (body: Parameters<typeof updateMinion>[2]) =>
      updateMinion(cache.apiKey ?? '', minion.id, body),
    onSuccess: (savedRecord) => {
      cache.storeSaved(savedRecord)
      setName(savedRecord.name)
      setDescription(savedRecord.description)
      setDefaultModel(savedRecord.default_model ?? '')
      setInstructions(savedRecord.instructions)
      setFieldErrors({})
      setFormError(null)
      setSaved(true)
    },
    onError: (cause) => {
      setFormError(errorMessage(cause, 'Could not save the minion.'))
    },
  })

  const instructionChars = [...instructions].length

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (!canEdit) return
    const errors = validateMinionGeneralForm({
      name,
      description,
      defaultModel,
      instructions,
    })
    if (Object.keys(errors).length > 0) {
      setFieldErrors(errors)
      return
    }
    setFieldErrors({})
    setFormError(null)
    setSaved(false)
    const trimmedModel = defaultModel.trim()
    saveMutation.mutate({
      ...(minion.is_default ? {} : { name: name.trim() }),
      description,
      default_model: trimmedModel === '' ? null : trimmedModel,
      instructions,
    })
  }

  return (
    <Card>
      <CardContent className="space-y-4 p-4">
        <div>
          <h2 className="text-[14px] font-medium tracking-[-0.03em]">General</h2>
          <p className="mt-0.5 text-[11px] text-mut">
            Name, description, default model and standing instructions.
          </p>
        </div>
        <form onSubmit={handleSubmit} className="space-y-4">
          <div className="grid gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="minion-name">Name</Label>
              <Input
                id="minion-name"
                value={name}
                disabled={!canRename}
                onChange={(event) => {
                  setName(event.target.value)
                  setSaved(false)
                }}
                autoComplete="off"
              />
              {minion.is_default ? (
                <p className="text-[10.5px] text-mut">
                  The Default minion cannot be renamed.
                </p>
              ) : null}
              {fieldErrors.name ? (
                <p className="text-[11px] text-bad" role="alert">
                  {fieldErrors.name}
                </p>
              ) : null}
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="minion-description">Description</Label>
              <Input
                id="minion-description"
                value={description}
                disabled={!canEdit}
                onChange={(event) => {
                  setDescription(event.target.value)
                  setSaved(false)
                }}
                placeholder="What this minion is for"
                autoComplete="off"
              />
            </div>
          </div>

          <div className="space-y-1.5">
            <Label>Default model</Label>
            <div>
              <ModelPicker
                models={modelOptions}
                model={defaultModel}
                onChange={(value) => {
                  setDefaultModel(value)
                  setSaved(false)
                }}
                pending={modelsQuery.isPending && canEdit}
                disabled={!canEdit}
                allowNone
                ariaLabel="Default model"
                placement="down"
              />
            </div>
            <p className="text-[10.5px] text-mut">
              Used for chats started as this minion unless the caller may edit
              the minion and picks another model.
            </p>
            {fieldErrors.default_model ? (
              <p className="text-[11px] text-bad" role="alert">
                {fieldErrors.default_model}
              </p>
            ) : null}
          </div>

          <div className="space-y-1.5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <Label htmlFor="minion-instructions">Standing instructions</Label>
              <span
                className={
                  instructionChars > MAX_MINION_INSTRUCTIONS_CHARS
                    ? 'font-mono text-[10px] text-bad'
                    : 'font-mono text-[10px] text-mut'
                }
              >
                {instructionChars} / {MAX_MINION_INSTRUCTIONS_CHARS}
              </span>
            </div>
            <Textarea
              id="minion-instructions"
              rows={8}
              value={instructions}
              disabled={!canEdit}
              onChange={(event) => {
                setInstructions(event.target.value)
                setSaved(false)
              }}
              placeholder="Instructions the agent receives at the start of every run as this minion."
            />
            <p className="text-[10.5px] text-mut">
              Standing instructions are given to the agent at the start of
              every chat run as this minion and are never shown in the
              transcript.
            </p>
            {fieldErrors.instructions ? (
              <p className="text-[11px] text-bad" role="alert">
                {fieldErrors.instructions}
              </p>
            ) : null}
          </div>

          {formError ? (
            <p className="text-[11px] text-bad" role="alert">
              {formError}
            </p>
          ) : null}

          {canEdit ? (
            <div className="flex flex-wrap items-center gap-2">
              <Button type="submit" size="sm" disabled={saveMutation.isPending}>
                {saveMutation.isPending ? 'Saving...' : 'Save general'}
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
