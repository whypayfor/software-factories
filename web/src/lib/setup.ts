import type { SetupStatus } from '../types'

export const JOIN_TOKEN_COMMAND = 'sf server create-join-token --pool default'

export const NODE_COMMAND = [
  'sf-node \\',
  '  --url ws://127.0.0.1:8080/v1/node/connect \\',
  '  --join-token "$SF_JOIN_TOKEN" \\',
  '  --state-dir /tmp/sf-node \\',
  '  --kernel .sf/guest/vmlinux \\',
  '  --rootfs .sf/guest/rootfs.ext4',
].join('\n')

export const NODE_SETUP_COMMANDS = `${JOIN_TOKEN_COMMAND}\n${NODE_COMMAND}`

export interface SetupChecklistState {
  showChecklist: boolean
  providerDone: boolean
  nodeDone: boolean
  doneCount: number
  missingProvider: boolean
  missingNode: boolean
  composerDisabled: boolean
  disabledMessage: string | null
}

export function setupChecklistState(
  setup: SetupStatus | undefined,
): SetupChecklistState {
  if (!setup) {
    return {
      showChecklist: false,
      providerDone: false,
      nodeDone: false,
      doneCount: 0,
      missingProvider: false,
      missingNode: false,
      composerDisabled: false,
      disabledMessage: null,
    }
  }

  const missingProvider = !setup.provider_configured
  const missingNode = !setup.node_online
  const missing = missingProvider || missingNode
  const doneCount = (setup.provider_configured ? 1 : 0) + (setup.node_online ? 1 : 0)

  let disabledMessage: string | null = null
  if (!setup.can_manage && missing) {
    if (missingProvider && missingNode) {
      disabledMessage =
        'A model provider and a node are missing. Ask your admin to finish setup.'
    } else if (missingProvider) {
      disabledMessage =
        'No model provider is connected. Ask your admin to finish setup.'
    } else {
      disabledMessage = 'No node is attached. Ask your admin to finish setup.'
    }
  }

  return {
    showChecklist: setup.can_manage && missing,
    providerDone: setup.provider_configured,
    nodeDone: setup.node_online,
    doneCount,
    missingProvider,
    missingNode,
    composerDisabled: !setup.can_manage && missing,
    disabledMessage,
  }
}
