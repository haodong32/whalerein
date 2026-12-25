<script lang="ts">
  import { LoaderCircle } from '@lucide/svelte';
  import { Button } from 'bits-ui';
  let {
    variant = 'primary',
    size = 'default',
    loading = false,
    loadingLabel,
    disabled,
    type,
    'aria-busy': busy,
    children,
    class: className = '',
    ref = $bindable(null),
    ...rest
  }: Button.RootProps & {
    variant?: 'primary' | 'secondary' | 'outline' | 'ghost' | 'danger' | 'danger-ghost';
    size?: 'default' | 'sm' | 'lg' | 'icon';
    loading?: boolean;
    loadingLabel?: string;
  } = $props();

  const attributes = $derived.by((): Button.RootProps => {
    const base = loading ? { ...rest, onclick: undefined } : rest;
    // Bits UI leaves the native button type unset, which makes it a submit
    // control inside forms; default to "button" unless the consumer chooses.
    if (base.href !== undefined) return base as Button.RootProps;
    return { ...base, type: type ?? 'button' } as Button.RootProps;
  });
</script>

<Button.Root
  bind:ref
  class={`wr-button wr-button--${variant} wr-button--${size} ${className}`}
  {...attributes}
  disabled={disabled || loading}
  aria-busy={loading || busy}
  data-loading={loading ? '' : undefined}
>
  {#if loadingLabel !== undefined && size !== 'icon'}
    <span class="wr-button-content">
      <span class="wr-button-label" aria-hidden={loading || undefined}>
        {@render children?.()}
      </span>
      <span class="wr-button-progress" aria-hidden={!loading || undefined}>
        {#if loading}<LoaderCircle class="wr-spin" aria-hidden="true" />{/if}
        <span>{loadingLabel}</span>
      </span>
    </span>
  {:else}
    {#if loading}<LoaderCircle class="wr-spin" aria-hidden="true" />{/if}
    {#if loading && size === 'icon'}
      <span class="loading-name">{@render children?.()}</span>
    {:else}
      {@render children?.()}
    {/if}
  {/if}
</Button.Root>

<style>
  .loading-name {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
</style>
