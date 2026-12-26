<script lang="ts">
  import { place } from '../lib/place.svelte.ts'
  import { session } from '../lib/session.svelte.ts'
  import Attendance from './Attendance.svelte'
  import Debts from './Debts.svelte'
  import Expenses from './Expenses.svelte'
  import ProfitReport from './ProfitReport.svelte'
  import VoucherReport from './VoucherReport.svelte'

  const me = session.me
  const reports = [
    { id: 'profit', name: 'အရှုံးအမြတ်' },
    ...(me?.owner ? [{ id: 'expenses', name: 'အသုံးစရိတ်' }] : []),
    ...(me?.can_see_all_vouchers && me.can_see_costs ? [{ id: 'vouchers', name: 'ကုန်ရောင်းပြေစာများနှင့် အကြမ်းအမြတ်' }] : []),
    { id: 'debts', name: 'ရရန်ကျန်သူများ စာရင်း' },
    ...(me?.owner ? [{ id: 'attendance', name: 'အလုပ်တက်ဆင်း' }] : []),
  ]
  const open = $derived(reports.find(({ id }) => id === place.part) ?? reports[0]!)
</script>

<div class="tabs">
  {#each reports as { id, name } (id)}
    <a href="#reports/{id}" aria-current={open.id === id ? 'page' : undefined}>{name}</a>
  {/each}
</div>
{#if open.id === 'profit'}<ProfitReport />{:else if open.id === 'vouchers'}<VoucherReport />{:else if open.id === 'expenses'}<Expenses />{:else if open.id === 'attendance'}<Attendance />{:else}<Debts />{/if}
