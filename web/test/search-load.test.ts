import { afterEach, describe, expect, it, vi } from 'vitest'

// The eight-byte header is a complete empty WebAssembly module, not the product search executable.
const emptyModule = () => new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0])

afterEach(() => {
  vi.unstubAllGlobals()
  vi.resetModules()
})

describe('loading the local search program', () => {
  it('recovers from an unreadable cached body and coalesces concurrent callers', async () => {
    const bad = new Response(emptyModule())
    await bad.arrayBuffer()
    let stored = bad
    const put = vi.fn(async (_address: string, value: Response) => { stored = value })
    vi.stubGlobal('caches', { open: async () => ({ match: async () => stored, put }) })
    const fetch = vi.fn(async () => new Response(emptyModule()))
    vi.stubGlobal('fetch', fetch)
    const { loadSearch } = await import('../src/lib/search.ts')
    const [first, second] = await Promise.all([loadSearch(), loadSearch()])
    expect(first).toBeInstanceOf(WebAssembly.Module)
    expect(second).toBe(first)
    expect(fetch).toHaveBeenCalledTimes(1)
    expect(put).toHaveBeenCalledTimes(1)

    vi.resetModules()
    fetch.mockRejectedValue(new Error('offline'))
    const reload = await import('../src/lib/search.ts')
    expect(await reload.loadSearch()).toBeInstanceOf(WebAssembly.Module)
    expect(fetch).toHaveBeenCalledTimes(1)
  })

  it('keeps a failed replacement out of the cache and can retry later', async () => {
    const put = vi.fn(async () => {})
    vi.stubGlobal('caches', { open: async () => ({ match: async () => new Response(new Uint8Array([0])), put }) })
    const fetch = vi.fn().mockResolvedValueOnce(new Response(new Uint8Array([0]))).mockResolvedValueOnce(new Response(emptyModule()))
    vi.stubGlobal('fetch', fetch)
    const { loadSearch } = await import('../src/lib/search.ts')
    await expect(loadSearch()).rejects.toThrow()
    expect(put).not.toHaveBeenCalled()
    expect(await loadSearch()).toBeInstanceOf(WebAssembly.Module)
    expect(fetch).toHaveBeenCalledTimes(2)
    expect(put).toHaveBeenCalledTimes(1)
  })
})
