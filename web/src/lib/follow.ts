/** Tracks whether the transcript should follow new content. */
export interface FollowState {
  following: boolean
  pointerDown: boolean
  pendingScroll: boolean
}

/** A user or transcript action that can affect following. */
export type FollowEvent =
  | { type: 'pointer-down' }
  | { type: 'pointer-up' }
  | { type: 'pointer-cancel' }
  | { type: 'content' }
  | { type: 'expansion' }
  | { type: 'scroll'; nearBottom: boolean }
  | { type: 'jump' }

/** The next follow state and whether to scroll now. */
export interface FollowResult {
  state: FollowState
  scroll: boolean
}

/** Returns the initial follow state. */
export function initialFollowState(): FollowState {
  return {
    following: true,
    pointerDown: false,
    pendingScroll: false,
  }
}

/** Reduces a follow event into the next state and scroll decision. */
export function followReducer(
  state: FollowState,
  event: FollowEvent,
): FollowResult {
  switch (event.type) {
    case 'pointer-down':
      return {
        state: { ...state, pointerDown: true },
        scroll: false,
      }
    case 'pointer-up':
    case 'pointer-cancel': {
      if (!state.pointerDown) return { state, scroll: false }
      const scroll = state.following && state.pendingScroll
      return {
        state: {
          ...state,
          pointerDown: false,
          pendingScroll: false,
        },
        scroll,
      }
    }
    case 'content':
      if (!state.following) return { state, scroll: false }
      if (state.pointerDown) {
        return {
          state: { ...state, pendingScroll: true },
          scroll: false,
        }
      }
      return {
        state: { ...state, pendingScroll: false },
        scroll: true,
      }
    case 'expansion':
      return {
        state: { ...state, pendingScroll: false },
        scroll: false,
      }
    case 'scroll':
      return {
        state: { ...state, following: event.nearBottom },
        scroll: false,
      }
    case 'jump':
      return {
        state: {
          ...state,
          following: true,
          pendingScroll: false,
        },
        scroll: true,
      }
  }
}
