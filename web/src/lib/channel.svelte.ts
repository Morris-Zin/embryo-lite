import { Failure, problem } from './api.ts'
import { smaller } from './pages.svelte.ts'
import { session } from './session.svelte.ts'

export type Message = {
  id: string
  seq: number
  sender: string
  text: string
  createdAt: number
  mime: string
  size: number
}
export type Draft = { id: string; text: string; media?: Blob }

const PART = 5 * 1024 * 1024
const PAGE = 50

export async function attachment(file: File): Promise<Blob> {
  if (file.type.startsWith('image/')) return smaller(file)
  if (!['video/mp4', 'video/quicktime', 'video/webm'].includes(file.type) || !file.size || file.size > 512 * 1024 * 1024)
    throw new Failure('invalid_video')
  return file
}

/** An open conversation belongs to one visit, even in two tabs of the same account. */
export class Channel {
  messages = $state.raw<Message[]>([])
  older = $derived((this.messages[0]?.seq ?? 1) > 1)
  connected = $state(false)
  error = $state('')
  progress = $state(0)

  readonly #shop: number
  readonly #revision = session.me?.channels?.revision
  readonly #token = session.token
  readonly #path = `/channel/${crypto.randomUUID()}/`
  readonly #stop = new AbortController()
  #opening: Promise<void> | null = null
  #until = 0
  #socket: WebSocket | null = null
  #timer?: ReturnType<typeof setTimeout>
  #tries = 0
  #window = 2 * PAGE

  constructor(shop: number) {
    this.#shop = shop
  }

  get active(): boolean {
    return !!this.#token && this.#token === session.token && !this.#stop.signal.aborted
  }

  media(id: string): string {
    return `/api${this.#path}media/${encodeURIComponent(id)}`
  }

  async #open(): Promise<void> {
    if (!this.active) throw new Failure('left')
    if (Date.now() >= this.#until) {
      const started = Date.now()
      this.#opening ??= session.post<{ seconds: number }>(this.#path + 'open/' + this.#shop + '/' + this.#revision, {}, { token: this.#token })
        .then(({ seconds }) => { this.#until = started + (seconds - 30) * 1000 })
        .catch((error) => {
          if (this.active && error instanceof Failure && [403, 404].includes(error.status)) {
            this.error = problem(error)
            this.close()
            void session.refresh().catch(() => {})
          }
          throw error
        })
        .finally(() => {
          this.#opening = null
          if (!this.active) this.#leave()
        })
      await this.#opening
      if (!this.active) throw new Failure('left')
    }
  }

  async #ask<T>(path: string, body?: object, retry = true): Promise<T> {
    await this.#open()
    if (!this.active) throw new Failure('left')
    const part = body instanceof Blob
    const stop = new AbortController()
    const abort = () => stop.abort()
    this.#stop.signal.addEventListener('abort', abort)
    const timer = setTimeout(abort, part ? 15 * 60_000 : 30_000)
    try {
      const reply = await fetch('/api' + this.#path + path, {
        method: part ? 'PUT' : body ? 'POST' : 'GET',
        body: part ? body : body ? JSON.stringify(body) : undefined,
        headers: !part && body ? { 'content-type': 'application/json' } : {},
        signal: stop.signal,
      })
      if (!this.active) throw new Failure('left')
      if (reply.status === 401 && retry) {
        this.#until = 0
        return this.#ask(path, body, false)
      }
      if (!reply.ok) throw new Failure(reply.status === 403 ? 'forbidden' : 'no_answer', reply.status)
      return reply.status === 204 ? undefined as T : await reply.json()
    } finally {
      clearTimeout(timer)
      this.#stop.signal.removeEventListener('abort', abort)
    }
  }

  #show(incoming: Message[], reconcile = false): void {
    if (!this.active) return
    const all = new Map(this.messages.map((message) => [message.seq, message]))
    for (const message of incoming) all.set(message.seq, message)
    const ordered = [...all.values()].sort((a, b) => a.seq - b.seq)
    // On reconnect a live event can arrive before the latest page. A gap must still
    // have an earlier-page button, even if the last event is already on screen.
    let first = Math.max(0, ordered.length - this.#window)
    if (reconcile) {
      for (let i = ordered.length - 1; i > first; i--) {
        if (ordered[i]!.seq > ordered[i - 1]!.seq + 1) first = i
      }
    }
    this.messages = ordered.slice(first)
  }

  async history(before?: number): Promise<void> {
    const { messages } = await this.#ask<{ messages: Message[] }>('messages' + (before ? '?before=' + before : ''))
    if (!this.active) return
    if (before) this.#window += PAGE
    this.#show(messages, true)
  }

  #pause(): void {
    clearTimeout(this.#timer)
    this.#socket?.close()
    this.#socket = null
    this.connected = false
  }

  #again(): void {
    this.#pause()
    if (!this.active || document.hidden) return
    const wait = Math.min(30_000, 1000 * 2 ** this.#tries++) + Math.random() * 500
    this.#timer = setTimeout(() => this.connect(), wait)
  }

  async connect(): Promise<void> {
    this.#pause()
    if (document.hidden || !this.active) return
    try {
      await this.#open()
      if (this.#socket || document.hidden || !this.active) return
      const url = new URL('/api' + this.#path + 'socket', location.href)
      url.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:'
      const socket = this.#socket = new WebSocket(url)
      const current = () => this.active && socket === this.#socket
      socket.onmessage = (event) => {
        if (!current()) return
        const data = JSON.parse(event.data)
        if (data?.type === 'message') this.#show([data.message])
      }
      socket.onopen = async () => {
        if (!current()) return
        try {
          await this.history()
          if (!current()) return
          clearTimeout(this.#timer)
          this.connected = true
          this.error = ''
          this.#tries = 0
          this.#timer = setTimeout(() => this.connect(), Math.max(1, this.#until - Date.now()))
        } catch {
          if (current()) this.#again()
        }
      }
      socket.onclose = () => {
        if (!current()) return
        if (!this.connected) void this.history().catch(() => {})
        this.#again()
      }
      this.#timer = setTimeout(() => this.#again(), 30_000)
    } catch (error) {
      if (!this.active) return
      this.error = problem(error)
      this.#again()
    }
  }

  close(): void {
    this.#stop.abort()
    this.#pause()
    this.messages = []
    if (!this.#opening) this.#leave()
  }

  #leave(): void {
    void fetch('/api' + this.#path + 'leave', { method: 'POST', keepalive: true }).catch(() => {})
  }

  async send(draft: Draft): Promise<void> {
    for (let attempt = 0; ; attempt++) {
      try {
        await this.#send(draft)
        return
      } catch (error) {
        const status = error instanceof Failure ? error.status : 0
        if (!this.active || attempt >= 3 || (status > 0 && status < 500 && ![408, 429].includes(status))) throw error
        await new Promise<void>((resolve) => setTimeout(resolve, 1000 * 2 ** attempt + Math.random() * 500))
      }
    }
  }

  async #send({ id, text, media }: Draft): Promise<void> {
    this.progress = 0
    if (!media) {
      this.#show([await this.#ask<Message>('messages', { id, text })])
      return
    }
    const { parts, complete } = await this.#ask<{ parts: number[]; complete: boolean }>('uploads', {
      id, text, mime: media.type, size: media.size,
    })
    if (!complete) {
      for (let offset = 0, part = 1; offset < media.size; offset += PART, part++) {
        if (!parts.includes(part)) await this.#ask(`uploads/${id}/${part}`, media.slice(offset, offset + PART))
        this.progress = Math.min(99, Math.floor((offset + PART) * 100 / media.size))
      }
    }
    this.#show([await this.#ask<Message>(`uploads/${id}/complete`, {})])
    this.progress = 100
  }
}
