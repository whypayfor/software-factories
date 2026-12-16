import { describe, expect, it } from 'vitest'
import { followReducer, initialFollowState } from './follow'

describe('transcript follow logic', () => {
  it('scrolls for new content while following', () => {
    const result = followReducer(initialFollowState(), { type: 'content' })
    expect(result.scroll).toBe(true)
    expect(result.state.following).toBe(true)
  })

  it('defers scrolling while the pointer is pressed and applies it after release', () => {
    const pressed = followReducer(initialFollowState(), {
      type: 'pointer-down',
    })
    expect(pressed.scroll).toBe(false)
    expect(pressed.state.pointerDown).toBe(true)

    const pending = followReducer(pressed.state, { type: 'content' })
    expect(pending.scroll).toBe(false)
    expect(pending.state.pendingScroll).toBe(true)

    const released = followReducer(pending.state, { type: 'pointer-up' })
    expect(released.scroll).toBe(true)
    expect(released.state.pointerDown).toBe(false)
    expect(released.state.pendingScroll).toBe(false)

    const idle = followReducer(released.state, { type: 'content' })
    expect(idle.scroll).toBe(true)
  })

  it('applies the pending scroll after the pointer is cancelled', () => {
    const pressed = followReducer(initialFollowState(), {
      type: 'pointer-down',
    })
    const pending = followReducer(pressed.state, { type: 'content' })
    const cancelled = followReducer(pending.state, {
      type: 'pointer-cancel',
    })
    expect(cancelled.scroll).toBe(true)
    expect(cancelled.state.pointerDown).toBe(false)
    expect(cancelled.state.pendingScroll).toBe(false)
  })

  it('never scrolls for an expansion the user triggered', () => {
    const expanded = followReducer(initialFollowState(), {
      type: 'expansion',
    })
    expect(expanded.scroll).toBe(false)
    expect(expanded.state.following).toBe(true)

    const pressed = followReducer(expanded.state, { type: 'pointer-down' })
    const pending = followReducer(pressed.state, { type: 'content' })
    const afterExpansion = followReducer(pending.state, {
      type: 'expansion',
    })
    expect(afterExpansion.scroll).toBe(false)
    expect(afterExpansion.state.pendingScroll).toBe(false)
  })

  it('stops following when scrolled away and resumes on jump', () => {
    const away = followReducer(initialFollowState(), {
      type: 'scroll',
      nearBottom: false,
    })
    expect(away.state.following).toBe(false)

    const ignored = followReducer(away.state, { type: 'content' })
    expect(ignored.scroll).toBe(false)

    const jumped = followReducer(ignored.state, { type: 'jump' })
    expect(jumped.scroll).toBe(true)
    expect(jumped.state.following).toBe(true)
  })
})
