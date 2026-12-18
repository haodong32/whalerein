<script lang="ts">
  import { Calendar } from 'bits-ui';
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
  }: Omit<Extract<Calendar.RootProps, { type: 'single' }>, 'type' | 'children'> & {
    label: string;
    previousLabel: string;
    nextLabel: string;
  } = $props();
</script>

<Calendar.Root
  type="single"
  bind:value
  {locale}
  {disabled}
  {minValue}
  {maxValue}
  {isDateDisabled}
  calendarLabel={label}
  {...rest}
  weekdayFormat="short"
  class="wr-floating wr-calendar wr-calendar-panel"
>
  {#snippet children({ months, weekdays })}
    <Calendar.Header class="wr-calendar-header">
      <Calendar.PrevButton>
        {#snippet child({ props })}<button
            {...props}
            aria-label={previousLabel}
            class="wr-icon-button"
          >
            <ChevronLeft size={16} />
          </button>{/snippet}
      </Calendar.PrevButton><Calendar.Heading /><Calendar.NextButton>
        {#snippet child({ props })}<button {...props} aria-label={nextLabel} class="wr-icon-button">
            <ChevronRight size={16} />
          </button>{/snippet}
      </Calendar.NextButton>
    </Calendar.Header>
    {#each months as month}<Calendar.Grid class="wr-calendar-grid">
        <Calendar.GridHead>
          <Calendar.GridRow>
            {#each weekdays as day}<Calendar.HeadCell>{day}</Calendar.HeadCell>{/each}
          </Calendar.GridRow>
        </Calendar.GridHead><Calendar.GridBody>
          {#each month.weeks as week}<Calendar.GridRow>
              {#each week as date}<Calendar.Cell {date} month={month.value}>
                  <Calendar.Day class="wr-calendar-day" />
                </Calendar.Cell>{/each}
            </Calendar.GridRow>{/each}
        </Calendar.GridBody>
      </Calendar.Grid>{/each}
  {/snippet}
</Calendar.Root>
