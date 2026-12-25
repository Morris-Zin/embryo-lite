import 'fake-indexeddb/auto'
import { IDBFactory } from 'fake-indexeddb'
import { beforeEach, expect, it, vi } from 'vitest'
import program from '../search/target/wasm32-unknown-unknown/release/search.wasm?url&inline'

const real = fetch

/** One phone: several tabs share what it keeps. */
let stored: Map<string, string>
type Reply = [number, unknown] | Promise<[number, unknown]>
let server: (method: string, path: string, token: string | undefined) => Reply
let calls: string[]

beforeEach(() => {
  stored = new Map()
  calls = []
  const storage = {
    getItem: (name: string) => stored.get(name) ?? null,
    setItem: (name: string, value: string) => (stored.set(name, value), Object.assign(storage, { [name]: value })),
    removeItem: (name: string) => (stored.delete(name), delete (storage as Record<string, unknown>)[name]),
  }
  for (const name of ['getItem', 'setItem', 'removeItem']) Object.defineProperty(storage, name, { enumerable: false })
  vi.stubGlobal('localStorage', storage)
  vi.stubGlobal('indexedDB', new IDBFactory())
  vi.stubGlobal('fetch', async (address: string, init: RequestInit) => {
    if (address.endsWith('.wasm')) return real(program)
    const token = new Headers(init.headers).get('authorization')?.slice(7)
    calls.push(`${init.method} ${address.slice(4)} ${token ?? ''}`.trim())
    const [status, body] = await server(init.method!, address.slice(4), token)
    return new Response(JSON.stringify(body), { status })
  })
  server = usual
})

const me = (token = '') => ({ user_id: token[0] === 'x' ? 1 : 2, username: token[0], owner: false, shop_id: Number(token[1]), can_see_profit: true, today: '2026-12-24' })
const usual = (_: string, path: string, token?: string): Reply => {
  if (path === '/login') return [200, { token: 'x1' }]
  if (path === '/switch-shop') return [200, { token: 'x2' }]
  if (path === '/me') return [200, me(token)]
  if (path === '/shops') return [200, [{ id: 1 }, { id: 2 }]]
  return [200, { of: token, path }]
}
/** A tab of its own, with everything the page holds in memory. */
async function tab() {
  vi.resetModules()
  const { session } = await import('../src/lib/session.svelte.ts')
  const { Live } = await import('../src/lib/live.svelte.ts')
  const { copy } = await import('../src/lib/copy.svelte.ts')
  return { session, Live, copy }
}
const later = () => {
  let done!: (reply: [number, unknown]) => void
  return { reply: new Promise<[number, unknown]>((resolve) => (done = resolve)), done: (...reply: [number, unknown]) => done(reply) }
}
const settle = () => new Promise((done) => setTimeout(done, 20))
const seen = () => [...stored.keys()].filter((name) => name.startsWith('seen:'))

it('shows no late answer under another question', async () => {
  const { session, Live } = await tab()
  await session.signIn('x', 'p')
  const slow = later()
  server = (method, path, token) => (path === '/month' ? slow.reply : usual(method, path, token))
  const live = new Live<{ path: string }>()
  live.open('/today')
  await settle()
  live.open('/month')
  live.open('/today')
  slow.done(200, { path: '/month' })
  await settle()
  expect([live.value?.path, live.loading]).toEqual(['/today', false])
})

it('stays signed out when somebody leaves while the shop changes', async () => {
  const { session } = await tab()
  await session.signIn('x', 'p')
  const slow = later()
  server = (method, path, token) => (path === '/me' && token === 'x2' ? slow.reply : usual(method, path, token))
  const change = session.changeShop(2).catch((error) => error.code)
  await settle()
  session.signOut()
  slow.done(200, me('x2'))
  expect(await change).toBe('left')
  expect([session.token, stored.has('who'), seen()]).toEqual([null, false, []])
  expect(calls).toContain('POST /logout x2')
})

it('does not take the end of the old token for the end of the session', async () => {
  const { session } = await tab()
  await session.signIn('x', 'p')
  const [slow, old] = [later(), later()]
  server = (method, path, token) => (path === '/switch-shop' ? slow.reply : path === '/old' ? old.reply : usual(method, path, token))
  const asked = session.get('/old').catch((error) => error.code)
  await settle()
  const change = session.changeShop(2)
  const during = session.get<{ of: string }>('/during')
  old.done(401, { error: 'unauthorized' })
  await settle()
  slow.done(200, { token: 'x2' })
  await change
  expect([await asked, (await during).of, session.token, session.ended]).toEqual(['left', 'x2', 'x2', false])
})

it('wipes every figure when rights change, but not when only the day does', async () => {
  const { session, Live } = await tab()
  await session.signIn('x', 'p')
  new Live().open('/reports/debts')
  await settle()
  server = (method, path, token) => (path === '/me' ? [200, { ...me(token), today: '2026-12-25' }] : usual(method, path, token))
  await session.refresh()
  expect(seen().length).toBe(2)
  server = (method, path, token) => (path === '/me' ? [200, { ...me(token), can_see_profit: false }] : usual(method, path, token))
  await session.refresh()
  expect([seen(), session.me?.can_see_profit]).toEqual([[], false])
})

it('lets an old tab neither end nor read the session of another one', async () => {
  const old = await tab()
  await old.session.signIn('x', 'p')
  server = (method, path, token) => (path === '/login' ? [200, { token: 'y2' }] : token === 'x1' ? [401, { error: 'unauthorized' }] : usual(method, path, token))
  const other = await tab()
  other.session.signOut()
  await other.session.signIn('y', 'p')
  await old.session.get('/reports/debts').catch(() => {})
  expect(JSON.parse(stored.get('who')!).token).toBe('y2')
  expect([old.session.token, other.session.token]).toEqual(['y2', 'y2'])
  expect(seen().every((name) => name.startsWith('seen:2-2-'))).toBe(true)
})

// The copy of the goods.
type Page = { short_names?: [string, string][]; after: string; more: boolean; anew: boolean; as_of: number; products: unknown[]; stock: number[][] }
const now = Math.floor(Date.now() / 1000)
const page = (after: string, ids: number[], more: Partial<Page> = {}): Page => ({
  after, more: false, anew: false, as_of: now, products: ids.map((id) => ({ id, name: `n${id}`, code: `c${id}`, active: true, prices: {}, search_text: `n${id}\nc${id}` })), stock: ids.map((id) => [id, 1, id, 0]), ...(more.anew ? { short_names: [] } : {}), ...more,
})
const from = (...pages: (Page | Error)[]) => {
  const asked: string[] = []
  const get = async <T>(path: string) => {
    asked.push(decodeURIComponent(path.split('after=')[1]!))
    const next = pages.shift()
    if (!next || next instanceof Error) throw next ?? new Error('asked too often')
    return next as T
  }
  return { get, asked }
}

it('goes on with a first copy that was interrupted', async () => {
  const first = await tab()
  await first.copy.open('x')
  await expect(first.copy.update(from(page('1', [1], { anew: true, more: true }), new Error('gone')).get, true)).rejects.toThrow('gone')
  expect([first.copy.goods, first.copy.failed, first.copy.cut]).toEqual([null, true, true])
  const second = await tab()
  await second.copy.open('x')
  expect(second.copy.goods).toBeNull()
  const { get, asked } = from(page('2', [2]))
  await second.copy.update(get, true)
  expect([asked, second.copy.goods?.size, second.copy.failed]).toEqual([['1'], 2, false])
  // Without opening the app again as well.
  const rest = from(page('2', [2]))
  await first.copy.update(rest.get, false)
  expect([rest.asked, first.copy.goods?.size, first.copy.cut]).toEqual([['1'], 2, false])
})

it('fetches nothing while it still reads what the phone kept', async () => {
  const first = await tab()
  await first.copy.open('x')
  await first.copy.update(from(page('1', [1, 2], { anew: true })).get, true)
  const { copy } = await tab()
  const { get, asked } = from(page('2', [3]))
  await copy.update(get, true)
  const opening = copy.open('x')
  await copy.update(get, true)
  expect([asked, copy.ready]).toEqual([[], false])
  await opening
  await copy.update(get, true)
  expect([asked, copy.ready, copy.goods?.size]).toEqual([['1'], true, 3])
  copy.close()
  expect(copy.ready).toBe(false)
})

it('keeps the goods of two people in two tabs apart', async () => {
  const x = await tab()
  await x.copy.open('x')
  await x.copy.update(from(page('x1', [1, 2, 3], { anew: true })).get, true)
  const y = await tab()
  await y.copy.open('y')
  await y.copy.update(from(page('y1', [1], { anew: true })).get, true)
  vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 6_000)
  await x.copy.update(from(page('x2', [4])).get, true)
  vi.restoreAllMocks()
  expect(x.copy.goods?.size).toBe(4)
  const again = await tab()
  await again.copy.open('y')
  expect(again.copy.goods?.size).toBe(1)
  const other = await tab()
  await other.copy.open('x')
  expect(other.copy.goods).toBeNull()
})

it('leaves an older but whole copy when the phone is full', async () => {
  const { copy } = await tab()
  await copy.open('x')
  await copy.update(from(page('1', [1, 2], { anew: true })).get, true)
  const put = vi.spyOn((await import('fake-indexeddb')).IDBObjectStore.prototype, 'put').mockImplementationOnce(() => {
    throw new DOMException('full', 'QuotaExceededError')
  })
  let time = Date.now()
  vi.spyOn(Date, 'now').mockImplementation(() => (time += 6_000))
  await copy.update(from(page('2', [3])).get, true)
  await copy.update(from(page('3', [4])).get, true)
  put.mockRestore()
  vi.restoreAllMocks()
  expect(copy.goods?.size).toBe(4)
  const again = await tab()
  await again.copy.open('x')
  const { get, asked } = from(page('3', [3, 4]))
  await again.copy.update(get, true)
  expect([asked, again.copy.goods?.size]).toEqual([['1'], 4])
})

it('keeps the old list until a new one is complete, and starts none on a slow line', async () => {
  const { copy } = await tab()
  await copy.open('x')
  await copy.update(from(page('1', [1, 2], { anew: true })).get, true)
  let time = Date.now()
  vi.spyOn(Date, 'now').mockImplementation(() => (time += 6_000))
  await copy.update(from(page('n1', [7], { anew: true, more: true }), new Error('gone')).get, true).catch(() => {})
  expect(copy.goods?.size).toBe(2)
  const { get, asked } = from(page('n1', [7], { anew: true, more: true }), page('n2', [8]))
  await copy.update(get, true)
  expect([asked, copy.goods?.size, copy.goods?.find('n1', false, 9)]).toEqual([['1', 'n1'], 2, []])
  await copy.update(from(page('m1', [9], { anew: true, more: true })).get, false)
  expect([copy.goods, copy.started, copy.cut]).toEqual([null, false, false])
  vi.restoreAllMocks()
})

it('keeps the short names with the goods, and asks the server while the search is missing', async () => {
  const { copy } = await tab()
  await copy.open('x')
  const usualFetch = fetch
  vi.stubGlobal('fetch', async () => new Response('', { status: 404 }))
  const { get } = from(page('1', [1, 2], { anew: true, short_names: [['two', 'n2']] }), page('2', [3]))
  await expect(copy.update(get, true)).rejects.toThrow('no_answer')
  expect([copy.goods, copy.failed]).toEqual([null, true])
  vi.stubGlobal('fetch', usualFetch)
  await copy.update(get, true)
  let time = Date.now()
  vi.spyOn(Date, 'now').mockImplementation(() => (time += 6_000))
  await copy.update(get, true)
  vi.restoreAllMocks()
  const found = (goods: typeof copy.goods) => goods?.find('two', false, 1).map(({ id }) => id)
  expect(found(copy.goods)).toEqual([2])
  const again = await tab()
  await again.copy.open('x')
  expect([again.copy.goods?.size, found(again.copy.goods)]).toEqual([3, [2]])
})

it('replaces the short names, also with a new list and when all is stored again', async () => {
  const { copy } = await tab()
  await copy.open('x')
  const ids = Array.from({ length: 900 }, (_, at) => at + 1)
  await copy.update(from(page('1', ids, { anew: true, short_names: [['first', 'n2']] })).get, true)
  let time = Date.now()
  vi.spyOn(Date, 'now').mockImplementation(() => (time += 6_000))
  const found = async () => {
    const again = await tab()
    await again.copy.open('x')
    const asked = ['first', 'second', 'third'].map((word) => [copy, again.copy].map(({ goods }) => goods!.find(word, false, 1)[0]?.id))
    return asked
  }
  expect(await found()).toEqual([[2, 2], [undefined, undefined], [undefined, undefined]])
  // Only the names, and then so many changes that all is stored again.
  await copy.update(from(page('2', [], { short_names: [['second', 'n3']] })).get, true)
  expect(await found()).toEqual([[undefined, undefined], [3, 3], [undefined, undefined]])
  await copy.update(from(page('3', ids)).get, true)
  expect(await found()).toEqual([[undefined, undefined], [3, 3], [undefined, undefined]])
  // Of a new list, only the first answer has them.
  await copy.update(from(page('n1', [3], { anew: true, more: true, short_names: [['third', 'n4']] }), page('n2', [4])).get, true)
  expect(await found()).toEqual([[undefined, undefined], [undefined, undefined], [4, 4]])
  vi.restoreAllMocks()
})

it('goes on once the search is there, also without a new copy', async () => {
  const first = await tab()
  await first.copy.open('x')
  await first.copy.update(from(page('1', [1, 2], { anew: true })).get, true)
  const { copy } = await tab()
  const usualFetch = fetch
  vi.stubGlobal('fetch', () => Promise.reject(new TypeError('offline')))
  await copy.open('x')
  expect([copy.goods, copy.started]).toEqual([null, true])
  let answer!: () => void
  const line = new Promise<void>((resolve) => (answer = resolve))
  vi.stubGlobal('fetch', async (address: string, init: RequestInit) => (await line, usualFetch(address, init)))
  const other = await tab()
  const opening = other.copy.open('x')
  await settle()
  const updating = other.copy.update(from(page('1', [])).get, true)
  answer()
  await Promise.all([opening, updating])
  expect(other.copy.goods?.find('n', false, 9).length).toBe(2)
  await copy.update(from(page('1', [])).get, false)
  expect(copy.goods?.find('n', false, 9).length).toBe(2)
})

it('fetches no goods that it could not search', async () => {
  const { copy } = await tab()
  await copy.open('x')
  vi.stubGlobal('fetch', async () => new Response('no program'))
  const { get, asked } = from()
  await expect(copy.update(get, true)).rejects.toThrow('old_browser')
  expect([asked, copy.busy, copy.failed, copy.cut]).toEqual([[], false, true, false])
})

it('deletes goods that are too old, also when nobody signs in', async () => {
  const { copy } = await tab()
  await copy.open('x')
  await copy.update(from(page('1', [1], { anew: true, as_of: now - 8 * 86_400 })).get, true)
  const again = await tab()
  await again.copy.expire()
  await again.copy.open('x')
  expect(again.copy.goods).toBeNull()
})

/** What the phone holds, by store. */
async function stores(change?: (store: (name: string) => IDBObjectStore) => void): Promise<Record<string, unknown[]>> {
  const names = ['products', 'stock', 'marks']
  const db = await new Promise<IDBDatabase>((done) => {
    const asked = indexedDB.open('goods', 1)
    asked.onupgradeneeded = () => names.forEach((name) => asked.result.createObjectStore(name))
    asked.onsuccess = () => done(asked.result)
  })
  const all = db.transaction(names, 'readwrite')
  change?.((name) => all.objectStore(name))
  const asked = names.map((name) => all.objectStore(name).getAll())
  await new Promise((done) => (all.oncomplete = done))
  db.close()
  return Object.fromEntries(names.map((name, at) => [name, asked[at]!.result]))
}
/** The goods as the app stored them before: one record for each product and each shop. */
const storeAsBefore = () =>
  stores((store) => {
    for (const name of ['products', 'stock', 'marks']) store(name).clear()
    store('products').put(page('', [1]).products[0], 1)
    store('stock').put({ row: [1, 1, 5, 0] }, '1-1')
    store('marks').put({ after: '1', as_of: now, person: 'x', complete: true }, 'copy')
  })

it('deletes what the app stored before, and begins again', async () => {
  await storeAsBefore()
  const { copy } = await tab()
  await copy.open('x')
  expect(copy.goods).toBeNull()
  expect(await stores()).toEqual({ products: [], stock: [], marks: [] })
  const { get, asked } = from(page('1', [1, 2], { anew: true }))
  await copy.update(get, true)
  expect([asked, copy.goods?.size]).toEqual([[''], 2])
})

it('adds nothing to what a tab with the app as it was before has stored', async () => {
  const { copy } = await tab()
  await copy.open('x')
  await copy.update(from(page('1', [1, 2], { anew: true })).get, true)
  await storeAsBefore()
  vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 6_000)
  await copy.update(from(page('2', [3])).get, true)
  vi.restoreAllMocks()
  expect(copy.goods?.size).toBe(3)
  expect([(await stores()).products!.length, (await stores()).stock!.length]).toEqual([1, 1])
  // Neither app takes the goods of the other for its own.
  const again = await tab()
  await again.copy.open('x')
  expect(again.copy.goods).toBeNull()
  await again.copy.update(from(page('1', [1], { anew: true })).get, true)
  expect((await stores()).marks).not.toMatchObject([{ person: 'x' }])
})

it('stores neither ever more nor many small pieces, and finds the same after thousands of changes', async () => {
  let seed = 7
  const pick = (below: number) => (seed = (seed * 1103515245 + 12345) & 0x7fffffff) % below
  const products = new Map<number, unknown>()
  const stock = new Map<number, number>()
  const ids = Array.from({ length: 900 }, (_, at) => at + 1)
  /** Changes with new names and stock for these products. */
  const change = (after: string, ids: number[], more = {}) => {
    const next = page(after, ids, more)
    next.products = ids.map((id) => ({ id, name: `n${id}.${pick(1e6)}`, code: `c${id}`, active: true, prices: {}, search_text: `n${id}` }))
    next.stock = ids.map((id) => [id, 1, pick(1e6), 0])
    ids.forEach((id, at) => (products.set(id, next.products[at]), stock.set(id, next.stock[at]![2]!)))
    return next
  }
  let { copy } = await tab()
  await copy.open('x')
  await copy.update(from(change('0', ids, { anew: true })).get, true)
  const whole = JSON.stringify((await stores()).products).length
  let time = Date.now()
  vi.spyOn(Date, 'now').mockImplementation(() => (time += 6_000))
  for (let round = 1; round <= 400; round++) {
    if (round % 40 === 0) {
      ;({ copy } = await tab())
      await copy.open('x')
    }
    const { get, asked } = from(change(`${round}`, Array.from({ length: 1 + pick(20) }, () => 1 + pick(1000))))
    await copy.update(get, true)
    expect(asked).toEqual([`${round - 1}`])
  }
  vi.restoreAllMocks()
  const kept = (await stores()).products!
  expect(kept.length).toBeLessThan(12)
  expect(JSON.stringify(kept).length).toBeLessThan(2 * whole)
  const again = await tab()
  await again.copy.open('x')
  for (const { goods } of [copy, again.copy]) {
    expect(goods!.size).toBe(products.size)
    for (const [id, product] of products) {
      expect(goods!.find(`c${id}`, true, 1)).toEqual([product])
      expect(goods!.inShops(product as never, [1])).toEqual([{ shop_id: 1, qty: stock.get(id), coming: 0 }])
    }
  }
})

it('leaves everything as it was when it is stopped while it stores all again', async () => {
  const ids = Array.from({ length: 900 }, (_, at) => at + 1)
  const { copy } = await tab()
  await copy.open('x')
  await copy.update(from(page('1', ids, { anew: true })).get, true)
  const { IDBObjectStore } = await import('fake-indexeddb')
  const real = IDBObjectStore.prototype.put
  let cleared = false
  vi.spyOn(IDBObjectStore.prototype, 'clear').mockImplementationOnce(function (this: IDBObjectStore) {
    cleared = true
    return this.clear()
  })
  let puts = 0
  vi.spyOn(IDBObjectStore.prototype, 'put').mockImplementation(function (this: IDBObjectStore, ...given: unknown[]) {
    if (cleared && ++puts === 2) throw new DOMException('full', 'QuotaExceededError')
    return real.apply(this, given as never)
  } as never)
  vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 6_000)
  await copy.update(from(page('2', [...ids, 901])).get, true)
  vi.restoreAllMocks()
  expect([puts, copy.failed]).toEqual([2, false])
  const again = await tab()
  await again.copy.open('x')
  const { get, asked } = from(page('2', []))
  await again.copy.update(get, true)
  expect([asked, again.copy.goods?.size]).toEqual([['2'], 901])
})

it('saves no order in the shop that somebody changes to while its photo is sent', async () => {
  const { session } = await tab()
  const { Order, Page } = await import('../src/lib/pages.svelte.ts')
  const { prepare } = await import('../src/lib/order.ts')
  await session.signIn('x', 'p')
  const [photo, slow] = [later(), later()]
  server = (method, path, token) => (path === '/photos' ? photo.reply : path === '/switch-shop' ? slow.reply : usual(method, path, token))
  const pen = { id: 7, code: 'P7', name: 'Pen A', sale_unit: 'ခု', purchase_unit: 'ခု', units_per_purchase_unit: 1, active: true, exact: false, points: 1000 }
  const line = prepare(1, { text: 'Pen A', qty: 2, unit: null, available: null, crossed_out: false }, [pen])
  const order = new Order('A', [line], new Page(new Blob()))
  const saving = order.save().catch((error) => error.code)
  await settle()
  const change = session.changeShop(2)
  photo.done(200, { id: 40 })
  await settle()
  slow.done(200, { token: 'x2' })
  await change
  expect(await saving).toBe('left')
  expect(calls.some((call) => call.startsWith('POST /orders'))).toBe(false)
})

it('goes on with a copy by itself only over a good line or when somebody asked for it', async () => {
  let time = Date.now()
  vi.spyOn(Date, 'now').mockImplementation(() => time)
  const { copy } = await tab()
  await copy.open('x')
  const broken = () => from(page('1', [1], { anew: true, more: true }), new Error('gone')).get
  await copy.update(broken(), true).catch(() => {})
  time += 15_000
  const slow = from(page('2', [2]))
  await copy.retry(slow.get, false)
  expect([copy.cut, slow.asked]).toEqual([true, []])
  await copy.ask(from(new Error('gone')).get).catch(() => {})
  await copy.retry(slow.get, false)
  expect(slow.asked).toEqual([])
  time += 15_000
  await copy.retry(slow.get, false)
  expect([copy.goods?.size, slow.asked]).toEqual([2, ['1']])
  vi.restoreAllMocks()
})

it('leaves a server alone for longer each time that it cannot be reached', async () => {
  let time = Date.now()
  vi.spyOn(Date, 'now').mockImplementation(() => time)
  const { copy } = await tab()
  await copy.open('x')
  const tries: number[] = []
  const get = () => (tries.push(time), Promise.reject(new Error('gone')))
  await copy.update(get, true).catch(() => {})
  for (const end = time + 15 * 60_000; time < end; time += 15_000) await copy.retry(get, true).catch(() => {})
  const waits = tries.slice(1).map((at, before) => (at - tries[before]!) / 1000)
  expect(waits).toEqual([15, 30, 45, 90, 165, 165, 165, 165])
  vi.restoreAllMocks()
})

it("never shows or stores one person's goods under the name of the next", async () => {
  const fill = async () => {
    const { copy } = await tab()
    await copy.open('x all')
    await copy.update(from(page('all', [1, 2, 3], { anew: true })).get, true)
  }
  // The rights change while the phone still reads.
  await fill()
  const { copy } = await tab()
  await Promise.all([copy.open('x all'), copy.open('x own')])
  expect([copy.goods, copy.started, copy.ready]).toEqual([null, false, true])
  // The rights change while an answer is on its way, which comes sooner or later.
  for (let wait = 0; wait < 7; wait++) {
    await fill()
    const { copy } = await tab()
    await copy.open('x all')
    let done!: (page: unknown) => void
    const going = copy.update((() => new Promise((answer) => (done = answer))) as never, true)
    await settle()
    const next = copy.open('x own')
    for (let turn = 0; turn < wait; turn++) await new Promise((go) => setTimeout(go))
    done(page('more', [3]))
    await Promise.all([next, going])
    expect([copy.goods, copy.started]).toEqual([null, false])
    const later = await tab()
    await later.copy.open('x own')
    expect(later.copy.goods).toBeNull()
  }
})
