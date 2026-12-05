<script lang="ts">
  import { Label } from 'bits-ui';
  import type { Snippet } from 'svelte';
  let {
    id,
    label,
    description,
    error,
    children
  }: {
    id: string;
    label: string;
    description?: string;
    error?: string;
    children: Snippet<
      [{ id: string; 'aria-describedby': string | undefined; 'aria-invalid': boolean }]
    >;
  } = $props();
</script>

<div class="wr-field">
  <Label.Root for={id} class="wr-label">{label}</Label.Root>
  {@render children({
    id,
    'aria-describedby': error || description ? `${id}-help` : undefined,
    'aria-invalid': !!error
  })}
  {#if error || description}<p
      id={`${id}-help`}
      class:error={!!error}
      class="wr-field-help"
      aria-live="polite"
    >
      {error || description}
    </p>{/if}
</div>
