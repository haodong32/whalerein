<script lang="ts">
  import type { HTMLInputAttributes } from 'svelte/elements';
  import type { Snippet } from 'svelte';
  let {
    value = $bindable(''),
    ref = $bindable(null),
    leading,
    trailing,
    class: className = '',
    ...rest
  }: HTMLInputAttributes & {
    ref?: HTMLInputElement | null;
    leading?: Snippet;
    trailing?: Snippet;
  } = $props();
</script>

<div
  class={`wr-input-shell ${className}`}
  data-disabled={rest.disabled || undefined}
  data-invalid={rest['aria-invalid'] === true || rest['aria-invalid'] === 'true' || undefined}
>
  {#if leading}<span class="wr-input-adornment">{@render leading()}</span>{/if}
  <input bind:this={ref} bind:value {...rest} />
  {#if trailing}<span class="wr-input-adornment">{@render trailing()}</span>{/if}
</div>
