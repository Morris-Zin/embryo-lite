/** The order pages that somebody is checking. They stay while other pages of the app are open. */
import { Failure } from './api.ts'
import { choose, prepare, ready, toSave, typedOrder, type Choice, type Line, type ReadLine, type ReadOrder, type Suggested } from './order.ts'
import { session } from './session.svelte.ts'

export type Customer = { id: number; name: string; phone: string }

/** Long enough for a model to read a full page. */
const READING = 90_000
/** The largest photo takes half a minute on a weak line. */
const SENDING = 90_000
/** How many texts the server takes at once. */
const AT_ONCE = 100
/** Refused before the server looks whether it was saved: signed out, not allowed, too slow, too often. */
const UNSEEN = [401, 403, 408, 429]
/** Larger than this, a phone sends for long and nothing is read better. */
const LONGEST_SIDE = 2000
/** The server keeps no larger photo. */
const LARGEST = 1_500_000

/** The photo of a page. The server keeps it once, for all the orders on it. */
export class Page {
  readonly #photo: Blob
  #sent: Promise<number> | null = null
  #id: number | null = null
  /** The last try did not work, so an order can be saved without it if somebody says so. */
  failed = $state(false)

  constructor(photo: Blob) {
    this.#photo = photo
  }

  /** Its number. Whoever saves an order hears about it when the photo cannot be sent. */
  async id(): Promise<number> {
    this.#sent ??= session.post<{ id: number }>('/photos', this.#photo, { patience: SENDING, token: session.token }).then(({ id }) => id)
    const sent = this.#sent
    try {
      const id = await sent
      if (this.#sent === sent) {
        this.#id = id
        this.failed = false
      }
      return id
    } catch (error) {
      if (this.#sent === sent) this.#sent = null
      if (!(error instanceof Failure) || error.status === 401 || error.code === 'left') throw error
      this.failed = true
      throw new Failure('photo_not_sent')
    }
  }

  /** The server does not have it any more, so the next order sends it again, unless another one did. */
  gone(id: number | null): void {
    if (id !== this.#id) return
    this.#sent = null
    this.failed = true
  }
}

export class Order {
  written = $state('')
  customer = $state.raw<Customer | null>(null)
  lines = $state.raw<Line[]>([])
  /** `sent` has no answer yet: it can be saved already, so only the same may be sent again. */
  state = $state<'open' | 'sending' | 'sent' | 'saved'>('open')
  number = $state(0)
  readonly #key = crypto.randomUUID()
  /** What was sent and may be saved. */
  #body: unknown = null
  #photo: number | null = null
  /** Somebody wanted it saved, and its photo could not be sent. */
  #unsaved = false
  readonly page: Page | null
  /** Somebody chose to save it although the photo could not be sent. */
  bare = $state(false)

  constructor(written: string, lines: Line[], page: Page | null = null) {
    this.written = written
    this.lines = lines
    this.page = page
  }

  get open(): number {
    return this.lines.filter((line) => !ready(line)).length
  }
  get complete(): boolean {
    return this.open === 0 && this.lines.some(({ kept }) => kept) && (this.customer !== null || this.written.trim() !== '')
  }

  change(key: number, next: (line: Line) => Line): void {
    if (this.state === 'open') this.lines = this.lines.map((line) => (line.key === key ? next(line) : line))
  }
  /** Somebody from the list, or `null` and the name as it is written. */
  of(customer: Customer | null, written = this.written): void {
    if (this.state === 'open') [this.customer, this.written] = [customer, written]
  }
  /** It may be saved already, and only this page knows its key. */
  get waiting(): boolean {
    return this.state === 'sending' || this.state === 'sent'
  }
  /** Whoever wanted it saved may not have seen yet that it was not. */
  get kept(): boolean {
    return this.waiting || this.#unsaved
  }
  choose(key: number, product: Choice): void {
    this.change(key, (line) => choose(line, product))
  }

  /** Nothing is saved while the photo cannot be sent, unless it is left out on purpose. */
  async save(withPhoto = true): Promise<void> {
    if (!this.complete || this.state === 'sending' || this.state === 'saved') return
    const again = this.state === 'sent'
    this.state = 'sending'
    // The photo takes a while. The order must not go to the shop that somebody changes to meanwhile.
    const { token } = session
    try {
      if (!this.#body) {
        this.#photo = this.page && withPhoto ? await this.page.id() : null
        this.#body = toSave(this.lines, this.customer, this.written, this.#photo)
        this.bare = this.page !== null && this.#photo === null
      }
      const { id } = await session.post<{ id: number }>('/orders', this.#body, { key: this.#key, token })
      this.number = id
      this.state = 'saved'
      this.#unsaved = false
    } catch (error) {
      // Refused means that nothing was saved, so it can be changed. When an earlier try may have
      // been saved, that is only so if the server got as far as looking for it.
      const status = error instanceof Failure ? error.status : 0
      const code = error instanceof Failure ? error.code : ''
      const refused = code === 'photo_not_sent' || status >= 400 && status < 500 && !(again && UNSEEN.includes(status))
      this.state = refused ? 'open' : 'sent'
      if (refused) this.#body = null
      this.#unsaved = code === 'photo_not_sent' || code === 'unknown_photo'
      if (code === 'unknown_photo') this.page?.gone(this.#photo)
      throw error
    }
  }
}

class Pages {
  #person = ''
  /** What is being looked up. Anything else that ends then is too late. */
  #work: object | null = null
  /** Orders that were not saved, or without an answer, for whoever comes back to them. */
  readonly #left = new Map<string, Order[]>()
  photo = $state('')
  busy = $state(false)
  orders = $state.raw<Order[] | null>(null)

  /** Another person or shop starts without the pages of the one before. */
  open(person: string): void {
    if (this.#person === person) return
    const kept = this.orders?.filter((order) => order.kept) ?? []
    if (kept.length) this.#left.set(this.#person, kept)
    this.clear()
    this.#person = person
    this.orders = this.#left.get(person) ?? null
    this.#left.delete(person)
  }

  /** Another photo would lose an order that may be saved already. */
  get waiting(): boolean {
    return this.orders?.some((order) => order.waiting) ?? false
  }

  clear(): void {
    this.#work = null
    if (this.photo) URL.revokeObjectURL(this.photo)
    this.photo = ''
    this.busy = false
    this.orders = null
  }

  /** An order that somebody typed or copied. No model sees it. */
  async write(value: string): Promise<void> {
    const order = typedOrder(value)
    if (!order.lines.length) return
    this.clear()
    const mine = (this.#work = {})
    this.busy = true
    try {
      const checked = await check([order])
      if (this.#work === mine) this.orders = checked
    } finally {
      if (this.#work === mine) this.busy = false
    }
  }

  async read(file: File): Promise<void> {
    this.clear()
    const mine = (this.#work = {})
    const { token, person } = session
    const current = () => this.#work === mine && this.#person === person && session.person === person && session.token === token
    this.busy = true
    try {
      const photo = await smaller(file)
      if (!current()) return
      this.photo = URL.createObjectURL(photo)
      const { orders } = await session.post<{ orders: ReadOrder[] }>('/order-page', photo, { patience: READING, token })
      if (!current()) return
      const page = new Page(photo)
      const checked = await check(orders, page, current)
      if (!current()) return
      // It goes now, so that nobody waits for it when saving.
      if (orders.length) page.id().catch(() => {})
      this.orders = checked
    } catch (error) {
      if (current()) throw error
    } finally {
      if (this.#work === mine) {
        if (current()) this.busy = false
        else this.clear()
      }
    }
  }
}

/** The products are looked up, so that a person can check the orders. */
async function check(orders: ReadOrder[], page: Page | null = null, current?: () => boolean): Promise<Order[]> {
  const found = await look(orders.flatMap(({ lines }) => lines), current)
  let key = 0
  return orders.map(({ customer, lines }) => new Order(customer ?? '', lines.map((line) => prepare(key, line, found[key++]!)), page))
}

/** Likely products for each line. What the reader recognised comes first. */
export async function look(lines: ReadLine[], current?: () => boolean): Promise<Choice[][]> {
  const { token } = session
  const known = [...new Set(lines.flatMap(({ code }) => (code ? [code] : [])))]
  const texts = [...lines.map(({ text }) => text), ...known]
  const found: Choice[][] = []
  for (let from = 0; from < texts.length; from += AT_ONCE) {
    if (current && !current()) throw new Failure('left')
    const some = texts.slice(from, from + AT_ONCE)
    try {
      found.push(...(await session.post<Choice[][]>('/products/likely', { texts: some, most: 5 }, { token })))
    } catch (error) {
      if (!(error instanceof Failure) || error.status === 401 || error.code === 'left') throw error
      // The page was read and paid for. The person can still search for these.
      found.push(...some.map(() => []))
    }
  }
  return lines.map(({ code }, at) => {
    const first = code ? found[lines.length + known.indexOf(code)]?.find((choice) => choice.code === code) : undefined
    const others = found[at]!
    if (!first) return others
    // Its points say how well it fits the text, and not its own code.
    const { exact = false, points = 0 } = others.find(({ id }) => id === first.id) ?? {}
    return [{ ...first, exact, points }, ...others.filter(({ id }) => id !== first.id)]
  })
}

export function find(text: string): Promise<Choice[]> {
  return session.get<Choice[]>(`/products?q=${encodeURIComponent(text)}`)
}

/** What is here of these goods, what sells best, and what this customer took before. */
export async function suggest(words: string, customer: Customer | null): Promise<Suggested[]> {
  const buyer = customer ? `&customer_id=${customer.id}` : ''
  return (await session.get<{ products: Suggested[] }>(`/assorted?q=${encodeURIComponent(words)}${buyer}`)).products
}

/** The photo upright and small enough to send. */
export async function smaller(file: File): Promise<Blob> {
  const image = new Image()
  const address = URL.createObjectURL(file)
  try {
    image.src = address
    await image.decode()
    const scale = Math.min(1, LONGEST_SIDE / Math.max(image.naturalWidth, image.naturalHeight))
    const canvas = document.createElement('canvas')
    canvas.width = Math.round(image.naturalWidth * scale)
    canvas.height = Math.round(image.naturalHeight * scale)
    canvas.getContext('2d')!.drawImage(image, 0, 0, canvas.width, canvas.height)
    for (const quality of [0.85, 0.7, 0.5]) {
      const photo = await new Promise<Blob | null>((done) => canvas.toBlob(done, 'image/jpeg', quality))
      if (photo && photo.size <= LARGEST) return photo
    }
  } catch {
    // Not a picture, or one that this browser cannot open.
  } finally {
    URL.revokeObjectURL(address)
  }
  throw new Failure('not_a_photo')
}

export const pages = new Pages()
