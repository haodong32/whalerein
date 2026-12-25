<script lang="ts">
  import darkMark from '../../../../../assets/brand/svg/whalerein-mark-dark.svg';
  import lightMark from '../../../../../assets/brand/svg/whalerein-mark-light.svg';
  import type { Snippet } from 'svelte';
  import { Button } from '@whalerein/ui';
  import type { CloudState, ServiceSettings, SignInView } from '../lib/bridge.types';

  /**
   * Cloud account and sign-in states only. This component must never import the
   * self-hosted journey: Cloud and Standalone are isolated service profiles, and
   * the window shell composes both entry points without sharing their state.
   */
  let {
    settings,
    signIn,
    connection,
    busy,
    onSignIn,
    onCancelSignIn,
    onSignOut,
    onReopenBrowser,
    children
  }: {
    settings: ServiceSettings;
    signIn: SignInView | null;
    connection: CloudState | undefined;
    busy: boolean;
    onSignIn: () => Promise<void>;
    onCancelSignIn: () => Promise<void>;
    onSignOut: () => Promise<void>;
    onReopenBrowser: () => Promise<void>;
    children?: Snippet;
  } = $props();

  const waiting = $derived(signIn?.state === 'waiting');
  const sessionExpired = $derived(signIn?.state === 'expired');
  const email = $derived(settings.accountEmail);
  const status = $derived.by(() => {
    // An absent snapshot is unknown, not offline: only the canonical runtime
    // state may report a relay outcome.
    if (connection === undefined || connection === 'ready') return '';
    if (connection === 'connecting') return 'Connecting…';
    if (connection === 'degraded') return 'Reconnecting…';
    return email ? 'Relay offline' : '';
  });
</script>

{#if waiting}
  <section class="inset-group sign-in" aria-labelledby="sign-in-heading">
    <p class="waiting-label" role="status">Waiting for browser…</p>
    <h2 id="sign-in-heading">Continue in your browser</h2>
    <p>Hub connects automatically when you finish signing in.</p>
    {#if signIn?.error}<p class="sign-in-error" role="status">{signIn.error}</p>{/if}
    <div class="row-actions">
      {#if signIn?.url}
        <Button size="sm" variant="secondary" onclick={onReopenBrowser}>Reopen browser</Button>
      {/if}
      <Button size="sm" variant="ghost" disabled={busy} onclick={onCancelSignIn}>Cancel</Button>
    </div>
  </section>
{:else if sessionExpired}
  <section aria-labelledby="account-heading">
    <h2 id="account-heading" class="group-heading">Account</h2>
    <div class="inset-group">
      <div class="inset-row account-row">
        <div class="row-copy" role="status">
          <strong>
            <span class="status-dot status-dot--warning"></span> Session expired
          </strong>
          <small>Sign in again to resume remote access.</small>
        </div>
        <Button size="sm" disabled={busy} onclick={onSignIn}>Sign in</Button>
      </div>
    </div>
  </section>
{:else if email}
  <section aria-labelledby="account-heading">
    <h2 id="account-heading" class="group-heading">Account</h2>
    <div class="inset-group">
      <div class="inset-row account-row">
        <div class="account-address">
          <span class="status-dot" data-ready={connection === 'ready'}></span>
          <strong title={email}>{email}</strong>
        </div>
        <Button size="sm" variant="secondary" disabled={busy} onclick={onSignOut}>Sign out</Button>
      </div>
    </div>
    {#if status}<p class="group-detail" role="status">{status}</p>{/if}
  </section>
{:else}
  <section class="inset-group sign-in" aria-labelledby="sign-in-heading">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset={lightMark} />
      <img src={darkMark} class="sign-in-mark" alt="" width="26" height="26" />
    </picture>
    <h2 id="sign-in-heading">Sign in to WhaleRein</h2>
    <p>Access local DSH and Codex sessions from your phone or CLI.</p>
    {#if signIn?.error}<p class="sign-in-error" role="status">{signIn.error}</p>{/if}
    <Button disabled={busy} onclick={onSignIn}>Sign in with browser</Button>
    {@render children?.()}
  </section>
{/if}
