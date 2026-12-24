/**
 * Every product with its prices and stock, kept on the phone, so that a search answers while
 * the finger is still on the key. The server says what changed since the last time.
 */
import { code, words } from './text.ts'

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
export type Page = { after: string; more: boolean; anew: boolean; as_of: number; products: Copied[]; stock: Row[] }

export type InShop = { shop_id: number; qty: number; coming: number }
export type Found = { product: Product; stock: InShop[] }

type Mark = { after: string; as_of: number; person: string; complete: boolean }

/** After this long without the server, prices are too old to be shown. */
const TOO_OLD = 7 * 86_400

/** The goods themselves, apart from where they are kept. */
export class Goods {
  #products = new Map<number, Copied>()
  #stock = new Map<number, Map<number, [number, number]>>()
  #sorted: Copied[] | null = null

  get size(): number {
    return this.#products.size
  }

  take(products: Copied[], stock: Row[]): void {
    for (const product of products) this.#products.set(product.id, product)
    if (products.length) this.#sorted = null
    for (const [product, shop, qty, coming] of stock) {
      let shops = this.#stock.get(product)
      if (!shops) this.#stock.set(product, (shops = new Map()))
      shops.set(shop, [qty, coming])
    }
  }

  /** The same products in the same order as `GET /products?q=`. */
  find(query: string, withInactive: boolean, limit: number): Copied[] {
    const scanned = code(query).toLowerCase()
    this.#sorted ??= [...this.#products.values()].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : a.id - b.id))
    const exact = this.#sorted.filter(
      (product) => product.code.toLowerCase() === scanned || product.barcode?.toLowerCase() === scanned,
    )
    if (exact.length) return exact
    const wanted = words(query)
    const found: Copied[] = []
    for (const product of this.#sorted) {
      if (!product.active && !withInactive) continue
      if (!wanted.every((word) => product.search_text.includes(word))) continue
      found.push(product)
      if (found.length === limit) break
    }
    return found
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
  #mark: Mark | null = null
  /** What there is so far, which is not shown before it is complete. */
  #held: Goods | null = null
  #person = ''
  #opened = false
  /** Grows when somebody leaves, so that work begun for them stops. */
  #turn = 0
  #next = 0

  /** Reads what the phone kept of this person's goods. */
  async open(person: string): Promise<void> {
    if (this.#opened && this.#person === person) return
    this.#opened = true
    this.#person = person
    const turn = this.#turn
    try {
      const mark = await read<Mark | undefined>('marks', (store) => store.get('copy'))
      if (turn !== this.#turn || !mark) return
      if (mark.person !== person || Date.now() / 1000 - mark.as_of > TOO_OLD) return await this.#clear()
      const goods = new Goods()
      const [products, stock] = await Promise.all([
        read<Copied[]>('products', (store) => store.getAll()),
        read<{ row: Row }[]>('stock', (store) => store.getAll()),
      ])
      goods.take(products, stock.map(({ row }) => row))
      if (turn !== this.#turn) return
      this.#mark = mark
      this.#held = goods
      if (!mark.complete) return
      this.goods = goods
      this.as_of = mark.as_of
    } catch {
      // Some browsers keep nothing in private windows. The server is asked instead.
    }
  }

  /** Whether only the changes are missing, which is little. */
  get started(): boolean {
    return this.goods !== null
  }

  /** Fetches what changed. The first time that is everything. */
  async update(get: Get): Promise<void> {
    if (this.busy || Date.now() < this.#next) return
    this.busy = true
    const turn = this.#turn
    try {
      for (;;) {
        const page = await get<Page>(`/copy?after=${encodeURIComponent(this.#mark?.after ?? '')}`)
        if (turn !== this.#turn) return
        if (page.anew) await this.#clear()
        const mark = { after: page.after, as_of: page.as_of, person: this.#person, complete: !page.more }
        await this.#save(page, mark)
        if (turn !== this.#turn) return await this.#clear()
        this.#mark = mark
        this.#held ??= new Goods()
        this.#held.take(page.products, page.stock)
        if (!page.more) break
      }
      this.goods = this.#held
      this.as_of = this.#mark?.as_of ?? 0
      // The server looks for changes at most this often.
      this.#next = Date.now() + 5_000
    } finally {
      if (turn === this.#turn) this.busy = false
    }
  }

  async #save(page: Page, mark: Mark): Promise<void> {
    try {
      await write((store) => {
        for (const product of page.products) store('products').put(product, product.id)
        for (const row of page.stock) store('stock').put({ row }, `${row[0]}-${row[1]}`)
        store('marks').put(mark, 'copy')
      })
    } catch {
      // It then lives only as long as the page.
    }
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

  /** Puts the goods out of sight. The same person finds them again after signing in. */
  close(): void {
    this.#turn++
    this.#opened = false
    this.#person = ''
    this.#mark = null
    this.#held = null
    this.#next = 0
    this.goods = null
    this.busy = false
  }

  async wipe(): Promise<void> {
    this.close()
    await this.#clear()
  }
}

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

export const copy = new Copy()
