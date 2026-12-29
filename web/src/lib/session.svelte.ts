/** Who is signed in. Leaving wipes everything the phone kept, and being signed out by the server the figures. */
import { ask, Failure, type More } from './api.ts'
import { copy } from './copy.svelte.ts'
import { forgetAll, keep } from './kept.ts'
import { dayAgo, now } from './show.ts'

export type Me = {
  user_id: number
  channels?: { shops: number[]; revision: string }
  username: string
  owner: boolean
  shop_id: number | null
  can_see_totals: boolean
  can_see_profit: boolean
  can_see_all_vouchers: boolean
  can_see_costs: boolean
  can_see_other_shops_stock: boolean
  can_change_prices: boolean
  can_handle_orders: boolean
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
  /** Settles when a change of shop that is under way has ended. */
  #changing: Promise<unknown> | null = null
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

  /** Follows what another tab did: all of them show the same person. */
  follow(): void {
    const next = saved()
    if (next?.token === this.token) return
    const person = this.person
    this.#saved = next
    if (this.person !== person) copy.close()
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
    await this.#enter(reply.token, allowed, null)
    write(NAME, username)
  }

  /** Begins with a new token, unless the person `before` it left meanwhile. */
  async #enter(token: string, allowed: number[] | null, before: string | null): Promise<void> {
    try {
      // Asked together, because each trip costs more than the answer. Who may not see the first
      // page's figures is refused, and gets another page.
      const path = profitOf(dayAgo(0))
      const [me, shops, profit] = await Promise.all([
        ask<Me>('GET', '/me', token).then(lasting),
        ask<Shop[]>('GET', '/shops', token),
        ask('GET', path, token).catch(() => null),
      ])
      if (this.token !== before) throw new Failure('left')
      forgetAll()
      copy.close()
      this.ended = false
      this.#set({ token, me, shops, allowed })
      if (profit) keep(`${this.person} ${path}`, profit, now())
    } catch (error) {
      this.#end(token)
      throw error
    }
  }

  /** Rights can change while someone is signed in. */
  async refresh(): Promise<void> {
    const before = this.#saved
    if (!before) return
    const [me, shops] = await Promise.all([this.get<Me>('/me').then(lasting), this.get<Shop[]>('/shops')])
    if (this.#saved !== before) return
    const changed = JSON.stringify(me) !== JSON.stringify(before.me)
    // Some of the figures may not be this person's to see any more.
    if (changed) forgetAll()
    if (changed || JSON.stringify(shops) !== JSON.stringify(before.shops)) this.#set({ ...before, me, shops })
  }

  async changeShop(shop_id: number): Promise<void> {
    const before = this.#saved
    if (!before || this.#changing) return
    const change = async () => {
      const reply = await ask<{ token: string }>('POST', '/switch-shop', before.token, { shop_id })
      await this.#enter(reply.token, before.allowed, before.token)
    }
    const changing = change()
    // The old token stops working before the new one is here. Until then nothing else is asked.
    this.#changing = changing.catch(() => {})
    try {
      await changing
    } catch (error) {
      if (error instanceof Failure && error.status === 401) this.#expire(before.token)
      throw error
    } finally {
      this.#changing = null
    }
  }

  get<T>(path: string): Promise<T> {
    return this.#ask('GET', path)
  }
  post<T>(path: string, body: unknown, more?: More): Promise<T> {
    return this.#ask('POST', path, body, more)
  }

  /** An answer for someone who has left meanwhile is thrown away. */
  async #ask<T>(method: 'GET' | 'POST', path: string, body?: unknown, more?: More): Promise<T> {
    await this.#changing
    const token = this.token
    if (more?.token !== undefined && more.token !== token) throw new Failure('left')
    if (!token) throw new Failure('unauthorized', 401)
    try {
      const answer = await ask<T>(method, path, token, body, more)
      if (this.token !== token) throw new Failure('left')
      return answer
    } catch (error) {
      if (!(error instanceof Failure) || error.status !== 401) throw error
      await this.#changing
      if (this.token !== token) throw new Failure('left')
      this.#expire(token)
      throw error
    }
  }

  signOut(): void {
    const token = this.token
    this.#leave()
    void copy.wipe()
    if (token) this.#end(token)
  }

  /** Without internet the server ends it by itself after some hours. */
  #end(token: string): void {
    void ask('POST', '/logout', token).catch(() => {})
  }

  /** The server does not know this token any more. */
  #expire(token: string): void {
    if (this.token !== token) return
    // Another tab can have gone on with a new one.
    if (saved()?.token !== token) this.follow()
    if (this.token !== token) return
    // The goods stay for when this person signs in again, which is every day.
    this.#leave()
    copy.close()
    this.ended = true
  }

  #leave(): void {
    this.#set(null)
    forgetAll()
  }
}

/** The date in it is of the moment, and nothing about the person. */
function lasting(me: Me & { today?: string }): Me {
  const { today: _, ...rest } = me
  return rest
}

export const session = new Session()

if (typeof addEventListener !== 'undefined') {
  addEventListener('storage', (event) => (event.key === WHO || event.key === null) && session.follow())
  addEventListener('pageshow', (event) => event.persisted && session.follow())
}
