<script lang="ts">
  import { copy } from './lib/copy.svelte.ts'
  import { goodLine } from './lib/line.ts'
  import { whileSeen } from './lib/live.svelte.ts'
  import { place } from './lib/place.svelte.ts'
  import { session } from './lib/session.svelte.ts'
  import Channel from './pages/Channel.svelte'
  import Goods from './pages/Goods.svelte'
  import Order from './pages/Order.svelte'
  import Person from './pages/Person.svelte'
  import Reports from './pages/Reports.svelte'
  import SignIn from './pages/SignIn.svelte'
  import Today from './pages/Today.svelte'

  const TODAY = { id: 'today', name: 'ယနေ့' }
  const GOODS = { id: 'goods', name: 'ကုန်ပစ္စည်း' }
  const ORDER = { id: 'order', name: 'ကုန်ရောင်း အမှာ (SO)' }
  const REPORTS = { id: 'reports', name: 'အစီရင်ခံစာ' }

  const channels = $derived(session.shops.filter((shop) => session.me?.channels?.shops.includes(shop.id)))
  const chosen = $derived(channels.length === 1 ? channels[0] : channels.find((shop) => shop.id === Number(place.part)))
  const pages = $derived([
    ...(session.me?.can_see_totals || session.me?.can_see_profit ? [TODAY] : []),
    GOODS,
    ...(session.me?.can_handle_orders && session.me.shop_id ? [ORDER] : []),
    ...(session.me?.can_see_profit ? [REPORTS] : []),
    ...(channels.length ? [{ id: 'channel', name: 'စကားဝိုင်း' }] : []),
  ])
  const page = $derived(pages.find(({ id }) => id === place.page) ?? pages[0]!)
  let menu = $state(false)
  // Another person or shop starts with fresh pages.
  const person = $derived(session.me ? session.person : '')

  $effect(() => {
    if (!person) return void copy.expire()
    // The page on the screen asks first. Then rights are read again, in case they changed.
    const timer = setTimeout(() => {
      void session.refresh().catch(() => {})
      void copy.open(person).then(fetchGoods)
    }, 300)
    const stop = whileSeen(() => void session.refresh().catch(() => {}), 5 * 60_000)
    const stopCopy = whileSeen(() => void copy.retry(get, goodLine()).catch(() => {}), 15_000)
    return () => {
      clearTimeout(timer)
      stop()
      stopCopy()
    }
  })

  const get = <T,>(path: string) => session.get<T>(path)
  const update = () => void copy.update(get, goodLine()).catch(() => {})

  /** The whole list is large, so it waits for good internet or for somebody to ask for it. */
  function fetchGoods(): void {
    if (copy.started || goodLine()) update()
  }
</script>

{#if session.me}
  <header>
    <h1>{page.name}</h1>
    <button class="who" aria-expanded={menu} onclick={() => (menu = !menu)}>
      {session.shop?.name ?? session.me.username}
      <svg viewBox="0 0 12 8" width="12" height="8" aria-hidden="true"><path d="m1 1.5 5 5 5-5" /></svg>
    </button>
  </header>
  {#if menu}<Person close={() => (menu = false)} />{/if}
  {#key JSON.stringify(session.me)}
    <main>
      {#if page.id === 'channel'}
        {#if channels.length > 1}
          <div class="tabs">
            {#each channels as shop (shop.id)}
              <a href="#channel/{shop.id}" aria-current={chosen === shop ? 'page' : undefined}>{shop.name}</a>
            {/each}
          </div>
        {/if}
        {#if chosen}
          {#key JSON.stringify([session.token, chosen.id])}<Channel shop={chosen} />{/key}
        {:else}
          <p class="note">စကားပြောရန် ဆိုင်ရွေးပါ</p>
        {/if}
      {:else if page.id === 'today'}<Today />{:else if page.id === 'goods'}<Goods />{:else if page.id === 'order'}<Order />{:else}<Reports />{/if}
    </main>
  {/key}
  {#if pages.length > 1}
    <nav>
      {#each pages as { id, name } (id)}
        <a href="#{id}" aria-current={page.id === id ? 'page' : undefined} onclick={() => (menu = false)}>
          <svg viewBox="0 0 24 24" width="24" height="24" aria-hidden="true">
            {#if id === 'today'}<path d="M4 20V10m5.3 10V4m5.4 16v-8M20 20V7" />
            {:else if id === 'goods'}<path d="m4 8 8-4 8 4v8l-8 4-8-4zm0 0 8 4 8-4m-8 4v8" />
            {:else if id === 'order'}<path d="M4 8h3.5L9 5.5h6l1.5 2.5H20v11H4zm8 2.5a3 3 0 1 0 0 6 3 3 0 0 0 0-6" />
            {:else if id === 'channel'}<path d="M4 4h16v13H9l-5 4zM8 9h8m-8 4h5" />
            {:else}<path d="M6 3h9l4 4v14H6zM9.5 11h6m-6 4h6" />{/if}
          </svg>
          {name}
        </a>
      {/each}
    </nav>
  {/if}
{:else}
  <SignIn />
{/if}
