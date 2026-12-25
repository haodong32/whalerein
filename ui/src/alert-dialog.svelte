<script lang="ts">
  import { AlertDialog } from 'bits-ui';
  import { TriangleAlert } from '@lucide/svelte';
  import Button from './button.svelte';
  let {
    open = $bindable(false),
    title,
    description,
    confirmLabel,
    loadingLabel,
    cancelLabel,
    busy = false,
    error,
    onConfirm,
    onOpenChange
  }: {
    open?: boolean;
    title: string;
    description: string;
    confirmLabel: string;
    loadingLabel?: string;
    cancelLabel: string;
    busy?: boolean;
    error?: string;
    onConfirm: () => void | Promise<void>;
    onOpenChange?: (open: boolean) => void;
  } = $props();
  let cancelButton: HTMLButtonElement | null = $state(null);
  $effect(() => {
    if (busy) cancelButton?.focus();
  });
</script>

<AlertDialog.Root bind:open {onOpenChange}>
  <AlertDialog.Portal>
    <AlertDialog.Overlay class="wr-overlay" />
    <AlertDialog.Content
      class="wr-floating wr-dialog wr-alert-dialog"
      aria-busy={busy || undefined}
      onOpenAutoFocus={(event) => {
        event.preventDefault();
        cancelButton?.focus();
      }}
      onEscapeKeydown={(e) => {
        if (busy) e.preventDefault();
      }}
    >
      <div class="wr-decision-message">
        <span class="wr-decision-icon"><TriangleAlert size={16} /></span>
        <div>
          <AlertDialog.Title class="wr-dialog-title">
            {title}
          </AlertDialog.Title><AlertDialog.Description class="wr-dialog-description">
            {description}
          </AlertDialog.Description>
        </div>
      </div>
      {#if error}<p class="wr-field-help error" role="alert">{error}</p>{/if}
      <div class="wr-dialog-actions">
        <AlertDialog.Cancel
          bind:ref={cancelButton}
          class="wr-button wr-button--secondary"
          type="button"
          aria-disabled={busy}
          onclick={(event) => {
            if (busy) event.preventDefault();
          }}
          onkeydown={(event) => {
            if (busy && (event.key === 'Enter' || event.key === ' ')) event.preventDefault();
          }}
        >
          {cancelLabel}
        </AlertDialog.Cancel><Button
          variant="danger"
          loading={busy}
          loadingLabel={loadingLabel ?? confirmLabel}
          onclick={onConfirm}
        >
          {confirmLabel}
        </Button>
      </div>
    </AlertDialog.Content>
  </AlertDialog.Portal>
</AlertDialog.Root>
