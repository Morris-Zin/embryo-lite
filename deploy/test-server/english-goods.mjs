// Turns english-goods.csv (name, unit, price in kyat; all invented) into the files that
// `embryo-lite import` reads: products.csv, and stock-A.csv to stock-F.csv for the shops of
// web/dev/seed.mjs. The files are the same each time.
//   node english-goods.mjs FOLDER
import { readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'

const folder = process.argv[2]
if (!folder) throw new Error('name the folder for the files')

let state = 11
const random = () => (state = (state * 48271) % 2147483647) / 2147483647
const whole = (from, to) => from + Math.floor(random() * (to - from + 1))

const lines = readFileSync(new URL('english-goods.csv', import.meta.url), 'utf8').trim().split(/\r?\n/).slice(1)
const goods = lines.map((line) => {
  const fields = line.split(',')
  if (fields.length !== 3 || line.includes('"')) throw new Error(`not three plain fields: ${line}`)
  return { name: fields[0], unit: fields[1], kyat: Number(fields[2]) }
})
const round = (kyat) => Math.ceil(kyat / 10) * 10
const csv = (rows) => rows.map((row) => row.join(',')).join('\n') + '\n'
const code = (n) => `E${1001 + n}`
writeFileSync(join(folder, 'products.csv'), csv([
  ['code', 'barcode', 'name', 'group', 'sale_unit', 'price1', 'price2', 'price3'],
  ...goods.map((g, n) => [code(n), 88600100000 + n, g.name, 'English names', g.unit, g.kyat, round(g.kyat * 0.92), round(g.kyat * 0.88)]),
]))
for (const shop of 'ABCDEF')
  writeFileSync(join(folder, `stock-${shop}.csv`), csv([
    ['code', 'qty', 'unit_cost'],
    ...goods.map((g, n) => [code(n), whole(6, 120), round(g.kyat * 0.75)]),
  ]))
console.log(`${goods.length} products`)
