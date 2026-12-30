<script lang="ts">
  import { onMount, untrack } from 'svelte'
  import { Failure, problem } from '../lib/api.ts'
  import { attachment, Channel, type Draft } from '../lib/channel.svelte.ts'
  import { session, type Shop } from '../lib/session.svelte.ts'
  import { clock, day, dayAgo } from '../lib/show.ts'

  let { shop }: { shop: Shop } = $props()
  const channel = new Channel(untrack(() => shop.id))
  let text = $state('')
  let file = $state<File>()
  let draft = $state.raw<Draft>()
  let opening = $state('')
  let sending = $state(false)
  let reading = $state(false)
  let told = $state('')

  onMount(() => {
    const connect = () => void channel.connect()
    document.addEventListener('visibilitychange', connect)
    window.addEventListener('online', connect)
    connect()
    return () => {
      document.removeEventListener('visibilitychange', connect)
      window.removeEventListener('online', connect)
      channel.close()
    }
  })

  async function earlier(): Promise<void> {
    reading = true
    told = ''
    try {
      await channel.history(channel.messages[0]?.seq)
    } catch (error) {
      told = problem(error)
    } finally {
      reading = false
    }
  }

  function size(bytes: number): string {
    return bytes < 1048576 ? Math.ceil(bytes / 1024) + ' KB' : (bytes / 1048576).toFixed(1) + ' MB'
  }

  function choose(input: HTMLInputElement): void {
    file = input.files?.[0]
    input.value = ''
    told = ''
  }

  function reset(): void {
    draft = undefined
    file = undefined
    text = ''
    told = ''
  }

  async function send(): Promise<void> {
    if (sending || (!text.trim() && !file)) return
    sending = true
    told = ''
    try {
      draft ??= { id: crypto.randomUUID(), text: text.trim(), media: file && await attachment(file) }
      await channel.send(draft)
      reset()
    } catch (error) {
      told = error instanceof Failure && error.code === 'invalid_video'
        ? 'MP4၊ MOV သို့မဟုတ် WebM ဗီဒီယို 512 MB အောက်ကို ရွေးပါ'
        : draft ? 'ပို့ပြီးကြောင်း အတည်မပြုနိုင်သေးပါ။ ထပ်ပို့ပါ' : problem(error)
    } finally {
      sending = false
    }
  }
</script>

<div class="state">
  <strong>{shop.name}</strong>
  {#if channel.connected}
    <small>ချိတ်ဆက်ထားသည်</small>
  {:else}
    <small>{channel.error || 'ချိတ်ဆက်နေသည်…'}</small>
    <button class="plain" onclick={() => channel.connect()}>ပြန်ချိတ်မည်</button>
  {/if}
</div>
<div class="feed">
  <div role="log" aria-label="ဆိုင် စကားဝိုင်း">
    {#if channel.older}<button class="more" disabled={reading} onclick={earlier}>စာအဟောင်းများ ကြည့်မည်</button>{/if}
    {#each channel.messages as message (message.seq)}
      {const own = $derived(message.sender === 'desktop:' + session.me?.user_id)}
      {const when = $derived(Math.floor(message.createdAt / 1000))}
      <article class={{ own }}>
        <small>{own ? 'မိမိ' : message.sender.startsWith('mobile:') ? 'ဖုန်း' : 'ကွန်ပျူတာ ' + message.sender.slice(8)} · {day(dayAgo(0, when))} {clock(when)}</small>
        {#if message.text}<p>{message.text}</p>{/if}
        {#if message.mime}
          {const photo = $derived(message.mime === 'image/jpeg')}
          <button class="plain" aria-expanded={opening === message.id} onclick={() => { opening = opening === message.id ? '' : message.id }}>
            {opening === message.id ? 'ပိတ်မည်' : photo ? 'ဓာတ်ပုံ ကြည့်မည်' : 'ဗီဒီယို ကြည့်မည်'} · {size(message.size)}
          </button>
          {#if opening === message.id}
            {#if photo}
              <img src={channel.media(message.id)} onload={(e) => e.currentTarget.scrollIntoView({ block: 'nearest' })} alt={message.text || 'ဆိုင် ဓာတ်ပုံ'} onerror={() => { told = 'ဓာတ်ပုံ မဖွင့်နိုင်ပါ။ ထပ်ဖွင့်ပါ' }} />
            {:else}
              <video muted controls playsinline preload="metadata" src={channel.media(message.id)} aria-label={message.text || 'ဆိုင် ဗီဒီယို'} onerror={() => { told = 'ဗီဒီယို မဖွင့်နိုင်ပါ' }}></video>
            {/if}
          {/if}
        {/if}
      </article>
    {:else}
      {#if channel.connected}<p class="note">စာမရှိသေးပါ</p>{/if}
    {/each}
  </div>
</div>

{#if told}<p role="alert" class="note bad">{told}</p>{/if}
{#if file}
  <div class="state">
    <small>{file.name}</small>
    {#if sending}<small>{channel.progress}% · ဤစာမျက်နှာကို မပိတ်ပါနှင့်</small>
    {:else if !draft}<button class="plain" onclick={() => { file = undefined }}>ဖယ်မည်</button>{/if}
  </div>
{/if}
<div class="compose">
  {#if draft && !sending}
    <button class="plain" onclick={reset}>ပယ်မည်</button>
  {:else}
    <label class="take">
      <input type="file" aria-label="ဓာတ်ပုံ သို့မဟုတ် ဗီဒီယို ထည့်မည်" accept="image/*,video/mp4,video/quicktime,video/webm" disabled={sending} onchange={(e) => choose(e.currentTarget)} />
      <svg width="22" height="22" viewBox="0 0 24 24" aria-hidden="true"><path d="M12 5v14M5 12h14" stroke="currentColor" stroke-width="2" /></svg>
    </label>
  {/if}
  <textarea rows="2" aria-label="ဆိုင်သို့ စာပို့ရန်" placeholder="စာရေးပါ" bind:value={text} disabled={sending || !!draft} maxlength="2000"></textarea>
  <button class="main" disabled={sending || (!text.trim() && !file)} onclick={send}>
    {sending ? 'ပို့နေသည်…' : draft ? 'ထပ်ပို့မည်' : 'ပို့မည်'}
  </button>
</div>

<style>
  .feed {
    display: flex;
    flex-direction: column-reverse;
    overflow: auto;
    height: 52vh;
    height: clamp(12rem, 100dvh - 23rem, 50rem);
    padding: 0 0.5rem;
    border-block: 1px solid var(--line);
  }
  article {
    margin: 0.75rem 0;
    width: fit-content;
    max-width: 88%;
    padding: 0.5rem 0.8rem;
    background: var(--sheet);
    border-radius: 0.9rem 0.9rem 0.9rem 0;
    overflow-wrap: anywhere;
  }
  article.own {
    background: var(--bar);
    color: white;
    margin-left: auto;
    border-radius: 0.9rem 0.9rem 0 0.9rem;
  }
  .own small { color: #dce9ff }
  article p { white-space: pre-wrap }
  img, video { max-height: 37vh; object-fit: contain }
  article button, img, video {
    display: block;
    max-width: 100%;
    margin-top: 0.4rem;
  }
  .compose {
    display: grid;
    gap: 0.5rem;
    align-items: center;
    margin-top: 0.75rem;
    grid-template-columns: auto 1fr auto;
  }
  .take { margin: 0; padding: 0.7rem }
  .take svg { display: block }
  .state small, strong { overflow-wrap: anywhere }
</style>
