<script lang="ts">
  import { Select } from 'bits-ui';
  import { Check, ChevronDown } from '@lucide/svelte';
  let {
    value = $bindable(''),
    options,
    label,
    placeholder = '',
    disabled = false,
    name,
    id,
    onValueChange
  }: {
    value?: string;
    options: { value: string; label: string; disabled?: boolean }[];
    label: string;
    placeholder?: string;
    disabled?: boolean;
    name?: string;
    id?: string;
    onValueChange?: (value: string) => void;
  } = $props();
</script>

<Select.Root type="single" bind:value {disabled} {name} {onValueChange}>
  <Select.Trigger {id} class="wr-select-trigger" aria-label={label}>
    <span class="wr-select-label">
      {options.find((o) => o.value === value)?.label || placeholder}
    </span><ChevronDown size={16} />
  </Select.Trigger>
  <Select.Portal>
    <Select.Content
      align="start"
      class="wr-floating wr-select-content"
      sideOffset={6}
      collisionPadding={12}
      aria-label={label}
    >
      <Select.Viewport class="wr-select-options">
        {#each options as option (option.value)}<Select.Item
            value={option.value}
            label={option.label}
            disabled={option.disabled}
            aria-disabled={option.disabled || undefined}
            class="wr-menu-item"
          >
            <span class="wr-select-label">{option.label}</span><span
              class="wr-select-indicator"
              aria-hidden="true"
            >
              {#if option.value === value}<Check size={16} />{/if}
            </span>
          </Select.Item>{/each}
      </Select.Viewport>
    </Select.Content>
  </Select.Portal>
</Select.Root>
