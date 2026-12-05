<script lang="ts">
  import { TimeField } from 'bits-ui';
  import { Clock3 } from '@lucide/svelte';
  let {
    value = $bindable(),
    label,
    locale = 'en',
    disabled = false,
    ...rest
  }: Omit<TimeField.RootProps, 'children'> & { label: string } = $props();
</script>

<div class="wr-field">
  <TimeField.Root bind:value {locale} {disabled} {...rest}>
    <TimeField.Label class="wr-label">{label}</TimeField.Label><TimeField.Input
      class="wr-date-input"
    >
      {#snippet children({ segments })}{#each segments as segment}<TimeField.Segment
            part={segment.part}
            class="wr-date-segment"
          >
            {segment.value}
          </TimeField.Segment>{/each}
        <span class="wr-input-adornment wr-time-adornment" aria-hidden="true">
          <Clock3 size={16} />
        </span>
      {/snippet}
    </TimeField.Input>
  </TimeField.Root>
</div>
