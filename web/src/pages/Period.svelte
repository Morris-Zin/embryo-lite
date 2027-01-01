<script lang="ts">
  import { day, dayAgo, period, reportRange, PERIODS, type Days } from '../lib/show.ts'

  let { choose }: { choose: (days: Days) => void } = $props()
  const OWN = PERIODS.length
  let chosen = $state(0)
  let days = $state(period(0))
  let invalid = $state(false)

  function pick(index: number): void {
    chosen = index
    invalid = false
    if (index === OWN) return
    days = period(index)
    type()
  }
  function type(): void {
    const selected = reportRange(days, dayAgo(0))
    invalid = selected === null
    if (selected) choose(selected)
  }
</script>

<div class="days">
  <select value={chosen} onchange={(event) => pick(Number(event.currentTarget.value))} aria-label="ရက်">
    {#each PERIODS as name, index (index)}<option value={index}>{name}</option>{/each}
    <option value={OWN}>ရက်ရွေးမည်</option>
  </select>
  {#if chosen === OWN}
    <input type="date" bind:value={days.from} max={dayAgo(0)} onchange={type} aria-invalid={invalid} aria-label="မှ" />
    <input type="date" bind:value={days.to} max={dayAgo(0)} onchange={type} aria-invalid={invalid} aria-label="အထိ" />
    {#if invalid}<small role="status">ရက်စွဲများကို ပြန်စစ်ပါ။ အစီရင်ခံစာ မပြောင်းရသေးပါ။</small>{/if}
  {:else}
    <!-- The page can stay open past midnight, and then "today" is not today. -->
    <small>{day(days.from)}{days.from === days.to ? '' : ` - ${day(days.to)}`}</small>
  {/if}
</div>
