import { beforeAll, describe, expect, it, vi } from 'vitest'
import program from '../search/target/wasm32-unknown-unknown/release/search.wasm?url&inline'
import { Goods, type Page } from '../src/lib/copy.svelte.ts'
import { allShops, profitLines, type ShopProfit } from '../src/lib/reports.ts'
import { clock, count, day, kyat, money, period } from '../src/lib/show.ts'
import { clean, code, words } from '../src/lib/text.ts'

const at = (time: string) => Date.parse(time) / 1000

describe('amounts and days', () => {
  it('shows cents only when there are any', () => {
    expect([0, 50, 100, 150000, 123456700, -250050].map(money)).toEqual(['0', '0.50', '1', '1,500', '1,234,567', '-2,500.50'])
    expect(money(900_000_000_000_000)).toBe('9,000,000,000,000')
    expect(kyat(306736505)).toBe('3,067,365')
    expect(kyat(-40)).toBe('0')
    expect(count(-12345)).toBe('-12,345')
  })

  it('uses the shops’ days, wherever the phone is', () => {
    // 23:59 and 00:00 in Yangon.
    const late = at('2026-12-31T17:29:00Z')
    const next = at('2026-12-31T17:30:00Z')
    expect(period(0, late)).toEqual({ from: '2026-12-31', to: '2026-12-31' })
    expect(period(0, next)).toEqual({ from: '2027-01-01', to: '2027-01-01' })
    expect(period(1, next)).toEqual({ from: '2026-12-31', to: '2026-12-31' })
    expect(period(2, next)).toEqual({ from: '2026-12-26', to: '2027-01-01' })
    expect(period(3, late)).toEqual({ from: '2026-12-01', to: '2026-12-31' })
    expect(period(4, next)).toEqual({ from: '2026-12-01', to: '2026-12-31' })
    expect(period(4, at('2028-03-31T05:00:00Z'))).toEqual({ from: '2028-02-01', to: '2028-02-29' })
    expect(clock(late)).toBe('23:59')
    expect(day('2026-12-24')).toBe('24/12/2026')
  })
})

describe('searching', () => {
  it('spells like the server, by the same examples as src/text.rs', () => {
    expect(clean('ခွင\u{1037}\u{103A}')).toBe(clean('ခွင\u{103A}\u{1037}'))
    expect(clean('က\u{1036}\u{102F}')).toBe(clean('က\u{102F}\u{1036}'))
    expect(clean(' K1\u{200B} ')).toBe('K1')
    expect(code('၈၈၅၀')).toBe('8850')
    expect(words(' ကော်ဖီမစ်  A၁ ')).toEqual(['ကော်ဖီမစ်', 'a1'])
  })

  const product = (id: number, name: string, more = {}) => ({
    id, name, code: `P${id}`, sale_unit: 'ခု', active: true, prices: {}, search_text: `${name.toLowerCase().replaceAll(' ', '')}\np${id}`, ...more,
  })
  const goods = new Goods()
  const all = {
    products: [
      product(1, 'စာအုပ်'),
      product(2, 'Pen B', { barcode: 'P1' }),
      product(3, 'Pen A'),
      product(4, 'Pen old', { active: false }),
      product(5, 'Pen A dozen', { base: { id: 3, units: 12 } }),
    ] as unknown as Page['products'],
    stock: [[3, 1, 30, 11], [3, 2, -1, 0]] as Page['stock'],
  }
  beforeAll(async () => {
    const real = fetch
    vi.stubGlobal('fetch', () => real(program))
    goods.take(all)
    // The second one must not end with a search that knows no goods.
    await Promise.all([goods.prepare(), goods.prepare()])
  })
  const ids = (query: string, all = false) => goods.find(query, all, 30).map(({ id }) => id)

  it('finds by name, and an exact code alone', () => {
    expect(ids('pen')).toEqual([3, 2, 5])
    expect(ids('pen', true)).toEqual([3, 2, 4, 5])
    expect(ids('dozen PEN')).toEqual([5])
    expect(ids('စာ')).toEqual([1])
    expect(ids('p၃')).toEqual([3])
    expect(ids('p1')).toEqual([2, 1])
    expect(ids('nothing')).toEqual([])
  })

  it('forgives mistakes like the server', () => {
    expect(ids('dozne')).toEqual([5])
    expect(ids('စာအုတ်')).toEqual([1])
  })

  it('counts full packs, and a shop without goods as none', () => {
    const [single, pack] = [goods.find('p3', false, 1)[0]!, goods.find('p5', false, 1)[0]!]
    expect(goods.inShops(single, [1, 2, 3]).map(({ qty, coming }) => [qty, coming])).toEqual([[30, 11], [-1, 0], [0, 0]])
    expect(goods.inShops(pack, [1, 2, 3]).map(({ qty, coming }) => [qty, coming])).toEqual([[2, 0], [-1, 0], [0, 0]])
  })

  it('follows changes', async () => {
    goods.take({ products: [product(1, 'Pen C')] as unknown as Page['products'], stock: [[1, 1, 4, 0]], short_names: [['biro', 'pen']] })
    await goods.prepare()
    expect(ids('pen')).toEqual([3, 2, 1, 5])
    expect(ids('biro')).toEqual(ids('pen'))
    expect(goods.inShops(goods.find('pen c', false, 1)[0]!, [1])[0]!.qty).toBe(4)
  })
})

it('adds shops up and hides lines that are rarely used', () => {
  const shop = { net_sales_cents: 500, cost_corrections_cents: 0, net_profit_cents: 90 } as ShopProfit
  const total = allShops([shop, { ...shop, cost_corrections_cents: 7 }].map((shop) => ({ ...allShops([]), ...shop })))
  expect([total.net_sales_cents, total.net_profit_cents, total.cost_corrections_cents]).toEqual([1000, 180, 7])
  expect(profitLines(total).map(([name]) => name)).toContain('ကုန်ကျစရိတ် ပြင်ဆင်ချက်')
  expect(profitLines({ ...allShops([]), ...shop }).map(([name]) => name)).not.toContain('ကုန်ကျစရိတ် ပြင်ဆင်ချက်')
})
