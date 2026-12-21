import { createHash } from 'node:crypto'
import { afterEach, describe, expect, it, vi } from 'vitest'
import type { VoiceModel, VoiceModelFile } from '../types'
import {
  VOICE_CACHE_WRITE_ERROR,
  VOICE_STORAGE_ERROR,
  downloadModel,
  modelCacheName,
  modelCached,
  removeModel,
  setDictationWorkerReset,
} from './voiceModel'

function sha256(bytes: Uint8Array): string {
  return createHash('sha256').update(bytes).digest('hex')
}

function keyOf(key: RequestInfo | URL): string {
  if (typeof key === 'string') return key
  if (key instanceof URL) return key.href
  return key.url
}

class MemoryCache {
  readonly entries = new Map<string, Response>()

  constructor(
    private readonly options: {
      failWrites?: boolean
      failWriteName?: string
    } = {},
  ) {}

  async match(key: RequestInfo | URL): Promise<Response | undefined> {
    const response = this.entries.get(keyOf(key))
    return response?.clone()
  }

  async put(key: RequestInfo | URL, response: Response): Promise<void> {
    if (this.options.failWrites) {
      const error = new Error('quota exceeded')
      error.name = this.options.failWriteName ?? 'QuotaExceededError'
      throw error
    }
    const body = await response.arrayBuffer()
    this.entries.set(
      keyOf(key),
      new Response(body, { status: response.status, headers: response.headers }),
    )
  }

  async delete(key: RequestInfo | URL): Promise<boolean> {
    return this.entries.delete(keyOf(key))
  }

  async keys(): Promise<Request[]> {
    return Array.from(this.entries.keys(), (url) => new Request(url))
  }
}

class MemoryCacheStorage {
  readonly caches = new Map<string, MemoryCache>()

  constructor(
    private readonly options: {
      failWrites?: boolean
      failWriteName?: string
    } = {},
  ) {}

  async open(name: string): Promise<MemoryCache> {
    let cache = this.caches.get(name)
    if (!cache) {
      cache = new MemoryCache(this.options)
      this.caches.set(name, cache)
    }
    return cache
  }

  async has(name: string): Promise<boolean> {
    return this.caches.has(name)
  }

  async delete(name: string): Promise<boolean> {
    return this.caches.delete(name)
  }

  async keys(): Promise<string[]> {
    return Array.from(this.caches.keys())
  }
}

const encoderBytes = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8])
const decoderBytes = new Uint8Array([9, 10, 11])
const vocabBytes = new TextEncoder().encode('a 0\nb 1\n')

function makeModel(overrides: {
  encoderBytes?: number
  encoderSha?: string
  decoderSha?: string
  vocabSha?: string
  files?: Partial<VoiceModelFile>[]
} = {}): VoiceModel {
  const revision = 'rev-1'
  const files: VoiceModelFile[] = [
    {
      name: 'encoder-model.int8.onnx',
      bytes: overrides.encoderBytes ?? encoderBytes.byteLength,
      sha256: overrides.encoderSha ?? sha256(encoderBytes),
      path: `/v1/voice/model/${revision}/encoder-model.int8.onnx`,
    },
    {
      name: 'decoder_joint-model.int8.onnx',
      bytes: decoderBytes.byteLength,
      sha256: overrides.decoderSha ?? sha256(decoderBytes),
      path: `/v1/voice/model/${revision}/decoder_joint-model.int8.onnx`,
    },
    {
      name: 'vocab.txt',
      bytes: vocabBytes.byteLength,
      sha256: overrides.vocabSha ?? sha256(vocabBytes),
      path: `/v1/voice/model/${revision}/vocab.txt`,
    },
  ]
  if (overrides.files) {
    overrides.files.forEach((override, index) => {
      files[index] = { ...files[index]!, ...override }
    })
  }
  return {
    id: 'parakeet-test',
    name: 'Parakeet test',
    revision,
    license: 'CC-BY-4.0',
    attribution: 'test attribution',
    total_bytes: files.reduce((sum, file) => sum + file.bytes, 0),
    files,
  }
}

function streamResponse(chunks: Uint8Array[]): Response {
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const chunk of chunks) controller.enqueue(chunk)
      controller.close()
    },
  })
  return new Response(body, { status: 200 })
}

function responseFor(path: string, model: VoiceModel): Response {
  if (path.endsWith('encoder-model.int8.onnx')) {
    return new Response(encoderBytes, { status: 200 })
  }
  if (path.endsWith('decoder_joint-model.int8.onnx')) {
    return new Response(decoderBytes, { status: 200 })
  }
  if (path.endsWith('vocab.txt')) {
    return new Response(vocabBytes, { status: 200 })
  }
  return new Response(model.name, { status: 200 })
}

afterEach(() => {
  vi.unstubAllGlobals()
  setDictationWorkerReset(null)
})

describe('modelCached', () => {
  it('is true only when all three files have the manifest length', async () => {
    vi.stubGlobal('caches', new MemoryCacheStorage())
    const model = makeModel()
    expect(await modelCached(model)).toBe(false)
    const cache = await caches.open(modelCacheName(model))
    await cache.put(model.files[0]!.path, new Response(encoderBytes))
    await cache.put(model.files[1]!.path, new Response(decoderBytes))
    expect(await modelCached(model)).toBe(false)
    await cache.put(model.files[2]!.path, new Response(vocabBytes))
    expect(await modelCached(model)).toBe(true)
    await cache.put(model.files[2]!.path, new Response(vocabBytes.slice(1)))
    expect(await modelCached(model)).toBe(false)
  })
})

describe('downloadModel', () => {
  it('caches three files and reports progress ending at the total', async () => {
    const storage = new MemoryCacheStorage()
    vi.stubGlobal('caches', storage)
    const persist = vi.fn(async () => true)
    vi.stubGlobal('navigator', {
      storage: {
        persist,
        estimate: async () => ({ quota: 10_000_000, usage: 0 }),
      },
    })
    const model = makeModel()
    const requests: Array<{ url: string; authorization: string | null }> = []
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = keyOf(input)
      const headers = new Headers(init?.headers)
      requests.push({ url, authorization: headers.get('Authorization') })
      return responseFor(url, model)
    })
    vi.stubGlobal('fetch', fetchMock)
    const progress: Array<{ loadedBytes: number; totalBytes: number }> = []
    await downloadModel(model, 'secret-key', {
      onProgress: (next) => progress.push(next),
    })
    expect(persist).toHaveBeenCalledTimes(1)
    expect(requests).toHaveLength(3)
    for (const request of requests) {
      expect(request.authorization).toBe('Bearer secret-key')
    }
    const cache = storage.caches.get(modelCacheName(model))
    expect(cache?.entries.size).toBe(3)
    expect(await modelCached(model)).toBe(true)
    expect(progress.at(-1)).toEqual({
      loadedBytes: model.total_bytes,
      totalBytes: model.total_bytes,
    })
  })

  it('does not fetch files already cached with the right length', async () => {
    const storage = new MemoryCacheStorage()
    vi.stubGlobal('caches', storage)
    const model = makeModel()
    const storageCache = await caches.open(modelCacheName(model))
    await storageCache.put(model.files[0]!.path, new Response(encoderBytes))
    const fetched: string[] = []
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
      const url = keyOf(input)
      fetched.push(new URL(url, 'http://localhost').pathname)
      return responseFor(url, model)
    })
    const progress: Array<{ loadedBytes: number; totalBytes: number }> = []
    await downloadModel(model, 'key', {
      onProgress: (next) => progress.push(next),
    })
    expect(fetched).toEqual([
      '/v1/voice/model/rev-1/decoder_joint-model.int8.onnx',
      '/v1/voice/model/rev-1/vocab.txt',
    ])
    expect(progress.at(-1)?.loadedBytes).toBe(model.total_bytes)
    expect(storage.caches.get(modelCacheName(model))?.entries.size).toBe(3)
  })

  it('rejects a wrong length and removes that entry while keeping completed files', async () => {
    const storage = new MemoryCacheStorage()
    vi.stubGlobal('caches', storage)
    const model = makeModel({ files: [{}, { bytes: 99 }, {}] })
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
      const url = keyOf(input)
      return responseFor(url, model)
    })
    await expect(downloadModel(model, 'key')).rejects.toThrow(/wrong size/)
    const cache = storage.caches.get(modelCacheName(model))
    expect(cache?.entries.has(model.files[0]!.path)).toBe(true)
    expect(cache?.entries.has(model.files[1]!.path)).toBe(false)
    expect(cache?.entries.has(model.files[2]!.path)).toBe(false)
  })

  it('rejects a wrong hash on a small file and removes that entry', async () => {
    const storage = new MemoryCacheStorage()
    vi.stubGlobal('caches', storage)
    const model = makeModel({ decoderSha: '0'.repeat(64) })
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
      const url = keyOf(input)
      return responseFor(url, model)
    })
    await expect(downloadModel(model, 'key')).rejects.toThrow(/checksum/)
    const cache = storage.caches.get(modelCacheName(model))
    expect(cache?.entries.has(model.files[0]!.path)).toBe(true)
    expect(cache?.entries.has(model.files[1]!.path)).toBe(false)
    expect(cache?.entries.has(model.files[2]!.path)).toBe(false)
  })

  it('checks files over 64 MB by length only and removes a wrong-length entry', async () => {
    const storage = new MemoryCacheStorage()
    vi.stubGlobal('caches', storage)
    const digest = vi.fn(async () => {
      throw new Error('large file must not be hashed')
    })
    vi.stubGlobal('crypto', { subtle: { digest } })
    const model = makeModel({ encoderBytes: 64 * 1024 * 1024 + 1 })
    vi.stubGlobal(
      'fetch',
      async () => new Response(encoderBytes, { status: 200 }),
    )
    await expect(downloadModel(model, 'key')).rejects.toThrow(/wrong size/)
    expect(digest).not.toHaveBeenCalled()
    const cache = storage.caches.get(modelCacheName(model))
    expect(cache?.entries.has(model.files[0]!.path)).toBe(false)
  })

  it('rejects a 404 and leaves no entry for that file', async () => {
    const storage = new MemoryCacheStorage()
    vi.stubGlobal('caches', storage)
    const model = makeModel()
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
      const url = keyOf(input)
      if (url.endsWith('decoder_joint-model.int8.onnx')) {
        return new Response('missing', { status: 404 })
      }
      return responseFor(url, model)
    })
    await expect(downloadModel(model, 'key')).rejects.toThrow(/HTTP 404/)
    const cache = storage.caches.get(modelCacheName(model))
    expect(cache?.entries.has(model.files[0]!.path)).toBe(true)
    expect(cache?.entries.has(model.files[1]!.path)).toBe(false)
    expect(cache?.entries.has(model.files[2]!.path)).toBe(false)
  })

  it('rejects an abort and removes the partial file while keeping completed ones', async () => {
    const storage = new MemoryCacheStorage()
    vi.stubGlobal('caches', storage)
    const model = makeModel()
    const controller = new AbortController()
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) => {
      const url = keyOf(input)
      if (url.endsWith('decoder_joint-model.int8.onnx')) {
        return streamResponse([
          new Uint8Array([9]),
          new Uint8Array([10, 11]),
        ])
      }
      return responseFor(url, model)
    })
    await expect(
      downloadModel(model, 'key', {
        signal: controller.signal,
        onProgress: (next) => {
          if (next.loadedBytes > encoderBytes.byteLength) controller.abort()
        },
      }),
    ).rejects.toMatchObject({ name: 'AbortError' })
    const cache = storage.caches.get(modelCacheName(model))
    expect(cache?.entries.has(model.files[0]!.path)).toBe(true)
    expect(cache?.entries.has(model.files[1]!.path)).toBe(false)
    expect(cache?.entries.has(model.files[2]!.path)).toBe(false)
  })

  it('rejects before fetching when storage is too small', async () => {
    vi.stubGlobal('caches', new MemoryCacheStorage())
    vi.stubGlobal('navigator', {
      storage: {
        persist: async () => true,
        estimate: async () => ({ quota: 100, usage: 90 }),
      },
    })
    const fetchMock = vi.fn()
    vi.stubGlobal('fetch', fetchMock)
    const model = makeModel()
    await expect(downloadModel(model, 'key')).rejects.toThrow(
      VOICE_STORAGE_ERROR,
    )
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it('maps a quota error while writing to the storage error', async () => {
    vi.stubGlobal('caches', new MemoryCacheStorage({ failWrites: true }))
    const model = makeModel()
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) =>
      responseFor(keyOf(input), model),
    )
    await expect(downloadModel(model, 'key')).rejects.toThrow(
      VOICE_STORAGE_ERROR,
    )
  })

  it('maps an unknown cache write failure to the cannot-store error', async () => {
    vi.stubGlobal(
      'caches',
      new MemoryCacheStorage({ failWrites: true, failWriteName: 'UnknownError' }),
    )
    const model = makeModel()
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) =>
      responseFor(keyOf(input), model),
    )
    await expect(downloadModel(model, 'key')).rejects.toThrow(
      VOICE_CACHE_WRITE_ERROR,
    )
  })

  it('deletes older revision caches after a successful download', async () => {
    const storage = new MemoryCacheStorage()
    vi.stubGlobal('caches', storage)
    await caches.open('sf-voice-parakeet-test-old')
    await caches.open('unrelated-cache')
    const model = makeModel()
    vi.stubGlobal('fetch', async (input: RequestInfo | URL) =>
      responseFor(keyOf(input), model),
    )
    await downloadModel(model, 'key')
    expect(await caches.keys()).toEqual([
      'unrelated-cache',
      modelCacheName(model),
    ])
  })
})

describe('removeModel', () => {
  it('deletes every voice cache and tells the worker to drop its model', async () => {
    const storage = new MemoryCacheStorage()
    vi.stubGlobal('caches', storage)
    await caches.open('sf-voice-one')
    await caches.open('sf-voice-two')
    await caches.open('other')
    const reset = vi.fn()
    setDictationWorkerReset(reset)
    await removeModel()
    expect(await caches.keys()).toEqual(['other'])
    expect(reset).toHaveBeenCalledTimes(1)
  })
})
