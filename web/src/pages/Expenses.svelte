<script lang="ts">
  import { untrack } from 'svelte'
  import { Failure, problem } from '../lib/api.ts'
  import { calendar } from '../lib/calendar.svelte.ts'
  import { expenses, expensesPath, type Expense } from '../lib/expenses.ts'
  import { session } from '../lib/session.svelte.ts'
  import { clock, dayAgo, money, now } from '../lib/show.ts'

  let shop = $state(session.shop?.id ?? session.shops[0]?.id)
  let date = $state(dayAgo(0))
  let data = $state.raw<Awaited<ReturnType<typeof expenses>> | null>(null)
  let busy = $state(false)
  let more = $state(false)
  let message = $state('')
  let at = $state(0)
  let turn = 0

  $effect(() => {
    const selected = shop
    const when = date
    const today = calendar.today
    untrack(() => {
      turn++
      data = null
      message = ''
      if (selected && when && when <= today) void load(selected, when)
    })
    return () => { turn++ }
  })

  async function load(id: number, when: string, before?: number): Promise<void> {
    const request = ++turn
    busy = true
    message = ''
    try {
      if (before && data) {
        const rows = await session.get<Expense[]>(expensesPath(id, when) + '&before_id=' + before)
        if (request !== turn) return
        data = { ...data, rows: [...data.rows, ...rows] }
        more = rows.length === 100
      } else {
        const result = await expenses(session, id, when)
        if (request !== turn) return
        data = result
        more = data.rows.length === 100
        at = now()
      }
    } catch (error) {
      if (request !== turn) return
      if (error instanceof Failure && (error.status === 401 || error.status === 403)) {
        data = null
        void session.refresh().catch(() => {})
      }
      message = problem(error)
    } finally {
      if (request === turn) busy = false
    }
  }
</script>

<div class="days">
  <select bind:value={shop} aria-label="ဆိုင်">
    {#each session.shops as item (item.id)}<option value={item.id}>{item.name}</option>{/each}
  </select>
  <input type="date" bind:value={date} max={calendar.today} aria-label="ရက်" />
</div>
{#if !shop}
  <p class="note">ဆိုင် မရှိပါ</p>
{:else if !date || date > calendar.today}
  <p class="note">ရက်ရွေးပါ</p>
{:else}
  {#if data}
    <dl class="total">
      <div><dt>အသုံးစရိတ် စုစုပေါင်း</dt><dd>{data.total === undefined ? 'မသိရပါ' : money(data.total)}</dd></div>
      {#if data.waiting}
        <div><dt>အတည်ပြုရန် ကျန် ({data.waiting.count})</dt><dd>{money(data.waiting.cents)}</dd></div>
      {:else}
        <div><dt>အတည်ပြုရန် ကျန်</dt><dd>မသိရပါ</dd></div>
      {/if}
    </dl>
    {#each data.rows as row (row.id)}
      <details class="voucher">
        <summary>
          <b class="name">{row.category}</b><b class={{ bad: row.voided }}>{money(row.amount_cents)}</b>
          <small class="name">{row.number}</small><small class={{ bad: row.voided }}>{row.voided ? 'ပယ်ဖျက်ပြီး' : row.method}</small>
        </summary>
        <dl>
          <div><dt>စာရင်းသွင်းသူ</dt><dd>{row.entered_by}</dd></div>
          <div><dt>ငွေပေးချေနည်း</dt><dd>{row.method}</dd></div>
          {#if row.note}<div><dt>မှတ်ချက်</dt><dd>{row.note}</dd></div>{/if}
        </dl>
      </details>
    {:else}
      <p class="note">အသုံးစရိတ် မရှိပါ</p>
    {/each}
    {#if more}<button class="more" disabled={busy} onclick={() => load(shop!, date, data?.rows[data.rows.length - 1]?.id)}>နောက်ထပ် ပြမည်</button>{/if}
  {/if}
  <div class="state" role="status">
    {#if message}<span class="bad">{message}</span>{/if}
    {#if data}<span>{clock(at)} အထိ</span>{/if}
    {#if busy}<span>ခဏစောင့်ပါ…</span>
    {:else}<button class="plain" onclick={() => load(shop!, date)}>{message ? 'ထပ်ကြိုးစားမည်' : 'အသစ်ယူမည်'}</button>{/if}
  </div>
{/if}

<style>
  summary { grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); overflow-wrap: anywhere; }
</style>
