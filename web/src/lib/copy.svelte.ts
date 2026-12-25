/**
 * Every product with its prices and stock, kept on the phone, so that a search answers while
 * the finger is still on the key. The server says what changed since the last time.
 */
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

/** After this long without the server, prices are too old to be shown. */
const TOO_OLD = 7 * 86_400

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

type Get = <T>(path: string) => Promise<T>

class Copy {
  goods = $state.raw<Goods | null>(null)
  as_of = $state(0)
  busy = $state(false)
  /** Whether the last attempt to bring it up to date did not work. */
  failed = $state(false)
  #mark: Mark | null = null
  /** What there is so far, which is not shown before it is complete. */
  #held: Goods | null = null
  #person = ''
  #opened = false
  /** Grows when somebody leaves, so that work begun for them stops. */
  #turn = 0
  #next = 0
  /** Whether this tab still writes. What is stored always belongs to the mark beside it. */
  #keeps = true

  /** Reads what the phone kept of this person's goods. */
  async open(person: string): Promise<void> {
    if (this.#opened && this.#person === person) return
    this.#opened = true
    this.#person = person
    const turn = this.#turn
    try {
      const mark = await read<Mark | undefined>('marks', (store) => store.get('copy'))
      if (turn !== this.#turn || !mark) return
      if (mark.person !== person || tooOld(mark) || !mark.short_names) return await this.#clear()
      const goods = new Goods()
      const [products, stock] = await Promise.all([
        read<Copied[]>('products', (store) => store.getAll()),
        read<{ row: Row }[]>('stock', (store) => store.getAll()),
      ])
      goods.take({ products, stock: stock.map(({ row }) => row), short_names: mark.short_names })
      if (turn !== this.#turn) return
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
    }
  }

  /** Whether only the changes are missing, which is little. */
  get started(): boolean {
    return this.#mark?.complete ?? false
  }

  /**
   * Fetches what changed. The first time that is everything, and also after the server was
   * restarted. That is large, so then it only goes on when `whole` allows it.
   */
  async update(get: Get, whole: boolean): Promise<void> {
    if (this.busy || Date.now() < this.#next) return
    this.busy = true
    const turn = this.#turn
    /** A new list is built beside the old one, which stays in use until the new one is complete. */
    let anew: Page[] | null = null
    try {
      // Without it the goods are of no use, and they are much larger.
      await loadSearch()
      if (turn !== this.#turn) return
      for (;;) {
        const after = anew?.at(-1)?.after ?? this.#mark?.after ?? ''
        const page = await get<Page>(`/copy?after=${encodeURIComponent(after)}`)
        if (turn !== this.#turn) return
        if (page.anew && this.started && !whole) {
          // The server searches from now on, until somebody asks for the list.
          this.goods = null
          this.#held = null
          this.#mark = null
          return
        }
        if (page.anew && this.goods) anew = []
        if (anew) {
          anew.push(page)
          if (page.more) continue
          const all = {
            ...page,
            anew: true,
            products: anew.flatMap(({ products }) => products),
            stock: anew.flatMap(({ stock }) => stock),
            short_names: anew.reduce<ShortName[] | undefined>((names, { short_names }) => short_names ?? names, undefined),
          }
          await this.#take(all, turn)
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
      // The server looks for changes at most this often.
      this.#next = Date.now() + 5_000
    } catch (error) {
      if (turn === this.#turn) this.failed = true
      throw error
    } finally {
      if (turn === this.#turn) this.busy = false
    }
  }

  async #take(page: Page, turn: number): Promise<void> {
    const before = this.#mark
    const mark = { after: page.after, as_of: page.as_of, person: this.#person, complete: !page.more, short_names: page.short_names ?? before?.short_names ?? [] }
    if (this.#keeps) {
      try {
        const kept = await save(page, mark, before, () => turn === this.#turn)
        if (turn !== this.#turn) return
        this.#keeps = kept
      } catch {
        // The phone is full. What is stored still fits its mark, so it is only older.
        if (turn !== this.#turn) return
        this.#keeps = false
      }
    }
    if (page.anew || !this.#held) this.#held = new Goods()
    this.#mark = mark
    this.#held.take(page)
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
      const mark = await read<Mark | undefined>('marks', (store) => store.get('copy'))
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
    this.#keeps = true
    this.goods = null
    this.busy = false
    this.failed = false
  }

  async wipe(): Promise<void> {
    this.close()
    await this.#clear()
  }
}

const tooOld = (mark: Mark) => Date.now() / 1000 - mark.as_of > TOO_OLD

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

async function read<T>(name: StoreName, ask: (store: IDBObjectStore) => IDBRequest): Promise<T> {
  const store = (await database()).transaction(name).objectStore(name)
  return new Promise((resolve, reject) => {
    const request = ask(store)
    request.onsuccess = () => resolve(request.result as T)
    request.onerror = () => reject(request.error)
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
 * Stores a page together with its mark, or nothing. `false` if another tab has written meanwhile:
 * changes only fit what they are changes of.
 */
async function save(page: Page, mark: Mark, before: Mark | null, wanted: () => boolean): Promise<boolean> {
  const all = (await database()).transaction(STORES, 'readwrite')
  return new Promise((resolve, reject) => {
    let fits = true
    all.oncomplete = () => resolve(fits)
    all.onabort = () => reject(all.error)
    const marks = all.objectStore('marks')
    const asked = marks.get('copy')
    asked.onsuccess = () => {
      const stored = asked.result as Mark | undefined
      fits = wanted() && (page.anew || (stored?.person === mark.person && stored.after === before?.after))
      if (!fits) return
      const [products, stock] = [all.objectStore('products'), all.objectStore('stock')]
      if (page.anew) {
        products.clear()
        stock.clear()
      }
      for (const product of page.products) products.put(product, product.id)
      for (const row of page.stock) stock.put({ row }, `${row[0]}-${row[1]}`)
      marks.put(mark, 'copy')
    }
  })
}

export const copy = new Copy()
