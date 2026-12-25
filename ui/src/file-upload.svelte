<script lang="ts">
  import { Upload, File, X } from '@lucide/svelte';
  let {
    files = $bindable(),
    label,
    hint,
    removeLabel,
    accept,
    multiple = false,
    disabled = false
  }: {
    files?: FileList;
    label: string;
    hint?: string;
    removeLabel: string;
    accept?: string;
    multiple?: boolean;
    disabled?: boolean;
  } = $props();
  let input: HTMLInputElement;
</script>

<div class="wr-upload" data-disabled={disabled || undefined}>
  <label class="wr-upload-target">
    <span class="wr-upload-icon" aria-hidden="true"><Upload size={16} /></span><span>
      <span class="wr-label">{label}</span>{#if hint}<span class="wr-upload-hint">{hint}</span>{/if}
    </span><input bind:this={input} bind:files type="file" {accept} {multiple} {disabled} />
  </label>
  {#if files?.length}<ul>
      {#each Array.from(files) as file}<li>
          <span class="wr-upload-icon" aria-hidden="true"><File size={16} /></span>
          <span class="wr-upload-file-name">{file.name}</span><span class="wr-upload-hint">
            {Math.ceil(file.size / 1024)} KB
          </span>
        </li>{/each}
    </ul>
    <button
      class="wr-button wr-button--ghost"
      type="button"
      {disabled}
      onclick={() => {
        input.value = '';
        files = undefined;
        // The clear control unmounts with the file list; return focus to the
        // hidden picker so keyboard users do not fall back to the document.
        input.focus();
      }}
    >
      <X size={16} />{removeLabel}
    </button>{/if}
</div>
