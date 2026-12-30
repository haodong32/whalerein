<script lang="ts">
  import { onDestroy, onMount, tick } from 'svelte';
  import { Badge, Button, Card, Notice, toast } from '@whalerein/ui';
  import {
    bridge,
    safeDetail,
    type OwnerPairingRequest,
    type PairingInfo,
    type PairingStatus,
    type ServiceSettings
  } from '../lib/bridge';
  import { formatExpiry, formatFingerprint, invitationDisplay, pairingLabel } from '../lib/format';
  import { LEGACY_RELAY_HINT, serverOrigin } from '../lib/standalone';
  import { copyText } from '../lib/desktop';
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
  // Epoch of the status read currently in flight. A read from an earlier
  // invitation still owns its own result, but must never block or clear the
  // polling state of a newer invitation.
  let pollingEpoch: number | null = null;
  let pollQueued = false;
  // Identifies the current invitation. Beginning, cancelling or closing the
  // window advances it, so in-flight status reads and owner refreshes from an
  // earlier invitation cannot apply afterwards.
  let statusEpoch = 0;
  // Issue order of owner snapshot reads. The latest read owns the request list
  // even when an earlier read resolves later.
  let requestsRead = 0;
  // Set as soon as the window starts closing. A state event or a timer tick
  // that lands while the native close is in flight must not read or apply
  // anything, and the next invitation may only start after this is cleared.
  let closing = false;
  let requests = $state<OwnerPairingRequest[]>([]);
  let service = $state<ServiceSettings | null>(null);

  const legacy = $derived(service?.legacyStandaloneRelay === true);
  const origin = $derived(service ? serverOrigin(service) : '');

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
  }

  // Leaving the current invitation (new invitation, cancel, close or destroy)
  // advances every polling identity together so no response from the replaced
  // generation can apply afterwards, and no timer outlives the invitation.
  function invalidateInvitation() {
    statusEpoch += 1;
    pollingEpoch = null;
    pollQueued = false;
    stopPolling();
  }

  // The backend no longer tracks the pending invitation. Drop the local copy
  // and its polling so the window cannot present a dead QR or copyable link.
  function clearInvitation(detail: string | null) {
    pairing = null;
    requests = [];
    phase = 'idle';
    statusDetail = detail;
    stopPolling();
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
      clearInvitation(next.detail);
      if (clearedLocalInvitation && !statusDetail) {
        statusDetail =
          'This invitation was cleared after the Hub account or relay settings changed. Create a new invitation to pair a device.';
      }
    } else {
      phase = 'waiting';
      // Waiting is the only phase that refreshes the request list and watches
      // for the backend-owned outcome, so its timer follows the phase itself.
      startPolling();
    }
    return phase === 'waiting';
  }

  // Read through a function so svelte-check does not narrow `phase` across an
  // await to the value assigned before it.
  function isStartingOrWaiting(): boolean {
    return phase === 'loading' || phase === 'waiting';
  }

  function isStaleRequestRead(epoch: number, read: number): boolean {
    return closing || epoch !== statusEpoch || read !== requestsRead || !isPollingPhase();
  }

  async function refreshRequests(epoch: number) {
    // Only a pollable phase (waiting/expired) owns an owner request list, and a
    // closing window must never apply one.
    if (closing || epoch !== statusEpoch || !isPollingPhase()) return;
    const read = ++requestsRead;
    // The owner snapshot is the only polling input besides `pairing_status`:
    // the terminal paired outcome is backend-owned, never inferred from
    // diffing the paired-device list.
    let next: OwnerPairingRequest[];
    try {
      next = (await bridge.ownerSnapshot()).pairingRequests;
    } catch (error) {
      // A newer read owns the request list; an older read's failure must not
      // overwrite that result by turning the window into an error.
      if (isStaleRequestRead(epoch, read)) return;
      throw error;
    }
    if (isStaleRequestRead(epoch, read)) return;
    requests = next;
  }

  async function onDecision(request: OwnerPairingRequest, approved: boolean) {
    if (approved) statusDetail = `Approved ${request.displayName}. Activating access…`;
    // `decide_pairing` commits the terminal outcome before it returns, so the
    // next status read observes the backend's paired state.
    await pollStatus();
  }

  // `waiting` is live and `expired` can still become `paired` when a committed
  // approval arrives after the deadline, so only those phases may poll on.
  function isPollingPhase(): boolean {
    return phase === 'waiting' || phase === 'expired';
  }

  async function pollStatus() {
    // A queued timer tick or state event must not start a read once the window
    // is closing, even if it is still mounted while the native close settles.
    if (closing) return;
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
          // `begin`, cancel or close replaced this read while it was in flight.
          if (epoch !== statusEpoch) return;
          const waiting = applyStatus(status);
          if (waiting) await refreshRequests(epoch);
        } catch (error) {
          if (epoch !== statusEpoch) return;
          // The outcome is already settled (paired, idle or error); a queued
          // re-read must never replace it with a status read failure.
          if (!isPollingPhase()) return;
          // A state event queued a re-read while this read was in flight. The
          // failed intermediate read must not replace that re-read.
          if (pollQueued) continue;
          errorText = safeDetail(error);
          phase = 'error';
          stopPolling();
          return;
        }
      } while (pollQueued && epoch === statusEpoch && isPollingPhase());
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
    if (timer !== null) return;
    timer = setInterval(() => void pollStatus(), 1000);
  }

  async function begin() {
    invalidateInvitation();
    const epoch = statusEpoch;
    closing = false;
    phase = 'loading';
    pairing = null;
    statusDetail = null;
    requests = [];
    errorText = '';
    try {
      const info = await bridge.beginStandalonePairing();
      if (epoch !== statusEpoch) return;
      pairing = info;
      now = Date.now();
      const status = await bridge.pairingStatus();
      if (epoch !== statusEpoch) return;
      const waiting = applyStatus(status);
      if (waiting) await refreshRequests(epoch);
    } catch (error) {
      // A newer invitation, cancel or terminal status owns the window now; a
      // failed request-list refresh must not overwrite it with an error.
      if (closing || epoch !== statusEpoch || !isStartingOrWaiting()) return;
      errorText = safeDetail(error);
      phase = 'error';
      stopPolling();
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
      invalidateInvitation();
      // The cancel committed on the Hub. Reflect the cleared invitation before
      // closing so a failed native close cannot leave a dead invitation live.
      clearInvitation('This invitation was cancelled. Create a new one to pair a device.');
      closing = true;
      await bridge.closeWindow('pairing');
    } catch (error) {
      closing = false;
      toast.error(safeDetail(error));
    } finally {
      cancelBusy = false;
    }
  }

  async function closeWindow() {
    if (closing) return;
    // A close is terminal for this window: stop every poll and advance every
    // epoch before awaiting the native round trip, so a timer tick or queued
    // state event that lands meanwhile can neither read nor apply state.
    invalidateInvitation();
    closing = true;
    try {
      await bridge.closeWindow('pairing');
    } catch (error) {
      // The window is still open; resume the waiting view from a clean epoch.
      closing = false;
      if (phase === 'waiting') startPolling();
      toast.error('The window could not close', { description: safeDetail(error) });
    }
  }

  function onKeydown(event: KeyboardEvent) {
    if (event.key !== 'Escape' || event.defaultPrevented || cancelBusy || closing) return;
    event.preventDefault();
    if (phase === 'waiting') void confirmCancel();
    else void closeWindow();
  }

  async function openAdvanced() {
    try {
      await bridge.openAdvancedWindow();
    } catch (error) {
      toast.error(safeDetail(error));
    }
  }

  onMount(() => {
    void tick().then(() => document.getElementById('window-title')?.focus());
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
        // A committed approval is terminal and outlives the invitation
        // deadline, so an expired window still follows a later paired status.
        if (!closing && isPollingPhase()) void pollStatus();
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
    closing = true;
  });
</script>

<svelte:window onkeydown={onKeydown} />

<main class="hub-window hub-window--pairing" aria-labelledby="window-title" data-phase={phase}>
  <div class="hub-content">
    <h1 id="window-title" class="sr-only" tabindex="-1">Pair a device</h1>

    {#if legacy}
      <Notice tone="warning" title="Older relay configuration" live>
        <p>{LEGACY_RELAY_HINT}</p>
        <Button size="sm" variant="secondary" onclick={openAdvanced}>Open Advanced settings</Button>
      </Notice>
    {/if}

    {#if phase === 'loading'}
      <Notice loading title="Preparing a Standalone invitation" live>
        Asking the local Hub service for a fresh invitation…
      </Notice>
    {:else if phase === 'error' && !pairing}
      <Notice tone="danger" title="Standalone pairing couldn't start" live>
        <p>{errorText}</p>
        <p class="remediation">
          Connect this Hub to a self-hosted server in Settings, then create a new invitation.
        </p>
      </Notice>
      <div class="state-actions">
        <Button onclick={begin}>Try again</Button>
        <Button variant="secondary" onclick={closeWindow}>Close window</Button>
      </div>
    {:else}
      <!-- A device waiting for approval is the only actionable state in this
           window. Surface its request first so a new approval never appears
           silently below the invitation card on the compact pairing window. -->
      <PairingRequests {requests} {onDecision} />

      {#if pairing}
        <Card
          title="Hub identity"
          description="Compare this fingerprint on the device before approving."
        >
          <p class="fact-label">Fingerprint</p>
          <code class="fingerprint">
            {formatFingerprint(pairing.fingerprint) || 'Not reported'}
          </code>
          <p class="identity-meta">
            {origin ? `${origin} · no account required` : 'Standalone mode · no account required'}
          </p>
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
                <div class="row-actions">
                  <Button
                    size="sm"
                    variant="secondary"
                    onclick={() => copyText(pairing?.invitation ?? '', 'Invite link')}
                  >
                    Copy invite link
                  </Button>
                </div>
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
            Close this window, reconnect the self-hosted server in Settings, then try again.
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
