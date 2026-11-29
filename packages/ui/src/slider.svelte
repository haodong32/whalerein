<script lang="ts">
  import { Slider } from 'bits-ui';
  let {
    value = $bindable(0),
    min = 0,
    max = 100,
    step = 1,
    disabled = false,
    label
  }: {
    value?: number;
    min?: number;
    max?: number;
    step?: number;
    disabled?: boolean;
    label: string;
  } = $props();
</script>

<Slider.Root
  type="single"
  bind:value
  {min}
  {max}
  {step}
  {disabled}
  class="wr-slider"
  aria-label={label}
>
  {#snippet children({ thumbs })}<Slider.Range
      class="wr-slider-range"
    />{#each thumbs as index}<Slider.Thumb
        {index}
        class="wr-slider-thumb"
        aria-label={label}
      />{/each}{/snippet}
</Slider.Root>
