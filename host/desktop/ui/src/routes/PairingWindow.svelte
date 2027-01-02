<script lang="ts">
  import { onDestroy, onMount, tick } from 'svelte';
  import { fade, fly } from 'svelte/transition';
  import { Button, Notice, toast } from '@whalerein/ui';
  import {
    bridge,
    safeDetail,
    type PairingInfo,
    type PairingStatus,
    type ServiceSettings
  } from '../lib/bridge';
  import { LEGACY_RELAY_HINT, serverOrigin } from '../lib/standalone';
  import PairingQr from '../components/PairingQr.svelte';

  type Phase = 'loading' | 'waiting' | 'paired' | 'expired' | 'error' | 'idle';
  // Why a start attempt failed decides both the remediation copy and the
  // actions: retrying is only offered when the Hub can plausibly succeed.
  type StartFailure = 'settings' | 'local-service' | 'retry';

  // How long the success state stays on screen before the window closes itself.
  const AUTO_CLOSE_MS = 1200;
  // Automatic close is retried after a failed native round trip, but only a
  // bounded number of times; after that the owner gets explicit controls.
  const AUTO_CLOSE_MAX_ATTEMPTS = 3;
  const COPIED_FEEDBACK_MS = 1600;

  let phase = $state<Phase>('loading');
  let pairing = $state<PairingInfo | null>(null);
  let statusDetail = $state<string | null>(null);
  let errorText = $state('');
  let startFailure = $state<StartFailure | null>(null);
  let now = $state(Date.now());
  let copied = $state(false);
  let service = $state<ServiceSettings | null>(null);
  let pollTimer: ReturnType<typeof setInterval> | null = null;
  let clockTimer: ReturnType<typeof setInterval> | null = null;
  let autoCloseTimer: ReturnType<typeof setTimeout> | null = null;
  let copiedTimer: ReturnType<typeof setTimeout> | null = null;
  let autoCloseAttempts = 0;
  let autoCloseFailed = $state(false);
  let autoCloseRetrying = $state(false);
  // Identifies the latest service projection read triggered by a state event.
  let serviceSync = 0;
  // Epoch of the status read currently in flight. A read from an earlier
  // invitation still owns its own result, but must never block or clear the
  // polling state of a newer invitation.
  let pollingEpoch: number | null = null;
  let pollQueued = false;
  // Identifies the current invitation. Beginning the next invitation or
  // closing the window advances it, so in-flight status reads from an earlier
  // invitation cannot apply afterwards.
  let statusEpoch = 0;
  // Set as soon as the window starts closing. A state event or a timer tick
  // that lands while the native close is in flight must not read or apply
  // anything, and the next invitation may only start after this is cleared.
  let closingNow = $state(false);

  const legacy = $derived(service?.legacyStandaloneRelay === true);
  const origin = $derived(service ? serverOrigin(service) : '');
  const invitation = $derived(pairing?.invitation ?? '');
  const copyable = $derived(/^[a-z][a-z0-9+.-]*:\/\//i.test(invitation));
  const expiresText = $derived.by(() => {
    if (!pairing?.expiresAtUnixMs) return 'Waiting for a device';
    const remaining = pairing.expiresAtUnixMs - now;
    if (remaining <= 0) return 'Invitation expired';
    const total = Math.ceil(remaining / 1000);
    const minutes = Math.floor(total / 60);
    const seconds = String(total % 60).padStart(2, '0');
    return `Expires in ${minutes}:${seconds}`;
  });
  // The backend reports the paired outcome as `Paired with <name>.`; the
  // heading carries the device name and the detail line stays empty for it.
  const pairedHeading = $derived.by(() => {
    const detail = (statusDetail ?? '').trim();
    const match = /^Paired with (.*?)[.]?$/i.exec(detail);
    if (match && match[1]) return `Paired with ${match[1]}`;
    return 'Paired with this device';
  });
  const pairedDetail = $derived(/^Paired with /i.test(statusDetail ?? '') ? null : statusDetail);

  function stopPolling() {
    if (pollTimer !== null) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  // Leaving the current invitation (new invitation or close) advances every
  // polling identity together so no response from the replaced generation can
  // apply afterwards, and no timer outlives the invitation.
  function invalidateInvitation() {
    statusEpoch += 1;
    pollingEpoch = null;
    pollQueued = false;
    stopPolling();
  }

  function clearAutoClose() {
    if (autoCloseTimer !== null) {
      clearTimeout(autoCloseTimer);
      autoCloseTimer = null;
    }
  }

  // The success view is terminal: the window closes itself unless the owner
  // chooses to pair another device first (which cancels this timer).
  function scheduleAutoClose() {
    if (autoCloseTimer !== null || autoCloseAttempts >= AUTO_CLOSE_MAX_ATTEMPTS) return;
    autoCloseTimer = setTimeout(() => {
      autoCloseTimer = null;
      void runAutoClose();
    }, AUTO_CLOSE_MS);
  }

  async function runAutoClose() {
    if (closingNow || phase !== 'paired') return;
    autoCloseAttempts += 1;
    const closed = await closeWindowOnly();
    if (closed || phase !== 'paired') return;
    autoCloseFailed = true;
    if (autoCloseAttempts < AUTO_CLOSE_MAX_ATTEMPTS) {
      autoCloseRetrying = true;
      scheduleAutoClose();
    } else {
      autoCloseRetrying = false;
    }
  }

  // The backend no longer tracks the pending invitation. Drop the local copy
  // and its polling so the window cannot present a dead QR or copyable link.
  function clearInvitation(detail: string | null) {
    pairing = null;
    phase = 'idle';
    statusDetail = detail;
    stopPolling();
  }

  function applyStatus(next: PairingStatus): void {
    now = Date.now();
    statusDetail = next.detail;
    if (next.state === 'paired') {
      const enteringPaired = phase !== 'paired';
      phase = 'paired';
      stopPolling();
      if (enteringPaired) {
        autoCloseAttempts = 0;
        autoCloseFailed = false;
        autoCloseRetrying = false;
        scheduleAutoClose();
      }
    } else if (next.state === 'expired') {
      phase = 'expired';
      stopPolling();
    } else if (next.state === 'error') {
      errorText = next.detail ?? 'The pairing service reported an error.';
      phase = 'error';
      stopPolling();
    } else if (next.state === 'idle') {
      // The Hub clears its pending invitation when the authority, sign-in or
      // relay selection changes. Never keep showing (and polling for) an
      // invitation the backend no longer tracks.
      const clearedLocalInvitation = pairing !== null;
      clearInvitation(next.detail);
      if (clearedLocalInvitation && !statusDetail) {
        statusDetail =
          'This invitation was cleared after the Hub account or relay settings changed. Create a new invitation to pair a device.';
      }
    } else {
      phase = 'waiting';
      startPolling();
    }
  }

  // Read through a function so svelte-check does not narrow `phase` across an
  // await to the value assigned before it.
  function isStartingOrWaiting(): boolean {
    return phase === 'loading' || phase === 'waiting';
  }

  // `waiting` is live and `expired` can still become `paired` when a committed
  // approval arrives after the deadline, so only those phases may poll on.
  function isPollingPhase(): boolean {
    return phase === 'waiting' || phase === 'expired';
  }

  // Once an outcome is settled (paired, idle or error), a queued re-read must
  // never replace it with a status read failure or another attempt. `loading`
  // is the establishing read of a new invitation, not a settled view: if it
  // rejects, the window must show the recoverable error/Try again view just
  // like a failure in the polling loop.
  function isSettledPhase(): boolean {
    return phase === 'paired' || phase === 'idle' || phase === 'error';
  }

  async function pollStatus() {
    // A queued timer tick or state event must not start a read once the window
    // is closing, even if it is still mounted while the native close settles.
    if (closingNow) return;
    if (pollingEpoch === statusEpoch) {
      // A state event arrived while a status read was in flight. Re-read once
      // the current response settles so a stale response cannot drop it.
      pollQueued = true;
      return;
    }
    const epoch = statusEpoch;
    pollingEpoch = epoch;
    pollQueued = false;
    try {
      do {
        pollQueued = false;
        try {
          const status = await bridge.pairingStatus();
          // `begin` or close replaced this read while it was in flight.
          if (epoch !== statusEpoch) return;
          applyStatus(status);
        } catch (error) {
          if (epoch !== statusEpoch) return;
          if (isSettledPhase()) return;
          // A state event queued a re-read while this read was in flight. The
          // failed intermediate read must not replace that re-read.
          if (pollQueued) continue;
          errorText = safeDetail(error);
          phase = 'error';
          stopPolling();
          return;
        }
      } while (pollQueued && epoch === statusEpoch && !isSettledPhase());
    } finally {
      // An earlier generation's response must not clear the queue or polling
      // ownership of the invitation that replaced it.
      if (pollingEpoch === epoch) {
        pollingEpoch = null;
        pollQueued = false;
      }
    }
  }

  function startPolling() {
    if (pollTimer !== null) return;
    pollTimer = setInterval(() => {
      void pollStatus();
    }, 1000);
  }

  // Pick the remediation from the Hub's actual settings state, not from a
  // generic assumption. A fresh read also notices a server connected while
  // this window was open, or a local service that stopped answering.
  async function classifyStartFailure(detail: string): Promise<StartFailure> {
    let settings: ServiceSettings | null = null;
    try {
      settings = await bridge.serviceSettings();
      service = settings;
    } catch {
      settings = null;
    }
    if (!settings) return 'local-service';
    if (/could not reach its local service|local service did not answer/i.test(detail)) {
      return 'local-service';
    }
    if (settings.legacyStandaloneRelay) return 'settings';
    // Unbound Hub, lost selection, unreadable configuration or Cloud mode all
    // need the settings surface before pairing can ever start.
    if (settings.mode !== 'standalone' || settings.error || !settings.standalone) {
      return 'settings';
    }
    if (
      /requires standalone mode|not connected to a self-hosted server|connect a self-hosted server before pairing/i.test(
        detail
      )
    ) {
      return 'settings';
    }
    return 'retry';
  }

  async function begin() {
    clearAutoClose();
    invalidateInvitation();
    const epoch = statusEpoch;
    closingNow = false;
    autoCloseAttempts = 0;
    autoCloseFailed = false;
    autoCloseRetrying = false;
    phase = 'loading';
    pairing = null;
    statusDetail = null;
    errorText = '';
    startFailure = null;
    copied = false;
    try {
      const info = await bridge.beginStandalonePairing();
      if (epoch !== statusEpoch) return;
      pairing = info;
      now = Date.now();
    } catch (error) {
      // A newer invitation or a terminal status owns the window now; a failed
      // begin must not overwrite it with an error.
      if (closingNow || epoch !== statusEpoch || !isStartingOrWaiting()) return;
      const detail = safeDetail(error);
      const kind = await classifyStartFailure(detail);
      if (closingNow || epoch !== statusEpoch || !isStartingOrWaiting()) return;
      errorText = detail;
      startFailure = kind;
      phase = 'error';
      stopPolling();
      return;
    }
    // Observe the backend outcome through the shared queued poll path, so a
    // state event that lands while this first read is in flight is re-read
    // instead of being dropped.
    await pollStatus();
  }

  async function copyInvitation() {
    try {
      await navigator.clipboard.writeText(invitation);
      copied = true;
      if (copiedTimer !== null) clearTimeout(copiedTimer);
      copiedTimer = setTimeout(() => {
        copied = false;
        copiedTimer = null;
      }, COPIED_FEEDBACK_MS);
    } catch {
      toast.error('Could not copy the invite link');
    }
  }

  // Close without touching the invitation: the paired outcome already consumed
  // it, and the native window close invalidates anything left on the backend.
  async function closeWindowOnly(): Promise<boolean> {
    if (closingNow) return false;
    // A close is terminal for this window: stop every poll and advance every
    // epoch before awaiting the native round trip, so a timer tick or queued
    // state event that lands meanwhile can neither read nor apply state.
    invalidateInvitation();
    closingNow = true;
    try {
      await bridge.closeWindow('pairing');
      return true;
    } catch (error) {
      // The window is still open; resume the waiting view from a clean epoch.
      closingNow = false;
      if (isPollingPhase()) startPolling();
      if (phase === 'paired') autoCloseFailed = true;
      toast.error('The window could not close', { description: safeDetail(error) });
      return false;
    }
  }

  // Explicit Close/Try again from the paired view. Keep the failure controls
  // mounted while this attempt is in flight so focus is not dropped if the
  // native close rejects again.
  function closePairedWindow() {
    if (closingNow) return;
    clearAutoClose();
    autoCloseRetrying = false;
    void closeWindowOnly();
  }

  // Closing (Close button or Escape) always cancels the invitation: the
  // window is the only surface that can approve it, so it must never outlive
  // the window. The cancel is best-effort because the native close invalidates
  // the invitation as well.
  async function closeAndCancel() {
    if (closingNow) return;
    clearAutoClose();
    invalidateInvitation();
    closingNow = true;
    let cancelled = false;
    try {
      await bridge.cancelStandalonePairing();
      cancelled = true;
    } catch {
      // The native close still invalidates the invitation on the Hub.
    }
    try {
      await bridge.closeWindow('pairing');
    } catch (error) {
      // Only switch to the idle notice when the window stays open after a
      // failed close, so normal dismissal never flashes "No active invitation".
      if (cancelled && pairing !== null) {
        clearInvitation('This invitation was cancelled. Create a new one to pair a device.');
      }
      closingNow = false;
      if (isPollingPhase()) startPolling();
      // Escape landed while begin() was still in flight. Invalidating the
      // invitation made that begin() return without applying anything, so the
      // open window must start a fresh invitation instead of staying on the
      // loading panel with no controls.
      else if (phase === 'loading') void begin();
      toast.error('The window could not close', { description: safeDetail(error) });
    }
  }

  async function pairAnother() {
    if (closingNow) return;
    clearAutoClose();
    autoCloseFailed = false;
    autoCloseRetrying = false;
    await begin();
  }

  function onKeydown(event: KeyboardEvent) {
    if (event.key !== 'Escape' || event.defaultPrevented || closingNow) return;
    event.preventDefault();
    if (phase === 'paired') {
      clearAutoClose();
      autoCloseRetrying = false;
      void closeWindowOnly();
    } else {
      void closeAndCancel();
    }
  }

  async function openAdvanced() {
    try {
      await bridge.openAdvancedWindow();
    } catch (error) {
      toast.error(safeDetail(error));
    }
  }

  function serviceHealthyForPairing(value: ServiceSettings): boolean {
    return (
      value.mode === 'standalone' &&
      !value.legacyStandaloneRelay &&
      !value.error &&
      value.standalone !== null
    );
  }

  // A state event can mean Advanced just re-enrolled or rebound the server in
  // its own window. Re-read the service projection outside live polling so a
  // legacy notice or settings start failure can recover in place instead of
  // freezing the old diagnosis and its CTA-only actions.
  async function syncServiceFromState() {
    if (closingNow) return;
    const request = ++serviceSync;
    let next: ServiceSettings;
    try {
      next = await bridge.serviceSettings();
    } catch {
      return;
    }
    if (closingNow || request !== serviceSync) return;
    service = next;
    if (
      phase === 'error' &&
      !pairing &&
      startFailure === 'settings' &&
      serviceHealthyForPairing(next)
    ) {
      // The remediation this window pointed at succeeded. Clear the stale
      // failure and mint a fresh invitation for the now-usable server.
      startFailure = null;
      errorText = '';
      void begin();
    }
  }

  onMount(() => {
    void tick().then(() => document.getElementById('window-title')?.focus());
    // The countdown is display-only; polling owns the backend outcome.
    clockTimer = setInterval(() => {
      now = Date.now();
    }, 1000);
    // The server origin and the deprecated-relay marker drive copy only; a
    // failed read leaves the pairing flow untouched.
    void bridge
      .serviceSettings()
      .then((value) => {
        service = value;
      })
      .catch(() => {});
    void begin();
    let unsubscribe: (() => void) | undefined;
    let destroyed = false;
    void bridge
      .onStateChanged(() => {
        if (closingNow) return;
        // A committed approval is terminal and outlives the invitation
        // deadline, so an expired window still follows a later paired status.
        // A state event that lands while a status read is in flight must queue
        // one re-read even if the window is still in its first `begin` read.
        if (isPollingPhase() || pollingEpoch !== null) {
          void pollStatus();
        } else if (phase === 'error' || (legacy && !pairing)) {
          // Legacy and start-failure views are not polling; refresh their
          // service projection from the state change instead.
          void syncServiceFromState();
        }
      })
      .then((stop) => {
        if (destroyed) stop();
        else unsubscribe = stop;
      })
      .catch(() => {});
    return () => {
      destroyed = true;
      unsubscribe?.();
    };
  });

  onDestroy(() => {
    invalidateInvitation();
    clearAutoClose();
    if (copiedTimer !== null) clearTimeout(copiedTimer);
    if (clockTimer !== null) clearInterval(clockTimer);
    closingNow = true;
  });
</script>

<svelte:window onkeydown={onKeydown} />

<main class="hub-window hub-window--pairing" aria-labelledby="window-title" data-phase={phase}>
  <h1 id="window-title" class="sr-only" tabindex="-1">Pair a device</h1>

  <div class="pairing-stage">
    {#key legacy && !pairing ? 'legacy' : phase}
      {#if legacy && !pairing}
        <section
          class="pairing-panel pairing-panel--notice"
          aria-live="polite"
          in:fade={{ duration: 160 }}
          out:fade={{ duration: 100 }}
        >
          <Notice tone="warning" title="Older relay configuration" live>
            <p>{LEGACY_RELAY_HINT}</p>
          </Notice>
          <div class="pairing-actions">
            <Button onclick={openAdvanced}>Open Advanced settings</Button>
            <Button variant="secondary" disabled={closingNow} onclick={closeAndCancel}>
              Close
            </Button>
          </div>
        </section>
      {:else if phase === 'loading'}
        <section
          class="pairing-panel"
          aria-live="polite"
          in:fade={{ duration: 160 }}
          out:fade={{ duration: 100 }}
        >
          <div class="pairing-loading" role="status">
            <span class="pairing-spinner" aria-hidden="true"></span>
            <p>Preparing pairing code…</p>
          </div>
        </section>
      {:else if phase === 'waiting' && pairing}
        <section
          class="pairing-panel"
          aria-label="Pairing invitation"
          in:fade={{ duration: 160 }}
          out:fade={{ duration: 100 }}
        >
          <div class="inset-group pairing-card">
            <div class="pairing-hero">
              <div class="pairing-header">
                <h2 class="pairing-title">Scan with WhaleRein</h2>
                <p class="pairing-expiry">{expiresText}</p>
              </div>
              <PairingQr value={pairing.invitation} size={188} />
            </div>
            {#if origin || copyable}
              <div class="inset-row pairing-footer">
                <span class="pairing-origin">{origin || 'Self-hosted server'}</span>
                {#if copyable}
                  <Button size="sm" variant="secondary" onclick={copyInvitation}>
                    {copied ? 'Copied' : 'Copy link'}
                  </Button>
                {/if}
              </div>
            {/if}
          </div>
        </section>
      {:else if phase === 'paired'}
        <section
          class="pairing-panel"
          aria-live="polite"
          in:fade={{ duration: 160 }}
          out:fade={{ duration: 100 }}
        >
          <div class="inset-group pairing-card pairing-success">
            <span class="pairing-check" in:fly={{ y: 6, duration: 220 }}>
              <svg width="26" height="26" viewBox="0 0 24 24" fill="none" aria-hidden="true">
                <path
                  d="M5 12.5L9.5 17L19 7.5"
                  stroke="currentColor"
                  stroke-width="2.2"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                />
              </svg>
            </span>
            <h2 class="pairing-title">{pairedHeading}</h2>
            {#if pairedDetail}<p class="pairing-subtle">{pairedDetail}</p>{/if}
            {#if autoCloseFailed}
              <p class="pairing-subtle" role="status">
                {autoCloseRetrying
                  ? 'The window could not close. Trying again…'
                  : 'The window could not close. Close it or try again.'}
              </p>
            {/if}
            <div class="pairing-actions">
              {#if autoCloseFailed}
                <Button size="sm" disabled={closingNow} onclick={closePairedWindow}>
                  Try again
                </Button>
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={closingNow}
                  onclick={closePairedWindow}
                >
                  Close
                </Button>
              {/if}
              <Button variant="secondary" size="sm" disabled={closingNow} onclick={pairAnother}>
                Pair another
              </Button>
            </div>
          </div>
        </section>
      {:else}
        <section
          class="pairing-panel pairing-panel--notice"
          aria-live="polite"
          in:fade={{ duration: 160 }}
          out:fade={{ duration: 100 }}
        >
          {#if phase === 'error' && !pairing}
            <Notice tone="danger" title="Standalone pairing couldn't start" live>
              <p>{errorText}</p>
              {#if startFailure === 'local-service'}
                <p class="pairing-remediation">
                  WhaleRein Hub's local service did not answer. Check that WhaleRein Hub is running
                  on this computer, then try again.
                </p>
              {:else if startFailure === 'retry'}
                <p class="pairing-remediation">
                  The pairing request did not complete. Check that the self-hosted server is
                  reachable, then try again.
                </p>
              {/if}
            </Notice>
          {:else if phase === 'error'}
            <Notice tone="danger" title="Pairing stopped" live>
              <p>{errorText}</p>
              <p class="pairing-remediation">
                Close this window, reconnect the self-hosted server in Settings, then try again.
              </p>
            </Notice>
          {:else if phase === 'expired'}
            <Notice tone="warning" title="Invitation expired" live>
              <p>{statusDetail ?? 'Create a new invitation to pair a device.'}</p>
            </Notice>
          {:else}
            <Notice tone="info" title="No active invitation">
              <p>{statusDetail ?? 'Start a new invitation to pair a standalone device.'}</p>
            </Notice>
          {/if}
          <div class="pairing-actions">
            {#if phase === 'error' && !pairing && startFailure === 'settings'}
              <Button disabled={closingNow} onclick={openAdvanced}>Open Advanced settings</Button>
            {:else}
              <Button disabled={closingNow} onclick={begin}>Try again</Button>
            {/if}
            <Button variant="secondary" disabled={closingNow} onclick={closeAndCancel}>
              Close
            </Button>
          </div>
        </section>
      {/if}
    {/key}
  </div>
</main>

<style>
  .hub-window--pairing {
    position: relative;
    padding: 18px 24px 20px;
    overflow: hidden;
  }
  .pairing-stage {
    position: relative;
    display: grid;
    flex: 1;
    place-items: center;
    min-height: 0;
  }
  .pairing-panel {
    position: absolute;
    inset: 0;
    display: grid;
    place-items: center;
    align-content: center;
    min-height: 0;
    padding-block: 4px;
  }
  .pairing-panel--notice {
    align-content: center;
    gap: 14px;
    justify-items: stretch;
    max-width: 420px;
    margin-inline: auto;
  }
  .pairing-panel--notice :global(p) {
    margin: 0;
    overflow-wrap: anywhere;
  }
  .pairing-remediation {
    margin-block-start: 6px !important;
    font-size: 12px;
    opacity: 0.8;
  }
  .pairing-loading {
    display: grid;
    justify-items: center;
    gap: 14px;
    color: var(--wr-text-muted);
  }
  .pairing-loading p {
    margin: 0;
    font-size: 12.5px;
  }
  .pairing-spinner {
    width: 22px;
    height: 22px;
    border: 2px solid var(--hub-micro-fill-hover);
    border-top-color: var(--wr-text-muted);
    border-radius: 50%;
    animation: pairing-spin 900ms linear infinite;
  }
  @keyframes pairing-spin {
    to {
      transform: rotate(360deg);
    }
  }
  .pairing-card {
    width: 100%;
    max-width: 360px;
  }
  .pairing-hero {
    display: grid;
    justify-items: center;
    gap: 14px;
    padding: 20px 6px 18px;
    text-align: center;
  }
  .pairing-header {
    display: grid;
    gap: 4px;
    justify-items: center;
  }
  .pairing-title {
    margin: 0;
    font-size: 16px;
    font-weight: 700;
    letter-spacing: -0.01em;
    text-align: center;
  }
  .pairing-expiry {
    margin: 0;
    color: var(--wr-text-muted);
    font-size: 12px;
    font-variant-numeric: tabular-nums;
  }
  .pairing-footer {
    flex-wrap: nowrap;
    gap: 10px;
    border-top: 1px solid var(--hub-hairline);
    padding: 10px 0;
  }
  .pairing-footer > :global(.wr-button) {
    flex-shrink: 0;
    min-width: 78px;
  }
  .pairing-origin {
    min-width: 0;
    overflow: hidden;
    color: var(--wr-text-muted);
    font-size: 12px;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .pairing-success {
    display: grid;
    justify-items: center;
    gap: 12px;
    padding: 28px 16px 24px;
    text-align: center;
  }
  .pairing-check {
    display: grid;
    place-items: center;
    width: 42px;
    height: 42px;
    border-radius: 50%;
    background: color-mix(in srgb, var(--wr-success) 16%, transparent);
    color: var(--wr-success);
  }
  .pairing-subtle {
    max-width: 34ch;
    margin: 0;
    color: var(--wr-text-muted);
    font-size: 12px;
    overflow-wrap: anywhere;
  }
  .pairing-actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: center;
    gap: 8px;
  }
</style>
