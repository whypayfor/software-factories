import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import type { VoiceModel } from '../types'
import {
  DownloadModelCard,
  downloadConsentText,
  downloadProgressText,
} from './DownloadModelCard'

const model: VoiceModel = {
  id: 'parakeet-tdt-0.6b-v3-int8',
  name: 'Parakeet TDT 0.6B v3',
  revision: 'rev',
  license: 'CC-BY-4.0',
  attribution:
    'NVIDIA Parakeet TDT 0.6B v3, licensed under CC BY 4.0; ONNX export by istupakov',
  total_bytes: 660_024_212,
  files: [
    {
      name: 'encoder-model.int8.onnx',
      bytes: 636_386_400,
      sha256: 'a'.repeat(64),
      path: '/v1/voice/model/rev/encoder-model.int8.onnx',
    },
    {
      name: 'decoder_joint-model.int8.onnx',
      bytes: 23_543_718,
      sha256: 'b'.repeat(64),
      path: '/v1/voice/model/rev/decoder_joint-model.int8.onnx',
    },
    {
      name: 'vocab.txt',
      bytes: 94_094,
      sha256: 'c'.repeat(64),
      path: '/v1/voice/model/rev/vocab.txt',
    },
  ],
}

describe('download consent card', () => {
  it('shows the model name, size, attribution and consent buttons', () => {
    const html = renderToStaticMarkup(
      createElement(DownloadModelCard, {
        model,
        apiKey: 'key',
        onCancel: () => undefined,
        onDownloaded: () => undefined,
      }),
    )
    expect(html).toContain('Download the speech model?')
    expect(html).toContain(
      'Dictation runs in your browser. This downloads Parakeet TDT 0.6B v3 (660 MB) once and keeps it on this device. No audio is sent anywhere.',
    )
    expect(html).toContain(
      'NVIDIA Parakeet TDT 0.6B v3, licensed under CC BY 4.0; ONNX export by istupakov',
    )
    expect(html).toContain('>Download</button>')
    expect(html).toContain('>Cancel</button>')
  })

  it('formats progress text in decimal megabytes', () => {
    expect(downloadProgressText(330_000_000, 660_024_212)).toBe(
      '330 of 660 MB',
    )
    expect(downloadProgressText(0, 660_024_212)).toBe('0 of 660 MB')
    expect(downloadConsentText(model)).toContain('Parakeet TDT 0.6B v3 (660 MB)')
  })
})
