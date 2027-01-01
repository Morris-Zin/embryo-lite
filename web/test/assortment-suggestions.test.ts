import { afterEach, describe, expect, it, vi } from 'vitest'
import { watchSuggestions, type Suggestions } from '../src/lib/assortment-suggestions.ts'

afterEach(() => { vi.useRealTimers() })

describe('assortment suggestion transitions', () => {
  it('clears old editable rows immediately and never restores them on a failed replacement', async () => {
    vi.useFakeTimers()
    const events: Suggestions<string>[] = []
    const publish = (state: Suggestions<string>) => { events.push(state) }
    const first = watchSuggestions('A', async () => ['item-A'], publish)
    await vi.advanceTimersByTimeAsync(500)
    expect(events.at(-1)).toEqual({ kind: 'found', rows: ['item-A'] })
    first?.()
    const second = watchSuggestions('B', async () => { throw new Error('unavailable') }, publish)
    expect(events.at(-1)).toEqual({ kind: 'waiting' })
    await vi.advanceTimersByTimeAsync(500)
    expect(events.at(-1)).toMatchObject({ kind: 'failed' })
    second?.()
    const noRequest = vi.fn(async () => ['unused'])
    watchSuggestions('', noRequest, publish)
    await vi.advanceTimersByTimeAsync(500)
    expect(events.at(-1)).toEqual({ kind: 'empty' })
    expect(noRequest).not.toHaveBeenCalled()
  })

  it('ignores a slow completion from a superseded request even when the query text repeats', async () => {
    vi.useFakeTimers()
    const events: Suggestions<string>[] = []
    const publish = (state: Suggestions<string>) => { events.push(state) }
    let finish!: (rows: string[]) => void
    const first = watchSuggestions('A', () => new Promise<string[]>((resolve) => { finish = resolve }), publish)
    await vi.advanceTimersByTimeAsync(500)
    first?.()
    const second = watchSuggestions('A', async () => ['current'], publish)
    await vi.advanceTimersByTimeAsync(500)
    finish(['obsolete'])
    await Promise.resolve()
    expect(events.at(-1)).toEqual({ kind: 'found', rows: ['current'] })
    second?.()
  })
})
