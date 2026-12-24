<script lang="ts">
  import { onMount } from 'svelte'
  import { Live, whileSeen } from '../lib/live.svelte.ts'
  import { allShops, type Profit, type ShopToday } from '../lib/reports.ts'
  import { profitOf, session } from '../lib/session.svelte.ts'
  import { count, day, dayAgo, kyat } from '../lib/show.ts'
  import Shops from './Shops.svelte'
  import State from './State.svelte'

  const profit = new Live<Profit>()
  const before = new Live<Profit>()
  const today = new Live<ShopToday>()
  const seesProfit = session.me?.can_see_profit ?? false
  let date = $state(dayAgo(0))

  function load(): void {
    date = dayAgo(0)
    if (!seesProfit) return today.open('/reports/today')
    // The dates are named, so that yesterday's figures are never shown as today's.
    profit.open(profitOf(date))
    before.open(profitOf(dayAgo(1)))
  }
  load()
  onMount(() => whileSeen(load))

  const shops = $derived(profit.value?.shops ?? [])
  const all = $derived(profit.value && allShops(shops))
  // What was fetched while that day was going on is not the whole day.
  const past = $derived(before.value && dayAgo(0, before.at) >= date && allShops(before.value.shops))
  // The answer of another day can be left when midnight passes without internet.
  const own = $derived(today.value?.date === date ? today.value : null)
</script>

<section class="hero">
  <p>{day(date)} ရောင်းရငွေ</p>
  <strong>{all ? kyat(all.net_sales_cents) : own ? kyat(own.net_sales_cents) : '…'}</strong>
  {#if past}<p>မနေ့က တစ်နေ့လုံး {kyat(past.net_sales_cents)}</p>{/if}
  {#if own}<p>ဘောက်ချာ {count(own.vouchers)} စောင်</p>{/if}
</section>

{#if all}
  <dl class="key">
    <div><dt>အကြမ်းအမြတ်</dt><dd class={{ bad: all.gross_profit_cents < 0 }}>{kyat(all.gross_profit_cents)}</dd></div>
    <div><dt>အသုံးစရိတ်</dt><dd>{kyat(all.expenses_cents)}</dd></div>
    <div><dt>အသားတင်အမြတ်</dt><dd class={{ bad: all.net_profit_cents < 0 }}>{kyat(all.net_profit_cents)}</dd></div>
    <div><dt>အသားတင် ရရှိငွေ</dt><dd>{kyat(all.net_received_cents)}</dd></div>
  </dl>
  {#if shops.length > 1}<Shops {shops} />{/if}
{:else if own}
  <dl class="key">
    <div><dt>ရောင်းရငွေ</dt><dd>{kyat(own.sales_cents)}</dd></div>
    <div><dt>ပြန်ပို့</dt><dd>{kyat(own.returns_cents)}</dd></div>
    <div><dt>အသားတင် ရရှိငွေ</dt><dd>{kyat(own.net_received_cents)}</dd></div>
    <div><dt>ယနေ့ အကြွေး</dt><dd>{kyat(own.due_from_today_cents)}</dd></div>
    <div><dt>အသုံးစရိတ်</dt><dd>{kyat(own.expenses_cents)}</dd></div>
  </dl>
{/if}
<State live={seesProfit ? profit : today} />
