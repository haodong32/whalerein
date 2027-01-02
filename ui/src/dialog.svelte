<script lang="ts">
  import { Dialog } from 'bits-ui';
  import { X } from '@lucide/svelte';
  import { untrack, type Snippet } from 'svelte';
  let {
    open = $bindable(false),
    title,
    description,
    closeLabel,
    children,
    actions,
    busy = false,
    onOpenChange,
    onEscapeKeydown,
    onInteractOutside
  }: {
    open?: boolean;
    title: string;
    description?: string;
    closeLabel: string;
    children?: Snippet;
    actions?: Snippet;
    busy?: boolean;
    onOpenChange?: (open: boolean) => void;
    onEscapeKeydown?: (event: KeyboardEvent) => void;
    onInteractOutside?: (event: PointerEvent) => void;
  } = $props();

  let content = $state<HTMLElement | null>(null);
  let head = $state<HTMLDivElement | null>(null);
  let body = $state<HTMLDivElement | null>(null);
  let actionsEl = $state<HTMLDivElement | null>(null);
  // Only switch the dialog into its pinned-header/scrollable-body layout when
  // the content cannot fit. Dialogs that fit keep the base grid and paint
  // identically; an overflowing result still never pushes title/Close off.
  let overflowing = $state(false);

  $effect(() => {
    const dialog = content;
    const headNode = head;
    const bodyNode = body;
    const actionsNode = actionsEl;
    if (!dialog || !headNode || !bodyNode) return;
    const check = () => {
      if (!dialog.isConnected || !bodyNode.isConnected) return;
      const maxHeight = Number.parseFloat(getComputedStyle(dialog).maxHeight);
      const limit = Number.isFinite(maxHeight) ? maxHeight : window.innerHeight - 32;
      // In pinned mode the dialog is already capped; measure the content the
      // body and pinned footer would need at their natural height instead of
      // the clipped box. Read `overflowing` via `untrack` so toggling it does
      // not tear down and recreate observers on every transition.
      const current = untrack(() => overflowing);
      const chrome = dialog.offsetHeight - dialog.clientHeight;
      const needed = current
        ? chrome + headNode.offsetHeight + bodyNode.scrollHeight + (actionsNode?.offsetHeight ?? 0)
        : dialog.scrollHeight;
      const next = needed > limit + 0.5;
      if (next !== current) overflowing = next;
    };
    const resizeObserver = new ResizeObserver(check);
    resizeObserver.observe(headNode);
    resizeObserver.observe(bodyNode);
    if (actionsNode) resizeObserver.observe(actionsNode);
    // In pinned mode the body stays viewport-sized while its content grows
    // (new result, expanded CA), so also re-check on DOM and window changes.
    const mutationObserver = new MutationObserver(check);
    mutationObserver.observe(bodyNode, {
      childList: true,
      subtree: true,
      characterData: true,
      attributes: true
    });
    window.addEventListener('resize', check);
    check();
    return () => {
      resizeObserver.disconnect();
      mutationObserver.disconnect();
      window.removeEventListener('resize', check);
    };
  });

  function guardCloseClick(event: MouseEvent) {
    if (busy) event.preventDefault();
  }

  // Block only activation keys; preventing Tab would trap keyboard focus on
  // the disabled close control instead of letting it reach the consumer's
  // actions.
  function guardCloseKeydown(event: KeyboardEvent) {
    if (busy && (event.key === 'Enter' || event.key === ' ')) event.preventDefault();
  }
</script>

<Dialog.Root bind:open {onOpenChange}>
  <Dialog.Portal>
    <Dialog.Overlay class="wr-overlay" /><Dialog.Content
      bind:ref={content}
      class={`wr-floating wr-dialog ${overflowing ? 'wr-dialog--scroll' : ''}`}
      aria-busy={busy || undefined}
      onEscapeKeydown={(event) => {
        onEscapeKeydown?.(event);
        if (busy) event.preventDefault();
      }}
      onInteractOutside={(event) => {
        onInteractOutside?.(event);
        if (busy) event.preventDefault();
      }}
    >
      <div class="wr-dialog-head" bind:this={head}>
        <Dialog.Title class="wr-dialog-title">
          {title}
        </Dialog.Title>{#if description}<Dialog.Description class="wr-dialog-description">
            {description}
          </Dialog.Description>{/if}
      </div>
      <Dialog.Close
        class="wr-icon-button wr-dialog-close"
        type="button"
        aria-label={closeLabel}
        aria-disabled={busy || undefined}
        onclick={guardCloseClick}
        onkeydown={guardCloseKeydown}
      >
        <X size={16} />
      </Dialog.Close>
      {#if children}<div class="wr-dialog-body" bind:this={body}>
          {@render children()}
        </div>{/if}{#if actions}<div class="wr-dialog-actions" bind:this={actionsEl}>
          {@render actions()}
        </div>{/if}
    </Dialog.Content>
  </Dialog.Portal>
</Dialog.Root>
