<script lang="ts">
  import { CalendarDate, Time } from '@internationalized/date';
  import { AtSign, Hash, Info, LoaderCircle, Search, Pencil, Trash2 } from '@lucide/svelte';
  import {
    AlertDialog,
    Badge,
    Button,
    Calendar,
    Card,
    Checkbox,
    Combobox,
    DatePicker,
    DateRangePicker,
    Dialog,
    DropdownMenu,
    Field,
    FileUpload,
    Input,
    MenuItem,
    Notice,
    PinInput,
    Popover,
    Progress,
    RadioGroup,
    RangeCalendar,
    Select,
    Slider,
    Switch,
    Textarea,
    TimeField,
    Toaster,
    Tooltip,
    toast
  } from '../src';

  const params = new URLSearchParams(location.search);
  const component = params.get('library-review');
  const theme = params.get('theme') === 'dark' ? 'dark' : 'light';
  document.documentElement.dataset.theme = theme;

  const options = [
    { value: 'personal', label: 'Personal workspace' },
    { value: 'team', label: 'Design team' },
    { value: 'archived', label: 'Archived workspace', disabled: true }
  ];
  const navigation = { previousLabel: 'Previous month', nextLabel: 'Next month' };
  const day = new CalendarDate(2026, 5, 22);
  const range = { start: new CalendarDate(2026, 5, 18), end: day };
  let dialogOpen = $state(false);
  let dialogBusy = $state(false);
  let busy = $state(false);
  let submitted = $state(0);
  let secondaryClicks = $state(0);
  let noticeDismissed = $state(false);
  let uploadFiles = $state<FileList>();

  function openDialog() {
    dialogBusy = false;
    dialogOpen = true;
  }

  function openBusyDialog() {
    dialogBusy = true;
    dialogOpen = true;
  }

  function finishSaving() {
    dialogBusy = false;
    dialogOpen = false;
  }
</script>

<main data-testid="library-review" class:tooltip-scene={component === 'Tooltip'}>
  {#if component === 'Card'}
    <Card title="Workspace overview" description="Sessions and devices for your workspace.">
      <Button variant="secondary">View details</Button>
    </Card>
    <div class="columns">
      <Card material="solid" title="Solid">Stable reading surface.</Card>
      <Card material="quiet" title="Quiet">Secondary grouping.</Card>
    </div>
  {:else if component === 'Badge'}
    <div class="row">
      <Badge tone="neutral">Offline</Badge>
      <Badge tone="info">Connected</Badge>
      <Badge tone="success">Online</Badge>
      <Badge tone="warning">Pending</Badge>
      <Badge tone="danger">Not confirmed</Badge>
    </div>
  {:else if component === 'Input'}
    <Input aria-label="Workspace name" placeholder="Enter a workspace name" />
    <Input type="search" aria-label="Search" value="onboarding">
      {#snippet leading()}<Search aria-hidden="true" />{/snippet}
    </Input>
    <Input type="email" aria-label="Email address" value="name@example.com">
      {#snippet leading()}<AtSign aria-hidden="true" />{/snippet}
    </Input>
    <Input type="password" aria-label="Password" value="password">
      {#snippet trailing()}<LoaderCircle aria-hidden="true" />{/snippet}
    </Input>
    <Input type="number" aria-label="Quantity" value={100}>
      {#snippet leading()}<Hash aria-hidden="true" />{/snippet}
    </Input>
    <Input aria-label="Filled" value="Personal workspace" />
    <Input aria-label="Invalid email" value="missing-at-sign" aria-invalid="true" />
    <Input aria-label="Disabled email" value="Unavailable" disabled />
    <Input aria-label="Read-only email" value="name@example.test" readonly />
  {:else if component === 'Field'}
    <Field id="workspace" label="Workspace name" description="Visible to workspace members.">
      {#snippet children(props)}<Input {...props} value="Personal workspace" />{/snippet}
    </Field>
    <Field id="email" label="Email address" error="Enter a valid email address.">
      {#snippet children(props)}<Input {...props} value="missing-at-sign" />{/snippet}
    </Field>
  {:else if component === 'Textarea'}
    <Textarea aria-label="Description" placeholder="Write a short description" />
    <Textarea aria-label="Invalid description" aria-invalid="true" value="More detail required." />
    <Textarea aria-label="Unavailable description" value="Unavailable" disabled />
  {:else if component === 'Checkbox'}
    <label class="choice"><Checkbox />Unchecked</label>
    <label class="choice"><Checkbox checked />Checked</label>
    <label class="choice"><Checkbox indeterminate />Partially selected</label>
    <label class="choice"><Checkbox checked disabled />Disabled</label>
  {:else if component === 'Switch'}
    <label class="choice"><Switch />Notifications off</label>
    <label class="choice"><Switch checked />Notifications on</label>
    <label class="choice"><Switch checked disabled />Unavailable</label>
  {:else if component === 'RadioGroup'}
    <RadioGroup label="Workspace" {options} value="personal" />
  {:else if component === 'Select'}
    <Select label="Workspace" {options} value="personal" />
    <Select label="Unavailable workspace" {options} placeholder="Unavailable" disabled />
  {:else if component === 'Combobox'}
    <Combobox
      label="Find workspace"
      placeholder="Search workspaces"
      emptyLabel="No matching workspace"
      {options}
    />
    <Combobox
      label="Unavailable workspace"
      placeholder="Unavailable"
      emptyLabel="No matching workspace"
      {options}
      disabled
    />
    <Combobox
      label="Assigned workspace"
      placeholder="Unassigned"
      emptyLabel="No matching workspace"
      {options}
      value="team"
    />
  {:else if component === 'Calendar'}
    <Calendar label="Choose date" {...navigation} value={day} />
  {:else if component === 'RangeCalendar'}
    <RangeCalendar label="Choose range" {...navigation} value={range} />
  {:else if component === 'DatePicker'}
    <DatePicker label="Start date" {...navigation} value={day} />
  {:else if component === 'DateRangePicker'}
    <DateRangePicker
      label="Date range"
      startLabel="Start date"
      endLabel="End date"
      {...navigation}
      value={range}
    />
  {:else if component === 'TimeField'}
    <TimeField label="Start time" value={new Time(9, 30)} hourCycle={24} />
    <TimeField label="Afternoon time" value={new Time(14, 5)} hourCycle={12} />
    <TimeField label="Disabled time" value={new Time(17, 0)} hourCycle={24} disabled />
  {:else if component === 'Slider'}
    {#each [0, 48, 100] as value}
      <div class="labelled">
        <span>{value}%</span><Slider label={`Capacity ${value}%`} {value} />
      </div>
    {/each}
    <div class="labelled">
      <span>Disabled</span><Slider label="Unavailable capacity" value={58} disabled />
    </div>
    <div class="labelled">
      <span>Step 10</span><Slider label="Threshold" value={50} step={10} />
    </div>
  {:else if component === 'Progress'}
    {#each [0, 65, 100] as value}
      <div class="labelled">
        <span>{value}%</span><Progress aria-label={`Progress ${value}%`} {value} />
      </div>
    {/each}
    <div class="labelled">
      <span>Checking status</span><Progress aria-label="Checking status" />
    </div>
  {:else if component === 'PinInput'}
    <div class="labelled"><span>Empty</span><PinInput label="Verification code" /></div>
    <div class="labelled">
      <span>Partially entered</span><PinInput label="Partial code" value="24" />
    </div>
    <div class="labelled">
      <span>Disabled</span><PinInput label="Unavailable code" value="248130" disabled />
    </div>
  {:else if component === 'FileUpload'}
    <FileUpload
      label="Choose files"
      hint="PDF, PNG or JPG"
      accept=".pdf,.png,.jpg"
      removeLabel="Clear files"
      multiple
    />
    <FileUpload
      label="Upload unavailable"
      hint="Your role cannot upload files."
      removeLabel="Clear files"
      disabled
    />
  {:else if component === 'Dialog'}
    <div class="row">
      <Button onclick={openDialog}>Open dialog</Button>
      <Button variant="secondary" onclick={openBusyDialog}>Start busy save</Button>
    </div>
    <Dialog
      bind:open={dialogOpen}
      busy={dialogBusy}
      title="Edit workspace"
      description="Change the name shown to workspace members."
      closeLabel="Close dialog"
    >
      <Field id="name" label="Workspace name">
        {#snippet children(props)}<Input
            {...props}
            value="Personal workspace"
            disabled={dialogBusy}
          />{/snippet}
      </Field>
      {#if dialogBusy}
        <Notice loading title="Saving changes" live>Waiting for the workspace update.</Notice>
      {/if}
      {#snippet actions()}
        {#if dialogBusy}
          <Button onclick={finishSaving}>Finish saving</Button>
        {:else}
          <Button variant="ghost" onclick={() => (dialogOpen = false)}>Cancel</Button>
          <Button onclick={() => (dialogOpen = false)}>Save changes</Button>
        {/if}
      {/snippet}
    </Dialog>
  {:else if component === 'AlertDialog'}
    <Button variant="danger" onclick={() => (dialogOpen = true)}>Open alert dialog</Button>
    <AlertDialog
      bind:open={dialogOpen}
      {busy}
      title="Remove this Device?"
      description="The device will lose access to this workspace."
      cancelLabel="Cancel"
      confirmLabel="Remove Device"
      loadingLabel="Removing…"
      onConfirm={() => {
        busy = true;
      }}
    />
  {:else if component === 'DropdownMenu' || component === 'MenuItem'}
    <DropdownMenu label="Workspace actions">
      <MenuItem><span class="row"><Pencil size={16} />Rename</span></MenuItem>
      <MenuItem>Duplicate</MenuItem>
      <MenuItem disabled>Archive</MenuItem>
      <MenuItem tone="danger"><span class="row"><Trash2 size={16} />Remove</span></MenuItem>
    </DropdownMenu>
  {:else if component === 'Tooltip'}
    <Tooltip text="Only confirmed enforcement revokes access.">
      <Info size={16} aria-hidden="true" /><span class="visually-hidden">About removal</span>
    </Tooltip>
  {:else if component === 'Popover'}
    <Popover label="Workspace details">
      <strong>Personal workspace</strong>
      <p>Hosts used: 1 of 3</p>
      <Button variant="secondary" size="sm">View details</Button>
    </Popover>
  {:else if component === 'Notice'}
    <Notice title="Workspace details">Changes apply to this workspace.</Notice>
    <Notice tone="success" title="Changes saved">Your preferences are up to date.</Notice>
    <Notice tone="warning" title="Enrollment paused">Existing Hosts can still reconnect.</Notice>
    <Notice tone="danger" title="Removal not confirmed">
      Access is retained until enforcement is confirmed.
    </Notice>
    <Notice loading title="Checking status">Waiting for the regional service.</Notice>
  {:else if component === 'Toaster'}
    <div class="row">
      <Button
        variant="secondary"
        onclick={() =>
          toast.success('Changes saved', {
            description: 'Your preferences are up to date.',
            duration: Infinity,
            closeButton: true,
            action: { label: 'View details', onClick: () => {} }
          })}
      >
        Success toast
      </Button>
      <Button
        variant="secondary"
        onclick={() =>
          toast.error('Changes could not be saved', {
            description: 'Your values are preserved. Please try again.',
            duration: Infinity,
            closeButton: true
          })}
      >
        Error toast
      </Button>
      <Button
        variant="secondary"
        onclick={() =>
          toast.loading('Removing Device…', {
            description: 'Waiting for enforcement confirmation.',
            duration: Infinity
          })}
      >
        Loading toast
      </Button>
    </div>
    <Toaster {theme} closeButtonAriaLabel="Dismiss notification" />
  {:else if component === 'Form'}
    <form
      class="form-review"
      onsubmit={(event) => {
        event.preventDefault();
        submitted += 1;
      }}
    >
      <Notice
        title="Workspace invitation"
        dismissLabel="Dismiss notice"
        onDismiss={() => (noticeDismissed = true)}
      >
        Review the invitation before continuing.
      </Notice>
      {#if noticeDismissed}
        <p class="wr-field-help" role="status">Notice dismissal requested.</p>
      {/if}
      <FileUpload
        bind:files={uploadFiles}
        label="Choose files"
        hint="PDF, PNG or JPG"
        accept=".pdf,.png,.jpg"
        removeLabel="Clear files"
      />
      <div class="row">
        <Button variant="secondary" onclick={() => (secondaryClicks += 1)}>Secondary action</Button>
        <Button type="submit">Submit form</Button>
        <output data-testid="secondary-clicks">{secondaryClicks}</output>
        <output data-testid="form-submissions">{submitted}</output>
      </div>
    </form>
  {/if}
</main>

<style>
  :global(*) {
    box-sizing: border-box;
  }
  :global(body) {
    margin: 0;
    background: var(--wr-canvas);
    color: var(--wr-text);
    font: 14px/1.5 var(--wr-font);
  }
  main {
    display: grid;
    justify-items: start;
    gap: 14px;
    padding: 24px;
    width: 100%;
  }
  main > :global(.wr-input-shell),
  main > :global(.wr-field),
  main > :global(.wr-textarea),
  main > :global(.wr-notice),
  main > :global(.wr-upload),
  main > :global(.wr-card) {
    width: 100%;
  }
  main > :global(.wr-select-trigger) {
    width: min(100%, 320px);
  }
  .columns {
    display: grid;
    grid-template-columns: 1fr 1fr;
    width: 100%;
    gap: 12px;
  }
  .row,
  .choice {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .labelled {
    display: grid;
    width: min(100%, 336px);
    gap: 4px;
  }
  .form-review {
    display: grid;
    gap: 14px;
    width: 100%;
  }
  .tooltip-scene {
    padding-block-start: 76px;
  }
  .visually-hidden {
    position: absolute;
    inline-size: 1px;
    block-size: 1px;
    overflow: hidden;
    clip-path: inset(50%);
  }
</style>
