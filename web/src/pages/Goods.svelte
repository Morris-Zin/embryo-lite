<script lang="ts">
  import { onMount } from 'svelte'
  import { problem } from '../lib/api.ts'
  import { calendar } from '../lib/calendar.svelte.ts'
  import { copy, type Found, type InShop, type Product } from '../lib/copy.svelte.ts'
  import { goodLine } from '../lib/line.ts'
  import { whileSeen } from '../lib/live.svelte.ts'
  import { session } from '../lib/session.svelte.ts'
  import { clock, count, day, dayAgo, money } from '../lib/show.ts'

  const MOST = 30
  type FromServer = Product & { stock: { shop_id: number; qty: number; on_the_way_qty: number }[] }

  let query = $state('')
  let asked = $state.raw<{ query: string; found: Found[] } | null>(null)
  let told = $state('')

  const everywhere = session.me?.can_see_other_shops_stock ?? false
  const shops = $derived(session.shops.filter((shop) => everywhere || shop.id === session.me?.shop_id))
  const level = String(session.shop?.default_price_level ?? 1)
  const changesPrices = $derived(session.me?.can_change_prices ?? false)

  const typed = $derived(query.trim())
  const kept = $derived.by<Found[] | null>(() => {
    // Read here so that the answer follows when the copy changes.
    void copy.as_of
    if (!copy.goods || !typed) return null
    const ids = shops.map((shop) => shop.id)
    return copy.goods.find(typed, changesPrices, MOST).map((product) => ({ product, stock: copy.goods!.inShops(product, ids) }))
  })
  const found = $derived(kept ?? (typed && asked ? asked.found : null))
  const waiting = $derived(!kept && typed !== '' && asked?.query !== typed && !told)

  const update = (whole: boolean) => copy.update((path) => session.get(path), whole)

  // Without the whole list on the phone, the server searches.
  $effect(() => {
    const wanted = typed
    if (copy.goods || !wanted) return
    told = ''
    const timer = setTimeout(async () => {
      try {
        const rows = await session.get<FromServer[]>(`/products?stock=all&q=${encodeURIComponent(wanted)}`)
        if (wanted !== typed) return
        const found = rows.map((product) => ({
          product,
          stock: product.stock.map(({ shop_id, qty, on_the_way_qty }) => ({ shop_id, qty, coming: on_the_way_qty })),
        }))
        asked = { query: wanted, found }
      } catch (error) {
        if (wanted === typed) told = problem(error)
      }
    }, 150)
    return () => clearTimeout(timer)
  })

  onMount(() => {
    const fresh = () => void (copy.started && update(goodLine()).catch(() => {}))
    fresh()
    return whileSeen(fresh, 15_000)
  })

  async function fetchAll(): Promise<void> {
    told = ''
    try {
      await update(true)
    } catch (error) {
      told = problem(error)
    }
  }

  const copied = $derived(dayAgo(0, copy.as_of))
  const sum = (stock: InShop[]) => stock.reduce((sum, shop) => sum + shop.qty, 0)
  const shopName = (id: number) => session.shops.find((shop) => shop.id === id)?.name ?? ''
</script>

<div class="search">
  <input
    type="search"
    bind:value={query}
    placeholder="အမည်၊ ကုဒ် သို့မဟုတ် Barcode"
    aria-label="ကုန်ပစ္စည်း ရှာရန်"
    autocomplete="off"
    autocapitalize="none"
    spellcheck="false"
    enterkeyhint="search"
  />
</div>

{#if told}<p class="note bad" role="alert">{told}</p>{/if}
{#if found}
  {#each found as { product, stock } (product.id)}
    <details class="product">
      <summary>
        <span class="name">{product.name}</span>
        <b>{product.prices[level] === undefined ? '—' : money(product.prices[level])}</b>
        <small>{product.code}{product.active ? '' : ' ရောင်းခြင်း ရပ်ထားသည်'}</small>
        <small class={{ bad: sum(stock) <= 0 }}>လက်ကျန် {count(sum(stock))} {product.sale_unit}</small>
      </summary>
      {#if product.photo_url}<img src={product.photo_url} alt="" loading="lazy" referrerpolicy="no-referrer" />{/if}
      <dl>
        {#each stock as shop (shop.shop_id)}
          <div>
            <dt>{shopName(shop.shop_id)}</dt>
            <dd class={{ bad: shop.qty < 0 }}>{count(shop.qty)}{shop.coming ? ` (လမ်းတွင် ${count(shop.coming)})` : ''}</dd>
          </div>
        {/each}
      </dl>
      <dl>
        {#each Object.entries(product.prices) as [number, cents] (number)}
          <div><dt>ဈေးနှုန်း {number}</dt><dd>{money(cents)}</dd></div>
        {/each}
      </dl>
    </details>
  {:else}
    <p class="note">ရှာမတွေ့ပါ</p>
  {/each}
  {#if found.length >= MOST}<p class="note">ပထမ {MOST} ခုသာ ပြထားသည်။ စာလုံး ထပ်ထည့်ပါ</p>{/if}
{:else if waiting}
  <p class="note">ရှာနေသည်…</p>
{/if}

<p class="note" role="status">
  {#if copy.goods}
    ကုန်ပစ္စည်း {count(copy.goods.size)} မျိုး၊ {copied === calendar.today ? '' : `${day(copied)} `}{clock(copy.as_of)} အထိ
    {#if copy.failed}<br /><span class="bad">အသစ် မယူနိုင်သေးပါ။ အင်တာနက်ကို စစ်ပါ</span>{/if}
  {:else if copy.busy}
    ကုန်စာရင်းကို ဖုန်းသို့ ကူးနေသည်…
  {:else if copy.ready}
    ကုန်စာရင်းကို ဖုန်းသို့ ကူးထားလျှင် ချက်ချင်း ရှာနိုင်သည်
    <button class="plain" onclick={fetchAll}>ကူးမည်</button>
  {/if}
</p>
