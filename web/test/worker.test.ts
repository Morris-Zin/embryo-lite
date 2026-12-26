import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { Env } from '../worker/index.ts'
import { LARGEST, understand } from '../worker/reader.ts'

const A = 'https://a.example.com'
const B = 'https://b.example.com'
type Answer = (request: { path: string; init: RequestInit }) => Response | Promise<Response>
let servers: Record<string, Answer>
let asked: string[]
let worker: { fetch(request: Request, env: Env): Promise<Response> }

const down: Answer = () => Promise.reject(new TypeError('connection refused'))
const main = (reign: number, name: string): Answer => ({ path }) =>
  path === '/health' ? new Response('ok', { headers: { reign: String(reign) } }) : Response.json({ name })

beforeEach(async () => {
  asked = []
  vi.stubGlobal('fetch', async (address: string, init: RequestInit = {}) => {
    const url = new URL(address)
    asked.push(`${init.method ?? 'GET'} ${address}`)
    return servers[url.origin]!({ path: url.pathname + url.search, init })
  })
  vi.resetModules()
  worker = (await import('../worker/index.ts')).default
})
afterEach(() => vi.unstubAllGlobals())

const get = (path: string, init: RequestInit = {}) =>
  worker.fetch(new Request(`https://web.example.com${path}`, init), { SERVERS: `${A}, ${B}`, WEB_KEY: 'secret' })

it('passes questions on and lets nobody keep the answers', async () => {
  let headers = new Headers()
  servers = { [A]: ({ path, init }) => ((headers = new Headers(init.headers)), Response.json({ path })), [B]: down }
  const reply = await get('/api/products?q=a%20b', {
    headers: { authorization: 'Bearer t', cookie: 'x=1', 'x-forwarded-for': '1.1.1.1', 'x-web-client': '6.6.6.6', 'cf-connecting-ip': '9.9.9.9' },
  })
  expect(await reply.json()).toEqual({ path: '/products?q=a%20b' })
  expect(reply.headers.get('cache-control')).toBe('no-store')
  expect(Object.fromEntries(headers)).toEqual({ authorization: 'Bearer t', 'x-web-key': 'secret', 'x-web-client': '9.9.9.9' })
})

it('lets only reading and signing in through', async () => {
  servers = { [A]: main(1, 'a'), [B]: down }
  expect((await get('/api/sales', { method: 'POST', body: '{}' })).status).toBe(405)
  expect((await get('/api/shops/1', { method: 'PUT', body: '{}' })).status).toBe(405)
  expect((await get('/api/login', { method: 'POST', body: '{}', headers: { origin: 'https://other.example.com' } })).status).toBe(403)
  expect((await get('/elsewhere')).status).toBe(404)
  expect(asked).toEqual([])
  expect((await get('/api/login', { method: 'POST', body: '{}', headers: { origin: 'https://web.example.com' } })).status).toBe(200)
})

it('changes to the other server, stays there, and never goes back to an older reign', async () => {
  servers = { [A]: down, [B]: main(2, 'b') }
  expect(await (await get('/api/me')).json()).toEqual({ name: 'b' })
  asked = []
  // The old one is back, but the shops are served by the other.
  servers[A] = main(1, 'a')
  expect(await (await get('/api/me')).json()).toEqual({ name: 'b' })
  expect(asked).toEqual([`GET ${B}/me`])
  servers[B] = () => new Response('', { status: 502 })
  expect((await get('/api/me')).status).toBe(503)
  servers[A] = main(3, 'a')
  expect(await (await get('/api/me')).json()).toEqual({ name: 'a' })
})

it('passes on that a server is busy, and takes an address with a slash', async () => {
  servers = { [A]: () => Response.json({ error: 'busy' }, { status: 503 }) }
  const reply = await worker.fetch(new Request('https://web.example.com/api/me'), { SERVERS: `${A}/` })
  expect([reply.status, await reply.json()]).toEqual([503, { error: 'busy' }])
  expect(asked).toEqual([`GET ${A}/me`])
})

it('does not take a refusal or a fault for a server that is gone', async () => {
  for (const status of [401, 403, 409, 429, 500]) {
    servers = { [A]: () => Response.json({ error: 'x' }, { status }), [B]: main(9, 'b') }
    expect((await get('/api/me')).status).toBe(status)
  }
  expect(asked.some((line) => line.includes(B))).toBe(false)
})

describe('reading an order page', () => {
  const READER = 'https://reader.example.com'
  const JPEG = new Uint8Array([0xff, 0xd8, 0xff, 1, 2, 3])
  const line = { text: 'Pen A', qty: 3, unit: null, available: null, crossed_out: false }
  const says = (content: unknown, finish_reason = 'stop') => ({ choices: [{ finish_reason, message: { content: JSON.stringify(content) } }] })
  const goods = [{ code: 'P1', name: 'Pen A' }, { code: 'B2', name: 'Book\nB' }]
  const seller: Answer = ({ path }) => Response.json(path === '/me' ? { can_handle_orders: true, shop_id: 1 } : goods)
  const read = (photo: Uint8Array = JPEG, more: Partial<Env> = {}) =>
    worker.fetch(
      new Request('https://web.example.com/api/order-page', { method: 'POST', body: photo as BodyInit, headers: { authorization: 'Bearer t', 'content-type': 'image/jpeg' } }),
      { SERVERS: A, READER_URL: `${READER}/chat`, READER_MODEL: 'm', READER_KEY: 'reader-key', ...more },
    )

  it('asks who it is, and then the reader, which learns nothing about them', async () => {
    let sent: RequestInit = {}
    servers = { [A]: seller, [READER]: ({ init }) => ((sent = init), Response.json(says({ orders: [{ customer: 'A', lines: ['Pen A|1|3|||'] }] }))) }
    const reply = await read()
    expect(await reply.json()).toEqual({ orders: [{ customer: 'A', lines: [{ ...line, code: 'P1' }] }] })
    expect(reply.headers.get('cache-control')).toBe('no-store')
    expect(asked).toEqual([`GET ${A}/me`, `GET ${A}/products/lately`, `POST ${READER}/chat`])
    expect(Object.fromEntries(new Headers(sent.headers))).toEqual({ authorization: 'Bearer reader-key', 'content-type': 'application/json' })
    const body = JSON.parse(String(sent.body))
    expect(body.provider.data_collection).toBe('deny')
    expect(body.messages[0].content).toMatch(/\n1\. Pen A\n2\. Book B\n\nCopy the page straight away\./)
    expect(body.service_tier).toBe('flex')
    expect(body.messages[1].content[0].image_url.url).toBe('data:image/jpeg;base64,/9j/AQID')
  })

  it('costs nothing for somebody who may not, for other files and without a reader', async () => {
    const reader = vi.fn(() => Response.json({}))
    servers = { [A]: () => Response.json({ error: 'unauthorized' }, { status: 401 }), [READER]: reader }
    expect((await read()).status).toBe(401)
    servers[A] = () => Response.json({ can_handle_orders: false, shop_id: 1 })
    expect((await read()).status).toBe(403)
    servers[A] = () => Response.json({ can_handle_orders: true, shop_id: null })
    expect((await read()).status).toBe(403)
    servers[A] = down
    expect((await read()).status).toBe(503)
    servers[A] = seller
    expect((await read(new Uint8Array([1, 2, 3]))).status).toBe(422)
    expect((await read(new Uint8Array(LARGEST + 1).fill(0xff))).status).toBe(413)
    expect(await (await read(JPEG, { READER_KEY: undefined })).json()).toEqual({ error: 'no_reader', detail: null })
    expect((await get('/api/order-page')).status).toBe(405)
    expect(reader).not.toHaveBeenCalled()
  })

  it('reads without the list when there is none', async () => {
    for (const answer of [() => Response.json({ error: 'busy' }, { status: 503 }), () => Response.json(null), () => new Response('nonsense')]) {
      servers = { [A]: (request) => (request.path === '/me' ? seller(request) : answer()), [READER]: () => Response.json(says({ orders: [{ customer: 'A', lines: ['Pen A|1|3|||'] }] })) }
      expect(await (await read()).json()).toEqual({ orders: [{ customer: 'A', lines: [{ ...line, code: null }] }] })
    }
  })

  it('does not wait long for the list', async () => {
    vi.useFakeTimers()
    const hanging = () => new Response(new ReadableStream({}))
    servers = { [A]: (request) => (request.path === '/me' ? seller(request) : hanging()), [READER]: () => Response.json(says({ orders: [] })) }
    const reply = read()
    await vi.advanceTimersByTimeAsync(4_000)
    expect((await reply).status).toBe(200)
    vi.useRealTimers()
  })

  it('pays the usual price only when the cheap reader is full', async () => {
    const tiers: unknown[] = []
    const full: Answer = ({ init }) => {
      tiers.push(JSON.parse(String(init.body)).service_tier)
      return tiers.length === 1 ? new Response('', { status: 503 }) : Response.json(says({ orders: [] }))
    }
    servers = { [A]: seller, [READER]: full }
    expect((await read()).status).toBe(200)
    expect(tiers).toEqual(['flex', undefined])
  })

  it('says so when the reader fails', async () => {
    servers = { [A]: seller, [READER]: () => new Response('no money left', { status: 402 }) }
    expect(await (await read()).json()).toEqual({ error: 'reader_busy', detail: null })
    servers[READER] = () => Response.json(says('nonsense'))
    expect(await (await read()).json()).toEqual({ error: 'not_read', detail: null })
  })

  it('takes nothing on trust from the reader', () => {
    expect(understand(says({ orders: [{ customer: 'A', lines: ['Pen A|1|3|||'] }] }, 'length'))).toBeNull()
    expect(understand(says({ orders: [{ customer: 'A' }] }))).toBeNull()
    expect(understand(null)).toBeNull()
    expect(understand(says({ orders: [{ customer: 'A', lines: [{ text: 'Pen' }] }] }))).toBeNull()
    const odd = [' Pen |7|-4||1.5|yes', '|1|1|||', 'B|3', 'C | D||12| box |6|x']
    expect(understand(says({ orders: [{ customer: 7, lines: odd }, { lines: [] }] }), goods)).toEqual([
      {
        customer: null,
        lines: [
          { text: 'Pen', qty: null, unit: null, available: null, crossed_out: false, code: null },
          { text: 'B', qty: null, unit: null, available: null, crossed_out: false, code: null },
          { text: 'C   D', qty: 12, unit: 'box', available: 6, crossed_out: true, code: null },
        ],
      },
    ])
  })
})

it('passes an order on with its key', async () => {
  let headers = new Headers()
  servers = { [A]: ({ init }) => ((headers = new Headers(init.headers)), Response.json({ id: 1 })) }
  const reply = await get('/api/orders', { method: 'POST', body: '{}', headers: { 'idempotency-key': 'k-12345678' } })
  expect(reply.status).toBe(200)
  expect(headers.get('idempotency-key')).toBe('k-12345678')
  expect((await get('/api/orders/1/cancel', { method: 'POST', body: '{}' })).status).toBe(405)
})

it('passes the photo of an order page on as it is', async () => {
  let got: RequestInit = {}
  let to = ''
  servers = { [A]: ({ path, init }) => ((got = init), (to = path), Response.json({ id: 4 })), [B]: down }
  await get('/api/photos?for=expense&of=1', { method: 'POST', body: new Uint8Array([0xff, 0xd8, 1]), headers: { 'content-type': 'image/jpeg' } })
  // Only to wait for its order, and not onto something that is there already.
  expect(to).toBe('/photos')
  expect([...new Uint8Array(got.body as ArrayBuffer)]).toEqual([0xff, 0xd8, 1])
  expect(new Headers(got.headers).get('content-type')).toBe('image/jpeg')
})

it('passes grouped reads to the server and still refuses an expense write', async () => {
  const body = JSON.stringify({ paths: ['/expenses?shop_id=1', '/cash-day?shop_id=1'] })
  servers = { [A]: ({ init }) => new Response(init.body), [B]: down }
  const reply = await get('/api/together', { method: 'POST', body })
  expect(await reply.text()).toBe(body)
  expect(reply.headers.get('cache-control')).toBe('no-store')
  expect((await get('/api/expenses', { method: 'POST', body: '{}' })).status).toBe(405)
  expect(asked).toEqual([`POST ${A}/together`])
})
