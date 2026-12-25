<script lang="ts">
  import { untrack } from 'svelte'
  import { problem } from '../lib/api.ts'
  import { take, taken, type Line, type Suggested } from '../lib/order.ts'
  import { suggest, type Customer } from '../lib/pages.svelte.ts'
  import { count, day } from '../lib/show.ts'

  type Props = { line: Line; customer: Customer | null; words: string; change: (next: (line: Line) => Line) => void; close: () => void }
  const { line, customer, words, change, close }: Props = $props()

  let query = $state(untrack(() => words))
  let found = $state.raw<Suggested[] | null>(null)
  let told = $state('')

  // Each look counts, so it waits until somebody stops typing.
  $effect(() => {
    const [wanted, buyer] = [query.trim(), customer]
    if (!wanted) return void (found = null)
    let left = false
    const timer = setTimeout(async () => {
      told = ''
      try {
        const next = await suggest(wanted, buyer)
        if (!left) found = next
      } catch (error) {
        if (!left) told = problem(error)
      }
    }, 500)
    return () => {
      left = true
      clearTimeout(timer)
    }
  })

  const chosen = (id: number) => line.parts.find((part) => part.id === id)?.qty ?? ''
  function typed(product: Suggested, value: string): void {
    const qty = Number(value)
    change((line) => take(line, product, Number.isInteger(qty) && qty > 0 ? qty : null))
  }
</script>

<input type="search" bind:value={query} placeholder="ထုတ်ဝေသူ သို့မဟုတ် အမည်" aria-label="အစုံထဲမှ ပစ္စည်း ရှာရန်" autocomplete="off" spellcheck="false" />
{#if told}<p class="note bad" role="alert">{told}</p>{/if}
{#if found}
  <p class="note">ရောင်းအားအကောင်းဆုံးမှ စပြထားသည်</p>
  {#each found as product (product.id)}
    <label class="part">
      <span>
        {product.name}
        <small class={{ bad: product.left_qty < Number(chosen(product.id)) }}>လက်ကျန် {count(product.left_qty)} {product.unit}</small>
        <small>{product.sold_qty ? `ရက် ၆၀ အတွင်း ${count(product.sold_qty)} ရောင်းရသည်` : product.sells ? '' : 'ရက် ၆၀ အတွင်း မရောင်းရသေးပါ'}</small>
        {#if product.last_bought}<small>ဤဖောက်သည် {day(product.last_bought)} တွင် {count(product.last_bought_qty ?? 0)} ယူခဲ့သည်</small>{/if}
      </span>
      <input inputmode="numeric" aria-label="{product.name} အရေအတွက်" value={chosen(product.id)} oninput={(event) => typed(product, event.currentTarget.value)} />
    </label>
  {:else}
    <p class="note">ဤဆိုင်တွင် လက်ကျန် မရှိပါ</p>
  {/each}
{/if}
<button class="more" onclick={close}>ရွေးပြီးပါပြီ ({count(taken(line))}{line.read.qty ? ` / ${count(line.read.qty)} ${line.read.unit ?? ''}` : ''})</button>
