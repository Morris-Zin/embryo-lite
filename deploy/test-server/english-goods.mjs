// Writes made-up school goods with English names as the files that `embryo-lite import` reads:
// products.csv, and stock-A.csv to stock-F.csv for the shops of web/dev/seed.mjs.
//   node english-goods.mjs FOLDER
// Every series and publisher is invented. The files are the same each time.
import { writeFileSync } from 'node:fs'
import { join } from 'node:path'

const folder = process.argv[2]
if (!folder) throw new Error('name the folder for the files')

let state = 11
const random = () => (state = (state * 48271) % 2147483647) / 2147483647
const whole = (from, to) => from + Math.floor(random() * (to - from + 1))

const goods = []
const add = (name, brand, group, unit, kyat) => goods.push({ name, brand, group, unit, kyat })

const grades = (from, to) => Array.from({ length: to - from + 1 }, (_, n) => from + n)
// Books that differ in one word only, as real ones do.
for (const [series, publisher, subjects, from, to, kyat] of [
  ['Bright Steps', 'Riverbend Press', ['English', 'Mathematics', 'Science'], 1, 6, 4500],
  ['Curious Otter', 'Lantern House', ['Phonics', 'Handwriting'], 1, 3, 3200],
  ['Summit', 'Northgate Books', ['Physics', 'Chemistry', 'Biology'], 9, 12, 8500],
  ['Summit Practice Tests', 'Northgate Books', ['Physics', 'Chemistry', 'Biology'], 9, 12, 5500],
  ['World Explorer', 'Lantern House', ['Geography', 'History'], 5, 8, 6000],
])
  for (const subject of subjects)
    for (const grade of grades(from, to))
      for (const kind of from < 4 ? ['Student Book', 'Workbook'] : ['Student Book'])
        add(series.endsWith('Tests') ? `${series} ${subject} Grade ${grade}` : `${series} ${subject} Grade ${grade} ${kind}`, publisher, 'Books', 'book', kind === 'Workbook' ? kyat * 0.7 : kyat)
for (const title of ['Animals', 'Fruits', 'Numbers', 'Alphabet', 'Vehicles', 'Colours', 'Flowers', 'Birds'])
  add(`Little Sparrow ${title} Colouring Book A4`, 'Lantern House', 'Books', 'book', 1500)
for (const size of ['A4', 'A5', 'B5'])
  for (const pages of [80, 120, 200]) {
    add(`Silver Lake Graph Book ${size} ${pages} Pages`, 'Silver Lake', 'Notebooks', 'book', pages * (size === 'A4' ? 18 : 12))
    add(`Silver Lake Single Line Notebook ${size} ${pages} Pages`, 'Silver Lake', 'Notebooks', 'book', pages * (size === 'A4' ? 15 : 10))
    add(`Silver Lake Spiral Notebook ${size} ${pages} Pages`, 'Silver Lake', 'Notebooks', 'book', pages * (size === 'A4' ? 20 : 14))
  }
for (const colour of ['Blue', 'Black', 'Red', 'Green'])
  for (const [kind, kyat] of [['Ball Pen 0.5 mm', 300], ['Ball Pen 0.7 mm', 300], ['Gel Pen 0.5 mm', 700], ['Whiteboard Marker', 900], ['Permanent Marker', 800], ['Highlighter', 1000]])
    add(`Bluebird ${kind} ${colour}`, 'Bluebird', 'Pens', 'piece', kyat)
for (const grade of ['HB', 'B', '2B', '3B', '4B', '6B', '8B', 'H', '2H']) add(`Bluebird Drawing Pencil ${grade}`, 'Bluebird', 'Pencils', 'piece', 250)
for (const count of [12, 18, 24, 36]) {
  add(`Rainbow Kite Colour Pencils ${count} Colours`, 'Rainbow Kite', 'Art', 'box', count * 170)
  add(`Rainbow Kite Wax Crayons ${count} Colours`, 'Rainbow Kite', 'Art', 'box', count * 110)
  add(`Rainbow Kite Water Colours ${count} Colours`, 'Rainbow Kite', 'Art', 'box', count * 240)
}
for (const size of ['Small', 'Medium', 'Large'])
  for (const [kind, kyat] of [['School Bag', 18000], ['Pencil Case', 3500], ['Scissors', 1400], ['Glue Stick', 600], ['Stapler', 4200]])
    add(`Maple Tree ${kind} ${size}`, 'Maple Tree', 'School goods', 'piece', kyat * { Small: 0.8, Medium: 1, Large: 1.3 }[size])
for (const length of [15, 20, 30, 50]) add(`Maple Tree Steel Ruler ${length} cm`, 'Maple Tree', 'School goods', 'piece', length * 40)
for (const size of ['A3', 'A4', 'A5']) {
  add(`Cloudberry Copy Paper ${size} 80 gsm`, 'Cloudberry', 'Paper', 'pack', size === 'A3' ? 32000 : size === 'A4' ? 16000 : 8500)
  add(`Cloudberry Clear File ${size}`, 'Cloudberry', 'Paper', 'piece', 700)
  add(`Cloudberry Ring Binder ${size}`, 'Cloudberry', 'Paper', 'piece', 4000)
}
for (const [name, unit, kyat] of [['Geometry Set', 'box', 3800], ['Scientific Calculator', 'piece', 24000], ['White Eraser', 'piece', 200], ['Metal Pencil Sharpener', 'piece', 300], ['Correction Tape 5 mm', 'piece', 1200], ['Sticky Notes Yellow', 'pack', 900], ['Paper Clips', 'box', 600], ['Lunch Box Blue', 'piece', 7500], ['Water Bottle 500 ml', 'piece', 6500], ['World Map Poster', 'piece', 5000]])
  add(`Maple Tree ${name}`, 'Maple Tree', 'School goods', unit, kyat)

const round = (kyat) => Math.ceil(kyat / 50) * 50
const csv = (rows) => rows.map((row) => row.join(',')).join('\n') + '\n'
const code = (n) => `E${1001 + n}`
writeFileSync(join(folder, 'products.csv'), csv([
  ['code', 'barcode', 'name', 'brand', 'group', 'sale_unit', 'price1', 'price2', 'price3'],
  ...goods.map((g, n) => [code(n), 88600100000 + n, g.name, g.brand, g.group, g.unit, round(g.kyat), round(g.kyat * 0.92), round(g.kyat * 0.88)]),
]))
for (const shop of 'ABCDEF')
  writeFileSync(join(folder, `stock-${shop}.csv`), csv([
    ['code', 'qty', 'unit_cost'],
    ...goods.map((g, n) => [code(n), whole(6, 120), round(g.kyat * 0.75)]),
  ]))
console.log(`${goods.length} products`)
