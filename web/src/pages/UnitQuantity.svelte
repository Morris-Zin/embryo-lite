<script lang="ts">
  import { count } from '../lib/show.ts'
  import { inSaleUnits, quantityUnits, type ProductUnits } from '../lib/order-quantity.ts'

  let { product, initial, apply }: { product: ProductUnits & { id: number }; initial: number | null; apply: (qty: number, productId: number) => void } = $props()
  let edited = $state<string | null>(null)
  let selected = $state('')
  let amount = $derived(edited ?? (initial === null ? '' : String(initial)))
  let units = $derived(quantityUnits(product))
  let total = $derived(inSaleUnits(amount, selected, units))

  function submit(event: SubmitEvent): void {
    event.preventDefault()
    if (total !== null) apply(total, product.id)
  }
</script>

<form class="unit-picker" onsubmit={submit}>
  <label>အရေအတွက်
    <input inputmode="numeric" required value={amount} oninput={(event) => (edited = event.currentTarget.value)} />
  </label>
  <div class="quick" role="group" aria-label="အရေအတွက် အမြန်ရွေးရန်">
    {#each [1, 2, 5, 10] as number (number)}
      <button type="button" onclick={() => (edited = String(number))} aria-label={`အရေအတွက် ${number}`}>{number}</button>
    {/each}
  </div>
  <label>ယူနစ်
    <select required bind:value={selected}>
      <option value="" disabled>ယူနစ် ရွေးပါ</option>
      {#each units as unit (unit.id)}
        <option value={unit.id}>{unit.label}{unit.factor > 1 ? ` (၁ = ${count(unit.factor)} ${product.sale_unit.trim()})` : ''}</option>
      {/each}
    </select>
  </label>
  <button type="submit" disabled={total === null}>အတည်ပြုမည်</button>
  <small aria-live="polite">{total === null ? 'အရေအတွက်နှင့် ယူနစ်ကို ရွေးပါ' : `စုစုပေါင်း ${count(total)} ${product.sale_unit.trim()}`}</small>
</form>

<style>
  .unit-picker { grid-column: 1 / -1; display: flex; flex-wrap: wrap; gap: .5rem; align-items: end }
  .quick { display: flex; gap: .2rem; flex-wrap: wrap }
  label { display: grid; gap: .2rem; min-width: 0; max-width: 100% }
  input { width: 6rem; max-width: 100% }
  select { max-width: 100% }
  small { flex-basis: 100% }
</style>
