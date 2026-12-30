import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { Channel, attachment, type Message } from '../src/lib/channel.svelte.ts'
import { session } from '../src/lib/session.svelte.ts'
import worker, { type Env } from '../worker/index.ts'

const origin = 'https://app.example.org'
const server = 'https://shop.example.org'
const path = '/api/channel/' + crypto.randomUUID() + '/'
const id = crypto.randomUUID()
const member = { user_id: 8, owner: false, shop_id: 4 }
const me = vi.fn(() => Response.json(member))
const service = vi.fn(async (_url: string, _init: RequestInit) => Response.json({ messages: [] }))
const config: Env = {
  SERVERS: server, CHANNELS: { fetch: service }, DESKTOP_CHANNEL_KEY: crypto.randomUUID(), CHANNEL_SHOPS: { 4: 'a', 5: 'b' },
}
const request = (action: string, method = 'GET', headers = {}, options = {}) => worker.fetch(
  new Request(origin + path + action, { method, headers: { origin, authorization: 'Bearer sample', ...headers }, ...options }),
  config,
)
const read = async (env = config) => (await worker.fetch(new Request(origin + '/api/me'), env)).json()
let revision: string
const cookieFor = async () => (await request('open/4/' + revision, 'POST')).headers.get('set-cookie')!.split(';')[0]!
const json = (part: string) => JSON.parse(atob(part.replace(/-/g, '+').replace(/_/g, '/')))

afterEach(() => {
  vi.useRealTimers()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

describe('the channel service binding', () => {
  beforeEach(async () => {
    vi.stubGlobal('fetch', me)
    revision = (await read()).channels.revision
    me.mockClear()
    service.mockClear()
  })

  it('lists only mapped shops of this session and signs a short-lived, path-scoped grant', async () => {
    expect(await read()).toEqual({ ...member, channels: { shops: [4], revision } })
    expect(await read({ ...config, CHANNELS: undefined })).toEqual(member)
    expect(await read({ ...config, CHANNEL_SHOPS: { 4: 'a', 5: 'a' } })).toEqual({ ...member, channels: { shops: [], revision: expect.any(String) } })
    expect(await read({ ...config, DESKTOP_CHANNEL_KEY: 'short' })).toEqual(member)
    const opened = await request('open/4/' + revision, 'POST')
    expect(await opened.json()).toEqual({ seconds: 300 })
    expect(opened.headers.get('cache-control')).toBe('no-store')
    const set = opened.headers.get('set-cookie')!
    expect(set).toContain(`Max-Age=300; Path=${path}; HttpOnly; Secure; SameSite=Strict`)
    const [header, payload, signature] = set.split(';')[0]!.split('=')[1]!.split('.')
    const claims = json(payload!)
    expect(json(header!)).toEqual({ alg: 'HS256', typ: 'JWT' })
    expect(claims).toEqual({ iss: 'desktop', aud: 'shop-channel', sub: 'desktop:8', iat: expect.any(Number), exp: claims.iat + 300, shop_id: 'a' })
    const utf8 = new TextEncoder()
    const key = await crypto.subtle.importKey('raw', utf8.encode(config.DESKTOP_CHANNEL_KEY), { name: 'HMAC', hash: 'SHA-256' }, false, ['verify'])
    const bytes = Uint8Array.from(atob(signature!.replace(/-/g, '+').replace(/_/g, '/')), (ch) => ch.charCodeAt(0))
    expect(await crypto.subtle.verify('HMAC', key, bytes, utf8.encode(header + '.' + payload))).toBe(true)
    expect((await request('leave', 'POST')).headers.get('set-cookie')).toContain('Max-Age=0')
  })

  it('checks current shop on every renewal and refuses an unassigned, expired, wrong or cross-origin session', async () => {
    expect((await request('open/4/' + revision, 'POST', { authorization: 'Phone other' })).status).toBe(401)
    expect((await request('open/4/' + revision, 'POST', { origin: 'https://other.example.org' })).status).toBe(403)
    expect((await request('socket', 'GET', { origin: '' })).status).toBe(403)
    expect(me).not.toHaveBeenCalled()
    expect((await request('open/5/' + revision, 'POST')).status).toBe(403)
    const owner = { ...member, owner: true, shop_id: null }
    me.mockReturnValueOnce(Response.json(owner)).mockReturnValueOnce(Response.json(owner))
    const all = (await read()).channels
    expect(all.shops).toEqual([4, 5])
    expect((await request('open/5/' + all.revision, 'POST')).status).toBe(200)
    const cookie = await cookieFor()
    for (const who of [{ ...member, shop_id: 5 }, { ...member, shop_id: null }, { ...member, user_id: 0 }]) {
      me.mockReturnValueOnce(Response.json(who))
      expect((await request('open/4/' + revision, 'POST', { cookie })).status).toBe(403)
    }
    me.mockReturnValueOnce(new Response(null, { status: 401 }))
    expect((await request('open/4/' + revision, 'POST', { cookie })).status).toBe(401)
    expect((await request('messages', 'GET', { cookie: cookie.replace(path.split('/')[3]!, crypto.randomUUID()) })).status).toBe(401)
    expect((await request('calls', 'GET', { cookie })).status).toBe(405)
    expect(service).not.toHaveBeenCalled()
  })

  it('refuses renewal if the same shop now points to a different conversation', async () => {
    const before = await cookieFor()
    const next = { ...config, CHANNEL_SHOPS: { 4: 'c', 5: 'b' } }
    const open = (version: string) => worker.fetch(new Request(origin + path + 'open/4/' + version, {
      method: 'POST', headers: { origin, authorization: 'Bearer sample', cookie: before },
    }), next)
    expect((await open(revision)).status).toBe(403)
    const latest = (await read(next)).channels
    expect(latest.shops).toEqual([4])
    expect((await open(latest.revision)).status).toBe(200)
  })

  it('streams range reads and upload parts without forwarding the sign-in, other cookies or private headers', async () => {
    const cookie = 'ignored=other; ' + await cookieFor()
    const headers = { cookie, range: 'bytes=1-3', 'x-web-key': 'not-sent', apikey: 'not-sent' }
    service.mockResolvedValueOnce(new Response('abc', { status: 206, headers: { 'content-range': 'bytes 1-3/4', 'set-cookie': 'unexpected=1' } }))
    const media = await request('media/' + id, 'GET', headers)
    expect([media.status, media.headers.get('content-range'), media.headers.get('set-cookie'), await media.text()]).toEqual([206, 'bytes 1-3/4', null, 'abc'])
    expect(media.headers.get('content-security-policy')).toContain('sandbox')
    await request('messages?before=42', 'GET', { cookie })
    await request(`uploads/${id}/1`, 'PUT', { cookie }, { body: new Blob(['abcd']) })
    expect(me).toHaveBeenCalledExactlyOnceWith(server + '/me', expect.anything())
    const [read, page, upload] = service.mock.calls
    expect(read![0]).toBe('https://channel.invalid/v1/media/' + id)
    expect(Object.fromEntries(new Headers(read![1].headers))).toEqual({ range: 'bytes=1-3', authorization: 'Bearer ' + cookie.split('=').at(-1) })
    expect(page![0]).toBe('https://channel.invalid/v1/messages?before=42')
    expect(upload![1].body).toBeInstanceOf(ReadableStream)
    expect(await new Response(upload![1].body).text()).toBe('abcd')
  })
})

const message = (seq: number): Message => ({ seq, id: crypto.randomUUID(), sender: 'desktop:8', createdAt: 1000, text: 'ok', mime: '', size: 0 })
const answer = (data: unknown) => Response.json(data)
const post = () => vi.spyOn(session, 'post').mockResolvedValue({ seconds: 300 })

describe('the open conversation', () => {
  beforeEach(() => {
    vi.spyOn(session, 'token', 'get').mockReturnValue('session')
  })

  it('closes a late grant when the conversation is gone and never sends the draft under another token', async () => {
    let finish!: () => void
    post().mockImplementationOnce(() => new Promise((done) => { finish = () => done({ seconds: 300 }) }))
    const fetch = vi.fn(async () => answer({}))
    vi.stubGlobal('fetch', fetch)
    const room = new Channel(4)
    const sending = room.send({ id, text: 'A' })
    vi.spyOn(session, 'token', 'get').mockReturnValue('new')
    room.close()
    finish()
    await expect(sending).rejects.toThrow('left')
    expect(fetch).toHaveBeenCalledExactlyOnceWith(expect.stringMatching(/\/leave$/), expect.anything())
    expect(room.messages).toHaveLength(0)
  })

  it('refreshes once after a 401, reuses one grant for concurrent requests and ignores a late reply after sign-out', async () => {
    const grant = post()
    const one = message(1)
    const fetch = vi.fn(async () => answer({ messages: [one] })).mockResolvedValueOnce(new Response(null, { status: 401 }))
    vi.stubGlobal('fetch', fetch)
    const room = new Channel(4)
    await Promise.all([room.history(), room.history()])
    expect(grant).toHaveBeenCalledTimes(2)
    expect(room.messages).toEqual([one])
    fetch.mockImplementationOnce(async () => {
      room.close()
      return answer({ messages: [message(2)] })
    })
    await expect(room.history()).rejects.toThrow('left')
    expect(room.messages).toHaveLength(0)
  })

  it('retries the same metadata after a lost part and final acknowledgement, sending each saved part only once', async () => {
    vi.useFakeTimers()
    const grant = post()
    const media = new Blob([new Uint8Array(5 * 1024 * 1024 + 11)], { type: 'video/webm' })
    const calls: string[] = []
    const parts: number[] = []
    let complete = false
    const sent = { ...message(1), id, mime: media.type, size: media.size }
    const sizes: number[] = []
    vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
      const step = url.split('/').at(-1)!
      calls.push(step)
      if (step === 'uploads') {
        expect(JSON.parse(String(init.body))).toEqual({ id, text: 'ok', mime: media.type, size: media.size })
        return answer({ complete, parts })
      }
      if (step === 'complete') {
        if (complete) return answer(sent)
        complete = true
        return new Response(null, { status: 503 })
      }
      parts.push(Number(step))
      sizes.push((init.body as Blob).size)
      if (step === '1') throw new TypeError('lost answer')
      return new Response(null, { status: 204 })
    })
    const room = new Channel(4)
    const sending = room.send({ id, text: 'ok', media })
    await vi.advanceTimersByTimeAsync(5000)
    await sending
    expect(calls).toEqual(['uploads', '1', 'uploads', '2', 'complete', 'uploads', 'complete'])
    expect(sizes).toEqual([5 * 1024 * 1024, 11])
    expect(room.messages).toEqual([sent])
    expect(grant).toHaveBeenCalledTimes(1)
  })

  it('keeps the socket open, repairs gaps and drops old sockets on refresh or hide', async () => {
    vi.useFakeTimers()
    const grant = post()
    const page = Array.from({ length: 50 }, (_, i) => message(i + 51))
    const fetch = vi.fn(async () => answer({ messages: page })).mockResolvedValueOnce(answer({ messages: [message(1)] }))
    vi.stubGlobal('fetch', fetch)
    vi.stubGlobal('document', { hidden: false })
    vi.stubGlobal('location', { href: origin, protocol: 'https:' })
    const connections: Link[] = []
    class Link {
      constructor() { connections.push(this) }
      onopen!: () => Promise<void>
      onmessage!: (event: { data: string }) => void
      close = vi.fn()
      tell(seq: number) { this.onmessage({ data: JSON.stringify({ type: 'message', message: message(seq) }) }) }
    }
    vi.stubGlobal('WebSocket', Link)
    const room = new Channel(4)
    await room.connect()
    const first = connections[0]!
    await first.onopen()
    await vi.advanceTimersByTimeAsync(269_999)
    expect(first.close).not.toHaveBeenCalled()
    await vi.advanceTimersByTimeAsync(1)
    expect(first.close).toHaveBeenCalledOnce()
    const second = connections[1]!
    first.tell(101)
    second.tell(100)
    await second.onopen()
    expect(room.messages).toEqual(page)
    expect(room.older).toBe(true)
    for (let i = 101; i <= 230; i++) second.tell(i)
    expect(room.messages.length).toBe(100)
    expect(grant).toHaveBeenCalledTimes(2)
    vi.stubGlobal('document', { hidden: true })
    await room.connect()
    await vi.advanceTimersByTimeAsync(300_000)
    expect(second.close).toHaveBeenCalledOnce()
    expect(connections).toHaveLength(2)
  })

  it('refuses empty, oversized and unsupported video before sending', async () => {
    for (const [type, size] of [['video/mp4', 0], ['video/mp4', 512 * 1024 * 1024 + 1], ['text/plain', 5]]) {
      await expect(attachment({ type, size } as File)).rejects.toThrow('invalid_video')
    }
  })
})
