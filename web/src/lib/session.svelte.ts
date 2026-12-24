/** Who is signed in. Leaving wipes everything the phone kept, and being signed out by the server the figures. */
import { ask, Failure } from './api.ts'
import { copy } from './copy.svelte.ts'
import { forgetAll, keep } from './kept.ts'
import { dayAgo, now } from './show.ts'

export type Me = {
  user_id: number
  username: string
  owner: boolean
  shop_id: number | null
  can_see_totals: boolean
  can_see_profit: boolean
  can_see_all_vouchers: boolean
  can_see_costs: boolean
  can_see_other_shops_stock: boolean
  can_change_prices: boolean
}
export type Shop = { id: number; code: string; name: string; default_price_level: number }

export const profitOf = (date: string) => `/reports/profit?from=${date}&to=${date}`

type Saved = { token: string; me: Me; shops: Shop[]; allowed: number[] | null }

const WHO = 'who'
const NAME = 'name'

function saved(): Saved | null {
  try {
    return JSON.parse(localStorage.getItem(WHO) ?? 'null')
  } catch {
    return null
  }
}

function write(name: string, value: string | null): void {
  try {
    if (value === null) localStorage.removeItem(name)
    else localStorage.setItem(name, value)
  } catch {
    // The person then signs in again next time.
  }
}

class Session {
  #saved = $state.raw<Saved | null>(saved())
  /** Why the sign-in page is shown, if the server ended the session. */
  ended = $state(false)

  get me(): Me | null {
    return this.#saved?.me ?? null
  }
  get shops(): Shop[] {
    return this.#saved?.shops ?? []
  }
  get token(): string | null {
    return this.#saved?.token ?? null
  }
  /** The shops a person with several can change to. */
  get choices(): Shop[] {
    const allowed = this.#saved?.allowed
    return allowed ? this.shops.filter((shop) => allowed.includes(shop.id)) : []
  }
  get shop(): Shop | null {
    return this.shops.find((shop) => shop.id === this.me?.shop_id) ?? null
  }
  /** Whose goods the phone keeps: what may be seen depends on the person and the shop. */
  get person(): string {
    return `${this.me?.user_id}-${this.me?.shop_id}-${this.me?.can_see_other_shops_stock}`
  }
  get lastName(): string {
    try {
      return localStorage.getItem(NAME) ?? ''
    } catch {
      return ''
    }
  }

  #set(next: Saved | null): void {
    this.#saved = next
    write(WHO, next && JSON.stringify(next))
  }

  async signIn(username: string, password: string): Promise<void> {
    let allowed: number[] | null = null
    let reply: { token: string }
    try {
      reply = await ask('POST', '/login', null, { username, password })
    } catch (error) {
      if (!(error instanceof Failure) || error.code !== 'choose_a_shop') throw error
      // Somebody who works in several shops starts in the first and can change it at the top.
      allowed = (error.detail as { shop_ids: number[] }).shop_ids
      reply = await ask('POST', '/login', null, { username, password, shop_id: allowed[0] })
    }
    await this.#enter(reply.token, allowed)
    write(NAME, username)
  }

  async #enter(token: string, allowed: number[] | null): Promise<void> {
    // Asked together, because each trip costs more than the answer. Who may not see the first
    // page's figures is refused, and gets another page.
    const path = profitOf(dayAgo(0))
    const [me, shops, profit] = await Promise.all([
      ask<Me>('GET', '/me', token),
      ask<Shop[]>('GET', '/shops', token),
      ask('GET', path, token).catch(() => null),
    ])
    forgetAll()
    if (profit) keep(path, profit, now())
    copy.close()
    this.ended = false
    this.#set({ token, me, shops, allowed })
  }

  /** Rights can change while someone is signed in. */
  async refresh(): Promise<void> {
    const before = this.#saved
    if (!before) return
    const [me, shops] = await Promise.all([this.get<Me>('/me'), this.get<Shop[]>('/shops')])
    if (this.#saved !== before) return
    const same = JSON.stringify([me, shops]) === JSON.stringify([before.me, before.shops])
    if (!same) this.#set({ ...before, me, shops })
  }

  async changeShop(shop_id: number): Promise<void> {
    const before = this.#saved
    if (!before) return
    const reply = await this.#send<{ token: string }>('POST', '/switch-shop', { shop_id })
    await this.#enter(reply.token, before.allowed)
  }

  get<T>(path: string): Promise<T> {
    return this.#send('GET', path)
  }

  /** An answer for someone who has left meanwhile is thrown away. */
  async #send<T>(method: 'GET' | 'POST', path: string, body?: unknown): Promise<T> {
    const token = this.token
    if (!token) throw new Failure('unauthorized', 401)
    try {
      const answer = await ask<T>(method, path, token, body)
      if (this.token !== token) throw new Failure('left', 401)
      return answer
    } catch (error) {
      if (error instanceof Failure && error.status === 401 && this.token === token) {
        // The goods stay for when this person signs in again, which is every day.
        this.#leave()
        copy.close()
        this.ended = true
      }
      throw error
    }
  }

  signOut(): void {
    const token = this.token
    this.#leave()
    void copy.wipe()
    // Without internet the server ends it by itself after some hours.
    if (token) void ask('POST', '/logout', token).catch(() => {})
  }

  #leave(): void {
    this.#set(null)
    forgetAll()
  }
}

export const session = new Session()
