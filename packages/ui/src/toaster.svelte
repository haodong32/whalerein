<script lang="ts">
  import { Toaster, type ToasterProps } from 'svelte-sonner';
  import { CircleCheck, Info, TriangleAlert, CircleAlert, LoaderCircle, X } from '@lucide/svelte';
  let {
    theme = 'system',
    position = 'bottom-right',
    toastOptions,
    ...rest
  }: ToasterProps = $props();
</script>

<Toaster
  {theme}
  {position}
  visibleToasts={3}
  gap={8}
  {...rest}
  toastOptions={{
    ...toastOptions,
    unstyled: true,
    classes: {
      toast: 'wr-toast',
      description: 'wr-toast-description',
      actionButton: 'wr-button wr-button--secondary',
      cancelButton: 'wr-button wr-button--secondary',
      closeButton: 'wr-icon-button',
      ...toastOptions?.classes
    }
  }}
>
  {#snippet closeIcon()}<X size={16} />{/snippet}
  {#snippet successIcon()}<CircleCheck size={16} />{/snippet}
  {#snippet infoIcon()}<Info size={16} />{/snippet}
  {#snippet warningIcon()}<TriangleAlert size={16} />{/snippet}
  {#snippet errorIcon()}<CircleAlert size={16} />{/snippet}
  {#snippet loadingIcon()}<LoaderCircle size={16} class="wr-spin" />{/snippet}
</Toaster>
