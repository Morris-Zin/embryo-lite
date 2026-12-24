import { afterEach, beforeEach, expect, it, vi } from 'vitest'

const A = 'https://a.example.com'
const B = 'https://b.example.com'
type Answer = (request: { path: string; init: RequestInit }) => Response | Promise<Response>
let servers: Record<string, Answer>
let asked: string[]
let worker: { fetch(request: Request, env: { SERVERS: string; WEB_KEY?: string }): Promise<Response> }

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
