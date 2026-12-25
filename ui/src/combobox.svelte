<script lang="ts">
  import { Combobox } from 'bits-ui';
  import { Check, Search } from '@lucide/svelte';
  let {
    value = $bindable(''),
    options,
    label,
    placeholder = '',
    emptyLabel,
    disabled = false
  }: {
    value?: string;
    options: { value: string; label: string; disabled?: boolean }[];
    label: string;
    placeholder?: string;
    emptyLabel: string;
    disabled?: boolean;
  } = $props();
  let anchor: HTMLDivElement | undefined = $state();
  let query = $state('');
  let inputValue = $state('');
  let open = $state(false);
  const filtered = $derived(
    options.filter((o) => o.label.toLocaleLowerCase().includes(query.toLocaleLowerCase()))
  );
  const selectedLabel = $derived(options.find((o) => o.value === value)?.label ?? '');
  $effect(() => {
    if (!open) inputValue = selectedLabel;
  });
</script>

<Combobox.Root
  type="single"
  bind:open
  bind:value
  {inputValue}
  {disabled}
  onOpenChange={(nextOpen) => {
    if (!nextOpen) {
      query = '';
      inputValue = selectedLabel;
    }
  }}
>
  <div class="wr-input-shell" data-disabled={disabled || undefined} bind:this={anchor}>
    <Combobox.Input
      aria-label={label}
      {placeholder}
      oninput={(e) => {
        query = e.currentTarget.value;
        inputValue = e.currentTarget.value;
        if (!query) value = '';
        open = true;
      }}
    /><Combobox.Trigger class="wr-icon-button wr-combobox-trigger" aria-label={label}>
      <Search size={16} aria-hidden="true" />
    </Combobox.Trigger>
  </div>
  <Combobox.Portal>
    <Combobox.Content
      customAnchor={anchor}
      align="start"
      class="wr-floating wr-select-content"
      sideOffset={6}
      collisionPadding={12}
      aria-label={label}
    >
      <Combobox.Viewport class="wr-select-options">
        {#each filtered as option}<Combobox.Item
            class="wr-menu-item"
            value={option.value}
            label={option.label}
            disabled={option.disabled}
            aria-disabled={option.disabled || undefined}
          >
            {option.label}{#if option.value === value}<Check size={16} />{/if}
          </Combobox.Item>{:else}<p class="wr-field-help" style="padding: 8px">
            {emptyLabel}
          </p>{/each}
      </Combobox.Viewport>
    </Combobox.Content>
  </Combobox.Portal>
</Combobox.Root>
