/** From what a page says to what is ordered. A person checks every line before it is saved. */
import { code } from './text.ts'

/** What the reader saw. See worker/reader.ts. */
export type ReadLine = { text: string; qty: number | null; unit: string | null; available: number | null; crossed_out: boolean; /** The number may be part of the name, as in "Grade 12". */ loose?: boolean }
export type ReadOrder = { customer: string | null; lines: ReadLine[] }

export type Choice = {
  id: number
  code: string
  name: string
  sale_unit: string
  purchase_unit: string
  units_per_purchase_unit: number
  active: boolean
  exact: boolean
}

/** One of the goods that a salesperson can choose from. See `GET /assorted`. */
export type Suggested = {
  id: number
  code: string
  name: string
  unit: string
  left_qty: number
  sells: boolean
  sold_qty?: number
  last_bought: string | null
  last_bought_qty: number | null
}
/** Goods that a person chose for an assortment, with how many of each. */
export type Part = { id: number; name: string; qty: number }

export type Line = {
  key: number
  /** Whether it goes into the order. A line that the page strikes out starts without. */
  kept: boolean
  read: ReadLine
  choices: Choice[]
  /** `null` until somebody or the search is sure. */
  product: Choice | null
  qty: number | null
  /** The number is the person's own, so choosing another product leaves it. */
  typed: boolean
  /** What an assortment is made of. Empty for every other line. */
  parts: Part[]
  /** The person takes the assortment as it is, with another number than on the page. */
  agreed: boolean
  /** Why a person has to look at it, or `null`. */
  doubt: 'product' | 'assorted' | 'quantity' | 'pack' | null
}

/** A whole pack, whatever the customer calls it. How many are in one, each product says itself. */
const PACK = /^(ဒါဇင်|ဒါဇင|dozen|doz|dz|ထုပ်|အထုပ်|pack|pk|pkt|packet|စည်း|အစည်း)$/
/** Containers. A box is not a carton, so each means a pack only where the product is bought in it. */
const CONTAINERS = [/^(ဘူး|ဗူး|ဘောက်|ဗောက်|box|bx)$/, /^(အိတ်|bag)$/, /^(ဖာ|အဖာ|ကတ်တွန်း|carton|ctn)$/]
/** Single ones, whatever the product calls its own unit. */
const PIECE = /^(ခု|အုပ်|စောင်|ချောင်း|လုံး|ကတ်|စုံ|တောင့်|pc|piece|set|book)$/
/** Many titles of one maker. Only a person knows which. */
const ASSORTED = /အမျိုးစုံ|အစုံ|assorted|mixed/g

/** What the goods of an assortment have in common, such as the maker. */
export function shared(read: ReadLine): string {
  return code(read.text).toLowerCase().replace(ASSORTED, ' ').trim().replace(/\s+/g, ' ')
}

const unitOf = (value: string | null) => code(value ?? '').toLowerCase().replace(/s$/, '')
const same = (one: string, other: string) => one === other || CONTAINERS.some((names) => names.test(one) && names.test(other))
const holdsMany = (unit: string) => PACK.test(unit) || CONTAINERS.some((names) => names.test(unit))

const split = (value: string) => code(value).toLowerCase().split(/[\s()/,၊.-]+/).filter(Boolean)

/** The number that is ordered, in the unit the product is sold in, or why nobody can tell. */
export function pieces(read: ReadLine, product: Choice): { qty: number | null; doubt: 'quantity' | 'pack' | null } {
  if (!read.qty || (read.loose && split(product.name).includes(String(read.qty)))) return { qty: null, doubt: 'quantity' }
  const [unit, sold, bought] = [unitOf(read.unit), unitOf(product.sale_unit), unitOf(product.purchase_unit)]
  if (!unit || same(unit, sold)) return { qty: read.qty, doubt: null }
  // Pieces of something that is sold by the box, or packs of it: only a person can tell.
  if (!holdsMany(sold)) {
    if (PIECE.test(unit) && unit !== bought) return { qty: read.qty, doubt: null }
    const packs = PACK.test(unit) || same(unit, bought)
    if (packs && product.units_per_purchase_unit > 1) return { qty: read.qty * product.units_per_purchase_unit, doubt: null }
  }
  return { qty: null, doubt: 'pack' }
}

/** Whether every word on the page is a whole word of the name. "Book 2" is not "Book 12". */
function named(text: string, { name, exact }: Choice): boolean {
  const known = new Set(split(name))
  return exact || split(text).every((word) => known.has(word))
}

/** What a copied chat puts before a message: when, and who. */
const SENDER = /^\[[^\]]*\d:\d\d[^\]]*\]\s*([^:]{1,60}):\s*/
/** A name, perhaps a dash, the number, and perhaps a unit. */
const TYPED = /^(.*?)(\s*[-–—=:×*]\s*|\s+|^)(\d{1,7})\s*([^\d\s]{1,20})?$/

/** An order that somebody types during a call, or copies from a chat: one product on each line. */
export function typedOrder(value: string): ReadOrder {
  let customer: string | null = null
  const lines: ReadLine[] = []
  for (const row of value.split('\n')) {
    let text = code(row.replace(/[\u2066-\u2069]/g, ''))
    const sender = SENDER.exec(text)
    if (sender) {
      customer ??= sender[1]!.trim()
      text = text.slice(sender[0].length).trim()
    }
    if (!text) continue
    const [, name = '', between = '', number, unit] = TYPED.exec(text) ?? []
    const known = !unit || PIECE.test(unitOf(unit)) || holdsMany(unitOf(unit))
    const more = { available: null, crossed_out: false }
    if (number && known) lines.push({ text: name.trim(), qty: Number(number), unit: unit ?? null, ...more, loose: !unit && !between.trim() })
    // The first line can be the name of the customer.
    else if (!number && !lines.length && customer === null) customer = text
    else lines.push({ text, qty: null, unit: null, ...more })
  }
  return { customer, lines }
}

/** Fills in a line only when nothing about it is open. */
export function prepare(key: number, read: ReadLine, found: Choice[]): Line {
  const choices = found.filter((choice) => choice.active)
  const assorted = code(read.text).toLowerCase().search(ASSORTED) >= 0
  const product = !assorted && choices.length === 1 && found.length === 1 && named(read.text, choices[0]!) ? choices[0]! : null
  const line = { key, kept: !read.crossed_out, read, choices, product, typed: false, parts: [], agreed: false }
  if (!product) return { ...line, qty: null, doubt: assorted ? 'assorted' : 'product' }
  return { ...line, ...pieces(read, product) }
}

/** The person says which product it is. */
export function choose(line: Line, product: Choice): Line {
  return { ...line, product, parts: [], ...(line.typed ? { doubt: null } : pieces(line.read, product)) }
}

/** How many of one of the goods go into an assortment. None takes it out. */
export function take(line: Line, { id, name }: { id: number; name: string }, qty: number | null): Line {
  const known = line.parts.some((part) => part.id === id)
  const parts = qty
    ? known
      ? line.parts.map((part) => (part.id === id ? { ...part, qty } : part))
      : [...line.parts, { id, name, qty }]
    : line.parts.filter((part) => part.id !== id)
  return { ...line, parts, product: null, qty: null, typed: false, agreed: false }
}

export const taken = (line: Line) => line.parts.reduce((sum, { qty }) => sum + qty, 0)

/** The goods chosen for an assortment are as many as the page says. Packs of mixed goods have no size. */
export function matches({ read, parts }: Line): boolean {
  const unit = unitOf(read.unit)
  return (!unit || PIECE.test(unit)) && read.qty === parts.reduce((sum, { qty }) => sum + qty, 0)
}

const fits = (qty: number) => Number.isInteger(qty) && qty > 0 && qty <= 1_000_000

export function ready(line: Line): boolean {
  if (!line.kept) return true
  if (line.parts.length) return line.parts.every(({ qty }) => fits(qty)) && (line.agreed || matches(line))
  return line.product !== null && line.qty !== null && fits(line.qty)
}

/** What the server is asked to save. The name on the page is kept when no customer was chosen. */
export function toSave(lines: Line[], customer: { id: number } | null, written: string): unknown {
  return {
    customer_id: customer?.id ?? null,
    destination: customer ? null : written.trim().slice(0, 500),
    lines: lines
      .filter(({ kept }) => kept)
      .flatMap(({ product, qty, parts }) => (parts.length ? parts.map((part) => ({ product_id: part.id, qty: part.qty })) : [{ product_id: product!.id, qty }])),
  }
}
