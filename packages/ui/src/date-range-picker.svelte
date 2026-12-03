<script lang="ts">
  import { DateRangePicker, Portal } from 'bits-ui';
  import { CalendarDays, ChevronLeft, ChevronRight } from '@lucide/svelte';
  let {
    value = $bindable(),
    label,
    previousLabel,
    startLabel,
    endLabel,
    nextLabel,
    locale = 'en',
    disabled = false,
    ...rest
  }: Omit<DateRangePicker.RootProps, 'children'> & {
    label: string;
    previousLabel: string;
    startLabel: string;
    endLabel: string;
    nextLabel: string;
  } = $props();
</script>

<div class="wr-field">
  <DateRangePicker.Root bind:value {locale} {disabled} {...rest}>
    <DateRangePicker.Label class="wr-label">{label}</DateRangePicker.Label>
    <div class="wr-date-input">
      {#each ['start', 'end'] as part}{#if part === 'end'}<span aria-hidden="true">
            →
          </span>{/if}<DateRangePicker.Input
          type={part as 'start' | 'end'}
          aria-label={part === 'start' ? startLabel : endLabel}
        >
          {#snippet children({ segments })}{#each segments as segment}<DateRangePicker.Segment
                part={segment.part}
                class="wr-date-segment"
              >
                {segment.value}
              </DateRangePicker.Segment>{/each}{/snippet}
        </DateRangePicker.Input>{/each}
      <DateRangePicker.Trigger class="wr-icon-button" aria-label={label}>
        <CalendarDays size={16} />
      </DateRangePicker.Trigger>
    </div>
    <Portal>
      <DateRangePicker.Content
        class="wr-floating wr-date-popover"
        sideOffset={6}
        collisionPadding={12}
      >
        <DateRangePicker.Calendar class="wr-calendar wr-range-calendar">
          {#snippet children({ months, weekdays })}<DateRangePicker.Header
              class="wr-calendar-header"
            >
              <DateRangePicker.PrevButton>
                {#snippet child({ props })}<button
                    {...props}
                    aria-label={previousLabel}
                    class="wr-icon-button"
                  >
                    <ChevronLeft size={16} />
                  </button>{/snippet}
              </DateRangePicker.PrevButton><DateRangePicker.Heading /><DateRangePicker.NextButton>
                {#snippet child({ props })}<button
                    {...props}
                    aria-label={nextLabel}
                    class="wr-icon-button"
                  >
                    <ChevronRight size={16} />
                  </button>{/snippet}
              </DateRangePicker.NextButton>
            </DateRangePicker.Header>{#each months as month}<DateRangePicker.Grid
                class="wr-calendar-grid"
              >
                <DateRangePicker.GridHead>
                  <DateRangePicker.GridRow>
                    {#each weekdays as day}<DateRangePicker.HeadCell>
                        {day}
                      </DateRangePicker.HeadCell>{/each}
                  </DateRangePicker.GridRow>
                </DateRangePicker.GridHead><DateRangePicker.GridBody>
                  {#each month.weeks as week}<DateRangePicker.GridRow>
                      {#each week as date}<DateRangePicker.Cell {date} month={month.value}>
                          <DateRangePicker.Day class="wr-calendar-day" />
                        </DateRangePicker.Cell>{/each}
                    </DateRangePicker.GridRow>{/each}
                </DateRangePicker.GridBody>
              </DateRangePicker.Grid>{/each}{/snippet}
        </DateRangePicker.Calendar>
      </DateRangePicker.Content>
    </Portal>
  </DateRangePicker.Root>
</div>
