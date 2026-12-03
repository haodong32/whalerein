<script lang="ts">
  import type { HTMLTextareaAttributes } from 'svelte/elements';
  let { value = $bindable(''), class: className = '', ...rest }: HTMLTextareaAttributes = $props();
</script>

<textarea bind:value class={`wr-textarea ${className}`} {...rest}></textarea>
