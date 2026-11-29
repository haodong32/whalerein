<script lang="ts">
  import { RadioGroup } from 'bits-ui';
  let {
    value = $bindable(''),
    options,
    label,
    disabled = false,
    name
  }: {
    value?: string;
    options: { value: string; label: string; disabled?: boolean }[];
    label: string;
    disabled?: boolean;
    name?: string;
  } = $props();
</script>

<RadioGroup.Root bind:value {disabled} {name} aria-label={label} class="wr-choice-group">
  {#each options as option}<label class="wr-choice">
      <RadioGroup.Item value={option.value} disabled={option.disabled} class="wr-radio">
        <span></span>
      </RadioGroup.Item>{option.label}
    </label>{/each}
</RadioGroup.Root>
