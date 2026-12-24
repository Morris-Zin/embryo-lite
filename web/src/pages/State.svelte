<script lang="ts">
  import { calendar } from '../lib/calendar.svelte.ts'
  import type { Live } from '../lib/live.svelte.ts'
  import { clock, dayAgo, day } from '../lib/show.ts'

  let { live }: { live: Live<unknown> } = $props()
  const old = $derived(live.at > 0 && dayAgo(0, live.at) !== calendar.today)
  const time = $derived(`${old ? `${day(dayAgo(0, live.at))} ` : ''}${clock(live.at)}`)
</script>

<!-- How old the figures are, and why there are no newer ones. -->
<div class={["state", { bad: live.problem }]} role="status">
  {#if live.problem}
    <span>{live.problem}{live.value ? `။ ${time} က စာရင်းကို ပြထားသည်` : ''}</span>
    <button class="plain" onclick={() => live.fetch()}>ထပ်ကြိုးစားမည်</button>
  {:else if live.value}
    <span>{time} အထိ</span>
    <button class="plain" disabled={live.loading} onclick={() => live.fetch()}>
      {live.loading ? 'ယူနေသည်…' : 'အသစ်ယူမည်'}
    </button>
  {:else}
    <span>ခဏစောင့်ပါ…</span>
  {/if}
</div>
