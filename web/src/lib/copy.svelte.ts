/**
 * Every product with its prices and stock, kept on the phone, so that a search answers while
 * the finger is still on the key. The server says what changed since the last time.
 */
import { Failure } from './api.ts'
import { loadSearch, newSearch, type Search, type ShortName } from './search.ts'
import { code } from './text.ts'

type Units = { id: number; code: string; name: string; sale_unit: string; units: number }
export type Product = {
  id: number
  code: string
  barcode?: string | null
  name: string
  brand?: string | null
  group?: string | null
  sale_unit: string
  active: boolean
  photo_url?: string | null
  prices: Record<string, number>
  base?: Units | null
}
type Copied = Product & { search_text: string }
/** Product, shop, quantity, and what is on its way there. */
type Row = [number, number, number, number]
export type Page = { after: string; more: boolean; anew: boolean; as_of: number; short_names?: ShortName[]; products: Copied[]; stock: Row[] }

export type InShop = { shop_id: number; qty: number; coming: number }
export type Found = { product: Product; stock: InShop[] }

type Mark = { after: string; as_of: number; person: string; complete: boolean; short_names: ShortName[] }
/**
 * The mark as it is stored: how many texts there are, how long they are together, how long the
 * last one is, and how long all of them were when they held nothing twice.
 */
type Kept = Mark & { texts: number; size: number; last: number; whole: number }

/** After this long without the server, prices are too old to be shown. */
const TOO_OLD = 7 * 86_400

/** Changes are put into the last text until it is this long, so that there are never many. */
const SHORT = 50_000
/** As much as the server puts into one answer. */
const PRODUCTS = 800
const ROWS = 8_000

/** The goods themselves, apart from where they are kept. */
export class Goods {
  #products = new Map<number, Copied>()
  #stock = new Map<number, Map<number, [number, number]>>()
  #search: Search | null = null
  /** Which product is at each place of the search. */
  #places: number[] = []
  #shortNames: ShortName[] = []
  /** What the search has not been told yet. */
  #told = { goods: false, shortNames: false }

  get size(): number {
    return this.#products.size
  }

  take({ products, stock, short_names }: Pick<Page, 'products' | 'stock' | 'short_names'>): void {
    for (const product of products) {
      const old = this.#products.get(product.id)
      // Prices change often, and the search does not look at them.
      if (!old || old.search_text !== product.search_text || old.name !== product.name || old.code !== product.code || old.brand !== product.brand || old.active !== product.active)
        this.#told.goods = false
      this.#products.set(product.id, product)
    }
    if (short_names) {
      this.#shortNames = short_names
      this.#told.shortNames = false
    }
    for (const [product, shop, qty, coming] of stock) {
      let shops = this.#stock.get(product)
      if (!shops) this.#stock.set(product, (shops = new Map()))
      shops.set(shop, [qty, coming])
    }
  }

  /** All of it as texts to be kept, made one at a time. */
  *texts(): Generator<string> {
    let products: Copied[] = []
    for (const product of this.#products.values()) {
      if (products.push(product) < PRODUCTS) continue
      yield text(products, [])
      products = []
    }
    let stock: Row[] = []
    for (const [product, shops] of this.#stock) {
      for (const [shop, [qty, coming]] of shops) stock.push([product, shop, qty, coming])
      if (stock.length < ROWS) continue
      yield text([], stock)
      stock = []
    }
    if (products.length || stock.length) yield text(products, stock)
  }

  /** Has to be done before `find`, and again after `take`. */
  async prepare(): Promise<void> {
    if (!this.#search) {
      const search = await newSearch()
      // Somebody else may have waited for one too, and has given it the goods.
      this.#search ??= search
    }
    if (!this.#told.goods) {
      const sorted = [...this.#products.values()].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : a.id - b.id))
      this.#search.takeGoods(sorted)
      this.#places = sorted.map(({ id }) => id)
    }
    if (!this.#told.shortNames) this.#search.takeShortNames(this.#shortNames)
    this.#told = { goods: true, shortNames: true }
  }

  /** The same products in the same order as `GET /products?q=`. */
  find(query: string, withInactive: boolean, limit: number): Copied[] {
    const scanned = code(query).toLowerCase()
    const all = this.#places.map((id) => this.#products.get(id)!)
    const exact = all.filter((product) => product.code.toLowerCase() === scanned || product.barcode?.toLowerCase() === scanned)
    if (exact.length) return exact.slice(0, limit)
    return (this.#search?.find(query, withInactive, limit) ?? []).map((place) => all[place]!)
  }

  /** A packing has as many full packs as its pieces make. */
  inShops(product: Product, shops: number[]): InShop[] {
    const held = this.#stock.get(product.base?.id ?? product.id)
    const units = product.base?.units ?? 1
    return shops.map((shop_id) => {
      const [qty, coming] = held?.get(shop_id) ?? [0, 0]
      return { shop_id, qty: Math.floor(qty / units), coming: Math.floor(coming / units) }
    })
  }
}

/** Several of these with a comma between them are a text too. */
const text = (products: Copied[], stock: Row[]) => JSON.stringify([products, stock])

type Get = <T>(path: string) => Promise<T>

class Copy {
  goods = $state.raw<Goods | null>(null)
  as_of = $state(0)
  busy = $state(false)
  /** Whether it is known what the phone kept. Nothing is fetched before. */
  ready = $state(false)
  /** Whether the last attempt to bring it up to date did not work. */
  failed = $state(false)
  /** With what is stored, as long as this tab writes. */
  #mark: Mark | Kept | null = null
  /** What there is so far, which is not shown before it is complete. */
  #held: Goods | null = null
  #person = ''
  #opened = false
  /** Whether this browser cannot run the search, so that trying again is of no use. */
  #helpless = false
  /** Grows when somebody leaves, so that work begun for them stops. */
  #turn = 0
  #next = 0
  /** Whether somebody asked for the whole list, which then may also come over a slow line. */
  #wanted = false
  /** How long to leave the server alone after a copy that got nowhere, and until when. */
  #pause = 0
  #again = 0
  /** Whether this tab still writes. What is stored always belongs to the mark beside it. */
  #keeps = true

  /** Reads what the phone kept of this person's goods. */
  async open(person: string): Promise<void> {
    if (this.#opened && this.#person === person) return
    // Work begun for the one before must not go on under this name.
    if (this.#opened) this.close()
    this.#opened = true
    this.#person = person
    const turn = this.#turn
    try {
      const fits = (mark: Mark) => mark.person === form(person) && !tooOld(mark)
      const { mark, goods } = await load(fits)
      if (turn !== this.#turn || !mark) return
      if (!fits(mark)) return await this.#clear()
      this.#mark = mark
      this.#held = goods
      if (!mark.complete) return
      await goods.prepare()
      if (turn !== this.#turn) return
      this.goods = goods
      this.as_of = mark.as_of
    } catch {
      // Some browsers keep nothing in private windows, and old ones cannot run the search. The
      // server is asked instead.
    } finally {
      if (turn === this.#turn) this.ready = true
    }
  }

  /** Whether only the changes are missing, which is little. */
  get started(): boolean {
    return this.#mark?.complete ?? false
  }

  /** Whether a copy stopped in the middle, so that somebody still waits for it. */
  get cut(): boolean {
    return this.failed && !this.goods && !this.#helpless
  }

  /** Fetches everything because somebody asked for it. */
  async ask(get: Get): Promise<void> {
    this.#wanted = true
    this.#pause = 0
    await this.update(get, true)
  }

  /** Goes on with a copy that stopped in the middle, but not over a slow line that nobody chose. */
  async retry(get: Get, good: boolean): Promise<void> {
    if (this.cut && (good || this.#wanted) && Date.now() >= this.#again) await this.update(get, true)
  }

  /**
   * Fetches what changed. The first time that is everything, and also after the server was
   * restarted. That is large, so then it only goes on when `whole` allows it.
   */
  async update(get: Get, whole: boolean): Promise<void> {
    if (!this.ready || this.busy || Date.now() < this.#next) return
    this.busy = true
    const turn = this.#turn
    /** A new list is built beside the old one, which stays in use until the new one is complete. */
    let anew: { goods: Goods; after: string; short_names?: ShortName[] } | null = null
    try {
      // Without it the goods are of no use, and they are much larger.
      await loadSearch()
      if (turn !== this.#turn) return
      for (;;) {
        const after = anew?.after ?? this.#mark?.after ?? ''
        const page = await get<Page>(`/copy?after=${encodeURIComponent(after)}`)
        if (turn !== this.#turn) return
        if (page.anew && this.started && !whole) {
          // The server searches from now on, until somebody asks for the list.
          this.goods = null
          this.#held = null
          this.#mark = null
          this.failed = false
          return
        }
        if (page.anew && this.goods) anew = { goods: new Goods(), after: '' }
        if (anew) {
          anew.goods.take(page)
          anew.short_names = page.short_names ?? anew.short_names
          anew.after = page.after
          if (page.more) continue
          await this.#keep(anew.goods.texts(), this.#marked({ ...page, short_names: anew.short_names }), null, turn)
          if (turn !== this.#turn) return
          this.#held = anew.goods
          break
        }
        await this.#take(page, turn)
        if (turn !== this.#turn) return
        if (!page.more) break
      }
      await this.#held?.prepare()
      if (turn !== this.#turn) return
      this.goods = this.#held
      this.as_of = this.#mark?.as_of ?? 0
      this.failed = false
      this.#wanted = false
      // The server looks for changes at most this often.
      this.#next = Date.now() + 5_000
      await this.#tidy(turn)
    } catch (error) {
      this.#helpless = error instanceof Failure && error.code === 'old_browser'
      if (turn === this.#turn) {
        this.failed = true
        this.#pause = Math.min(Math.max(this.#pause * 2, 10_000), 160_000)
        this.#again = Date.now() + this.#pause
      }
      throw error
    } finally {
      if (turn === this.#turn) this.busy = false
    }
  }

  async #take(page: Page, turn: number): Promise<void> {
    const texts = page.products.length || page.stock.length ? [text(page.products, page.stock)] : []
    await this.#keep(texts.values(), this.#marked(page), page.anew ? null : this.#mark, turn)
    if (turn !== this.#turn) return
    if (page.anew || !this.#held) this.#held = new Goods()
    this.#held.take(page)
    this.#pause = 0
  }

  #marked(page: Page): Mark {
    return { after: page.after, as_of: page.as_of, person: form(this.#person), complete: !page.more, short_names: page.short_names ?? this.#mark?.short_names ?? [] }
  }

  /** Goes on to `mark`, and stores what belongs to it if that is still possible. */
  async #keep(texts: Iterator<string>, mark: Mark, before: Mark | null, turn: number, again = false): Promise<void> {
    let kept: Kept | null = null
    if (this.#keeps) {
      try {
        kept = await save(texts, mark, before, again, () => turn === this.#turn)
      } catch {
        // The phone is full. What is stored still fits its mark, so it is only older.
      }
    }
    if (turn !== this.#turn) return
    this.#keeps = kept !== null
    this.#mark = kept ?? mark
  }

  /** Changes replace nothing in the texts before them. When they are many, all is stored again. */
  async #tidy(turn: number): Promise<void> {
    const mark = this.#mark
    if (!mark || !('texts' in mark) || !this.#held) return
    if (mark.size - mark.whole > Math.max(mark.whole / 2, SHORT)) await this.#keep(this.#held.texts(), mark, mark, turn, true)
  }

  async #clear(): Promise<void> {
    this.#mark = null
    this.#held = null
    this.goods = null
    try {
      await write((store) => {
        for (const name of STORES) store(name).clear()
      })
    } catch {
      // Nothing was kept.
    }
  }

  /** Deletes goods that nobody came back for. */
  async expire(): Promise<void> {
    try {
      const { mark } = await load(() => false)
      if (!this.#opened && mark && tooOld(mark)) await this.#clear()
    } catch {
      // Nothing was kept.
    }
  }

  /** Puts the goods out of sight. The same person finds them again after signing in. */
  close(): void {
    this.#turn++
    this.#opened = false
    this.#person = ''
    this.#mark = null
    this.#held = null
    this.#next = 0
    this.#wanted = false
    this.#pause = 0
    this.#again = 0
    this.#keeps = true
    this.goods = null
    this.ready = false
    this.busy = false
    this.failed = false
  }

  async wipe(): Promise<void> {
    this.close()
    await this.#clear()
  }
}

const tooOld = (mark: Mark) => Date.now() / 1000 - mark.as_of > TOO_OLD

/**
 * Names whose goods these are, and how they are stored. An app that stores them differently, or
 * did so before, takes them for somebody else's and deletes them.
 */
const form = (person: string) => `texts ${person}`

/** The texts are in `products`, by number. `stock` is only used by the app as it was before. */
const STORES = ['products', 'stock', 'marks'] as const
type StoreName = (typeof STORES)[number]
let opening: Promise<IDBDatabase> | null = null

function database(): Promise<IDBDatabase> {
  opening ??= new Promise<IDBDatabase>((resolve, reject) => {
    const request = indexedDB.open('goods', 1)
    request.onupgradeneeded = () => STORES.forEach((name) => request.result.createObjectStore(name))
    request.onsuccess = () => resolve(request.result)
    request.onerror = () => reject(request.error)
  }).catch((error) => {
    opening = null
    throw error
  })
  return opening
}

/**
 * Reads the mark, and the goods if it `fits`, as they were at one moment. One text at a time, so
 * that a finger never waits for long.
 */
async function load(fits: (mark: Mark) => boolean): Promise<{ mark?: Kept; goods: Goods }> {
  const all = (await database()).transaction(STORES)
  return new Promise((resolve, reject) => {
    let mark: Kept | undefined
    const goods = new Goods()
    all.oncomplete = () => resolve({ mark, goods })
    all.onabort = () => reject(all.error)
    const next = (at: number) => {
      if (at === mark!.texts) return
      const asked = all.objectStore('products').get(at)
      asked.onsuccess = () => {
        // The phone fetches the next one while this one is unpacked.
        next(at + 1)
        for (const [products, stock] of JSON.parse(`[${asked.result}]`)) goods.take({ products, stock })
      }
    }
    const asked = all.objectStore('marks').get('copy')
    asked.onsuccess = () => {
      mark = asked.result
      if (!mark || !fits(mark)) return
      goods.take({ products: [], stock: [], short_names: mark.short_names })
      next(0)
    }
  })
}

async function write(work: (store: (name: StoreName) => IDBObjectStore) => void): Promise<void> {
  const all = (await database()).transaction(STORES, 'readwrite')
  return new Promise((resolve, reject) => {
    all.oncomplete = () => resolve()
    all.onabort = () => reject(all.error)
    work((name) => all.objectStore(name))
  })
}

/**
 * Stores texts together with their mark, or nothing. They are added to what is there, or take its
 * place if there is nothing `before` them or it is stored `again`. `null` if another tab has
 * written meanwhile: changes only fit what they are changes of.
 */
async function save(texts: Iterator<string>, mark: Mark, before: Mark | null, again: boolean, wanted: () => boolean): Promise<Kept | null> {
  const all = (await database()).transaction(STORES, 'readwrite')
  return new Promise((resolve, reject) => {
    let kept: Kept | null = null
    all.oncomplete = () => resolve(kept)
    all.onabort = () => reject(all.error)
    const [products, marks] = [all.objectStore('products'), all.objectStore('marks')]
    const asked = marks.get('copy')
    asked.onsuccess = () => {
      const stored = asked.result as Kept | undefined
      if (!wanted() || (before && (stored?.person !== before.person || stored.after !== before.after))) return
      const clean = !stored || !before || again
      if (clean) for (const name of STORES) all.objectStore(name).clear()
      const now: Kept = clean ? { ...mark, texts: 0, size: 0, last: 0, whole: 0 } : { ...stored, ...mark }
      const put = (text: string) => {
        now.size += text.length - now.last
        now.last = text.length
        // The next one is made when this one is stored, so that a finger never waits for long.
        products.put(text, now.texts - 1).onsuccess = next
      }
      const next = () => {
        const { value, done } = texts.next()
        if (done) {
          if (mark.complete) now.whole ||= now.size
          marks.put(now, 'copy')
        } else if (now.last && now.last + value.length < SHORT) {
          const last = products.get(now.texts - 1)
          last.onsuccess = () => put(`${last.result},${value}`)
        } else {
          now.texts++
          now.last = 0
          put(value)
        }
      }
      kept = now
      next()
    }
  })
}

export const copy = new Copy()
