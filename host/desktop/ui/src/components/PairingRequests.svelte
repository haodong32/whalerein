<script lang="ts">
  import { Button, Card, Notice } from '@whalerein/ui';
  import { bridge, safeDetail, type OwnerPairingRequest } from '../lib/bridge';

  let {
    requests,
    onDecision
  }: {
    requests: OwnerPairingRequest[];
    onDecision: (request: OwnerPairingRequest, approved: boolean) => Promise<void>;
  } = $props();

  let busy = $state<string | null>(null);
  let error = $state('');
  let errorClaimId = $state<string | null>(null);

  // A decision error belongs to the request that produced it. Once that claim
  // leaves the list (expired, decided on another surface, or replaced), drop
  // the stale error instead of keeping an empty "Pairing requests" card alive.
  $effect(() => {
    if (errorClaimId && !requests.some((request) => request.claimId === errorClaimId)) {
      error = '';
      errorClaimId = null;
    }
  });

  async function decide(request: OwnerPairingRequest, approve: boolean) {
    busy = request.claimId;
    error = '';
    errorClaimId = null;
    try {
      await bridge.decidePairing(request.claimId, approve);
      await onDecision(request, approve);
    } catch (cause) {
      error = safeDetail(cause);
      errorClaimId = request.claimId;
    } finally {
      busy = null;
    }
  }
</script>

{#if requests.length > 0 || error}
  <Card title="Pairing requests">
    {#if error}<Notice tone="danger" live>{error}</Notice>{/if}
    {#each requests as request (request.claimId)}
      <section aria-label={`Pairing request from ${request.displayName}`}>
        <h3>{request.displayName}</h3>
        <p>Device-reported name · {request.platform}</p>
        <p>Device key fingerprint <code>{request.keyFingerprint}</code></p>
        <div class="pairing-actions">
          <Button size="sm" disabled={busy !== null} onclick={() => decide(request, true)}>
            Approve
          </Button>
          <Button
            variant="secondary"
            size="sm"
            disabled={busy !== null}
            onclick={() => decide(request, false)}
          >
            Reject
          </Button>
        </div>
      </section>
    {/each}
  </Card>
{/if}

<style>
  code {
    overflow-wrap: anywhere;
  }
  section + section {
    margin-block-start: 1rem;
  }
  .pairing-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem;
  }
</style>
