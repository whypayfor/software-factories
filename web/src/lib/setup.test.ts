import { describe, expect, it } from 'vitest'
import { setupChecklistState } from './setup'

describe('setupChecklistState', () => {
  it('hides the checklist and enables the composer when both are ready', () => {
    const state = setupChecklistState({
      provider_configured: true,
      node_online: true,
      can_manage: true,
    })
    expect(state).toEqual({
      showChecklist: false,
      providerDone: true,
      nodeDone: true,
      doneCount: 2,
      missingProvider: false,
      missingNode: false,
      composerDisabled: false,
      disabledMessage: null,
    })
  })

  it('shows a checklist for a manager when only the provider is missing', () => {
    const state = setupChecklistState({
      provider_configured: false,
      node_online: true,
      can_manage: true,
    })
    expect(state.showChecklist).toBe(true)
    expect(state.providerDone).toBe(false)
    expect(state.nodeDone).toBe(true)
    expect(state.doneCount).toBe(1)
    expect(state.missingProvider).toBe(true)
    expect(state.missingNode).toBe(false)
    expect(state.composerDisabled).toBe(false)
    expect(state.disabledMessage).toBeNull()
  })

  it('shows a checklist for a manager when only the node is missing', () => {
    const state = setupChecklistState({
      provider_configured: true,
      node_online: false,
      can_manage: true,
    })
    expect(state.showChecklist).toBe(true)
    expect(state.doneCount).toBe(1)
    expect(state.missingProvider).toBe(false)
    expect(state.missingNode).toBe(true)
    expect(state.composerDisabled).toBe(false)
  })

  it('shows a checklist with no ticks when both are missing for a manager', () => {
    const state = setupChecklistState({
      provider_configured: false,
      node_online: false,
      can_manage: true,
    })
    expect(state.showChecklist).toBe(true)
    expect(state.doneCount).toBe(0)
    expect(state.missingProvider).toBe(true)
    expect(state.missingNode).toBe(true)
    expect(state.composerDisabled).toBe(false)
  })

  it('disables the composer for a non-manager when both are missing', () => {
    const state = setupChecklistState({
      provider_configured: false,
      node_online: false,
      can_manage: false,
    })
    expect(state.showChecklist).toBe(false)
    expect(state.composerDisabled).toBe(true)
    expect(state.disabledMessage).toBe(
      'A model provider and a node are missing. Ask your admin to finish setup.',
    )
  })

  it('disables the composer for a non-manager when only the provider is missing', () => {
    const state = setupChecklistState({
      provider_configured: false,
      node_online: true,
      can_manage: false,
    })
    expect(state.showChecklist).toBe(false)
    expect(state.composerDisabled).toBe(true)
    expect(state.disabledMessage).toBe(
      'No model provider is connected. Ask your admin to finish setup.',
    )
  })

  it('disables the composer for a non-manager when only the node is missing', () => {
    const state = setupChecklistState({
      provider_configured: true,
      node_online: false,
      can_manage: false,
    })
    expect(state.showChecklist).toBe(false)
    expect(state.composerDisabled).toBe(true)
    expect(state.disabledMessage).toBe(
      'No node is attached. Ask your admin to finish setup.',
    )
  })

  it('enables the composer for a non-manager when both are ready', () => {
    const state = setupChecklistState({
      provider_configured: true,
      node_online: true,
      can_manage: false,
    })
    expect(state.showChecklist).toBe(false)
    expect(state.composerDisabled).toBe(false)
    expect(state.disabledMessage).toBeNull()
  })

  it('does not block before setup has loaded', () => {
    const state = setupChecklistState(undefined)
    expect(state.showChecklist).toBe(false)
    expect(state.composerDisabled).toBe(false)
  })
})
