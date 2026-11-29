<script lang="ts">
  import type { Snippet } from 'svelte';
  import type { HTMLAttributes } from 'svelte/elements';
  let {
    title,
    description,
    children,
    material = 'glass',
    class: className = '',
    ...rest
  }: HTMLAttributes<HTMLElement> & {
    title?: string;
    description?: string;
    children?: Snippet;
    material?: 'glass' | 'solid' | 'quiet';
  } = $props();
</script>

<section class={`wr-card wr-card--${material} ${className}`} {...rest}>
  {#if title || description}<header class="wr-card-heading">
      {#if title}<h2>{title}</h2>{/if}{#if description}<p>{description}</p>{/if}
    </header>{/if}
  {@render children?.()}
</section>
