<script lang="ts">
  import { onDestroy, onMount, tick } from 'svelte';
  import { Badge, Button, Card, Notice, toast } from '@whalerein/ui';
  import {
    bridge,
    safeDetail,
    type OwnerPairingRequest,
    type PairingInfo,
    type PairingStatus
  } from '../lib/bridge';
  import { formatExpiry, formatFingerprint, invitationDisplay, pairingLabel } from '../lib/format';
  import PairingRequests from '../components/PairingRequests.svelte';
  import PairingQr from '../components/PairingQr.svelte';

  type Phase = 'loading' | 'idle' | 'waiting' | 'paired' | 'expired' | 'error';

  let phase = $state<Phase>('loading');
  let pairing = $state<PairingInfo | null>(null);
  let statusDetail = $state<string | null>(null);
  let errorText = $state('');
  let now = $state(Date.now());
  let cancelBusy = $state(false);
  let timer: ReturnType<typeof setInterval> | null = null;
  let polling = false;
  let requests = $state<OwnerPairingRequest[]>([]);

  const stateLabel = $derived(
    pairingLabel(
      phase === 'paired'
        ? 'paired'
        : phase === 'expired'
          ? 'expired'
          : phase === 'error'
            ? 'error'
            : phase === 'idle'
              ? 'idle'
              : 'waiting'
    )
  );
  const expiresText = $derived.by(() => {
    if (!pairing?.expiresAtUnixMs) return 'No expiry reported';
    const remaining = pairing.expiresAtUnixMs - now;
    if (remaining <= 0) return 'Expired';
    const total = Math.ceil(remaining / 1000);
    const minutes = Math.floor(total / 60);
    const seconds = String(total % 60).padStart(2, '0');
    return `Expires in ${minutes}:${seconds}`;
  });
  const expiryLine = $derived(
    pairing?.expiresAtUnixMs
      ? `Expires at ${formatExpiry(pairing.expiresAtUnixMs)}.`
      : 'No expiry reported.'
  );
  const invitation = $derived(invitationDisplay(pairing?.invitation ?? ''));

  function stopPolling() {
    if (timer !== null) {
      clearInterval(timer);
      timer = null;
    }
    polling = false;
  }

  function applyStatus(next: PairingStatus): boolean {
    now = Date.now();
    statusDetail = next.detail;
    if (next.state === 'paired') {
      phase = 'paired';
      stopPolling();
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
      pairing = null;
      requests = [];
      phase = 'idle';
      stopPolling();
      if (clearedLocalInvitation && !statusDetail) {
        statusDetail =
          'This invitation was cleared after the Hub account or relay settings changed. Create a new invitation to pair a device.';
      }
    } else {
      phase = 'waiting';
    }
    return phase === 'waiting';
  }

  async function refreshRequests() {
    // The owner snapshot is the only polling input besides `pairing_status`:
    // the terminal paired outcome is backend-owned, never inferred from
    // diffing the paired-device list.
    requests = (await bridge.ownerSnapshot()).pairingRequests;
  }

  async function onDecision(request: OwnerPairingRequest, approved: boolean) {
    if (approved) statusDetail = `Approved ${request.displayName}. Activating access…`;
    // `decide_pairing` commits the terminal outcome before it returns, so the
    // next status read observes the backend's paired state.
    await pollStatus();
  }

  async function pollStatus() {
    if (polling) return;
    polling = true;
    try {
      const waiting = applyStatus(await bridge.pairingStatus());
      if (waiting) await refreshRequests();
    } catch (error) {
      errorText = safeDetail(error);
      phase = 'error';
      stopPolling();
    } finally {
      polling = false;
    }
  }

  function startPolling() {
    stopPolling();
    timer = setInterval(() => void pollStatus(), 1000);
  }

  async function begin() {
    stopPolling();
    phase = 'loading';
    pairing = null;
    statusDetail = null;
    requests = [];
    errorText = '';
    try {
      const info = await bridge.beginStandalonePairing();
      pairing = info;
      now = Date.now();
      const waiting = applyStatus(await bridge.pairingStatus());
      await refreshRequests();
      if (waiting) startPolling();
    } catch (error) {
      errorText = safeDetail(error);
      phase = 'error';
    }
  }

  async function confirmCancel() {
    if (cancelBusy) return;
    cancelBusy = true;
    try {
      if (
        !(await bridge.confirmNative(
          'Cancel this pairing?',
          'The invitation stops working. You can create a new one at any time.'
        ))
      )
        return;
      await bridge.cancelStandalonePairing();
      stopPolling();
      await bridge.closeWindow('pairing');
    } catch (error) {
      toast.error(safeDetail(error));
    } finally {
      cancelBusy = false;
    }
  }

  async function closeWindow() {
    try {
      await bridge.closeWindow('pairing');
    } catch (error) {
      toast.error('The window could not close', { description: safeDetail(error) });
    }
  }

  function onKeydown(event: KeyboardEvent) {
    if (event.key !== 'Escape' || event.defaultPrevented || cancelBusy) return;
    event.preventDefault();
    if (phase === 'waiting') void confirmCancel();
    else void closeWindow();
  }

  onMount(() => {
    void tick().then(() => document.getElementById('window-title')?.focus());
    void begin();
    let unsubscribe: (() => void) | undefined;
    let destroyed = false;
    void bridge
      .onStateChanged(() => {
        if (phase === 'waiting') void pollStatus();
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

  onDestroy(stopPolling);
</script>

<svelte:window onkeydown={onKeydown} />

<main class="hub-window hub-window--pairing" aria-labelledby="window-title" data-phase={phase}>
  <div class="hub-content">
    <h1 id="window-title" class="sr-only" tabindex="-1">Pair a device</h1>

    {#if phase === 'loading'}
      <Notice loading title="Preparing a Standalone invitation" live>
        Asking the local Hub service for a fresh invitation…
      </Notice>
    {:else if phase === 'error' && !pairing}
      <Notice tone="danger" title="Standalone pairing couldn't start" live>
        <p>{errorText}</p>
        <p class="remediation">
          Check that Standalone is selected and that WhaleRein Hub has a relay and
          WHALEREIN_HUB_ACCESS configured, then try again.
        </p>
      </Notice>
      <div class="state-actions">
        <Button onclick={begin}>Try again</Button>
        <Button variant="secondary" onclick={closeWindow}>Close window</Button>
      </div>
    {:else}
      {#if pairing}
        <Card
          title="Hub identity"
          description="Compare this fingerprint on the device before approving."
        >
          <p class="fact-label">Fingerprint</p>
          <code class="fingerprint">
            {formatFingerprint(pairing.fingerprint) || 'Not reported'}
          </code>
          <p class="identity-meta">Standalone mode · no account required</p>
        </Card>
      {/if}

      {#if phase === 'waiting' && pairing}
        <Card
          title="Standalone invitation"
          description="Scan or enter this code on the device you want to pair."
        >
          <div class="pairing-grid">
            <PairingQr value={pairing.invitation} />
            <div class="invitation-copy">
              <div class="invitation-status">
                <Badge tone={stateLabel.tone}>{stateLabel.label}</Badge>
                <span class="expiry">{expiresText}</span>
              </div>
              <p class="fact-label">{invitation.isLink ? 'Invitation' : 'Invitation code'}</p>
              <code class="invitation" class:link={invitation.isLink}>{invitation.text}</code>
              {#if invitation.isLink}
                <p class="pairing-hint muted">
                  The QR code carries this one-time invitation. It is shown only in this window.
                </p>
              {/if}
              <p class="pairing-hint">
                Waiting for a device to approve this invitation. Keep this window open.
              </p>
              <p class="pairing-hint muted">{expiryLine}</p>
            </div>
          </div>
        </Card>

        <PairingRequests {requests} {onDecision} />

        <div class="state-actions">
          <Button variant="danger-ghost" disabled={cancelBusy} onclick={confirmCancel}>
            Cancel pairing
          </Button>
          <Button variant="ghost" size="sm" onclick={closeWindow}>Close window</Button>
        </div>
      {:else if phase === 'paired'}
        <Notice tone="success" title="Device approved" live>
          {statusDetail ?? 'The device can now discover the sources shared from this Hub.'}
        </Notice>
        <div class="state-actions">
          <Button onclick={closeWindow}>Done</Button>
          <Button variant="secondary" onclick={begin}>Pair another device</Button>
        </div>
      {:else if phase === 'expired'}
        <Notice tone="warning" title="Invitation expired" live>
          {statusDetail ?? 'Create a new invitation to pair a device.'}
        </Notice>
        <div class="state-actions">
          <Button onclick={begin}>Create a new invitation</Button>
          <Button variant="secondary" onclick={closeWindow}>Close window</Button>
        </div>
      {:else if phase === 'error' && pairing}
        <Notice tone="danger" title="Pairing stopped" live>
          <p>{errorText}</p>
          <p class="remediation">
            Close this window and reopen Standalone pairing from the tray, then try again.
          </p>
        </Notice>
        <div class="state-actions">
          <Button onclick={begin}>Try again</Button>
          <Button variant="secondary" onclick={closeWindow}>Close window</Button>
        </div>
      {:else if phase === 'idle'}
        <Notice tone="info" title="No active invitation">
          {statusDetail ?? 'Start a new invitation to pair a standalone device.'}
        </Notice>
        <div class="state-actions">
          <Button onclick={begin}>Create an invitation</Button>
          <Button variant="secondary" onclick={closeWindow}>Close window</Button>
        </div>
      {/if}
    {/if}
  </div>
</main>
