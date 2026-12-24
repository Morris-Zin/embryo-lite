<script lang="ts">
  import { problem } from '../lib/api.ts'
  import { session } from '../lib/session.svelte.ts'

  let { close }: { close: () => void } = $props()
  let told = $state('')
  let busy = $state(false)

  async function change(id: number): Promise<void> {
    busy = true
    told = ''
    try {
      await session.changeShop(id)
      close()
    } catch (error) {
      told = problem(error)
    } finally {
      busy = false
    }
  }

  /** Whoever signs in next starts on their first page. */
  function leave(): void {
    close()
    location.hash = ''
    session.signOut()
  }
</script>

<section class="person">
  <p>{session.me?.username}</p>
  {#each session.choices as shop (shop.id)}
    <button disabled={busy || shop.id === session.shop?.id} onclick={() => change(shop.id)}>
      {shop.name}{shop.id === session.shop?.id ? ' ✓' : ''}
    </button>
  {/each}
  {#if told}<p class="bad" role="alert">{told}</p>{/if}
  <button onclick={leave}>ထွက်မည်</button>
</section>
