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
  await (await caches.open(KEPT)).put('/', reply)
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
