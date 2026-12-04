<script lang="ts">
  import type { Snippet } from 'svelte';

  let {
    version,
    hostname,
    children
  }: {
    version?: string;
    hostname?: string | null;
    children?: Snippet;
  } = $props();
</script>

<footer class="status-bar">
  <span title={hostname ?? undefined}>
    {[version ? `v${version}` : '', hostname].filter(Boolean).join(' · ')}
  </span>
  {@render children?.()}
</footer>
