<script lang="ts">
  import { CircleCheck, Info, TriangleAlert, CircleAlert, LoaderCircle, X } from '@lucide/svelte';
  import type { Snippet } from 'svelte';
  let {
    title,
    children,
    tone = 'info',
    loading = false,
    onDismiss,
    dismissLabel,
    actions,
    live = false
  }: {
    title?: string;
    children?: Snippet;
    tone?: 'info' | 'success' | 'warning' | 'danger';
    loading?: boolean;
    onDismiss?: () => void;
    dismissLabel?: string;
    actions?: Snippet;
    live?: boolean;
  } = $props();
  const Icon = $derived(
    loading
      ? LoaderCircle
      : { info: Info, success: CircleCheck, warning: TriangleAlert, danger: CircleAlert }[tone]
  );
</script>

<div
  class={`wr-notice wr-tone--${tone}`}
  role={live ? (tone === 'danger' ? 'alert' : 'status') : undefined}
  aria-busy={loading}
>
  <div class="wr-notice-row">
    <Icon size={16} class={loading ? 'wr-spin' : ''} />
    <div class="wr-notice-content">
      {#if title}<p class="wr-notice-title">{title}</p>{/if}
      {#if children}<div>{@render children()}</div>{/if}
    </div>
    {#if onDismiss && dismissLabel}<button
        class="wr-icon-button"
        type="button"
        aria-label={dismissLabel}
        onclick={onDismiss}
      >
        <X size={16} />
      </button>{/if}
  </div>
  {#if actions}<div class="wr-notice-actions">{@render actions()}</div>{/if}
</div>
