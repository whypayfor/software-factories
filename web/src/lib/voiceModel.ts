import type { VoiceModel } from '../types'

const CACHE_PREFIX = 'sf-voice-'
const HASH_LIMIT_BYTES = 64 * 1024 * 1024

/** Error message shown when the browser cannot hold the speech model. */
export const VOICE_STORAGE_ERROR =
  'Not enough browser storage to download the speech model'

/** Error message shown when the browser refuses to store the speech model. */
export const VOICE_CACHE_WRITE_ERROR =
  'This browser window could not store the speech model. Private windows often cannot; try a normal window.'

type WorkerResetHandler = () => void

let workerResetHandler: WorkerResetHandler | null = null

/** Registers the callback that drops the model loaded in the dictation worker. */
export function setDictationWorkerReset(
  handler: WorkerResetHandler | null,
): void {
  workerResetHandler = handler
}

/** Returns the Cache Storage name for a model revision. */
export function modelCacheName(model: VoiceModel): string {
  return `${CACHE_PREFIX}${model.id}-${model.revision}`
}

function abortError(): Error {
  const error = new Error('The operation was aborted')
  error.name = 'AbortError'
  return error
}

function isQuotaExceeded(cause: unknown): boolean {
  if (typeof cause !== 'object' || cause === null) return false
  const name = 'name' in cause ? String(cause.name) : ''
  return (
    name === 'QuotaExceededError' || name === 'NS_ERROR_DOM_QUOTA_REACHED'
  )
}

function isCacheWriteFailure(cause: unknown): boolean {
  if (typeof cause !== 'object' || cause === null) return false
  return 'name' in cause && String(cause.name) === 'UnknownError'
}

function throwIfAborted(signal: AbortSignal | undefined): void {
  if (signal?.aborted) throw abortError()
}

function toHex(buffer: ArrayBuffer): string {
  return Array.from(new Uint8Array(buffer), (byte) =>
    byte.toString(16).padStart(2, '0'),
  ).join('')
}

async function sha256Hex(bytes: Uint8Array<ArrayBuffer>): Promise<string> {
  const digest = await crypto.subtle.digest('SHA-256', bytes)
  return toHex(digest)
}

async function cachedSize(
  cache: Cache,
  path: string,
): Promise<number | null> {
  const response = await cache.match(path)
  if (!response) return null
  const blob = await response.blob()
  return blob.size
}

async function readBodyWithProgress(
  response: Response,
  onChunk: (chunk: Uint8Array) => void,
  signal: AbortSignal | undefined,
): Promise<void> {
  const body = response.body
  if (!body) return
  const reader = body.getReader()
  const cancel = () => {
    void reader.cancel().catch(() => undefined)
  }
  signal?.addEventListener('abort', cancel, { once: true })
  try {
    for (;;) {
      throwIfAborted(signal)
      const { done, value } = await reader.read()
      throwIfAborted(signal)
      if (done) return
      if (value) onChunk(value)
    }
  } finally {
    signal?.removeEventListener('abort', cancel)
    reader.releaseLock()
  }
}

async function downloadHashedFile(
  cache: Cache,
  response: Response,
  file: VoiceModel['files'][number],
  signal: AbortSignal | undefined,
  report: (bytesRead: number) => void,
): Promise<void> {
  const chunks: Uint8Array[] = []
  let bytesRead = 0
  await readBodyWithProgress(
    response,
    (chunk) => {
      chunks.push(chunk)
      bytesRead += chunk.byteLength
      report(chunk.byteLength)
    },
    signal,
  )
  throwIfAborted(signal)
  if (bytesRead !== file.bytes) {
    throw new Error(`Downloaded ${file.name} has the wrong size`)
  }
  const bytes = new Uint8Array(bytesRead)
  let offset = 0
  for (const chunk of chunks) {
    bytes.set(chunk, offset)
    offset += chunk.byteLength
  }
  const digest = await sha256Hex(bytes)
  if (digest !== file.sha256.toLowerCase()) {
    throw new Error(`Downloaded ${file.name} failed its checksum`)
  }
  await cache.put(
    file.path,
    new Response(bytes, { status: 200, headers: response.headers }),
  )
}

async function downloadUnhashedFile(
  cache: Cache,
  response: Response,
  file: VoiceModel['files'][number],
  signal: AbortSignal | undefined,
  report: (bytesRead: number) => void,
): Promise<void> {
  const body = response.body
  if (!body) throw new Error(`Downloaded ${file.name} is empty`)
  const reader = body.getReader()
  let bytesRead = 0
  const cancel = () => {
    void reader.cancel().catch(() => undefined)
  }
  signal?.addEventListener('abort', cancel, { once: true })
  const stream = new ReadableStream<Uint8Array>({
    async pull(controller) {
      try {
        throwIfAborted(signal)
        const { done, value } = await reader.read()
        throwIfAborted(signal)
        if (done) {
          controller.close()
          return
        }
        if (!value) return
        bytesRead += value.byteLength
        report(value.byteLength)
        controller.enqueue(value)
      } catch (cause) {
        controller.error(cause)
      }
    },
    cancel(reason) {
      return reader.cancel(reason)
    },
  })
  let putError: unknown = null
  try {
    await cache.put(
      file.path,
      new Response(stream, { status: 200, headers: response.headers }),
    )
  } catch (cause) {
    putError = cause
    await reader.cancel(cause).catch(() => undefined)
  } finally {
    signal?.removeEventListener('abort', cancel)
    try {
      reader.releaseLock()
    } catch {
      void 0
    }
  }
  if (putError !== null) throw putError
  throwIfAborted(signal)
  if (bytesRead !== file.bytes) {
    throw new Error(`Downloaded ${file.name} has the wrong size`)
  }
}

/** Reports whether every model file is cached with its manifest byte length. */
export async function modelCached(model: VoiceModel): Promise<boolean> {
  if (typeof caches === 'undefined') return false
  const name = modelCacheName(model)
  const names = await caches.keys()
  if (!names.includes(name)) return false
  const cache = await caches.open(name)
  for (const file of model.files) {
    const size = await cachedSize(cache, file.path)
    if (size !== file.bytes) return false
  }
  return true
}

/** Downloads and verifies the missing model files into Cache Storage. */
export async function downloadModel(
  model: VoiceModel,
  apiKey: string,
  options: {
    onProgress?: (progress: { loadedBytes: number; totalBytes: number }) => void
    signal?: AbortSignal
  } = {},
): Promise<void> {
  const { onProgress, signal } = options
  throwIfAborted(signal)
  if (
    typeof navigator !== 'undefined' &&
    typeof navigator.storage?.persist === 'function'
  ) {
    try {
      await navigator.storage.persist()
    } catch {
      void 0
    }
  }
  throwIfAborted(signal)
  const cacheName = modelCacheName(model)
  let cache: Cache
  try {
    cache = await caches.open(cacheName)
  } catch (cause) {
    if (isQuotaExceeded(cause)) {
      throw new Error(VOICE_STORAGE_ERROR, { cause })
    }
    if (isCacheWriteFailure(cause)) {
      throw new Error(VOICE_CACHE_WRITE_ERROR, { cause })
    }
    throw cause
  }
  const totalBytes = model.files.reduce((sum, file) => sum + file.bytes, 0)
  const missing: VoiceModel['files'] = []
  let cachedBytes = 0
  for (const file of model.files) {
    const size = await cachedSize(cache, file.path)
    if (size === file.bytes) {
      cachedBytes += file.bytes
    } else {
      if (size !== null) await cache.delete(file.path)
      missing.push(file)
    }
  }
  const neededBytes = totalBytes - cachedBytes
  if (
    neededBytes > 0 &&
    typeof navigator !== 'undefined' &&
    typeof navigator.storage?.estimate === 'function'
  ) {
    const estimate = await navigator.storage.estimate()
    if (
      typeof estimate.quota === 'number' &&
      typeof estimate.usage === 'number' &&
      estimate.quota - estimate.usage < neededBytes
    ) {
      throw new Error(VOICE_STORAGE_ERROR)
    }
  }
  let loadedBytes = cachedBytes
  onProgress?.({ loadedBytes, totalBytes })
  for (const file of missing) {
    throwIfAborted(signal)
    const startBytes = loadedBytes
    let fileBytes = 0
    try {
      const response = await fetch(file.path, {
        headers: { Authorization: `Bearer ${apiKey}` },
        signal,
      })
      if (response.status !== 200) {
        throw new Error(
          `Could not download ${file.name} (HTTP ${response.status})`,
        )
      }
      const report = (bytes: number) => {
        fileBytes += bytes
        loadedBytes = startBytes + fileBytes
        onProgress?.({ loadedBytes, totalBytes })
      }
      if (file.bytes <= HASH_LIMIT_BYTES) {
        await downloadHashedFile(cache, response, file, signal, report)
      } else {
        await downloadUnhashedFile(cache, response, file, signal, report)
      }
    } catch (cause) {
      await cache.delete(file.path).catch(() => undefined)
      if (isQuotaExceeded(cause)) {
        throw new Error(VOICE_STORAGE_ERROR, { cause })
      }
      if (isCacheWriteFailure(cause)) {
        throw new Error(VOICE_CACHE_WRITE_ERROR, { cause })
      }
      throw cause
    }
    loadedBytes = startBytes + file.bytes
    onProgress?.({ loadedBytes, totalBytes })
  }
  const names = await caches.keys()
  await Promise.all(
    names
      .filter(
        (name) => name.startsWith(CACHE_PREFIX) && name !== cacheName,
      )
      .map((name) => caches.delete(name)),
  )
}

/** Removes every cached speech model and drops the worker's loaded model. */
export async function removeModel(): Promise<void> {
  workerResetHandler?.()
  if (typeof caches === 'undefined') return
  const names = await caches.keys()
  await Promise.all(
    names
      .filter((name) => name.startsWith(CACHE_PREFIX))
      .map((name) => caches.delete(name)),
  )
}
