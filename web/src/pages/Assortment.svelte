<script lang="ts">
  import { untrack } from 'svelte'
  import { watchSuggestions, type Suggestions } from '../lib/assortment-suggestions.ts'
  import { problem } from '../lib/api.ts'
  import { take, taken, type Line, type Suggested } from '../lib/order.ts'
  import { suggest, type Customer } from '../lib/pages.svelte.ts'
  import { count, day } from '../lib/show.ts'

  type Props = { line: Line; customer: Customer | null; words: string; change: (next: (line: Line) => Line) => void; close: () => void }
  const { line, customer, words, change, close }: Props = $props()

  let query = $state(untrack(() => words))
  let result = $state.raw<Suggestions<Suggested>>({ kind: 'empty' })

  $effect(() => {
    const wanted = query.trim()
    const buyer = customer
    return watchSuggestions(wanted, () => suggest(wanted, buyer), (next) => (result = next))
  })

  const chosen = (id: number) => line.parts.find((part) => part.id === id)?.qty ?? ''
  function typed(product: Suggested, value: string): void {
    const qty = Number(value)
    change((line) => take(line, product, Number.isInteger(qty) && qty > 0 ? qty : null))
  }
</script>

<input type="search" bind:value={query} placeholder="ထုတ်ဝေသူ သို့မဟုတ် အမည်" aria-label="အစုံထဲမှ ပစ္စည်း ရှာရန်" autocomplete="off" spellcheck="false" />
{#if result.kind === 'waiting'}<p class="note" role="status">ရှာဖွေနေသည်…</p>{/if}
{#if result.kind === 'failed'}<p class="note bad" role="alert">{problem(result.cause)}</p>{/if}
{#if result.kind === 'found'}
  <p class="note">ရောင်းအားအကောင်းဆုံးမှ စပြထားသည်</p>
  {#each result.rows as product (product.id)}
    <label class="part">
      <span>
        {product.name}
        <small class={{ bad: product.left_qty < Number(chosen(product.id)) }}>လက်ကျန် {count(product.left_qty)} {product.unit}</small>
        <small>{product.sold_qty ? `ရက် ၆၀ အတွင်း ${count(product.sold_qty)} ရောင်းရသည်` : product.sells ? '' : 'ရက် ၆၀ အတွင်း မရောင်းရသေးပါ'}</small>
        {#if product.last_bought}<small>ဤဝယ်သူ {day(product.last_bought)} တွင် {count(product.last_bought_qty ?? 0)} ယူခဲ့သည်</small>{/if}
      </span>
      <input inputmode="numeric" aria-label="{product.name} အရေအတွက်" value={chosen(product.id)} oninput={(event) => typed(product, event.currentTarget.value)} />
    </label>
  {:else}
    <p class="note">ဤဆိုင်တွင် လက်ကျန် မရှိပါ</p>
  {/each}
{/if}
<button class="more" onclick={close}>ရွေးပြီးပါပြီ ({count(taken(line))}{line.read.qty ? ` / ${count(line.read.qty)} ${line.read.unit ?? ''}` : ''})</button>
