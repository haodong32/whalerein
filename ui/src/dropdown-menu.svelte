<script lang="ts">
  import { DropdownMenu } from 'bits-ui';
  import { ChevronDown } from '@lucide/svelte';
  import type { Snippet } from 'svelte';
  let {
    label,
    children,
    variant = 'secondary',
    class: className = ''
  }: {
    label: string;
    children: Snippet;
    variant?: 'secondary' | 'ghost' | 'select';
    class?: string;
  } = $props();
</script>

<DropdownMenu.Root>
  <DropdownMenu.Trigger
    class={`${variant === 'select' ? 'wr-select-trigger' : `wr-button wr-button--${variant}`} ${className}`}
    title={label}
  >
    <span class="wr-menu-trigger-label">{label}</span><ChevronDown size={16} />
  </DropdownMenu.Trigger><DropdownMenu.Portal>
    <DropdownMenu.Content
      class="wr-floating wr-menu"
      sideOffset={6}
      align="end"
      collisionPadding={12}
      aria-label={label}
    >
      {@render children()}
    </DropdownMenu.Content>
  </DropdownMenu.Portal>
</DropdownMenu.Root>
