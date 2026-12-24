<script lang="ts">
  import { Live } from '../lib/live.svelte.ts'
  import { allShops, profitLines, type Profit } from '../lib/reports.ts'
  import { kyat, period, type Days } from '../lib/show.ts'
  import Period from './Period.svelte'
  import Shops from './Shops.svelte'
  import State from './State.svelte'

  const report = new Live<Profit>()
  const open = ({ from, to }: Days) => report.open(`/reports/profit?from=${from}&to=${to}`)
  open(period(0))
  const shops = $derived(report.value?.shops ?? [])
</script>

<Period choose={open} />
{#if report.value}
  <dl class="total">
    {#each profitLines(allShops(shops)) as [name, cents] (name)}
      <div><dt>{name}</dt><dd class={{ bad: cents < 0 }}>{kyat(cents)}</dd></div>
    {/each}
  </dl>
  {#if shops.length > 1}<Shops {shops} />{/if}
{/if}
<State live={report} />
