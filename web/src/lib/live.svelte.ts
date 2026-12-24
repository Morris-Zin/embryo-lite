import { Failure, problem } from './api.ts'
import { forget, keep, recall } from './kept.ts'
import { session } from './session.svelte.ts'
import { now } from './show.ts'

/** Seconds in which an answer is not worth asking for again. */
const JUST_NOW = 5

/** One question to the server: shows the last answer at once, then the newest one. */
export class Live<T> {
  value = $state.raw<T | null>(null)
  /** When the answer came, in seconds since 1970. */
  at = $state(0)
  loading = $state(false)
  problem = $state('')
  #path = ''
  /** What the answer is kept under: other people on this phone must not find it. */
  #key = ''
  #turn = 0

  /** Asks a question. The same one again only fetches. */
  open(path: string): void {
    const key = `${session.person} ${path}`
    if (key !== this.#key) {
      this.#path = path
      this.#key = key
      // An answer to the question before must not be shown under this one.
      this.#turn++
      this.loading = false
      const kept = recall(key)
      this.value = kept ? (kept.value as T) : null
      this.at = kept?.at ?? 0
      this.problem = ''
      if (kept && now() - kept.at < JUST_NOW) return
    }
    void this.fetch()
  }

  async fetch(): Promise<void> {
    const path = this.#path
    if (!path) return
    const key = this.#key
    const turn = ++this.#turn
    this.loading = true
    try {
      const value = await session.get<T>(path)
      const at = now()
      keep(key, value, at)
      if (turn !== this.#turn) return
      this.value = value
      this.at = at
      this.problem = ''
    } catch (error) {
      const refused = error instanceof Failure && error.status >= 400 && error.status < 500
      if (refused) forget(key)
      if (turn !== this.#turn) return
      // Figures somebody may no longer see must not stay on the screen.
      if (refused) this.value = null
      this.problem = problem(error)
      if (error instanceof Failure && error.status === 403) void session.refresh().catch(() => {})
    } finally {
      if (turn === this.#turn) this.loading = false
    }
  }
}

/** Runs `work` when the app comes back to the front or online, and every minute while it is looked at. */
export function whileSeen(work: () => void, every = 60_000): () => void {
  const wake = () => document.visibilityState === 'visible' && work()
  const timer = setInterval(wake, every)
  document.addEventListener('visibilitychange', wake)
  addEventListener('online', wake)
  return () => {
    clearInterval(timer)
    document.removeEventListener('visibilitychange', wake)
    removeEventListener('online', wake)
  }
}
