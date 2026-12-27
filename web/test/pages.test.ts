import { afterEach, describe, expect, it, vi } from 'vitest'
import { Failure } from '../src/lib/api.ts'
import { prepare, type Choice } from '../src/lib/order.ts'
import { look, Order, Page, pages } from '../src/lib/pages.svelte.ts'
import { session } from '../src/lib/session.svelte.ts'

const pen: Choice = { id: 7, code: 'P7', name: 'Pen A', sale_unit: 'ခု', purchase_unit: 'ခု', units_per_purchase_unit: 1, active: true, exact: false, points: 1000 }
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

describe('the photo of the page', () => {
  const from = (page: Page) => new Order('Shop A', order().lines, page)
  const sent = (post: ReturnType<typeof answers>) => post.mock.calls.map(([path, body]) => [path, (body as { photos?: number[] }).photos])

  it('goes once and is named by every order on it', async () => {
    const page = new Page(new Blob())
    const post = answers({ id: 40 }, { id: 5 }, { id: 6 })
    await from(page).save()
    await from(page).save()
    expect(sent(post)).toEqual([['/photos', undefined], ['/orders', [40]], ['/orders', [40]]])
  })

  it('is never missing from an order without a word', async () => {
    const post = answers(new Failure('no_answer'), { id: 40 }, { id: 5 })
    const page = new Page(new Blob())
    const saving = from(page)
    await expect(saving.save()).rejects.toThrow('photo_not_sent')
    // Nothing was saved, so it can still be changed.
    expect([saving.state, page.failed]).toEqual(['open', true])
    await saving.save()
    expect([saving.state, saving.bare, page.failed]).toEqual(['saved', false, false])
    expect(sent(post)).toEqual([['/photos', undefined], ['/photos', undefined], ['/orders', [40]]])
  })

  it('is left out when somebody says so, and the order stays the same when it is sent again', async () => {
    const post = answers(new Failure('busy', 503), new Failure('no_answer'), { id: 5 })
    const saving = from(new Page(new Blob()))
    await expect(saving.save()).rejects.toThrow('photo_not_sent')
    await expect(saving.save(false)).rejects.toThrow('no_answer')
    expect(saving.state).toBe('sent')
    await saving.save()
    expect([saving.state, saving.bare]).toEqual(['saved', true])
    expect(sent(post)).toEqual([['/photos', undefined], ['/orders', undefined], ['/orders', undefined]])
  })

  it('has longer than other questions, because it is large', async () => {
    const post = answers({ id: 40 }, { id: 5 })
    await from(new Page(new Blob())).save()
    expect(post.mock.calls[0]![2]!.patience).toBeGreaterThanOrEqual(60_000)
  })

  it('is sent again when the server no longer has it', async () => {
    const post = answers({ id: 40 }, new Failure('unknown_photo', 422), { id: 41 }, { id: 5 })
    const saving = from(new Page(new Blob()))
    await expect(saving.save()).rejects.toThrow('unknown_photo')
    await saving.save()
    expect(sent(post)).toEqual([['/photos', undefined], ['/orders', [40]], ['/photos', undefined], ['/orders', [41]]])
  })

  it('that could not be sent keeps its order for whoever comes back to it', async () => {
    pages.open('three')
    const [unsaved, untouched] = [from(new Page(new Blob())), order()]
    pages.orders = [unsaved, untouched]
    answers(new Failure('no_answer'))
    await expect(unsaved.save()).rejects.toThrow('photo_not_sent')
    pages.open('four')
    pages.open('three')
    expect(pages.orders).toEqual([unsaved])
  })

  it('goes only once more when two orders hear that it is gone', async () => {
    const gone = new Failure('unknown_photo', 422)
    const page = new Page(new Blob())
    const [one, two] = [from(page), from(page)]
    const refusals: ((error: Failure) => void)[] = []
    const post = answers({ id: 40 })
    for (let times = 0; times < 2; times++) post.mockImplementationOnce(() => new Promise((_, refuse) => refusals.push(refuse)))
    const saving = [one.save(), two.save()].map((save) => save.catch(({ code }) => code))
    await vi.waitFor(() => expect(refusals.length).toBe(2))
    refusals[0]!(gone)
    expect(await saving[0]).toBe('unknown_photo')
    answers({ id: 41 }, { id: 5 })
    await one.save()
    refusals[1]!(gone)
    expect(await saving[1]).toBe('unknown_photo')
    expect(page.failed).toBe(false)
    answers({ id: 6 })
    await two.save()
    expect(sent(post).at(-1)).toEqual(['/orders', [41]])
  })

  it('saves nothing for somebody who has left meanwhile', async () => {
    const post = answers(new Failure('left'))
    const saving = from(new Page(new Blob()))
    await expect(saving.save()).rejects.toThrow('left')
    expect([post.mock.calls.length, saving.state]).toEqual([1, 'sent'])
  })
})

describe('looking up what was read', () => {
  const line = (text: string, code: string | null = null) => ({ text, qty: 1, unit: null, available: null, crossed_out: false, code })
  const book = { ...pen, id: 8, code: 'B8' }

  it('puts what the reader recognised first', async () => {
    const post = vi.spyOn(session, 'post').mockResolvedValueOnce([[book, pen], [book], [], [{ ...pen, exact: true }]])
    expect(await look([line('a', 'P7'), line('b'), line('c', 'P7')])).toEqual([[pen, book], [book], [{ ...pen, points: 0 }]])
    expect(post).toHaveBeenCalledExactlyOnceWith('/products/likely', { texts: ['a', 'b', 'c', 'P7'], most: 5 }, { token: session.token })
  })

  it('keeps the lines when a search fails, but not for somebody who has left', async () => {
    const post = vi.spyOn(session, 'post').mockRejectedValueOnce(new Failure('no_answer')).mockResolvedValueOnce([[pen]])
    const many = Array.from({ length: 101 }, () => line('a'))
    expect((await look(many)).map((found) => found.length)).toEqual([...Array(100).fill(0), 1])
    post.mockRejectedValue(new Failure('left'))
    await expect(look([line('a')])).rejects.toThrow('left')
  })
})

describe('reading a photo', () => {
  afterEach(() => {
    pages.clear()
    vi.unstubAllGlobals()
  })

  function convert() {
    const photo = new Blob(['page'])
    let finish!: () => void
    vi.stubGlobal('Image', class {
      naturalWidth = 20
      naturalHeight = 20
      decode() { return Promise.resolve() }
    })
    vi.stubGlobal('document', {
      createElement: () => ({
        getContext: () => ({ drawImage: () => {} }),
        toBlob: (done: (value: Blob) => void) => { finish = () => done(photo) },
      }),
    })
    pages.open(session.person)
    const reading = pages.read(new File(['page'], 'page.jpg'))
    return { reading, photo, finish: () => finish() }
  }

  it('discards conversion after leaving and returning to the same page', async () => {
    const post = answers()
    const pending = convert()
    await Promise.resolve()
    expect(pages.busy).toBe(true)
    pages.open('other')
    pages.open(session.person)
    const newer = order()
    pages.orders = [newer]
    pending.finish()
    await pending.reading
    expect(post).not.toHaveBeenCalled()
    expect([pages.photo, pages.busy, pages.orders]).toEqual(['', false, [newer]])
  })

  it('discards a conversion when the session changes away from the order screen', async () => {
    const post = answers()
    const pending = convert()
    await Promise.resolve()
    vi.spyOn(session, 'token', 'get').mockReturnValue('next')
    pending.finish()
    await pending.reading
    expect(post).not.toHaveBeenCalled()
    expect([pages.photo, pages.busy, pages.orders]).toEqual(['', false, null])
  })

  it('reads and stores the current photo with the same session', async () => {
    vi.spyOn(session, 'token', 'get').mockReturnValue('current')
    const post = answers().mockResolvedValueOnce({ orders: [{ lines: [] }] }).mockResolvedValueOnce({ id: 1 })
    const pending = convert()
    await Promise.resolve()
    pending.finish()
    await pending.reading
    expect(post.mock.calls.map(([path, body, options]) => [path, body, options?.token])).toEqual([
      ['/order-page', pending.photo, 'current'], ['/photos', pending.photo, 'current'],
    ])
    expect(pages.orders).toHaveLength(1)
    expect(pages.busy).toBe(false)
  })
})
