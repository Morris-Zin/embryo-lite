export type Suggestions<T> =
  | { kind: 'empty' | 'waiting' }
  | { kind: 'found'; rows: T[] }
  | { kind: 'failed'; cause: unknown }

/** Keep only rows belonging to the current search, including during the debounce and on errors. */
export function watchSuggestions<T>(query: string, read: () => Promise<T[]>, publish: (value: Suggestions<T>) => void): (() => void) | undefined {
  publish({ kind: query ? 'waiting' : 'empty' })
  if (!query) return
  let current = true
  const timer = setTimeout(async () => {
    try {
      const rows = await read()
      if (current) publish({ kind: 'found', rows })
    } catch (cause) {
      if (current) publish({ kind: 'failed', cause })
    }
  }, 500)
  return () => {
    current = false
    clearTimeout(timer)
  }
}
