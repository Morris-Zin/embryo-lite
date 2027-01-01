<script lang="ts">
  import { problem } from '../lib/api.ts'
  import type { Choice, Line } from '../lib/order.ts'
  import { confirmUnit, matches, ready, shared, taken } from '../lib/order.ts'
  import { find, pages, type Customer, type Order } from '../lib/pages.svelte.ts'
  import { session } from '../lib/session.svelte.ts'
  import UnitQuantity from './UnitQuantity.svelte'
  import Assortment from './Assortment.svelte'
  import { count } from '../lib/show.ts'

  pages.open(session.person)

  const WHY = {
    product: 'ဘယ်ပစ္စည်းလဲ ရွေးပါ',
    assorted: 'အစုံ မှာထားသည်။ ပစ္စည်း ရွေးပါ',
    quantity: 'အရေအတွက် ထည့်ပါ',
    pack: 'တစ်ထုပ်တွင် ဘယ်နှစ်ခုပါသည် မသိပါ။ အရေအတွက် ထည့်ပါ',
  }
  let told = $state('')
  /** The search that is open: for a line, or for the customer of an order. */
  let searching = $state<{ order: Order; line: Line | null } | null>(null)
  let query = $state('')
  let typedText = $state('')
  let results = $state.raw<{ query: string; products: Choice[]; customers: Customer[] } | null>(null)

  /** Shows where a number comes from that is not the one on the page. */
  function unit({ product, read, qty, typed }: Line): string {
    const { sale_unit, units_per_purchase_unit: size } = product!
    return !typed && read.qty && qty !== null && qty !== read.qty ? `${count(read.qty)} × ${count(size)} = ${count(qty)} ${sale_unit}` : sale_unit
  }

  const attempt = (work: Promise<unknown>) => ((told = ''), void work.catch((error) => (told = problem(error))))

  function take(event: Event & { currentTarget: HTMLInputElement }): void {
    const file = event.currentTarget.files?.[0]
    event.currentTarget.value = ''
    // The next page counts its lines from the start again, so an open search would land on one of them.
    if (file) (searching = null), attempt(pages.read(file))
  }

  async function write(): Promise<void> {
    searching = null
    await pages.write(typedText)
    if (pages.orders) typedText = ''
  }

  function search(order: Order, line: Line | null): void {
    if (line && line.key === searching?.line?.key) return void (searching = null)
    searching = { order, line }
    query = line ? '' : order.written
    results = null
  }

  $effect(() => {
    const wanted = query.trim()
    const customers = searching !== null && searching.line === null
    if (!searching || !wanted) return
    const timer = setTimeout(async () => {
      try {
        const next = { query: wanted, products: [] as Choice[], customers: [] as Customer[] }
        if (customers) next.customers = await session.get(`/parties/customers?q=${encodeURIComponent(wanted)}`)
        else next.products = await find(wanted)
        if (wanted === query.trim()) results = next
      } catch (error) {
        told = problem(error)
      }
    }, 150)
    return () => clearTimeout(timer)
  })

  function pick(order: Order, line: Line, product: Choice): void {
    order.choose(line.key, product)
    searching = null
  }
  function typed(order: Order, line: Line, value: string): void {
    const qty = value.trim() && Number.isInteger(Number(value)) ? Number(value) : null
    order.change(line.key, (line) => ({ ...line, qty, typed: qty !== null, unitChosen: false }))
  }
</script>

{#snippet searchBox(label: string)}
  <!-- svelte-ignore a11y_autofocus -->
  <input type="search" bind:value={query} placeholder={label} aria-label={label} autocomplete="off" autocapitalize="none" spellcheck="false" autofocus />
{/snippet}
{#snippet option(product: Choice, choose: () => void)}
  <button class="option" onclick={choose} disabled={!product.active}>
    <span>{product.name}</span><small>{product.code}{product.active ? '' : ' ရောင်းခြင်း ရပ်ထားသည်'}</small>
  </button>
{/snippet}

<label class="take">
  <input type="file" accept="image/*" onchange={take} disabled={pages.busy || pages.waiting} />
  {pages.orders ? 'နောက်တစ်ပုံ ဖတ်မည်' : 'အော်ဒါ ဓာတ်ပုံ ရွေးမည်'}
</label>

<details class="page">
  <summary>စာဖြင့် ရိုက်ထည့်မည်</summary>
  <textarea rows="6" bind:value={typedText} aria-label="အော်ဒါ စာရင်း" placeholder={'ဝယ်သူအမည်\nပစ္စည်း သို့မဟုတ် ကုဒ် - 2 ဒါဇင်\nပစ္စည်း သို့မဟုတ် ကုဒ် - 10'}></textarea>
  <button class="more" disabled={!typedText.trim() || pages.busy || pages.waiting} onclick={() => attempt(write())}>ပစ္စည်းများ ရှာမည်</button>
</details>

{#if told}<p class="note bad" role="alert">{told}</p>{/if}
{#if pages.busy}<p class="note" role="status">{pages.photo ? 'ဓာတ်ပုံကို ဖတ်နေသည်…' : 'ရှာနေသည်…'}</p>{/if}
{#if pages.photo}
  <details class="page" open={!pages.orders}>
    <summary>မူရင်း ဓာတ်ပုံ</summary>
    <img src={pages.photo} alt="အော်ဒါ စာမျက်နှာ" />
  </details>
{:else}
  <p class="note">စာအုပ်ထဲက စာမျက်နှာ သို့မဟုတ် Viber ပုံကို ရွေးပါ။ မသေချာသော စာကြောင်းများကို ရွေးပေးပြီးမှ သိမ်းနိုင်သည်</p>
{/if}

{#if pages.orders?.length === 0}<p class="note bad">ဤပုံတွင် အော်ဒါ မတွေ့ပါ</p>{/if}
{#each pages.orders ?? [] as order (order)}
  <section class="order" aria-label={order.customer?.name ?? order.written}>
    <h2>
      <button class="plain" disabled={order.state !== 'open'} onclick={() => search(order, null)}>
        {order.customer?.name ?? (order.written || 'ဝယ်သူ ရွေးပါ')}
      </button>
      {#if !order.customer && order.state !== 'saved'}<small>ဝယ်သူစာရင်းမှ မရွေးရသေးပါ</small>{/if}
    </h2>
    {#if searching?.order === order && !searching.line}
      {@render searchBox('ဝယ်သူအမည် သို့မဟုတ် ဖုန်း')}
      {#each results?.customers ?? [] as customer (customer.id)}
        <button class="option" onclick={() => (order.of(customer), (searching = null))}><span>{customer.name}</span><small>{customer.phone}</small></button>
      {/each}
      {#if query.trim()}
        <button class="option" onclick={() => (order.of(null, query.trim()), (searching = null))}><span>“{query.trim()}” အမည်ဖြင့် သိမ်းမည်</span></button>
      {/if}
    {/if}

    {#each order.lines as line (line.key)}
      <div class={{ line: true, asks: !ready(line), out: !line.kept }}>
        <small class="read">{line.read.text || '?'} — {line.read.qty ?? '?'} {line.read.unit ?? ''}{line.read.available ? ` (${count(line.read.available)} ရှိ)` : ''}</small>
        {#if line.kept}
          <button class="what" disabled={order.state !== 'open'} onclick={() => search(order, line)}>
            {#if line.parts.length}<span>{line.parts.map(({ name, qty }) => `${name} × ${count(qty)}`).join('၊ ')}</span>{:else if line.product}<span>{line.product.name}</span><small>{line.product.code} · {unit(line)}</small>{:else}<span class="bad">{WHY[line.doubt ?? 'product']}</span>{/if}
          </button>
          {#if line.doubt === 'assorted' && !line.product}
            <b class="sum">{count(taken(line))}{line.read.qty ? ` / ${count(line.read.qty)} ${line.read.unit ?? ''}` : ''}</b>
          {:else if order.state === 'open' && line.product && line.product.sale_unit.trim() && line.qty === null}
            {#key line.product.id}
              <UnitQuantity product={line.product} initial={line.doubt === 'pack' ? line.read.qty : null}
                apply={(qty, productId) => order.change(line.key, (current) => confirmUnit(current, productId, qty))} />
            {/key}
          {:else}<input
            inputmode="numeric"
            aria-label="အရေအတွက်"
            value={line.qty ?? ''}
            disabled={order.state !== 'open' || !line.product}
            oninput={(event) => typed(order, line, event.currentTarget.value)}
          />{/if}
          {#if line.product && line.qty === null && (order.state !== 'open' || !line.product.sale_unit.trim())}<small class="bad why">{WHY[line.doubt === 'pack' ? 'pack' : 'quantity']}</small>{/if}
        {/if}
        <button class="leave" disabled={order.state !== 'open'} onclick={() => order.change(line.key, (line) => ({ ...line, kept: !line.kept }))}>
          {line.kept ? 'ဖယ်မည်' : 'ပြန်ထည့်မည်'}
        </button>
        {#if line.kept && line.parts.length && !line.agreed && !matches(line)}
          <button class="more agree" disabled={order.state !== 'open'} onclick={() => order.change(line.key, (line) => ({ ...line, agreed: true }))}>
            စာရွက်နှင့် မတူပါ။ {count(taken(line))} ခုဖြင့် ယူမည်
          </button>
        {/if}
        {#if line.kept && line.doubt === 'product' && !line.product && order.state === 'open' && searching?.line?.key !== line.key}
          <div class="options">{#each line.choices.slice(0, 3) as product (product.id)}{@render option(product, () => pick(order, line, product))}{/each}</div>
        {/if}
        {#if line.kept && searching?.line?.key === line.key}
          <div class="options">
            {#if line.doubt === 'assorted'}
              <Assortment {line} customer={order.customer} words={shared(line.read)} change={(next) => order.change(line.key, next)} close={() => (searching = null)} />
            {:else}
            {#if !query.trim()}{#each line.choices.slice(0, 5) as product (product.id)}{@render option(product, () => pick(order, line, product))}{/each}{/if}
            {@render searchBox('အမည်၊ ကုဒ် သို့မဟုတ် Barcode')}
            {#if query.trim() && results}
              {#each results.products as product (product.id)}{@render option(product, () => pick(order, line, product))}{:else}<p class="note">ရှာမတွေ့ပါ</p>{/each}
            {/if}
            {/if}
          </div>
        {/if}
      </div>
    {/each}

    {#if order.state === 'saved'}
      <p class="note" role="status">သိမ်းပြီးပါပြီ။ အော်ဒါအမှတ် {order.number}{order.bare ? '။ ဓာတ်ပုံ မပါဘဲ သိမ်းထားသည်' : ''}</p>
    {:else}
      {#if order.open}<p class="note bad">စစ်ရန် {count(order.open)} ကြောင်း ကျန်သည်</p>{/if}
      {#if order.state === 'sent'}<p class="note bad">သိမ်းပြီး မပြီး မသိရသေးပါ။ ထပ်ပို့ပါ။ နှစ်ခါ မဖြစ်ပါ</p>{/if}
      {#if order.state === 'open' && order.page?.failed}<p class="note bad">ဓာတ်ပုံကို မပို့နိုင်သေးပါ။ အော်ဒါ သိမ်းလျှင် ထပ်ပို့မည်</p>{/if}
      <button class="main" disabled={!order.complete || order.state === 'sending'} onclick={() => attempt(order.save())}>
        {order.state === 'sending' ? 'သိမ်းနေသည်…' : order.state === 'sent' ? 'ထပ်ပို့မည်' : 'အော်ဒါ သိမ်းမည်'}
      </button>
      {#if order.state === 'open' && order.page?.failed && order.complete}
        <button class="more" onclick={() => attempt(order.save(false))}>ဓာတ်ပုံ မပါဘဲ သိမ်းမည်</button>
      {/if}
    {/if}
  </section>
{/each}
