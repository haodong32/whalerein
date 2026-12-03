<script lang="ts">
  import ThemeButton from './ThemeButton.svelte';

  let {
    eyebrow,
    title,
    subtitle
  }: {
    eyebrow: string;
    title: string;
    subtitle?: string;
  } = $props();
</script>

<header class="window-header">
  <div class="brand">
    <span class="brand-mark" aria-hidden="true">WR</span>
    <div class="brand-copy">
      <p class="eyebrow">{eyebrow}</p>
      <h1 id="window-title" class="window-title" tabindex="-1">{title}</h1>
      {#if subtitle}<p class="window-subtitle">{subtitle}</p>{/if}
    </div>
  </div>
  <ThemeButton />
</header>
