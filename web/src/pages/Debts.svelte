<script lang="ts">
  import { Live } from '../lib/live.svelte.ts'
  import type { Debt } from '../lib/reports.ts'
  import { session } from '../lib/session.svelte.ts'
  import { count, day, money } from '../lib/show.ts'
  import { words } from '../lib/text.ts'
  import State from './State.svelte'

  const report = new Live<Debt[]>()
  report.open('/reports/debts')
  let query = $state('')
  let shown = $state(100)

  const wanted = $derived(words(query))
  const rows = $derived(
    (report.value ?? []).filter((debt) => {
      const text = words(`${debt.customer} ${debt.phone ?? ''} ${debt.shop}`).join('')
      return wanted.every((word) => text.includes(word))
    }),
  )
  const sum = $derived(rows.reduce((sum, debt) => sum + debt.due_cents, 0))
</script>

{#if report.value}
  <div class="search">
    <input type="search" bind:value={query} placeholder="ဖောက်သည်အမည် သို့မဟုတ် ဖုန်း" aria-label="ဖောက်သည် ရှာရန်" autocomplete="off" spellcheck="false" />
  </div>
  <dl class="total"><div><dt>ကျန်ငွေ စုစုပေါင်း</dt><dd>{money(sum)}</dd></div></dl>
  {#each rows.slice(0, shown) as debt (`${debt.customer_id}-${debt.shop_id}`)}
    <div class="debt">
      <span class="name">{debt.customer}</span>
      <b>{money(debt.due_cents)}</b>
      <small>{debt.shop}၊ {day(debt.oldest)} မှ၊ {count(debt.vouchers)} စောင်</small>
      {#if debt.phone}<a href="tel:{debt.phone}">{debt.phone}</a>{/if}
    </div>
  {:else}
    <p class="note">{query ? 'ရှာမတွေ့ပါ' : 'အကြွေး မရှိပါ'}</p>
  {/each}
  {#if rows.length > shown}<button class="more" onclick={() => (shown += 100)}>နောက်ထပ် ပြမည်</button>{/if}
{/if}
<State live={report} />
