<script lang="ts">
  import { problem } from '../lib/api.ts'
  import { Live } from '../lib/live.svelte.ts'
  import type { Voucher, Vouchers } from '../lib/reports.ts'
  import { session } from '../lib/session.svelte.ts'
  import { clock, count, day, kyat, money, period, type Days } from '../lib/show.ts'
  import Period from './Period.svelte'
  import State from './State.svelte'

  /** As many as the server gives at once. */
  const PAGE = 100
  const report = new Live<Vouchers>()
  let path = ''
  let shop = $state(0)
  let days = $state(period(0))
  /** Older vouchers, and the first page they belong to. */
  let older = $state.raw<{ after: Vouchers; rows: Voucher[]; more: boolean } | null>(null)
  let busy = $state(false)
  let told = $state('')

  function open(): void {
    path = `/reports/sales-profit?from=${days.from}&to=${days.to}${shop ? `&shop_id=${shop}` : ''}`
    told = ''
    report.open(path)
  }
  open()

  const first = $derived(report.value)
  // A newer first page can overlap the older ones, so those start again.
  const rest = $derived(older && older.after === first ? older : null)
  const rows = $derived([...(first?.vouchers ?? []), ...(rest?.rows ?? [])])
  const more = $derived(rest ? rest.more : (first?.vouchers.length ?? 0) >= PAGE)

  async function next(): Promise<void> {
    const after = first
    const last = rows.at(-1)
    if (!after || !last || busy) return
    busy = true
    told = ''
    try {
      const page = await session.get<Vouchers>(`${path}&before_id=${last.id}`)
      if (after === first) older = { after, rows: [...(rest?.rows ?? []), ...page.vouchers], more: page.vouchers.length >= PAGE }
    } catch (error) {
      told = problem(error)
    } finally {
      busy = false
    }
  }
</script>

<Period
  choose={(chosen: Days) => {
    days = chosen
    open()
  }}
/>
{#if session.me?.owner}
  <div class="days">
    <select bind:value={shop} onchange={open} aria-label="ဆိုင်">
      <option value={0}>ဆိုင်အားလုံး</option>
      {#each session.shops as { id, name } (id)}<option value={id}>{name}</option>{/each}
    </select>
  </div>
{/if}
{#if first}
  {#if first.from > days.from}<p class="note">{day(first.from)} မှစ၍သာ ကြည့်ခွင့် ရှိသည်</p>{/if}
  <dl class="total">
    <div><dt>ပြေစာ</dt><dd>{count(first.totals.vouchers)}</dd></div>
    <div><dt>သင့်ငွေပေါင်း</dt><dd>{money(first.totals.total_cents)}</dd></div>
    {#if first.totals.returns_cents}<div><dt>ပြန်ပို့</dt><dd>{money(first.totals.returns_cents)}</dd></div>{/if}
    <div><dt>စုစုပေါင်း ကျန်ငွေ</dt><dd>{money(first.totals.due_cents)}</dd></div>
    <div>
      <dt>အကြမ်းအမြတ်ပေါင်း</dt>
      <dd class={{ bad: first.totals.gross_profit_after_returns_cents < 0 }}>{kyat(first.totals.gross_profit_after_returns_cents)}</dd>
    </div>
  </dl>
  {#each rows as voucher (voucher.id)}
    <details class="voucher">
      <summary>
        <span class="name">{voucher.number} <small>{voucher.customer ?? ''}</small></span>
        <b>{money(voucher.total_cents)}</b>
        <small>{days.from === days.to ? '' : `${day(voucher.date)} `}{clock(voucher.created_at)} {voucher.shop}</small>
        <small class={{ bad: voucher.gross_profit_cents < 0 }}>အကြမ်းအမြတ် {kyat(voucher.gross_profit_cents)}</small>
      </summary>
      <dl>
        {#each voucher.lines as line (line.id)}
          <div><dt>{line.name}<br /><small>{count(line.qty)} {line.unit}{line.foc ? ' FOC' : ''}</small></dt><dd>{money(line.amount_cents)}</dd></div>
        {/each}
        {#if voucher.discount_cents}<div><dt>လျှော့ငွေ</dt><dd>{money(-voucher.discount_cents)}</dd></div>{/if}
        {#if voucher.returned_cents}<div><dt>ပြန်ပို့</dt><dd>{money(-voucher.returned_cents)}</dd></div>{/if}
        {#if voucher.credited_cents}<div><dt>ပြန်ပို့ငွေဖြင့် အကြွေးနှိမ်</dt><dd>{money(-voucher.credited_cents)}</dd></div>{/if}
        {#if voucher.due_cents}<div><dt>ကျန်ငွေ</dt><dd>{money(voucher.due_cents)}</dd></div>{/if}
        <div><dt>အရောင်းဝန်ထမ်း</dt><dd>{voucher.entered_by}</dd></div>
        {#if voucher.remark}<div><dt>မှတ်ချက်</dt><dd>{voucher.remark}</dd></div>{/if}
      </dl>
    </details>
  {:else}
    <p class="note">ပြေစာ မရှိပါ</p>
  {/each}
  {#if told}<p class="note bad" role="alert">{told}</p>{/if}
  {#if more}<button class="more" disabled={busy} onclick={next}>{busy ? 'ခဏစောင့်ပါ…' : 'နောက်ထပ် ပြမည်'}</button>{/if}
{/if}
<State live={report} />
