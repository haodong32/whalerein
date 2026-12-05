<script lang="ts">
  import type { HTMLAttributes } from 'svelte/elements';
  let {
    tone = 'neutral',
    class: className = '',
    children,
    ...rest
  }: HTMLAttributes<HTMLSpanElement> & {
    tone?: 'neutral' | 'info' | 'success' | 'warning' | 'danger';
  } = $props();
</script>

<span class={`wr-badge wr-tone--${tone} ${className}`} {...rest}>{@render children?.()}</span>
