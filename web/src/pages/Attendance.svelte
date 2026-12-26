<script lang="ts">
  import { untrack } from 'svelte'
  import { attendancePath, attendanceStatus, type AttendanceStatus } from '../lib/attendance.ts'
  import { calendar } from '../lib/calendar.svelte.ts'
  import { Live } from '../lib/live.svelte.ts'
  import { session } from '../lib/session.svelte.ts'
  import { clock, day, dayAgo } from '../lib/show.ts'
  import State from './State.svelte'

  type Person = { person_id: number; name: string }
  type Visit = Person & { status: AttendanceStatus; came_at: number | null; left_at: number | null; asked_at: number | null }
  type Summary = Person & { present: number; absent: number; never_left: number; minutes: number }
  type Report = { date: string; start: string | null; end: string | null; people: Visit[] }
    | { from: string; to: string; people: Summary[] }

  let shop = $state(session.shop?.id ?? session.shops[0]?.id)
  let date = $state(dayAgo(0))
  let month = $state(dayAgo(0).slice(0, 7))
  let monthly = $state(false)
  const path = $derived(attendancePath(shop, monthly ? month + '-01' : date, monthly, calendar.today))
  const report = new Live<Report>()
  $effect(() => {
    const request = path
    if (request) untrack(() => report.open(request))
  })
  const value = $derived(report.value)
</script>

<div class="days">
  <select bind:value={shop} aria-label="ဆိုင်">
    {#each session.shops as item (item.id)}<option value={item.id}>{item.name}</option>{/each}
  </select>
  <select bind:value={monthly} aria-label="စာရင်းအမျိုးအစား">
    <option value={false}>တစ်ရက်စာ</option>
    <option value={true}>တစ်လစာ</option>
  </select>
  {#if monthly}
    <input type="month" bind:value={month} max={calendar.today.slice(0, 7)} aria-label="လ" />
  {:else}
    <input type="date" bind:value={date} max={calendar.today} aria-label="ရက်" />
  {/if}
</div>

{#if !session.shops.length}
  <p class="note">ဆိုင် မရှိပါ</p>
{:else if !path}
  <p class="note">ရက်ရွေးပါ</p>
{:else}
  {#if value && 'date' in value}
    <p class="note">{day(value.date)}{#if value.start && value.end} · အလုပ်ချိန် {value.start} – {value.end}{/if}</p>
    {#each value.people as person (person.person_id)}
      <div class="debt">
        <b class="name">{person.name}</b><span>{attendanceStatus(person.status, value.date, calendar.today)}</span>
        {#if person.came_at !== null}<small>တက် {clock(person.came_at)}</small>{/if}
        {#if person.left_at !== null}
          <small>ဆင်း {clock(person.left_at)}{dayAgo(0, person.left_at) !== value.date ? ' (နောက်နေ့)' : ''}</small>
        {:else if person.asked_at !== null}
          <small>တောင်းချိန် {clock(person.asked_at)}</small>
        {/if}
      </div>
    {:else}
      <p class="note">ဝန်ထမ်း မရှိပါ</p>
    {/each}
  {:else if value}
    <p class="note">{day(value.from)} – {day(value.to)} · ဤဆိုင်မှ ဝန်ထမ်းများ</p>
    {#each value.people as person (person.person_id)}
      <div class="debt">
        <b class="name">{person.name}</b><span>တက် {person.present} ရက်</span>
        <small>ပျက်ကွက် {person.absent} ရက်</small>
        <small>{Math.floor(person.minutes / 60)} နာရီ {person.minutes % 60} မိနစ်</small>
        {#if person.never_left}<small class="bad">အဆင်းမမှတ် {person.never_left} ရက်</small>{/if}
      </div>
    {:else}
      <p class="note">ဝန်ထမ်း မရှိပါ</p>
    {/each}
  {/if}
  <State live={report} />
{/if}
