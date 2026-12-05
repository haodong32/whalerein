<script lang="ts">
  import { Checkbox } from 'bits-ui';
  import { Check, Minus } from '@lucide/svelte';
  let {
    checked = $bindable(false),
    indeterminate = $bindable(false),
    class: className = '',
    ...rest
  }: Checkbox.RootProps = $props();
</script>

<Checkbox.Root bind:checked bind:indeterminate class={`wr-checkbox ${className}`} {...rest}>
  {#if indeterminate}<Minus size={16} />{:else if checked}<Check size={16} />{/if}
</Checkbox.Root>
