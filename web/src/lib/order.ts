/** From what a page says to what is ordered. A person checks every line before it is saved. */
import { code } from './text.ts'

/** What the reader saw. See worker/reader.ts. */
export type ReadLine = { text: string; qty: number | null; unit: string | null; available: number | null; crossed_out: boolean; /** The number may be part of the name, as in "Grade 12". */ loose?: boolean; /** What the reader recognised. */ code?: string | null }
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
  /** From `POST /products/likely`: 1000 when every word fits. A plain search has none. */
  points?: number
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
  /** Unlike a manually typed sale-unit count, an explicit unit conversion is specific to one product. */
  unitChosen?: boolean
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
const PIECE = /^(ခု|အုပ်|စောင်|ချောင်း|လုံး|ကတ်|စုံ|တောင့်|စီ|pc|piece|set|book)$/
/** So many of each. It does not say in what. */
const EACH = 'စီ'
/** Many titles of one maker. Only a person knows which. */
const ASSORTED = /အမျိုးစုံ|အစုံ|assorted|mixed/g

/** What the goods of an assortment have in common, such as the maker. */
export function shared(read: ReadLine): string {
  return code(read.text).toLowerCase().replace(ASSORTED, ' ').trim().replace(/\s+/g, ' ')
}

function unitOf(value: string | null): string {
  const unit = code(value ?? '').toLowerCase()
  return unit === 'boxes' ? 'box' : unit.replace(/s$/, '')
}
const same = (one: string, other: string) => one === other || CONTAINERS.some((names) => names.test(one) && names.test(other))
/** The typed and structured order editors must agree when two labels denote the selling unit. */
export function sameOrderUnit(one: string, other: string): boolean {
  return same(unitOf(one), unitOf(other))
}

const holdsMany = (unit: string) => PACK.test(unit) || CONTAINERS.some((names) => names.test(unit))

const split = (value: string) => code(value).toLowerCase().split(/[\s()/,၊.-]+/).filter(Boolean)

/** The number that is ordered, in the unit the product is sold in, or why nobody can tell. */
export function pieces(read: ReadLine, product: Choice): { qty: number | null; doubt: 'quantity' | 'pack' | null } {
  if (!read.qty || (read.loose && split(product.name).includes(String(read.qty)))) return { qty: null, doubt: 'quantity' }
  const [unit, sold, bought] = [unitOf(read.unit), unitOf(product.sale_unit), unitOf(product.purchase_unit)]
  if (!unit || unit === EACH || same(unit, sold)) return { qty: read.qty, doubt: null }
  // Pieces of something that is sold by the box, or packs of it: only a person can tell.
  if (!holdsMany(sold)) {
    if (PIECE.test(unit) && unit !== bought) return { qty: read.qty, doubt: null }
    const packs = PACK.test(unit) || same(unit, bought)
    if (packs && product.units_per_purchase_unit > 1) return { qty: read.qty * product.units_per_purchase_unit, doubt: null }
  }
  return { qty: null, doubt: 'pack' }
}

/** Below this many points, or this close to the next product, a person chooses. */
const ENOUGH = 850
const AHEAD = 100

const numbers = (value: string): string[] => code(value.normalize('NFKC')).match(/\d+/g) ?? []
const within = (some: string[], all: string[]) => some.every((one) => all.includes(one))

/** A name with every number of the text. "Grade 2" is not "Grade 12", however alike the rest is. */
const hasNumbers = (text: string, { name }: Choice) => within(numbers(text), numbers(name))

/** The product that the text alone surely means. `found` has the likeliest first. */
function clear(text: string, [first, second]: Choice[]): Choice | null {
  if (!first) return null
  if (first.exact) return second?.exact ? null : first
  // More than 1000 is for the beginning of a code, which many products can share.
  const points = first.points ?? 0
  return points >= ENOUGH && points <= 1000 && points - (second?.points ?? 0) >= AHEAD && hasNumbers(text, first) ? first : null
}

/** The product that a line surely means: by its text, or because the reader recognised it. */
function sure({ text, code: known }: ReadLine, found: Choice[]): Choice | null {
  const recognised = known ? found.find((choice) => choice.code === known) : undefined
  const read = clear(text, recognised ? [...found].sort((a, b) => rank(b) - rank(a)) : found)
  let product = read
  if (recognised) {
    // A name can write its numbers in words. Other numbers mean another product.
    const other = !hasNumbers(text, recognised) && !within(numbers(recognised.name), numbers(text))
    // When the reader and the text disagree, a person decides.
    product = other || (read && read.id !== recognised.id) ? null : recognised
  }
  return product?.active ? product : null
}
const rank = ({ exact, points }: Choice) => (exact ? 3000 : (points ?? 0))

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
  const product = assorted ? null : sure(read, found)
  const line = { key, kept: !read.crossed_out, read, choices, product, typed: false, parts: [], agreed: false }
  if (!product) return { ...line, qty: null, doubt: assorted ? 'assorted' : 'product' }
  return { ...line, ...pieces(read, product) }
}

/** The person says which product it is. */
export function choose(line: Line, product: Choice): Line {
  if (line.unitChosen && line.product?.id !== product.id) {
    return { ...line, product, parts: [], qty: null, typed: false, unitChosen: false, doubt: 'quantity' }
  }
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
  // Ten of each, and not ten together.
  if (unit === EACH) return parts.length > 0 && parts.every(({ qty }) => qty === read.qty)
  return (!unit || PIECE.test(unit)) && read.qty === parts.reduce((sum, { qty }) => sum + qty, 0)
}

const fits = (qty: number) => Number.isInteger(qty) && qty > 0 && qty <= 1_000_000

/** Apply only to the unresolved row/product the chooser belongs to, never to a replacement. */
export function confirmUnit(line: Line, productId: number, qty: number): Line {
  if (!line.kept || line.parts.length || line.product?.id !== productId || line.qty !== null || !fits(qty)) return line
  return { ...line, qty, typed: true, unitChosen: true, doubt: null }
}

export function ready(line: Line): boolean {
  if (!line.kept) return true
  if (line.parts.length) return line.parts.every(({ qty }) => fits(qty)) && (line.agreed || matches(line))
  return line.product !== null && line.qty !== null && fits(line.qty)
}

/** What the server is asked to save. The name on the page is kept when no customer was chosen. */
export function toSave(lines: Line[], customer: { id: number } | null, written: string, photo: number | null = null): unknown {
  return {
    ...(photo !== null && { photos: [photo] }),
    customer_id: customer?.id ?? null,
    destination: customer ? null : written.trim().slice(0, 500),
    lines: lines
      .filter(({ kept }) => kept)
      .flatMap(({ product, qty, parts }) => (parts.length ? parts.map((part) => ({ product_id: part.id, qty: part.qty })) : [{ product_id: product!.id, qty }])),
  }
}
