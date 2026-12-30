import { channel, enabled, withChannels } from './channel.ts'
import { readPage } from './reader.ts'

/**
 * Passes the app's questions on to the server. Cloudflare answers the phone from close by and
 * keeps its line to the server open, so a phone does not have to open one across the sea.
 *
 * Only what the app needs passes: reading, finding products, signing in and out, and writing down an order
 * with its photo. Every
 * one of them can be asked twice, which is why it may go to the other server when the first does
 * not answer. An order carries a key, so the server saves it once.
 */
export interface Env {
  /** Set in wrangler.jsonc, with a comma between two addresses. */
  SERVERS: string
  CHANNELS?: { fetch(url: string, init: RequestInit): Promise<Response> }
  CHANNEL_SHOPS?: Record<string, string>
  DESKTOP_CHANNEL_KEY?: string
  /** Shows our server that a visitor's address comes from here. `wrangler secret put WEB_KEY`. */
  WEB_KEY?: string
  /** Who reads photos of order pages, in the way of OpenAI's chat completions. Without these three nobody does. */
  READER_URL?: string
  READER_MODEL?: string
  /** `wrangler secret put READER_KEY`. */
  READER_KEY?: string
}

const POSTS = new Set(['/together', '/login', '/logout', '/switch-shop', '/orders', '/photos', '/products/likely'])
/** Answered here, and not by the server. */
const READ_PAGE = '/order-page'
/** After this the other server is asked. */
const PATIENCE = 8_000
/** Nobody else can be asked. The app itself waits a little longer than this. */
const ALONE = 22_000
/** How long to wait for a server to say whether it is the main one. */
const HEALTH = 2_000

/** Which server answered last. Nothing about a visitor is remembered. */
let usual = { server: '', reign: -1 }

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url)
    if (!url.pathname.startsWith('/api/')) return told(404, 'not_found')
    const path = url.pathname.slice(4)
    const inChannel = path.startsWith('/channel/')
    if (!inChannel && request.method !== 'GET' && !(request.method === 'POST' && (POSTS.has(path) || path === READ_PAGE))) return told(405, 'method_not_allowed')
    // A page of somebody else must not send anything in a visitor's name.
    const from = request.headers.get('origin')
    if (from && from !== url.origin) return told(403, 'forbidden')

    const servers = env.SERVERS.split(',').map((server) => server.trim().replace(/\/+$/, '')).filter(Boolean)
    const headers = new Headers()
    for (const name of ['authorization', 'content-type', 'accept-encoding', 'idempotency-key']) {
      const value = request.headers.get(name)
      if (value) headers.set(name, value)
    }
    if (env.WEB_KEY) {
      headers.set('x-web-key', env.WEB_KEY)
      headers.set('x-web-client', request.headers.get('cf-connecting-ip') ?? '')
    }
    if (inChannel) {
      headers.delete('content-type')
      headers.delete('accept-encoding')
      return channel(request, env, path, () => askServers(servers, '/me', { headers }))
    }
    if (path === READ_PAGE) {
      if (request.method !== 'POST') return told(405, 'method_not_allowed')
      headers.delete('content-type')
      return readPage(request, env, (path) => askServers(servers, path, { headers }))
    }
    const body = request.method === 'POST' ? await request.arrayBuffer() : undefined
    const reply = await askServers(servers, request.method === 'GET' ? path + url.search : path, { method: request.method, headers, body })
    // A server that says it is busy is passed on, so that the app does not blame the internet.
    if (!reply || reply.status === 502) return told(503, 'no_answer')
    if (path === '/me' && reply.ok && enabled(env)) return withChannels(reply, env)
    const passed = new Response(reply.body, reply)
    passed.headers.set('cache-control', 'no-store')
    return passed
  },
}

/** Asks the usual server, and the main one if that has changed. */
async function askServers(servers: string[], path: string, init: RequestInit): Promise<Response | null> {
  const ask = (server: string) =>
    within(servers.length > 1 ? PATIENCE : ALONE, (signal) => fetch(server + path, { ...init, signal, redirect: 'manual' }))
  const first = servers.includes(usual.server) ? usual.server : servers[0]
  if (!first) return null
  const reply = await ask(first)
  if (answered(reply) || servers.length < 2) return reply
  const main = await findMain(servers)
  return main ? ask(main) : reply
}

function answered(reply: Response | null): boolean {
  return reply !== null && reply.status !== 502 && reply.status !== 503
}

/** The server with the newest reign serves. See docs/standby.md. */
async function findMain(servers: string[]): Promise<string | null> {
  const found = await Promise.all(
    servers.map(async (server) => {
      const reply = await within(HEALTH, (signal) => fetch(`${server}/health`, { signal }))
      await reply?.body?.cancel()
      return { server, well: reply?.status === 200, reign: Number(reply?.headers.get('reign') ?? 0) }
    }),
  )
  const best = found.filter(({ well, reign }) => well && reign >= usual.reign).sort((a, b) => b.reign - a.reign)[0]
  if (!best) return null
  usual = { server: best.server, reign: best.reign }
  return best.server
}

/** `null` if there is no answer in time. What follows the first line may take longer. */
async function within(time: number, work: (signal: AbortSignal) => Promise<Response>): Promise<Response | null> {
  const stop = new AbortController()
  const timer = setTimeout(() => stop.abort(), time)
  try {
    return await work(stop.signal)
  } catch {
    return null
  } finally {
    clearTimeout(timer)
  }
}

function told(status: number, error: string): Response {
  return Response.json({ error, detail: null }, { status, headers: { 'cache-control': 'no-store' } })
}
