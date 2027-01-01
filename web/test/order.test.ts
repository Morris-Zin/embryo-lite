import { describe, expect, it } from 'vitest'
import { choose, matches, pieces, prepare, ready, shared, take, taken, toSave, typedOrder, type Choice, type ReadLine } from '../src/lib/order.ts'

const pen: Choice = { id: 7, code: 'P7', name: 'Pen A', sale_unit: 'ချောင်း', purchase_unit: 'ဘူး', units_per_purchase_unit: 36, active: true, exact: false, points: 1000 }
const book: Choice = { ...pen, points: 950, id: 8, code: 'B8', name: 'Book', sale_unit: 'အုပ်', purchase_unit: 'အုပ်', units_per_purchase_unit: 1 }
const read = (more: Partial<ReadLine> = {}): ReadLine => ({ text: 'Pen A', qty: 2, unit: null, available: null, crossed_out: false, ...more })

describe('how many', () => {
  it('takes the pack size from the product, and never twelve for a dozen', () => {
    for (const unit of ['ဒါဇင်', 'ထုပ်', 'Box', 'ဘူး', 'packs']) expect(pieces(read({ unit }), pen)).toEqual({ qty: 72, doubt: null })
    expect(pieces(read({ unit: 'ဒါဇင်' }), book)).toEqual({ qty: null, doubt: 'pack' })
  })
  it('reads plural boxes without confusing pieces with boxes or cartons', () => {
    const [line] = typedOrder('Pen A 2 BOXES').lines
    expect(line).toMatchObject({ text: 'Pen A', qty: 2, unit: 'BOXES' })
    expect(pieces(line!, pen)).toEqual({ qty: 72, doubt: null })
    expect(pieces(line!, { ...pen, purchase_unit: 'carton' })).toEqual({ qty: null, doubt: 'pack' })
    const boxed = { ...pen, sale_unit: 'boxes', purchase_unit: 'carton' }
    expect(pieces(read({ unit: 'pcs' }), boxed)).toEqual({ qty: null, doubt: 'pack' })
    expect(pieces(line!, boxed)).toEqual({ qty: 2, doubt: null })
  })
  it('takes single ones as they are', () => {
    for (const unit of [null, 'ချောင်း', 'စုံ', 'စီ', 'pcs']) expect(pieces(read({ unit }), pen)).toEqual({ qty: 2, doubt: null })
    expect(pieces(read({ unit: 'စီ' }), { ...pen, sale_unit: 'ထုပ်' })).toEqual({ qty: 2, doubt: null })
    // The product's own unit wins over what the word usually means.
    expect(pieces(read({ unit: 'ဘူး' }), { ...pen, sale_unit: 'ဘူး' })).toEqual({ qty: 2, doubt: null })
  })
  it('leaves open what it does not know', () => {
    const carton = { ...pen, purchase_unit: 'ဖာ', units_per_purchase_unit: 144 }
    expect(pieces(read({ unit: 'ဘူး' }), carton).qty).toBeNull()
    expect(pieces(read({ unit: 'carton' }), carton).qty).toBe(288)
    // Ten pieces of something sold by the box are not ten boxes.
    for (const unit of ['ချောင်း', 'ဒါဇင်']) expect(pieces(read({ unit }), { ...pen, sale_unit: 'ဘူး', purchase_unit: 'ဖာ' }).qty).toBeNull()
    expect(pieces(read({ unit: 'စီး' }), pen)).toEqual({ qty: null, doubt: 'pack' })
    expect(pieces(read({ qty: null }), pen)).toEqual({ qty: null, doubt: 'quantity' })
  })
})

describe('which product', () => {
  it('is filled in only when one is clearly the likeliest', () => {
    expect(prepare(1, read(), [pen])).toMatchObject({ product: pen, qty: 2, doubt: null })
    expect(prepare(1, read(), [pen, book])).toMatchObject({ product: null, qty: null, doubt: 'product' })
    expect(prepare(1, read(), [])).toMatchObject({ product: null, doubt: 'product' })
  })
  it('is asked for an assortment, and when the one that fits is off sale', () => {
    expect(prepare(1, read({ text: 'Star အစုံ' }), [pen])).toMatchObject({ product: null, doubt: 'assorted' })
    expect(prepare(1, read(), [{ ...pen, active: false }])).toMatchObject({ product: null, choices: [] })
    expect(prepare(1, read(), [{ ...pen, active: false }, book])).toMatchObject({ product: null, choices: [book] })
  })
  it('brings its pack size when a person chooses it', () => {
    const line = choose(prepare(1, read({ unit: 'ဒါဇင်' }), [pen, book]), pen)
    expect([line.product, line.qty, line.doubt]).toEqual([pen, 72, null])
    // A number that the person typed stays when the product changes.
    expect(choose({ ...line, qty: 5, typed: true }, book).qty).toBe(5)
  })
  it('needs enough points, and more than the next one', () => {
    const got = (...points: number[]) => prepare(1, read(), points.map((points, id) => ({ ...pen, id, points }))).product?.id ?? null
    expect([got(850), got(849), got(1000, 900), got(1000, 901), got(1550, 0)]).toEqual([0, null, 0, null, null])
    expect(prepare(1, read(), [{ ...pen, points: undefined }]).product).toBeNull()
    // Two products can have the same barcode.
    expect(prepare(1, read(), [{ ...pen, exact: true }, { ...book, exact: true }]).product).toBeNull()
  })
  it('is not one that only looks like it', () => {
    const twelve = { ...book, name: 'Book Grade 12' }
    expect(prepare(1, read({ text: 'Book Grade 2' }), [twelve])).toMatchObject({ product: null, choices: [twelve] })
    expect(prepare(1, read({ text: 'grade ၁၂ book' }), [twelve]).product).toBe(twelve)
    expect(prepare(1, read({ text: 'B8' }), [{ ...twelve, exact: true }]).product).not.toBeNull()
    // The beginning of a code gives many points.
    expect(prepare(1, read({ text: 'A4' }), [{ ...pen, code: 'A4017', name: 'Clip 4', points: 1550 }]).product).toBeNull()
  })
  it('is left to a person when the reader and the text disagree', () => {
    const weak = { ...pen, points: 0 }
    expect(prepare(1, read({ text: 'Book', code: 'P7' }), [weak, book]).product).toBeNull()
    expect(prepare(1, read({ text: 'B8', code: 'P7' }), [weak, { ...book, exact: true }]).product).toBeNull()
    const [two, words] = [{ ...weak, name: 'Reader 2' }, { ...weak, name: 'Reader two' }]
    expect(prepare(1, read({ text: 'Reader ③', code: 'P7' }), [two]).product).toBeNull()
    expect(prepare(1, read({ text: 'Reader ②', code: 'P7' }), [two]).product).toBe(two)
    expect(prepare(1, read({ text: 'Reader 2', code: 'P7' }), [words]).product).toBe(words)
  })
  it('is what the reader recognised, if it is on sale', () => {
    const weak = { ...pen, points: 300 }
    expect(prepare(1, read({ code: 'P7' }), [weak, { ...book, points: 500 }])).toMatchObject({ product: weak, qty: 2 })
    expect(prepare(1, read({ code: 'X9' }), [weak]).product).toBeNull()
    expect(prepare(1, read({ code: 'P7' }), [{ ...weak, active: false }, book]).product).toBeNull()
  })
})

it('saves only what is kept, and the name on the page when no customer is chosen', () => {
  const lines = [prepare(1, read(), [pen]), prepare(2, read({ crossed_out: true }), [pen, book])]
  expect(lines.map(ready)).toEqual([true, true])
  expect(ready({ ...lines[1]!, kept: true })).toBe(false)
  expect(toSave(lines, null, ' Shop A ')).toEqual({ customer_id: null, destination: 'Shop A', lines: [{ product_id: 7, qty: 2 }] })
  expect(toSave(lines, { id: 3 }, 'Shop A')).toEqual({ customer_id: 3, destination: null, lines: [{ product_id: 7, qty: 2 }] })
})

it('makes an order of the goods that a person chose for an assortment', () => {
  const open = prepare(1, read({ text: 'Star အစုံ', qty: 20 }), [pen])
  expect(shared(open.read)).toBe('star')
  expect(ready(open)).toBe(false)
  let line = take(take(take(open, pen, 5), book, 12), pen, 8)
  expect([taken(line), ready(line)]).toEqual([20, true])
  expect(toSave([line], null, 'A')).toMatchObject({ lines: [{ product_id: 7, qty: 8 }, { product_id: 8, qty: 12 }] })
  // Another number, or packs of mixed goods, only when the person says so.
  const fewer = take(line, pen, 1)
  expect([matches(fewer), ready(fewer), ready({ ...fewer, agreed: true })]).toEqual([false, false, true])
  expect(take({ ...fewer, agreed: true }, pen, 2).agreed).toBe(false)
  expect(ready(take(prepare(1, read({ text: 'Star အစုံ', qty: 2, unit: 'ဒါဇင်' }), []), pen, 2))).toBe(false)
  const each = prepare(1, read({ text: 'Star အစုံ', qty: 5, unit: 'စီ' }), [])
  expect(ready(take(take(each, pen, 5), book, 5))).toBe(true)
  expect(ready(take(take(each, pen, 2), book, 3))).toBe(false)
  line = take(take(line, pen, null), book, null)
  expect(ready(line)).toBe(false)
})

describe('an order that is typed or copied', () => {
  const lines = (value: string) => typedOrder(value).lines.map(({ text, qty, unit }) => [text, qty, unit])
  it('has a product, a number and perhaps a unit on each line', () => {
    expect(typedOrder('Shop A\nPen A - ၂ ဒါဇင်')).toMatchObject({ customer: 'Shop A', lines: [{ text: 'Pen A', qty: 2, unit: 'ဒါဇင်' }] })
    expect(lines('P7 10\nPen A ၁၀အုပ်\n\nBook=3\n၁ထုပ်')).toEqual([['P7', 10, null], ['Pen A', 10, 'အုပ်'], ['Book', 3, null], ['', 1, 'ထုပ်']])
  })
  it('keeps every line that it does not understand', () => {
    expect(lines('Pen A 2\nyes please\nPen 5kg')).toEqual([['Pen A', 2, null], ['yes please', null, null], ['Pen 5kg', null, null]])
  })
  it('leaves out who wrote it and when', () => {
    expect(typedOrder('[ 24/12/2026 4:46 PM ] \u2068Shop A\u2069: Pen A - 2\n[ 24/12/2026 4:47 PM ] Shop A: Book 1')).toMatchObject({ customer: 'Shop A', lines: [{ text: 'Pen A', qty: 2 }, { text: 'Book', qty: 1 }] })
  })
  it('does not take the number of a name for the number ordered', () => {
    const twelve = { ...book, name: 'Book Grade 12' }
    const [line] = typedOrder('book grade 12').lines
    expect(prepare(1, line!, [twelve])).toMatchObject({ product: twelve, qty: null, doubt: 'quantity' })
    expect(prepare(1, typedOrder('book grade 12 - 12').lines[0]!, [twelve])).toMatchObject({ qty: 12 })
    expect(prepare(1, typedOrder('book grade 12 5').lines[0]!, [twelve])).toMatchObject({ qty: 5 })
  })
})
