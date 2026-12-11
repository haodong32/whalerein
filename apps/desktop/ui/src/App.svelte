<script lang="ts">
  import { onMount } from 'svelte';
  import { Card, Toaster } from '@whalerein/ui';
  import { HUB_WINDOW_CLOSED_EVENT } from './lib/bridge';
  import AdvancedWindow from './routes/AdvancedWindow.svelte';
  import PairingWindow from './routes/PairingWindow.svelte';
  import SettingsWindow from './routes/SettingsWindow.svelte';

  type Route = 'settings' | 'pairing' | 'advanced';

  function routeFromHash(): Route {
    const hash = window.location.hash.replace(/^#\/?/, '').split('?')[0];
    return hash === 'pairing' || hash === 'advanced' ? hash : 'settings';
  }

  let route = $state<Route>(routeFromHash());
  let closed = $state(false);

  function onHashChange() {
    route = routeFromHash();
  }

  function onWindowClosed() {
    closed = true;
  }

  onMount(() => {
    window.addEventListener('hashchange', onHashChange);
    window.addEventListener(HUB_WINDOW_CLOSED_EVENT, onWindowClosed);
    return () => {
      window.removeEventListener('hashchange', onHashChange);
      window.removeEventListener(HUB_WINDOW_CLOSED_EVENT, onWindowClosed);
    };
  });
</script>

{#if closed}
  <main class="hub-content closed-window" aria-labelledby="window-title">
    <Card
      title="This window is closed"
      description="WhaleRein Hub keeps running in the system tray."
    >
      <h1 class="window-title" id="window-title" tabindex="-1">WhaleRein Hub</h1>
      <p class="closed-copy">Reopen Hub or Standalone pairing from the WhaleRein Hub tray.</p>
    </Card>
  </main>
{:else}
  {#key route}
    {#if route === 'pairing'}
      <PairingWindow />
    {:else if route === 'advanced'}
      <AdvancedWindow />
    {:else}
      <SettingsWindow />
    {/if}
  {/key}
{/if}

<Toaster theme="system" position="bottom-center" />
