/**
 * Stands in for the server in the version built with `vite build --mode demo`, which anyone can
 * try without one. Its answers were recorded by dev/record.mjs from made-up shops. Not part of
 * the real app.
 */
import type { Page } from './lib/copy.svelte.ts'
import type { Debt, ShopProfit, Voucher } from './lib/reports.ts'
import type { Me, Shop } from './lib/session.svelte.ts'
import { dayAgo, now } from './lib/show.ts'

/** Days and times are kept as how long ago they were, so that the demo is always about today. */
type Recorded = {
  people: Record<string, { me: Me; shop_ids: number[] }>
  shops: Shop[]
  copy: Page
  days: { profit: ShopProfit[]; counts: number[] }[]
  vouchers: (Omit<Voucher, 'date' | 'created_at'> & { ago: number; part: number; shop_id: number })[]
  debts: (Omit<Debt, 'oldest'> & { ago: number })[]
}

/** About what a phone waits for a server in a neighbouring country. */
const TRIP = 150

export function pretend(): void {
  let loading: Promise<Recorded> | null = null
  const real = window.fetch.bind(window)
  window.fetch = async (input, init) => {
    const address = String(input)
    if (!address.startsWith('/api')) return real(input, init)
    loading ??= real('data.json').then((reply) => reply.json())
    const [recorded] = await Promise.all([loading, new Promise((done) => setTimeout(done, TRIP))])
    const token = new Headers(init?.headers).get('authorization')?.slice(7) ?? ''
    const [status, answer] = reply(recorded, address.slice(4), token, init?.body ? JSON.parse(String(init.body)) : {})
    return new Response(JSON.stringify(answer), { status })
  }
}

function reply(all: Recorded, address: string, token: string, body: { username?: string; shop_id?: number }): [number, unknown] {
  const { pathname, searchParams } = new URL(address, 'https://demo.invalid')
  const no = (status: number, error: string, detail: unknown = null): [number, unknown] => [status, { error, detail }]
  if (pathname === '/login') {
    const name = body.username?.trim().toLowerCase() ?? ''
    const person = all.people[name]
    if (!person) return no(401, 'wrong_login')
    if (person.shop_ids.length > 1 && !body.shop_id) return no(422, 'choose_a_shop', { shop_ids: person.shop_ids })
    return [200, { token: `${name}/${body.shop_id ?? person.shop_ids[0] ?? ''}` }]
  }
  const [name = '', place] = token.split('/')
  const person = all.people[name]
  if (!person) return no(401, 'unauthorized')
  const own = place ? Number(place) : null
  const { me } = person
  const from = searchParams.get('from') ?? dayAgo(0)
  const to = searchParams.get('to') ?? from
  const only = me.owner ? Number(searchParams.get('shop_id')) || null : own
  const inside = (ago: number) => dayAgo(ago) >= from && dayAgo(ago) <= to
  const chosen = all.days.filter((_, ago) => inside(ago))
  const shops = all.shops
    .map((shop, at) => {
      const sum = { shop_id: shop.id, shop: shop.name } as ShopProfit
      for (const field of Object.keys(all.days[0]!.profit[0]!) as (keyof ShopProfit)[])
        if (field !== 'shop' && field !== 'shop_id') sum[field] = chosen.reduce((total, day) => total + day.profit[at]![field], 0)
      return sum
    })
    .filter((shop) => !only || shop.shop_id === only)

  switch (pathname) {
    case '/logout':
      return [200, null]
    case '/switch-shop':
      return [200, { token: `${name}/${body.shop_id}` }]
    case '/me':
      return [200, { ...me, shop_id: own }]
    case '/shops':
      return [200, all.shops]
    case '/copy': {
      const stock = all.copy.stock.filter(([, shop]) => me.can_see_other_shops_stock || shop === own)
      const known = searchParams.get('after') === `demo-${token}`
      return [200, { ...all.copy, after: `demo-${token}`, anew: !known, as_of: now(), more: false, ...(known ? { products: [], stock: [] } : { stock }) }]
    }
    case '/reports/profit':
      return me.can_see_profit ? [200, { from, to, shops }] : no(403, 'forbidden')
    case '/reports/today': {
      const day = shops[0]!
      const vouchers = all.days[0]!.counts[all.shops.findIndex((shop) => shop.id === own)]
      return [200, { date: dayAgo(0), vouchers, sales_cents: day.net_sales_cents, returns_cents: 0, net_sales_cents: day.net_sales_cents, net_received_cents: day.net_received_cents, due_from_today_cents: day.net_sales_cents - day.net_received_cents, expenses_cents: day.expenses_cents }]
    }
    case '/reports/debts':
      return [200, all.debts.filter((debt) => me.owner || debt.shop_id === own).map((debt) => ({ ...debt, oldest: dayAgo(debt.ago) }))]
    case '/reports/sales-profit': {
      const before = Number(searchParams.get('before_id')) || Infinity
      const found = all.vouchers.filter((voucher) => inside(voucher.ago) && (!only || voucher.shop_id === only) && voucher.id < before)
      const sum = (field: 'net_sales_cents' | 'gross_profit_cents' | 'net_received_cents') => shops.reduce((sum, shop) => sum + shop[field], 0)
      const vouchers = chosen.reduce((sum, day) => sum + day.counts.reduce((sum, count, at) => sum + (!only || all.shops[at]!.id === only ? count : 0), 0), 0)
      const open = 8 * 3600 - 6.5 * 3600
      const page = found.slice(0, 100).map((voucher) => {
        const date = dayAgo(voucher.ago)
        const start = Date.parse(date) / 1000 + open
        const end = voucher.ago ? start + 11 * 3600 : Math.max(start + 3600, now())
        return { ...voucher, date, created_at: Math.floor(start + voucher.part * (end - start)) }
      })
      return [200, { from, totals: { vouchers, total_cents: sum('net_sales_cents'), due_cents: sum('net_sales_cents') - sum('net_received_cents'), returns_cents: 0, gross_profit_after_returns_cents: sum('gross_profit_cents') }, vouchers: page }]
    }
    default:
      return no(404, 'not_found')
  }
}
