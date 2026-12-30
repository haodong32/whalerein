<script lang="ts">
  import { tick, untrack } from 'svelte';
  import { Badge, Button, Dialog, Input, Notice, Textarea, toast } from '@whalerein/ui';
  import { bridge, safeDetail } from '../lib/bridge';
  import type { EnrollResult, EnrollUriInfo, ServiceSettings } from '../lib/bridge.types';
  import {
    CA_HINT,
    CA_PEM_LIMIT_BYTES,
    INSECURE_HTTP_WARNING,
    composeEnrollUri,
    enrollStepViews,
    enrollSucceeded,
    normalizeDisplayName,
    validCaPem
  } from '../lib/standalone';

  let {
    open = $bindable(false),
    defaultDisplayName = 'WhaleRein Hub',
    onEnrolled
  }: {
    open?: boolean;
    defaultDisplayName?: string;
    onEnrolled: (server: ServiceSettings) => void | Promise<void>;
  } = $props();

  let manual = $state(false);
  let code = $state('');
  let accessUrl = $state('');
  let token = $state('');
  let displayName = $state('');
  let caOpen = $state(false);
  let caMode = $state<'file' | 'paste'>('file');
  let caPem = $state('');
  let caFileName = $state('');
  let caError = $state('');
  let caFileInput: HTMLInputElement | undefined;
  let parsed = $state<EnrollUriInfo | null>(null);
  // The exact input the current `parsed` verdict belongs to. Derived state only
  // trusts the verdict while the field still holds that value, so a stale
  // parse can never enable Connect, show an old origin or suppress the HTTP
  // warning after the owner edits the code.
  let parsedFor = $state<string | null>(null);
  let busy = $state(false);
  let result = $state<EnrollResult | null>(null);
  let error = $state('');
  let nameError = $state('');
  let codeInput = $state<HTMLInputElement | null>(null);
  let nameInput = $state<HTMLInputElement | null>(null);
  let parseSeq = 0;

  const rawEnrollment = $derived(manual ? composeEnrollUri(accessUrl, token) : code);
  const enrollmentUri = $derived(rawEnrollment.trim());
  // Manual URL and token fields are not a code until both are present; do not
  // validate the half-built URI while the owner is still typing. A composed
  // empty URI is syntactically complete but semantically invalid.
  const manualIncomplete = $derived(manual && (!accessUrl.trim() || !token.trim()));
  const currentParsed = $derived(parsedFor === rawEnrollment ? parsed : null);
  const steps = $derived(result ? enrollStepViews(result.steps) : []);
  const succeeded = $derived(result ? enrollSucceeded(result) : false);
  const insecure = $derived(currentParsed?.isValid === true && currentParsed.isInsecureHttp);
  const parsedOrigin = $derived(currentParsed?.isValid ? currentParsed.accessOrigin : '');
  const showInvalid = $derived(
    enrollmentUri.length > 0 && currentParsed !== null && !currentParsed.isValid
  );
  const canSubmit = $derived(
    !busy && currentParsed?.isValid === true && normalizeDisplayName(displayName) !== null
  );

  $effect(() => {
    if (!open) {
      reset();
      return;
    }
    reset();
    // A background settings refresh must not reset a half-filled form.
    displayName = untrack(() => defaultDisplayName);
    void tick().then(() => codeInput?.focus());
  });

  $effect(() => {
    // Track the fields that build the enrollment code; the token never leaves
    // this component except as the one-shot URI handed to the bridge.
    if (manualIncomplete) {
      // A half-built manual URI is not a code yet. Invalidate the in-flight
      // verdict without clearing the last one shown: `currentParsed` already
      // refuses to act on a verdict that does not belong to the exact input.
      parseSeq += 1;
      return;
    }
    void refreshParsed(rawEnrollment);
  });

  async function refreshParsed(raw: string) {
    const seq = ++parseSeq;
    if (!raw.trim()) {
      // An emptied field has no verdict at all.
      parsed = null;
      parsedFor = null;
      return;
    }
    // Re-parse without clearing the previous verdict: the identity gate below
    // keeps it unusable until the new response lands, so the field must not
    // flicker through an empty state on every keystroke.
    try {
      const info = await bridge.parseStandaloneEnrollUri(raw);
      if (seq === parseSeq) {
        parsed = info;
        parsedFor = raw;
      }
    } catch {
      if (seq === parseSeq) {
        parsed = null;
        parsedFor = null;
      }
    }
  }

  function reset() {
    manual = false;
    code = '';
    accessUrl = '';
    token = '';
    caOpen = false;
    caMode = 'file';
    caPem = '';
    caFileName = '';
    caError = '';
    parsed = null;
    parsedFor = null;
    busy = false;
    result = null;
    error = '';
    nameError = '';
    parseSeq += 1;
  }

  function switchCaMode(mode: 'file' | 'paste') {
    caMode = mode;
    caPem = '';
    caFileName = '';
    caError = '';
  }

  async function chooseCaFile() {
    if (caMode !== 'file') {
      caMode = 'file';
      caError = '';
      await tick();
    }
    caFileInput?.click();
  }

  function clearCa() {
    caPem = '';
    caFileName = '';
    caError = '';
  }

  async function readCaFile(event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    caError = '';
    if (!file) {
      clearCa();
      return;
    }
    if (file.size > CA_PEM_LIMIT_BYTES) {
      caError = 'The CA certificate file is larger than 256 KiB.';
      input.value = '';
      return;
    }
    try {
      const text = await file.text();
      if (!validCaPem(text)) {
        caError = 'That file does not contain a PEM certificate.';
        input.value = '';
        return;
      }
      caPem = text;
      caFileName = file.name;
    } catch {
      caError = 'The CA certificate file could not be read.';
    } finally {
      // Allow choosing the same file again after a failed import.
      input.value = '';
    }
  }

  async function submit(event?: SubmitEvent) {
    event?.preventDefault();
    if (busy) return;
    error = '';
    nameError = '';
    caError = '';
    const name = normalizeDisplayName(displayName);
    if (!name) {
      nameError = 'Enter a display name of 120 characters or fewer.';
      nameInput?.focus();
      return;
    }
    if (!currentParsed?.isValid) return;
    const ca = caPem.trim();
    if (ca && !validCaPem(ca)) {
      caOpen = true;
      caError = 'The CA certificate must be PEM text that contains a certificate.';
      return;
    }
    busy = true;
    result = null;
    try {
      const enrollment = await bridge.enrollStandaloneServer({
        enrollUri: enrollmentUri,
        displayName: name,
        ...(ca ? { caPem: ca } : {})
      });
      result = enrollment;
      if (enrollment.server) {
        await onEnrolled(enrollment.server);
      } else if (enrollment.steps.some((step) => step.code === 'tls_untrusted')) {
        // A rejected self-signed certificate is fixed by importing its CA.
        caOpen = true;
      }
    } catch (cause) {
      error = safeDetail(cause);
    } finally {
      busy = false;
    }
  }

  async function pairFirstPhone() {
    open = false;
    try {
      await bridge.openPairingWindow();
    } catch (cause) {
      toast.error(safeDetail(cause));
    }
  }

  /**
   * Refuse every dismissal path while the single-use enrollment check is in
   * flight. The shared Dialog's Escape, overlay and close control do not know
   * about `busy`, and letting them close the modal would reset the form and
   * let the late result land in a reopened modal.
   */
  function guardBusyDismiss(event: Event) {
    if (!open || !busy) return;
    const target = event.target instanceof Element ? event.target : null;
    if (event.type === 'keydown') {
      const key = (event as KeyboardEvent).key;
      const onCloseControl = target?.closest('[data-dialog-close]') != null;
      // Escape dismisses anywhere; Enter/Space activate a focused close control.
      if (key !== 'Escape' && !(onCloseControl && (key === 'Enter' || key === ' '))) return;
    } else {
      // Keep controls inside the form usable; only the close control and
      // clicks outside the dialog are dismissals.
      const insideDialog = target?.closest('[role="dialog"]');
      if (insideDialog && !target?.closest('[data-dialog-close]')) return;
    }
    event.preventDefault();
    event.stopPropagation();
  }
</script>

<svelte:window
  onkeydowncapture={guardBusyDismiss}
  onclickcapture={guardBusyDismiss}
  onpointerdowncapture={guardBusyDismiss}
/>

<Dialog
  bind:open
  title="Connect a self-hosted server"
  description={succeeded
    ? undefined
    : 'Paste the one-time enrollment code printed by whalerein-access enroll-host on your server.'}
  closeLabel="Close"
>
  {#if succeeded}
    <div class="enroll-success">
      <div class="enroll-success-mark" aria-hidden="true">
        <svg width="22" height="22" viewBox="0 0 24 24" fill="none">
          <path
            d="M5 12.5L9.5 17L19 7.5"
            stroke="currentColor"
            stroke-width="2.2"
            stroke-linecap="round"
            stroke-linejoin="round"
          />
        </svg>
      </div>
      <h2 class="enroll-success-title" role="status">Self-hosted server connected</h2>
      <p class="enroll-success-copy">
        This Hub is enrolled with <strong>{parsedOrigin || 'the server'}</strong> and the relay channel
        is reachable.
      </p>
      <div class="enroll-actions">
        <Button onclick={pairFirstPhone}>Pair a device</Button>
        <Button variant="secondary" onclick={() => (open = false)}>Done</Button>
      </div>
      <details class="enroll-diagnostics">
        <summary>Show diagnostics</summary>
        <section class="enroll-steps" aria-label="Enrollment diagnostics">
          <h3>Connection check</h3>
          {#each steps as step (step.id)}
            <div class="enroll-step" data-step={step.id} data-status={step.status}>
              <div class="enroll-step-head">
                <span class="enroll-step-label">{step.label}</span>
                <Badge tone={step.tone}>{step.statusLabel}</Badge>
              </div>
              {#if step.message}<p class="enroll-step-message">{step.message}</p>{/if}
            </div>
          {/each}
        </section>
      </details>
    </div>
  {:else}
    <form class="enroll-form" onsubmit={submit}>
      {#if manual}
        <div class="enroll-field">
          <label for="enroll-access-url">Server URL</label>
          <Input
            id="enroll-access-url"
            bind:value={accessUrl}
            placeholder="https://access.example.com"
            autocomplete="off"
            spellcheck="false"
            disabled={busy}
          />
          <label for="enroll-token">Enrollment token</label>
          <Input
            id="enroll-token"
            type="password"
            bind:value={token}
            autocomplete="off"
            spellcheck="false"
            disabled={busy}
          />
          <p class="enroll-hint">The token is used once and never stored on this computer.</p>
          <Button size="sm" variant="ghost" type="button" onclick={() => (manual = false)}>
            Use a single enrollment code
          </Button>
        </div>
      {:else}
        <div class="enroll-field">
          <label for="enroll-code">Host enrollment code</label>
          <Input
            id="enroll-code"
            bind:ref={codeInput}
            bind:value={code}
            placeholder="whalerein://enroll?v=1&…"
            autocomplete="off"
            spellcheck="false"
            disabled={busy}
            aria-invalid={showInvalid}
            aria-describedby={showInvalid ? 'enroll-code-error' : undefined}
          />
          <Button size="sm" variant="ghost" type="button" onclick={() => (manual = true)}>
            Enter the URL and token manually
          </Button>
        </div>
      {/if}

      {#if showInvalid}
        <p class="enroll-error" id="enroll-code-error" role="alert">
          {manual
            ? 'Enter a valid server URL and enrollment token.'
            : 'This is not a valid enrollment code. Paste the complete code printed by whalerein-access enroll-host.'}
        </p>
      {:else if parsedOrigin}
        <p class="enroll-hint">
          Server recognized: <code>{parsedOrigin}</code>
        </p>
      {/if}

      {#if insecure}
        <Notice tone="warning" title="Unencrypted HTTP connection">
          {INSECURE_HTTP_WARNING}
        </Notice>
      {/if}

      <div class="enroll-field">
        <label for="enroll-display-name">This computer's display name</label>
        <Input
          id="enroll-display-name"
          bind:ref={nameInput}
          bind:value={displayName}
          autocomplete="off"
          disabled={busy}
          aria-invalid={Boolean(nameError)}
          aria-describedby={nameError ? 'enroll-name-error' : undefined}
        />
        {#if nameError}<p class="enroll-error" id="enroll-name-error" role="alert">
            {nameError}
          </p>{/if}
      </div>

      <div class="enroll-ca">
        <button
          type="button"
          class="enroll-ca-toggle"
          aria-expanded={caOpen}
          onclick={() => (caOpen = !caOpen)}
        >
          <span>Custom CA certificate (optional)</span>
          <span class="enroll-ca-state">{caOpen ? 'Collapse' : 'Expand'}</span>
        </button>
        {#if caOpen}
          <div class="enroll-ca-body">
            <p class="enroll-hint">{CA_HINT}</p>
            <div class="row-actions">
              <Button
                size="sm"
                type="button"
                variant={caMode === 'file' ? 'secondary' : 'ghost'}
                onclick={() => void chooseCaFile()}
              >
                Choose a file
              </Button>
              <Button
                size="sm"
                type="button"
                variant={caMode === 'paste' ? 'secondary' : 'ghost'}
                onclick={() => switchCaMode('paste')}
              >
                Paste PEM text
              </Button>
            </div>
            {#if caMode === 'file'}
              <input
                bind:this={caFileInput}
                class="enroll-file sr-only"
                type="file"
                accept=".pem,.crt,.cer"
                aria-label="CA certificate file"
                tabindex="-1"
                disabled={busy}
                onchange={readCaFile}
              />
              {#if caFileName}
                <p class="enroll-hint">
                  Selected {caFileName}
                  <Button size="sm" variant="ghost" type="button" onclick={clearCa}>Remove</Button>
                </p>
              {/if}
            {:else}
              <label for="enroll-ca-pem">CA certificate PEM</label>
              <Textarea
                id="enroll-ca-pem"
                bind:value={caPem}
                rows={4}
                placeholder="-----BEGIN CERTIFICATE-----"
                disabled={busy}
              ></Textarea>
            {/if}
            {#if caError}<p class="enroll-error" role="alert">{caError}</p>{/if}
          </div>
        {/if}
      </div>

      {#if error}<Notice tone="danger" live>{error}</Notice>{/if}

      {#if result && !succeeded}
        <section class="enroll-steps" aria-label="Enrollment diagnostics">
          <h3>Connection check</h3>
          {#each steps as step (step.id)}
            <div class="enroll-step" data-step={step.id} data-status={step.status}>
              <div class="enroll-step-head">
                <span class="enroll-step-label">{step.label}</span>
                <Badge tone={step.tone}>{step.statusLabel}</Badge>
              </div>
              {#if step.message}<p class="enroll-step-message">{step.message}</p>{/if}
              {#if step.hint}<p class="enroll-step-hint">{step.hint}</p>{/if}
            </div>
          {/each}
        </section>
      {/if}

      <div class="enroll-actions">
        <Button type="submit" disabled={!canSubmit}>
          {busy ? 'Checking…' : insecure ? 'Connect anyway' : 'Connect and verify'}
        </Button>
        <Button type="button" variant="ghost" disabled={busy} onclick={() => (open = false)}>
          Cancel
        </Button>
      </div>
      {#if busy}
        <Notice loading title="Checking the server" live>
          The Hub checks the endpoint, redeems the code and tests the WebSocket channel.
        </Notice>
      {/if}
    </form>
  {/if}
</Dialog>

<style>
  .enroll-form,
  .enroll-success {
    display: grid;
    gap: 12px;
  }
  .enroll-success {
    justify-items: center;
    text-align: center;
  }
  .enroll-success-mark {
    display: grid;
    place-items: center;
    width: 40px;
    height: 40px;
    border-radius: 50%;
    background: color-mix(in srgb, var(--wr-success) 16%, transparent);
    color: var(--wr-success);
  }
  .enroll-success-title {
    margin: 0;
    font-size: 15px;
    font-weight: 650;
  }
  .enroll-success-copy {
    max-width: 40ch;
    margin: 0;
    color: var(--wr-text-muted);
    font-size: 12.5px;
    line-height: 1.45;
    overflow-wrap: anywhere;
  }
  .enroll-diagnostics {
    width: 100%;
    padding: 10px 12px;
    border: 1px solid var(--hub-rim);
    border-radius: 10px;
    background: var(--hub-recessed);
    text-align: start;
  }
  .enroll-diagnostics summary {
    color: var(--wr-text-muted);
    font-size: 12px;
    font-weight: 600;
    cursor: pointer;
  }
  .enroll-diagnostics .enroll-steps {
    margin-block-start: 10px;
    padding: 0;
    border: 0;
    background: none;
  }
  .enroll-field {
    display: grid;
    gap: 6px;
    min-width: 0;
  }
  .enroll-field label,
  .enroll-ca-body label {
    color: var(--wr-text-muted);
    font-size: 12px;
    font-weight: 600;
  }
  .enroll-hint {
    margin: 0;
    color: var(--wr-text-muted);
    font-size: 12px;
    overflow-wrap: anywhere;
  }
  .enroll-hint code {
    font-family: var(--hub-mono);
    font-size: 11.5px;
  }
  .enroll-error {
    margin: 0;
    color: var(--wr-danger);
    font-size: 12px;
  }
  .enroll-ca {
    padding: 10px 12px;
    border: 1px solid var(--hub-rim);
    border-radius: 10px;
    background: var(--hub-recessed);
  }
  .enroll-ca-toggle {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    width: 100%;
    padding: 0;
    border: 0;
    background: none;
    color: inherit;
    font: inherit;
    font-size: 12px;
    font-weight: 600;
    text-align: start;
    cursor: pointer;
  }
  .enroll-ca-state {
    color: var(--wr-text-muted);
    font-weight: 500;
  }
  .enroll-ca-body {
    display: grid;
    gap: 8px;
    margin-block-start: 10px;
    padding-block-start: 10px;
    border-top: 1px solid var(--hub-hairline);
  }
  .enroll-steps {
    display: grid;
    gap: 8px;
    padding: 10px 12px;
    border: 1px solid var(--hub-rim);
    border-radius: 10px;
    background: var(--hub-recessed);
  }
  .enroll-steps h3 {
    margin: 0;
    font-size: 12px;
    font-weight: 650;
  }
  .enroll-step {
    display: grid;
    gap: 3px;
    padding-block-end: 8px;
    border-bottom: 1px solid var(--hub-hairline);
  }
  .enroll-step:last-child {
    padding-block-end: 0;
    border-bottom: 0;
  }
  .enroll-step-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .enroll-step-label {
    font-size: 12px;
    font-weight: 600;
  }
  .enroll-step-message,
  .enroll-step-hint {
    margin: 0;
    font-size: 11.5px;
    line-height: 1.4;
    overflow-wrap: anywhere;
  }
  .enroll-step-message {
    color: var(--wr-text-muted);
  }
  .enroll-step-hint {
    color: var(--wr-danger);
  }
  .enroll-actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
  }
  .enroll-success .enroll-actions {
    justify-content: center;
  }
</style>
