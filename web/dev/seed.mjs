// Fills an empty database with made-up shops, goods and two weeks of vouchers, by asking the
// server itself. Run it with the server started and the owner "owner" / "owner-password". With
// SEED_PASSWORD=x that is "owner-x", and everybody else's password ends in it too:
//   EMBRYO_DB=postgresql://… node dev/seed.mjs http://127.0.0.1:8088
import { execFileSync } from 'node:child_process'

const server = process.argv[2] ?? 'http://127.0.0.1:8088'
const database = process.env.EMBRYO_DB
if (!database || !/@(localhost|127\.0\.0\.1)[:/]/.test(database)) throw new Error('EMBRYO_DB has to be on this machine')
// Everybody on this machine can read what a program was started with, so psql gets the password apart.
const address = new URL(database)
const password = decodeURIComponent(address.password)
address.password = ''
const secret = process.env.SEED_PASSWORD ?? 'password'
const DAYS = 14
const GOODS = Number(process.env.GOODS ?? 600)

let state = 7
const random = () => ((state = (state * 48271) % 2147483647) / 2147483647)
const whole = (from, to) => from + Math.floor(random() * (to - from + 1))
const one = (list) => list[Math.floor(random() * list.length)]

async function ask(method, path, token, body) {
  const headers = { 'content-type': 'application/json', 'idempotency-key': crypto.randomUUID() }
  if (token) headers.authorization = `Bearer ${token}`
  const reply = await fetch(server + path, { method, headers, body: body && JSON.stringify(body) })
  const text = await reply.text()
  if (!reply.ok) throw new Error(`${method} ${path} ${reply.status} ${text}`)
  return text ? JSON.parse(text) : null
}
const login = async (username, shop_id) =>
  (await ask('POST', '/login', null, { username, password: `${username}-${secret}`, shop_id })).token

const owner = await login('owner')
const NAMES = ['ဆိုင် က', 'ဆိုင် ခ', 'ဆိုင် ဂ', 'ဆိုင် ဃ', 'ဆိုင် င', 'ဆိုင် စ']
const shops = []
for (const [index, name] of NAMES.entries())
  shops.push(
    (await ask('POST', '/shops', owner, {
      code: 'ABCDEF'[index],
      name,
      history_days: index < 2 ? 8 : 4,
      default_price_level: index < 2 ? 2 : 1,
      scan_asks_qty: false,
      sell_without_stock: true,
      takes_all_payments: index < 2,
      uses_customer_prices: index < 2,
    })).id,
  )

// Three people who may see different things.
await ask('POST', '/staff', owner, { username: 'manager', password: `manager-${secret}`, shop_ids: shops.slice(0, 2), can_see_totals: true, can_see_profit: true, can_see_all_vouchers: true, can_see_costs: true })
await ask('POST', '/staff', owner, { username: 'cashier', password: `cashier-${secret}`, shop_ids: [shops[2]], can_see_totals: true, can_see_other_shops_stock: false })
await ask('POST', '/staff', owner, { username: 'helper', password: `helper-${secret}`, shop_ids: [shops[3]] })

const KINDS = [['ဗလာစာအုပ်', 'အုပ်', 60], ['ဘောပင်', 'ချောင်း', 20], ['ခဲတံ', 'ချောင်း', 10], ['ရောင်စုံခဲတံ', 'ဘူး', 250], ['ပေတံ', 'ချောင်း', 30], ['ခဲဖျက်', 'ခု', 15], ['ကော်ဘူး', 'ဘူး', 70], ['ကတ်ကြေး', 'ခု', 180], ['စာရေးစက္ကူ', 'ထုပ်', 900], ['ဖိုင်တွဲ', 'ခု', 120], ['ကျောပိုးအိတ်', 'လုံး', 2500], ['ရေဘူး', 'ဘူး', 700]]
const BRANDS = ['Lotus', 'Star', 'Pyi', 'Orchid', 'Delta', 'Comet']
const STYLES = ['အသေး', 'အလတ်', 'အကြီး', 'အပြာ', 'အနီ', 'အနက်']
const products = []
for (let n = 0; n < GOODS; n++) {
  const [kind, unit, base] = KINDS[n % KINDS.length]
  const brand = BRANDS[Math.floor(n / KINDS.length) % BRANDS.length]
  const cost = Math.round(base * (0.8 + random()) / 5) * 5 * 1000
  const price = (rate) => Math.ceil((cost * rate) / 5000) * 5000
  const { id } = await ask('POST', '/products', owner, {
    code: `P${1001 + n}`,
    barcode: `88500${100000 + n}`,
    name: `${brand} ${kind} ${one(STYLES)} ${whole(1, 9) * 10}`,
    brand,
    group: kind,
    sale_unit: unit,
    prices: { 1: price(1.35), 2: price(1.2), 3: price(1.15) },
  })
  products.push({ id, cost, prices: [price(1.35), price(1.2)] })
}
const customers = []
for (let n = 0; n < 24; n++)
  customers.push((await ask('POST', '/parties/customers', owner, { name: `${one(['မ', 'ကို', 'ဒေါ်', 'ဦး'])}${one(['လှ', 'အေး', 'မြ', 'သန်း', 'ခင်'])}${one(['လှ', 'ဝင်း', 'ဇော်', 'နွယ်', 'စိုး'])} ${n + 1}`, phone: `0900000${1000 + n}` })).id)
const supplier = (await ask('POST', '/parties/suppliers', owner, { name: 'ကုန်ပေးသူ ၁', phone: '09000009999' })).id

/** Moves everything one day into the past, since the server only writes down today. */
function yesterday() {
  execFileSync('psql', [address.href, '-qv', 'ON_ERROR_STOP=1', '-c', `SET session_replication_role = replica;
    DO $$ DECLARE t text; BEGIN
      FOR t IN SELECT c.table_name FROM information_schema.columns c JOIN information_schema.tables b USING (table_schema, table_name)
               WHERE c.table_schema = 'public' AND c.column_name = 'business_date' AND b.table_type = 'BASE TABLE' LOOP
        EXECUTE format('UPDATE %I SET business_date = business_date + 1000', t);
        EXECUTE format('UPDATE %I SET business_date = business_date - 1001', t);
      END LOOP;
      UPDATE sales SET created_at = created_at - 86400;
    END $$`], { stdio: ['ignore', 'ignore', 'inherit'], env: password ? { ...process.env, PGPASSWORD: password } : process.env })
}

for (let day = 0; day < DAYS; day++) {
  if (day) yesterday()
  await Promise.all(shops.map(async (shop, at) => {
    const till = await login('owner', shop)
    if (day === 0)
      for (let from = at * 7; from < products.length; from += 100)
        await ask('POST', '/purchases', till, { supplier_id: supplier, freight_cents: 500000, lines: products.slice(from, from + 100).map((p) => ({ product_id: p.id, qty: whole(5, 90), unit_price_cents: p.cost })) })
    const busy = [2.2, 1.7, 1, 0.8, 0.7, 0.5][at]
    for (let n = Math.round(whole(14, 24) * busy); n > 0; n--) {
      const lines = Array.from({ length: whole(1, 6) }, () => ({ p: one(products), qty: whole(1, at < 2 ? 12 : 4) }))
      const level = at < 2 ? 2 : 1
      const total = lines.reduce((sum, { p, qty }) => sum + p.prices[level - 1] * qty, 0)
      const credit = random() < 0.12
      const paid = credit ? Math.floor(total / 300000) * 100000 : total
      await ask('POST', '/sales', till, { customer_id: credit || random() < 0.4 ? one(customers) : null, price_level: level, lines: lines.map(({ p, qty }) => ({ product_id: p.id, qty })), paid_cents: paid, due_cents: total - paid })
    }
    if (random() < 0.8) await ask('POST', '/expenses', till, { category: one(['ထမင်းဖိုး', 'သယ်ယူခ', 'မီတာခ']), note: '', amount_cents: whole(2, 20) * 100000 })
  }))
}

// Some goods come from two suppliers, and each shop asks its customers about a new book.
const others = []
for (const [n, name] of ['ကုန်ပေးသူ ၂', 'ကုန်ပေးသူ ၃'].entries())
  others.push((await ask('POST', '/parties/suppliers', owner, { name, phone: `0900001000${n}` })).id)
for (const [at, shop] of shops.entries()) {
  const till = await login('owner', shop)
  for (const [n, id] of others.entries()) {
    const from = (at * 40 + n * 20) % products.length
    await ask('POST', '/purchases', till, { supplier_id: id, lines: products.slice(from, from + 40).map((p) => ({ product_id: p.id, qty: whole(5, 40), unit_price_cents: p.cost })) })
  }
  const group = (await ask('POST', '/customer-groups', till, { name: 'ကျောင်းများ' })).id
  await ask('POST', `/customer-groups/${group}/members`, till, { add: customers.slice(at, at + 9), remove: [] })
  const book = (await ask('POST', '/new-books', till, { name: 'Lotus Grade 5 အင်္ဂလိပ်စာ (အသစ်)', price_cents: 450000 })).id
  await ask('POST', `/new-books/${book}/customers`, till, { group_ids: [group], customer_ids: [] })
  await ask('POST', `/new-books/${book}/told`, till, { customer_ids: customers.slice(at, at + 5), told: true })
  for (const [n, answer] of ['order', 'order', 'later', 'no'].entries())
    await ask('POST', `/new-books/${book}/customers/${customers[at + n]}/answer`, till, { answer, qty: answer === 'order' ? whole(5, 30) : null, note: '', seen_answers: 0 })
}
console.log(`${shops.length} shops, ${products.length} products, ${DAYS} days`)
