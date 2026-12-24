<script lang="ts">
  import { day, dayAgo, period, PERIODS, type Days } from '../lib/show.ts'

  let { choose }: { choose: (days: Days) => void } = $props()
  const OWN = PERIODS.length
  let chosen = $state(0)
  let days = $state(period(0))

  function pick(index: number): void {
    chosen = index
    if (index === OWN) return
    days = period(index)
    choose(days)
  }
  function type(): void {
    if (days.from && days.to && days.from <= days.to) choose({ ...days })
  }
</script>

<div class="days">
  <select value={chosen} onchange={(event) => pick(Number(event.currentTarget.value))} aria-label="ရက်">
    {#each PERIODS as name, index (index)}<option value={index}>{name}</option>{/each}
    <option value={OWN}>ရက်ရွေးမည်</option>
  </select>
  {#if chosen === OWN}
    <input type="date" bind:value={days.from} max={dayAgo(0)} onchange={type} aria-label="မှ" />
    <input type="date" bind:value={days.to} max={dayAgo(0)} onchange={type} aria-label="အထိ" />
  {:else}
    <!-- The page can stay open past midnight, and then "today" is not today. -->
    <small>{day(days.from)}{days.from === days.to ? '' : ` - ${day(days.to)}`}</small>
  {/if}
</div>
