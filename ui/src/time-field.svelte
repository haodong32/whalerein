<script lang="ts">
  import { TimeField } from 'bits-ui';
  import { Clock3 } from '@lucide/svelte';

  type Segment = { part: string; value: string };
  let {
    value = $bindable(),
    label,
    locale = 'en',
    disabled = false,
    ...rest
  }: Omit<TimeField.RootProps, 'children'> & { label: string } = $props();

  // Bits UI mirrors the raw 24-hour number into the hour segment even for
  // 12-hour clocks and appends the day period even for 24-hour clocks, so the
  // hour segment's aria-valuenow/aria-valuetext must follow the rendered text.
  function hourAria(segments: readonly Segment[], segment: Segment): Record<string, string> {
    if (segment.part !== 'hour' || !/^\d{1,2}$/.test(segment.value)) return {};
    const hour = Number.parseInt(segment.value, 10);
    const dayPeriod = segments.find((entry) => entry.part === 'dayPeriod')?.value;
    return {
      'aria-valuenow': String(hour),
      'aria-valuetext': dayPeriod ? `${hour} ${dayPeriod}` : String(hour)
    };
  }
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
            {#snippet child({ props })}
              <span {...props} {...hourAria(segments, segment)}>{segment.value}</span>
            {/snippet}
          </TimeField.Segment>{/each}
        <span class="wr-input-adornment wr-time-adornment" aria-hidden="true">
          <Clock3 size={16} />
        </span>
      {/snippet}
    </TimeField.Input>
  </TimeField.Root>
</div>
