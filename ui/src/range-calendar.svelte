<script lang="ts">
  import { RangeCalendar } from 'bits-ui';
  import { ChevronLeft, ChevronRight } from '@lucide/svelte';
  let {
    value = $bindable(),
    locale = 'en',
    disabled = false,
    minValue,
    maxValue,
    isDateDisabled,
    label,
    previousLabel,
    nextLabel,
    ...rest
  }: Omit<RangeCalendar.RootProps, 'children'> & {
    label: string;
    previousLabel: string;
    nextLabel: string;
  } = $props();
</script>

<RangeCalendar.Root
  bind:value
  {locale}
  {disabled}
  {minValue}
  {maxValue}
  {isDateDisabled}
  calendarLabel={label}
  {...rest}
  weekdayFormat="short"
  class="wr-floating wr-calendar wr-calendar-panel wr-range-calendar"
>
  {#snippet children({ months, weekdays })}
    <RangeCalendar.Header class="wr-calendar-header">
      <RangeCalendar.PrevButton>
        {#snippet child({ props })}<button
            {...props}
            aria-label={previousLabel}
            class="wr-icon-button"
          >
            <ChevronLeft size={16} />
          </button>{/snippet}
      </RangeCalendar.PrevButton><RangeCalendar.Heading /><RangeCalendar.NextButton>
        {#snippet child({ props })}<button {...props} aria-label={nextLabel} class="wr-icon-button">
            <ChevronRight size={16} />
          </button>{/snippet}
      </RangeCalendar.NextButton>
    </RangeCalendar.Header>
    {#each months as month}<RangeCalendar.Grid class="wr-calendar-grid">
        <RangeCalendar.GridHead>
          <RangeCalendar.GridRow>
            {#each weekdays as day}<RangeCalendar.HeadCell>{day}</RangeCalendar.HeadCell>{/each}
          </RangeCalendar.GridRow>
        </RangeCalendar.GridHead><RangeCalendar.GridBody>
          {#each month.weeks as week}<RangeCalendar.GridRow>
              {#each week as date}<RangeCalendar.Cell {date} month={month.value}>
                  <RangeCalendar.Day class="wr-calendar-day" />
                </RangeCalendar.Cell>{/each}
            </RangeCalendar.GridRow>{/each}
        </RangeCalendar.GridBody>
      </RangeCalendar.Grid>{/each}
  {/snippet}
</RangeCalendar.Root>
