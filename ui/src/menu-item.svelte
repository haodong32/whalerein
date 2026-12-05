<script lang="ts">
  import { DropdownMenu } from 'bits-ui';
  import type { Snippet } from 'svelte';
  let {
    class: className = '',
    tone = 'default',
    href,
    children,
    ...rest
  }: DropdownMenu.ItemProps & {
    tone?: 'default' | 'danger';
    href?: string;
    children?: Snippet;
  } = $props();
  const classes = $derived(
    `wr-menu-item ${tone === 'danger' ? 'wr-menu-item--danger' : ''} ${className}`
  );
</script>

{#snippet link({ props }: { props: Record<string, unknown> })}
  <a {...props} {href}>{@render children?.()}</a>
{/snippet}

{#if href}
  <DropdownMenu.Item class={classes} {...rest} child={link} />
{:else}
  <DropdownMenu.Item class={classes} {...rest}>{@render children?.()}</DropdownMenu.Item>
{/if}
