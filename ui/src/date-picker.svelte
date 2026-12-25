<script lang="ts">
  import { DatePicker } from 'bits-ui';
  import { CalendarDays, ChevronLeft, ChevronRight } from '@lucide/svelte';
  let {
    value = $bindable(),
    label,
    previousLabel,
    nextLabel,
    locale = 'en',
    disabled = false,
    ...rest
  }: Omit<DatePicker.RootProps, 'children'> & {
    label: string;
    previousLabel: string;
    nextLabel: string;
  } = $props();
</script>

<div class="wr-field">
  <DatePicker.Root bind:value {locale} {disabled} calendarLabel={label} {...rest}>
    <DatePicker.Label class="wr-label">{label}</DatePicker.Label><DatePicker.Input
      class="wr-date-input"
    >
      {#snippet children({ segments })}{#each segments as segment}<DatePicker.Segment
            part={segment.part}
            class="wr-date-segment"
          >
            {segment.value}
          </DatePicker.Segment>{/each}<DatePicker.Trigger class="wr-icon-button" aria-label={label}>
          <CalendarDays size={16} />
        </DatePicker.Trigger>{/snippet}
    </DatePicker.Input>
    <DatePicker.Portal>
      <DatePicker.Content
        class="wr-floating wr-date-popover"
        sideOffset={6}
        collisionPadding={12}
        aria-label={label}
      >
        <DatePicker.Calendar class="wr-calendar">
          {#snippet children({ months, weekdays })}<DatePicker.Header class="wr-calendar-header">
              <DatePicker.PrevButton>
                {#snippet child({ props })}<button
                    {...props}
                    aria-label={previousLabel}
                    class="wr-icon-button"
                  >
                    <ChevronLeft size={16} />
                  </button>{/snippet}
              </DatePicker.PrevButton><DatePicker.Heading /><DatePicker.NextButton>
                {#snippet child({ props })}<button
                    {...props}
                    aria-label={nextLabel}
                    class="wr-icon-button"
                  >
                    <ChevronRight size={16} />
                  </button>{/snippet}
              </DatePicker.NextButton>
            </DatePicker.Header>{#each months as month}<DatePicker.Grid class="wr-calendar-grid">
                <DatePicker.GridHead>
                  <DatePicker.GridRow>
                    {#each weekdays as day}<DatePicker.HeadCell>{day}</DatePicker.HeadCell>{/each}
                  </DatePicker.GridRow>
                </DatePicker.GridHead><DatePicker.GridBody>
                  {#each month.weeks as week}<DatePicker.GridRow>
                      {#each week as date}<DatePicker.Cell {date} month={month.value}>
                          <DatePicker.Day class="wr-calendar-day" />
                        </DatePicker.Cell>{/each}
                    </DatePicker.GridRow>{/each}
                </DatePicker.GridBody>
              </DatePicker.Grid>{/each}{/snippet}
        </DatePicker.Calendar>
      </DatePicker.Content>
    </DatePicker.Portal>
  </DatePicker.Root>
</div>
