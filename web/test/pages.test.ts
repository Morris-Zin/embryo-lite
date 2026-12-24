import { afterEach, describe, expect, it, vi } from 'vitest'
import { Failure } from '../src/lib/api.ts'
import { prepare, type Choice } from '../src/lib/order.ts'
import { look, Order, pages } from '../src/lib/pages.svelte.ts'
import { session } from '../src/lib/session.svelte.ts'

const pen: Choice = { id: 7, code: 'P7', name: 'Pen A', sale_unit: 'ခု', purchase_unit: 'ခု', units_per_purchase_unit: 1, active: true, exact: false }
const order = () => new Order('Shop A', [prepare(1, { text: 'Pen A', qty: 2, unit: null, available: null, crossed_out: false }, [pen])])
const answers = (...all: (Failure | { id: number })[]) => {
  const post = vi.spyOn(session, 'post')
  for (const answer of all) answer instanceof Failure ? post.mockRejectedValueOnce(answer) : post.mockResolvedValueOnce(answer)
  return post
}
afterEach(() => vi.restoreAllMocks())

describe('an order without an answer', () => {
  it('cannot be changed until the server knows whether it was saved', async () => {
    const post = answers(new Failure('offline'), new Failure('unauthorized', 401), new Failure('slow', 429), { id: 5 })
    const saving = order()
    for (let times = 0; times < 3; times++) {
      await expect(saving.save()).rejects.toThrow()
      expect(saving.state).toBe('sent')
      saving.of({ id: 3, name: 'B', phone: '' })
      saving.change(1, (line) => ({ ...line, qty: 9 }))
    }
    await saving.save()
    expect([saving.state, saving.number]).toEqual(['saved', 5])
    // Four times the same, with the same key.
    expect(new Set(post.mock.calls.map((call) => JSON.stringify(call))).size).toBe(1)
  })

  it('can be changed when the server refused it', async () => {
    answers(new Failure('unauthorized', 401))
    const first = order()
    await expect(first.save()).rejects.toThrow()
    expect(first.state).toBe('open')
    answers(new Failure('offline'), new Failure('unknown_reference', 400))
    const second = order()
    await expect(second.save()).rejects.toThrow()
    await expect(second.save()).rejects.toThrow()
    expect(second.state).toBe('open')
  })

  it('waits for the person who sent it, and nobody else sees it', async () => {
    pages.open('one')
    const [lost, untouched] = [order(), order()]
    pages.orders = [lost, untouched]
    answers(new Failure('offline'))
    await expect(lost.save()).rejects.toThrow()
    expect(pages.waiting).toBe(true)
    pages.open('two')
    expect(pages.orders).toBeNull()
    pages.open('one')
    expect(pages.orders).toEqual([lost])
  })
})

it('keeps what was read when one search fails, but not for somebody who has left', async () => {
  const get = vi.spyOn(session, 'get').mockRejectedValueOnce(new Failure('offline')).mockResolvedValueOnce([pen])
  expect(await look(['a', 'b'])).toEqual([[], [pen]])
  get.mockRejectedValue(new Failure('left'))
  await expect(look(['a'])).rejects.toThrow('left')
})
