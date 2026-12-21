import { env } from 'onnxruntime-web'
import wasmBinaryUrl from 'onnxruntime-web/ort-wasm-simd-threaded.jsep.wasm?url'
import wasmModuleUrl from 'onnxruntime-web/ort-wasm-simd-threaded.jsep.mjs?url'
import { ParakeetModel } from 'parakeet.js/parakeet'
import type { VoiceModel, VoiceModelFile } from '../types'
import { modelCacheName } from '../lib/voiceModel'

function absoluteAssetUrl(url: string): string {
  return new URL(url, self.location.href).href
}

env.wasm.wasmPaths = {
  wasm: absoluteAssetUrl(wasmBinaryUrl),
  mjs: absoluteAssetUrl(wasmModuleUrl),
}

interface TranscribeRequest {
  type: 'transcribe'
  id: number
  samples: Float32Array
  sampleRate: number
  model: VoiceModel
}

interface ResetRequest {
  type: 'reset'
}

type WorkerRequest = TranscribeRequest | ResetRequest

const workerScope = self as unknown as {
  postMessage(message: unknown): void
  onmessage: ((event: MessageEvent<WorkerRequest>) => void) | null
}

let model: ParakeetModel | null = null
let loadedCacheName: string | null = null
let objectUrls: string[] = []

function dropModel(): void {
  model = null
  loadedCacheName = null
  for (const url of objectUrls) URL.revokeObjectURL(url)
  objectUrls = []
}

function findFile(
  files: VoiceModelFile[],
  name: string,
): VoiceModelFile {
  const file = files.find((candidate) => candidate.name === name)
  if (!file) throw new Error(`speech model file ${name} is missing`)
  return file
}

async function loadModel(voiceModel: VoiceModel): Promise<ParakeetModel> {
  const cacheName = modelCacheName(voiceModel)
  if (model && loadedCacheName === cacheName) return model
  dropModel()
  try {
    const cache = await caches.open(cacheName)
    const encoderFile = findFile(
      voiceModel.files,
      'encoder-model.int8.onnx',
    )
    const decoderFile = findFile(
      voiceModel.files,
      'decoder_joint-model.int8.onnx',
    )
    const vocabFile = findFile(voiceModel.files, 'vocab.txt')
    const toObjectUrl = async (file: VoiceModelFile) => {
      const response = await cache.match(file.path)
      if (!response) {
        throw new Error(
          `speech model file ${file.name} is not downloaded`,
        )
      }
      const blob = await response.blob()
      const url = URL.createObjectURL(blob)
      objectUrls.push(url)
      return url
    }
    const encoderUrl = await toObjectUrl(encoderFile)
    const decoderUrl = await toObjectUrl(decoderFile)
    const tokenizerUrl = await toObjectUrl(vocabFile)
    const loaded = await ParakeetModel.fromUrls({
      encoderUrl,
      decoderUrl,
      tokenizerUrl,
      backend: 'wasm',
      cpuThreads: 1,
      preprocessorBackend: 'js',
    })
    model = loaded
    loadedCacheName = cacheName
    return loaded
  } catch (cause) {
    dropModel()
    throw cause
  }
}

async function transcribe(request: TranscribeRequest): Promise<void> {
  try {
    const loaded = await loadModel(request.model)
    const text =
      request.samples.length <= 16000 * 30
        ? (await loaded.transcribe(request.samples, 16000)).utterance_text
        : (await loaded.transcribeLongAudio(request.samples, 16000)).text
    workerScope.postMessage({
      type: 'result',
      id: request.id,
      text: typeof text === 'string' ? text.trim() : '',
    })
  } catch (cause) {
    workerScope.postMessage({
      type: 'error',
      id: request.id,
      message:
        cause instanceof Error && cause.message
          ? cause.message
          : 'transcription failed',
    })
  }
}

let queue: Promise<void> = Promise.resolve()

workerScope.onmessage = (event) => {
  const request = event.data
  if (request.type === 'reset') {
    queue = queue
      .then(() => {
        dropModel()
      })
      .catch(() => undefined)
    return
  }
  queue = queue
    .then(() => transcribe(request))
    .catch(() => undefined)
}
