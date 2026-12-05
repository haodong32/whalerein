<script lang="ts">
  import { onMount, type Snippet } from 'svelte';
  let { children }: { children: Snippet } = $props();
  const gradientId = $props.id();
  let element: HTMLDivElement;
  let w = $state(280),
    h = $state(40),
    side = $state('bottom');
  const path = $derived.by(() => {
    const x = 8,
      y = 8,
      right = w + 8,
      bottom = h + 8,
      r = Math.min(14, h / 2),
      cx = w / 2 + 8,
      cy = h / 2 + 8,
      b = Math.min(10, w / 4, h / 4);
    return `M ${x + r} ${y} ${side === 'bottom' ? `H ${cx - b} L ${cx - 1} 1 Q ${cx} 0 ${cx + 1} 1 L ${cx + b} ${y}` : ''} H ${right - r} Q ${right} ${y} ${right} ${y + r} ${side === 'left' ? `V ${cy - b} L ${right + 7} ${cy - 1} Q ${right + 8} ${cy} ${right + 7} ${cy + 1} L ${right} ${cy + b}` : ''} V ${bottom - r} Q ${right} ${bottom} ${right - r} ${bottom} ${side === 'top' ? `H ${cx + b} L ${cx + 1} ${bottom + 7} Q ${cx} ${bottom + 8} ${cx - 1} ${bottom + 7} L ${cx - b} ${bottom}` : ''} H ${x + r} Q ${x} ${bottom} ${x} ${bottom - r} ${side === 'right' ? `V ${cy + b} L 1 ${cy + 1} Q 0 ${cy} 1 ${cy - 1} L ${x} ${cy - b}` : ''} V ${y + r} Q ${x} ${y} ${x + r} ${y} Z`;
  });
  onMount(() => {
    const sync = () => {
      w = element.offsetWidth;
      h = element.offsetHeight;
      side = element.parentElement?.dataset.side || 'bottom';
    };
    const resize = new ResizeObserver(sync);
    resize.observe(element);
    const mutation = new MutationObserver(sync);
    if (element.parentElement)
      mutation.observe(element.parentElement, { attributes: true, attributeFilter: ['data-side'] });
    sync();
    return () => {
      resize.disconnect();
      mutation.disconnect();
    };
  });
</script>

<div bind:this={element} class="wr-bubble-body">
  <div class="wr-bubble-blur" style:clip-path={`path('${path}')`}></div>
  <svg
    class="wr-bubble-outline"
    width={w + 16}
    height={h + 16}
    viewBox={`0 0 ${w + 16} ${h + 16}`}
    aria-hidden="true"
  >
    <defs>
      <linearGradient id={gradientId} x1="0" y1="0" x2="1" y2="1">
        <stop stop-color="var(--wr-panel-rim-start)" />
        <stop offset=".55" stop-color="var(--wr-panel-rim-middle)" />
        <stop offset="1" stop-color="var(--wr-panel-rim-end)" />
      </linearGradient>
    </defs><path
      d={path}
      fill="var(--wr-panel-fill)"
      stroke={`url(#${gradientId})`}
      stroke-width="1"
    />
  </svg>
  <div class="wr-bubble-content">{@render children()}</div>
</div>
