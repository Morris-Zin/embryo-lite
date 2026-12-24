<script lang="ts">
  import { problem } from '../lib/api.ts'
  import { session } from '../lib/session.svelte.ts'

  let username = $state(session.lastName)
  let password = $state('')
  let shown = $state(false)
  let busy = $state(false)
  let told = $state('')

  async function signIn(event: SubmitEvent): Promise<void> {
    event.preventDefault()
    if (busy) return
    busy = true
    told = ''
    try {
      await session.signIn(username, password)
    } catch (error) {
      told = problem(error)
    } finally {
      busy = false
    }
  }
</script>

<form class="sign-in" onsubmit={signIn}>
  <img src="icon.svg" alt="" width="64" height="64" />
  {#if session.ended && !told}<p>အသုံးပြုချိန် ကုန်သွားပါပြီ။ ပြန်ဝင်ပါ</p>{/if}
  {#if __DEMO__}<p class="note">စမ်းသုံးရန် စာရင်းများ မှန်သမျှ စိတ်ကူးယဉ် ဖြစ်သည်။ owner, manager, cashier, helper ဖြင့် ဝင်နိုင်သည်။ စကားဝှက် ကြိုက်ရာထည့်ပါ</p>{/if}
  <label>
    အသုံးပြုသူအမည်
    <input bind:value={username} name="username" autocomplete="username" autocapitalize="none" spellcheck="false" required />
  </label>
  <label>
    စကားဝှက်
    <input
      bind:value={password}
      type={shown ? 'text' : 'password'}
      name="password"
      autocomplete="current-password"
      autocapitalize="none"
      spellcheck="false"
      required
    />
  </label>
  <label class="tick"><input type="checkbox" bind:checked={shown} /> စကားဝှက်ကို ပြမည်</label>
  {#if told}<p class="bad" role="alert">{told}</p>{/if}
  <button class="main" disabled={busy}>{busy ? 'ခဏစောင့်ပါ…' : 'ဝင်မည်'}</button>
</form>
