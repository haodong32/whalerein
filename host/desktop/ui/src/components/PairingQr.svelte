<script lang="ts">
  import { encode } from 'uqr';

  let { value, size = 180 }: { value: string; size?: number } = $props();

  const qr = $derived.by(() => {
    try {
      const result = encode(value || 'WhaleRein Hub', { ecc: 'M', border: 2 });
      return {
        size: result.size,
        cells: result.data.flat(),
        columns: `repeat(${result.size}, 1fr)`
      };
    } catch {
      return null;
    }
  });
</script>

<div class="qr-frame" style={`--qr-size: ${size}px`}>
  {#if qr}
    <div class="qr" role="img" aria-label="Pairing QR code" style={`--qr-columns: ${qr.columns}`}>
      {#each qr.cells as filled}
        <span class:filled></span>
      {/each}
    </div>
  {:else}
    <p class="qr-caption">QR code unavailable</p>
  {/if}
</div>
