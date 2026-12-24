/**
 * The last answers, kept on the phone so that a page opens with figures at once.
 * They are read without waiting, which is why they are not in a database.
 */
const PREFIX = 'seen:'
const MOST = 24

export type Kept = { at: number; value: unknown }

export function recall(path: string): Kept | null {
  try {
    const text = localStorage.getItem(PREFIX + path)
    return text ? (JSON.parse(text) as Kept) : null
  } catch {
    return null
  }
}

export function keep(path: string, value: unknown, at: number): void {
  try {
    localStorage.setItem(PREFIX + path, JSON.stringify({ at, value }))
    const all = names()
    if (all.length > MOST) {
      const old = all.map((name) => ({ name, at: recall(name.slice(PREFIX.length))?.at ?? 0 }))
      old.sort((a, b) => a.at - b.at)
      for (const { name } of old.slice(0, all.length - MOST)) localStorage.removeItem(name)
    }
  } catch {
    // The phone is full or keeps nothing. The figures then come from the server each time.
    forgetAll()
  }
}

export function forget(path: string): void {
  try {
    localStorage.removeItem(PREFIX + path)
  } catch {
    // Nothing is kept then.
  }
}

export function forgetAll(): void {
  try {
    for (const name of names()) localStorage.removeItem(name)
  } catch {
    // Nothing is kept then.
  }
}

function names(): string[] {
  return Object.keys(localStorage).filter((name) => name.startsWith(PREFIX))
}
