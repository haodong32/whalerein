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

  const ranges = ['start', 'end'] as const;
  let dateInput: HTMLDivElement | undefined = $state();

  // Bits UI 2.22 labels every range segment from the single DateRangePicker.Label
  // and renders each input wrapper as role="presentation", so startLabel and
  // endLabel cannot reach the spinbutton names. Label each wrapper as its own
  // group and point its segments at that group instead.
  $effect(() => {
    if (!dateInput) return;
    const root = dateInput;
    const relabel = () => {
      for (const group of root.querySelectorAll<HTMLElement>('[data-wr-range-group]')) {
        if (!group.id) continue;
        for (const segment of group.querySelectorAll<HTMLElement>(
          '[role="spinbutton"][data-date-field-segment]'
        )) {
          const labelledBy = `${segment.id} ${group.id}`;
          if (segment.id && segment.getAttribute('aria-labelledby') !== labelledBy) {
            segment.setAttribute('aria-labelledby', labelledBy);
          }
        }
      }
    };
    relabel();
    // Bits UI resolves its own label node after mount, so re-apply whenever it
    // rewrites the segment references or replaces the segments.
    const observer = new MutationObserver(relabel);
    observer.observe(root, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ['aria-labelledby']
    });
    return () => observer.disconnect();
  });
</script>

<div class="wr-field">
  <DateRangePicker.Root
    bind:value
    {locale}
    {disabled}
    calendarLabel={label}
    aria-label={label}
    {...rest}
  >
    <DateRangePicker.Label class="wr-label">{label}</DateRangePicker.Label>
    <div class="wr-date-input" bind:this={dateInput}>
      {#each ranges as type (type)}{#if type === 'end'}<span aria-hidden="true">
            →
          </span>{/if}<DateRangePicker.Input
          {type}
          data-wr-range-group={type}
          aria-label={type === 'start' ? startLabel : endLabel}
        >
          {#snippet child({ props, segments })}<div
              {...props}
              role="group"
              aria-labelledby={undefined}
            >
              {#each segments as segment}<DateRangePicker.Segment
                  part={segment.part}
                  class="wr-date-segment"
                >
                  {segment.value}
                </DateRangePicker.Segment>{/each}
            </div>{/snippet}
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
        aria-label={label}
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
