<script lang="ts">
  import { PinInput } from 'bits-ui';
  let {
    value = $bindable(''),
    label,
    disabled = false,
    maxlength = 6,
    onComplete
  }: {
    value?: string;
    label: string;
    disabled?: boolean;
    maxlength?: number;
    onComplete?: (value: string) => void;
  } = $props();
</script>

<PinInput.Root bind:value {disabled} {maxlength} {onComplete} aria-label={label} class="wr-pin">
  {#snippet children({ cells })}{#each cells as cell}<PinInput.Cell
        {cell}
        class="wr-pin-cell"
        aria-hidden="true"
      >
        {#if cell.char}
          {cell.char}
        {:else if cell.hasFakeCaret}
          <span class="wr-pin-caret" aria-hidden="true"></span>
        {:else}
          <span class="wr-pin-marker" aria-hidden="true"></span>
        {/if}
      </PinInput.Cell>{/each}{/snippet}
</PinInput.Root>
