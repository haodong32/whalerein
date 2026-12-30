<script lang="ts">
  import { Progress } from 'bits-ui';
  let { value = null, max = 100, class: className = '', ...rest }: Progress.RootProps = $props();
</script>

<Progress.Root {value} {max} class={`wr-progress ${className}`} {...rest}>
  <div
    class="wr-progress-fill"
    class:wr-progress-indeterminate={value === null}
    style:width={value === null ? '35%' : `${Math.min(100, Math.max(0, (value / max) * 100))}%`}
  ></div>
</Progress.Root>
