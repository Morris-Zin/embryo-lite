<script lang="ts">
  import { profitLines, type ShopProfit } from '../lib/reports.ts'
  import { kyat } from '../lib/show.ts'

  let { shops }: { shops: ShopProfit[] } = $props()
  const most = $derived(Math.max(1, ...shops.map((shop) => shop.net_sales_cents)))
</script>

<!-- Each shop's sales beside the others, and everything about it when it is opened. -->
{#each shops as shop (shop.shop_id)}
  <details class="shop">
    <summary>
      <span class="name">{shop.shop}</span>
      <b>{kyat(shop.net_sales_cents)}</b>
      <span class="bar"><i style:width="{Math.max(0, (shop.net_sales_cents / most) * 100)}%"></i></span>
      <small class={{ bad: shop.gross_profit_cents < 0 }}>အကြမ်းအမြတ် {kyat(shop.gross_profit_cents)}</small>
    </summary>
    <dl>
      {#each profitLines(shop) as [name, cents] (name)}
        <div><dt>{name}</dt><dd class={{ bad: cents < 0 }}>{kyat(cents)}</dd></div>
      {/each}
    </dl>
  </details>
{/each}
