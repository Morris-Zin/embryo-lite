/**
 * The server's own product search (src/likely.rs), built for the phone from ../../search. So the
 * same words find the same goods in the same order everywhere.
 */
import address from '../../search/target/wasm32-unknown-unknown/release/search.wasm?url'
import { Failure } from './api.ts'

type Named = { code: string; name: string; brand?: string | null; search_text: string; active: boolean }
/** A word that staff use, and what it stands for. */
export type ShortName = [short: string, means: string]

type Program = {
  memory: WebAssembly.Memory
  room(bytes: number): number
  take_goods(): void
  take_short_names(): void
  find(withInactive: number, most: number): number
  found(): number
}

export class Search {
  #program: Program

  constructor(program: WebAssembly.Instance) {
    this.#program = program.exports as Program
  }

  /** All goods, in the order of their names. */
  takeGoods(goods: Named[]): void {
    this.#write(ended(goods.flatMap(({ active, code, name, brand, search_text }) => [active ? '1' : '0', code, name, brand ?? '', search_text])))
    this.#program.take_goods()
  }

  takeShortNames(names: ShortName[]): void {
    this.#write(ended(names.flat()))
    this.#program.take_short_names()
  }

  /** The places of the goods that were found, the likeliest first. */
  find(typed: string, withInactive: boolean, most: number): number[] {
    this.#write(typed)
    const count = this.#program.find(Number(withInactive), most)
    return [...new Uint32Array(this.#program.memory.buffer, this.#program.found(), count)]
  }

  #write(text: string): void {
    const bytes = new TextEncoder().encode(text)
    const place = this.#program.room(bytes.length)
    new Uint8Array(this.#program.memory.buffer, place, bytes.length).set(bytes)
  }
}

const ended = (texts: string[]) => texts.map((text) => `${text}\0`).join('')

/** Longer than the slowest line needs for it. */
const PATIENCE = 25_000

let loading: Promise<WebAssembly.Module> | null = null

/** Fetches the program, or finds it on the phone. Afterwards it is there at once. */
export function loadSearch(): Promise<WebAssembly.Module> {
  loading ??= load().catch((error) => {
    loading = null
    throw error
  })
  return loading
}

/** A search without goods. Old browsers only start such a large program in the background. */
export async function newSearch(): Promise<Search> {
  return new Search(await WebAssembly.instantiate(await loadSearch()))
}

/** Its name changes with its content, so what is kept is never too old. sw.js deletes old ones. */
async function load(): Promise<WebAssembly.Module> {
  const kept = await globalThis.caches?.open('search').catch(() => undefined)
  const own = await kept?.match(address).catch(() => undefined)
  if (own) {
    try {
      return await compile(await own.arrayBuffer())
    } catch {
      // An unreadable or incomplete cached response should not defeat every later retry.
      // Only replace it after a fresh download compiles successfully.
    }
  }
  const bytes = await download()
  const module = await compile(bytes)
  // The phone can be full. It is fetched again next time.
  await kept?.put(address, new Response(bytes)).catch(() => {})
  return module
}

async function download(): Promise<ArrayBuffer> {
  const stop = new AbortController()
  const timer = setTimeout(() => stop.abort(), PATIENCE)
  try {
    const reply = await fetch(address, { signal: stop.signal })
    if (reply.ok) return await reply.arrayBuffer()
  } catch {
    // Told below.
  } finally {
    clearTimeout(timer)
  }
  throw new Failure('no_answer')
}

async function compile(bytes: ArrayBuffer): Promise<WebAssembly.Module> {
  try {
    return await WebAssembly.compile(bytes)
  } catch {
    throw new Failure('old_browser')
  }
}
