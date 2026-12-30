import type { Env } from './index.ts'

type Member = { user_id: number; owner: boolean; shop_id: number | null }
const LIFETIME = 300
const utf8 = new TextEncoder()
const ROOM = /^\/channel\/([a-f0-9-]{36})\/(.+)$/
const MEDIA = /^media\/[a-f0-9-]{36}$/
const PART = /^uploads\/[a-f0-9-]{36}\/\d{1,3}$/
const COMPLETE = /^uploads\/[a-f0-9-]{36}\/complete$/

export function enabled(env: Env): boolean {
  return !!env.CHANNELS && !!env.CHANNEL_SHOPS && !!env.DESKTOP_CHANNEL_KEY && utf8.encode(env.DESKTOP_CHANNEL_KEY).length >= 32
}

function allowed(env: Env, me: Member): number[] {
  if (!Number.isSafeInteger(me?.user_id) || me.user_id <= 0) return []
  const shops = Object.entries(env.CHANNEL_SHOPS!)
  const distinct = new Set(shops.map(([, name]) => name))
  if (distinct.size !== shops.length) return []
  return shops.filter(([id, name]) =>
    /^[1-9]\d*$/.test(id) && Number.isSafeInteger(Number(id)) &&
    typeof name === 'string' && /^[a-zA-Z0-9_-]{1,96}$/.test(name) &&
    (me.owner === true || me.shop_id === Number(id))
  ).map(([id]) => Number(id))
}

const json = (data: unknown, status = 200, cookie?: string) => {
  const headers = new Headers({ 'cache-control': 'no-store' })
  if (cookie) headers.set('set-cookie', cookie)
  return Response.json(data, { status, headers })
}
const denied = (error: string, status: number) => json({ error, detail: null }, status)

async function channels(env: Env, me: Member) {
  const shops = allowed(env, me)
  const map = shops.map((id) => [id, env.CHANNEL_SHOPS![id]])
  const digest = await crypto.subtle.digest('SHA-256', utf8.encode(JSON.stringify(map)))
  return { shops, revision: encoded(new Uint8Array(digest)) }
}

export async function withChannels(reply: Response, env: Env): Promise<Response> {
  const me = await reply.json() as Member
  return json({ ...me, channels: await channels(env, me) })
}

function encoded(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes)).replace(/=+$/, '').replace(/\+/g, '-').replace(/\//g, '_')
}

async function grant(env: Env, me: Member, shop: number): Promise<string> {
  const key = await crypto.subtle.importKey('raw', utf8.encode(env.DESKTOP_CHANNEL_KEY!), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign'])
  const iat = Math.floor(Date.now() / 1000)
  const claims = {
    iss: 'desktop', aud: 'shop-channel', sub: `desktop:${me.user_id}`, shop_id: env.CHANNEL_SHOPS![shop], iat, exp: iat + LIFETIME,
  }
  const encode = (value: object) => encoded(utf8.encode(JSON.stringify(value)))
  const input = `${encode({ alg: 'HS256', typ: 'JWT' })}.${encode(claims)}`
  const signature = await crypto.subtle.sign('HMAC', key, utf8.encode(input))
  return `${input}.${encoded(new Uint8Array(signature))}`
}

export async function channel(request: Request, env: Env, path: string, who: () => Promise<Response | null>): Promise<Response> {
  const match = ROOM.exec(path)
  if (!match || !enabled(env)) return denied('not_found', 404)
  const [, nonce, action = ''] = match
  const { method } = request
  const url = new URL(request.url)
  const socket = action === 'socket'
  if ((socket || !['GET', 'HEAD'].includes(method)) && request.headers.get('origin') !== url.origin) return denied('forbidden', 403)
  const name = `__Secure-channel-${nonce}=`
  const cookie = (value: string, seconds: number) =>
    `${name}${value}; Max-Age=${seconds}; Path=/api/channel/${nonce}/; HttpOnly; Secure; SameSite=Strict`

  if (action === 'leave' && method === 'POST') return json({}, 200, cookie('', 0))
  const open = /^open\/([1-9]\d*)\/([A-Za-z0-9_-]{43})$/.exec(action)
  if (open && method === 'POST') {
    if (!request.headers.get('authorization')?.startsWith('Bearer ')) return denied('unauthorized', 401)
    const reply = await who()
    if (!reply?.ok) return reply?.status === 401 ? denied('unauthorized', 401) : denied('no_answer', 503)
    const me = await reply.json() as Member
    const shop = Number(open[1])
    const { shops, revision } = await channels(env, me)
    if (!shops.includes(shop) || revision !== open[2]) return denied('forbidden', 403)
    return json({ seconds: LIFETIME }, 200, cookie(await grant(env, me, shop), LIFETIME))
  }

  const read = (method === 'GET' && (socket || action === 'messages')) || (['GET', 'HEAD'].includes(method) && MEDIA.test(action))
  const write = method === 'POST' && (action === 'messages' || action === 'uploads' || COMPLETE.test(action))
  if (!(read || write || (method === 'PUT' && PART.test(action)))) return denied('method_not_allowed', 405)
  const token = request.headers.get('cookie')?.split(';').map((one) => one.trim()).find((one) => one.startsWith(name))?.slice(name.length)
  if (!token) return denied('unauthorized', 401)
  const headers = new Headers({ authorization: `Bearer ${token}` })
  for (const field of socket ? ['upgrade', 'sec-websocket-key', 'sec-websocket-version'] : ['content-type', 'content-length', 'range']) {
    const value = request.headers.get(field)
    if (value) headers.set(field, value)
  }
  const reply = await env.CHANNELS!.fetch(`https://channel.invalid/v1/${action}${url.search}`, {
    method, headers, body: request.body, redirect: 'manual',
  })
  if (reply.status === 101) return reply
  if (reply.status >= 300 && reply.status < 400) return denied('no_answer', 503)
  const passed = new Response(reply.body, reply)
  passed.headers.set('cache-control', 'no-store')
  passed.headers.set('x-content-type-options', 'nosniff')
  // A file from the channel that is opened by itself must never run as a page of this site.
  passed.headers.set('content-security-policy', "default-src 'none'; sandbox")
  passed.headers.delete('set-cookie')
  return passed
}
