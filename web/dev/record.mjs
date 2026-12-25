// Writes the answers for the demo (see src/demo.ts) from a server that dev/seed.mjs has filled:
//   node dev/record.mjs http://127.0.0.1:8088 dist/data.json
import { writeFileSync } from 'node:fs'

const [server = 'http://127.0.0.1:8088', file = 'dist/data.json'] = process.argv.slice(2)
const DAYS = 14
const VOUCHERS = 7

async function login(username, shop_id) {
  const reply = await fetch(`${server}/login`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ username, password: `${username}-password`, shop_id }) })
  if (!reply.ok) throw new Error(await reply.text())
  return (await reply.json()).token
}
async function get(token, path) {
  const reply = await fetch(server + path, { headers: { authorization: `Bearer ${token}` } })
  if (!reply.ok) throw new Error(`${path} ${await reply.text()}`)
  return reply.json()
}
const pick = (from, names) => Object.fromEntries(names.map((name) => [name, from[name]]))
const RIGHTS = ['user_id', 'username', 'owner', 'shop_id', 'can_see_totals', 'can_see_profit', 'can_see_all_vouchers', 'can_see_costs', 'can_see_other_shops_stock', 'can_change_prices']

const owner = await login('owner')
const { today } = await get(owner, '/me')
const date = (ago) => new Date(Date.parse(today) - ago * 86_400_000).toISOString().slice(0, 10)
const ago = (date) => (Date.parse(today) - Date.parse(date)) / 86_400_000
const shops = (await get(owner, '/shops')).map((shop) => pick(shop, ['id', 'code', 'name', 'default_price_level']))

const people = {}
for (const [name, shop_ids] of [['owner', []], ['manager', [1, 2]], ['cashier', [3]], ['helper', [4]]])
  people[name] = { me: pick(await get(await login(name, shop_ids[0]), '/me'), RIGHTS), shop_ids }

const copy = { after: '', products: [], stock: [], more: true }
while (copy.more) {
  const page = await get(owner, `/copy?after=${copy.after}`)
  copy.products.push(...page.products)
  copy.stock.push(...page.stock)
  copy.short_names = page.short_names ?? copy.short_names
  Object.assign(copy, { after: page.after, more: page.more })
}

const days = []
const vouchers = []
for (let day = 0; day < DAYS; day++) {
  const range = `from=${date(day)}&to=${date(day)}`
  const { shops: profit } = await get(owner, `/reports/profit?${range}`)
  const counts = []
  const found = []
  for (const shop of shops) {
    let before = ''
    for (;;) {
      const page = await get(owner, `/reports/sales-profit?${range}&shop_id=${shop.id}${before}`)
      if (!before) counts.push(page.totals.vouchers)
      found.push(...page.vouchers)
      if (page.vouchers.length < 100) break
      before = `&before_id=${page.vouchers.at(-1).id}`
    }
  }
  days.push({ profit, counts })
  if (day >= VOUCHERS) continue
  found.sort((a, b) => b.id - a.id)
  for (const [at, voucher] of found.entries())
    vouchers.push({
      ...pick(voucher, ['id', 'number', 'shop_id', 'shop', 'customer', 'entered_by', 'remark', 'discount_cents', 'total_cents', 'returned_cents', 'credited_cents', 'due_cents', 'gross_profit_cents']),
      ago: day,
      part: Number((1 - (at + 0.5) / found.length).toFixed(3)),
      lines: voucher.lines.map((line) => pick(line, ['id', 'name', 'unit', 'qty', 'foc', 'amount_cents'])),
    })
}
const debts = (await get(owner, '/reports/debts')).map(({ oldest, ...debt }) => ({ ...debt, ago: ago(oldest) }))
writeFileSync(file, JSON.stringify({ people, shops, copy, days, vouchers, debts }))
