// Opens the app from the phone without asking the internet, and fetches a newer one for next
// time. The app is a single file, so an old and a new part can never be mixed. Figures never
// pass through here.
const KEPT = 'app'

self.addEventListener('install', (event) => {
  event.waitUntil(renew().then(() => self.skipWaiting()))
})
self.addEventListener('activate', (event) => event.waitUntil(self.clients.claim()))

async function renew() {
  const reply = await fetch('/', { cache: 'no-cache' })
  // A sign-in page of a public Wi-Fi must not be kept in place of the app.
  if (!reply.ok || reply.redirected || reply.headers.get('x-app') !== 'shops') throw new Error('not the app')
  const page = await reply.clone().text()
  const search = await caches.open('search')
  const [name] = page.match(/search-[\w-]+\.wasm/) ?? []
  const old = await search.keys()
  // On a phone that searches by itself, the new page must find its program without internet too.
  if (name && old.length && !(await search.match(`/${name}`))) {
    const program = await fetch(`/${name}`)
    if (program.ok) await search.put(`/${name}`, program)
  }
  await (await caches.open(KEPT)).put('/', reply)
  for (const key of old) if (!key.url.endsWith(`/${name}`)) await search.delete(key)
}

self.addEventListener('fetch', (event) => {
  if (event.request.mode !== 'navigate') return
  event.respondWith(
    caches.match('/').then((kept) => {
      if (!kept) return fetch(event.request)
      event.waitUntil(renew().catch(() => {}))
      return kept
    }),
  )
})
