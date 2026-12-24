<script lang="ts">
  import { place } from '../lib/place.svelte.ts'
  import { session } from '../lib/session.svelte.ts'
  import Debts from './Debts.svelte'
  import ProfitReport from './ProfitReport.svelte'
  import VoucherReport from './VoucherReport.svelte'

  const me = session.me
  const reports = [
    { id: 'profit', name: 'ဆိုင်အလိုက် အမြတ်' },
    ...(me?.can_see_all_vouchers && me.can_see_costs ? [{ id: 'vouchers', name: 'ပြေစာများနှင့် အမြတ်' }] : []),
    { id: 'debts', name: 'အကြွေးစာရင်း' },
  ]
  const open = $derived(reports.find(({ id }) => id === place.part) ?? reports[0]!)
</script>

<div class="tabs">
  {#each reports as { id, name } (id)}
    <a href="#reports/{id}" aria-current={open.id === id ? 'page' : undefined}>{name}</a>
  {/each}
</div>
{#if open.id === 'profit'}<ProfitReport />{:else if open.id === 'vouchers'}<VoucherReport />{:else}<Debts />{/if}
