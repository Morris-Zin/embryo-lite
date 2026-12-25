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

  constructor(module: WebAssembly.Module) {
    this.#program = new WebAssembly.Instance(module).exports as Program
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

let loading: Promise<WebAssembly.Module> | null = null

export function loadSearch(): Promise<WebAssembly.Module> {
  loading ??= load().catch((error) => {
    loading = null
    throw error
  })
  return loading
}

/** Its name changes with its content, so what is kept is never too old. */
async function load(): Promise<WebAssembly.Module> {
  const kept = await globalThis.caches?.open('search').catch(() => undefined)
  const own = await kept?.match(address)
  if (own) return WebAssembly.compile(await own.arrayBuffer())
  const reply = await fetch(address).catch(() => null)
  if (!reply?.ok) throw new Failure('no_answer')
  const bytes = await reply.arrayBuffer()
  const module = await WebAssembly.compile(bytes)
  try {
    for (const old of (await kept?.keys()) ?? []) await kept?.delete(old)
    await kept?.put(address, new Response(bytes))
  } catch {
    // The phone is full. It is fetched again next time.
  }
  return module
}
