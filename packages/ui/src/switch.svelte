<script lang="ts">
  import { Switch } from 'bits-ui';
  let { checked = $bindable(false), class: className = '', ...rest }: Switch.RootProps = $props();
</script>

<Switch.Root bind:checked class={`wr-switch ${className}`} {...rest}>
  <Switch.Thumb class="wr-switch-thumb" />
</Switch.Root>
