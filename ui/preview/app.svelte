<script lang="ts">
  import {
    Button,
    Card,
    Badge,
    Input,
    Field,
    Select,
    Checkbox,
    Switch,
    RadioGroup,
    Textarea,
    Notice,
    AlertDialog,
    Dialog,
    DropdownMenu,
    MenuItem,
    Popover,
    Tooltip,
    Progress,
    Slider,
    PinInput,
    FileUpload,
    Calendar,
    DatePicker,
    DateRangePicker,
    TimeField,
    RangeCalendar,
    Combobox,
    Toaster,
    toast
  } from '../src';
  import { Search, ArrowRight, Info, Moon, Sun } from '@lucide/svelte';
  let dark = $state(false),
    alertOpen = $state(false),
    dialogOpen = $state(false),
    selected = $state('first'),
    checked = $state(true),
    enabled = $state(true),
    text = $state(''),
    slider = $state(42),
    pin = $state(''),
    decision = $state('');
  $effect(() => {
    document.documentElement.dataset.theme = dark ? 'dark' : 'light';
  });
</script>

<svelte:head><title>WhaleRein UI · Soft Glass</title></svelte:head>
<main>
  <header>
    <div>
      <p class="eyebrow">WHALEREIN / UI</p>
      <h1>Soft Glass</h1>
      <p>Neutral surfaces. Clear actions. Quiet depth.</p>
    </div>
    <Button variant="secondary" onclick={() => (dark = !dark)} aria-label="Toggle appearance">
      {#if dark}<Sun size={16} />{:else}<Moon size={16} />{/if}Appearance
    </Button>
  </header>
  <div class="grid">
    <Card title="Actions" description="34 px height · 6 px radius · Lucide 16 px">
      <div class="row">
        <Button
          onclick={() =>
            toast.success('Changes saved', { description: 'Your preferences are up to date.' })}
        >
          Continue<ArrowRight size={16} />
        </Button><Button variant="secondary">Secondary</Button><Button variant="ghost">
          Quiet
        </Button><Button disabled>Unavailable</Button><Button variant="danger">Remove</Button>
        <Button
          variant="secondary"
          onclick={() =>
            toast.warning('Enrollment paused', {
              description: 'Existing Hosts can still reconnect.',
              duration: 8000,
              closeButton: true,
              action: {
                label: 'View details',
                onClick: () => {
                  decision = 'Details opened';
                }
              }
            })}
        >
          Action toast
        </Button>
      </div>
      <div class="row spaced">
        <Badge tone="success">Online</Badge><Badge tone="warning">Pending</Badge><Badge
          tone="danger"
        >
          Not confirmed
        </Badge><Badge tone="info">Connected</Badge>
      </div>
    </Card>
    <Card title="Text inputs" description="Filled surfaces with visible boundaries.">
      <div class="stack">
        <Field id="name" label="Workspace name" description="Used to identify this workspace.">
          {#snippet children(props)}<Input
              {...props}
              bind:value={text}
              placeholder="Personal workspace"
            >
              {#snippet trailing()}<span>Optional</span>{/snippet}
            </Input>{/snippet}
        </Field>
        <Field id="search" label="Find a Host">
          {#snippet children(props)}<Input {...props} placeholder="Search Hosts">
              {#snippet leading()}<Search size={16} />{/snippet}
            </Input>{/snippet}
        </Field>
        <Field id="invalid" label="Email address" error="Enter a valid email address.">
          {#snippet children(props)}<Input {...props} value="invalid" />{/snippet}
        </Field>
        <Textarea aria-label="Description" placeholder="A short description" />
      </div>
    </Card>
    <Card title="Selection" description="Keyboard navigation is provided by Bits UI.">
      <div class="stack">
        <Select
          label="Workspace"
          bind:value={selected}
          options={[
            { value: 'first', label: 'Personal workspace' },
            { value: 'second', label: 'Another workspace' },
            { value: 'disabled', label: 'Unavailable workspace', disabled: true }
          ]}
        />
        <label class="choice">
          <Checkbox bind:checked aria-label="Remember this Device" />Remember this Device
        </label>
        <label class="choice">
          <Switch bind:checked={enabled} aria-label="Notifications" />Notifications
        </label>
        <RadioGroup
          label="Environment"
          value="production"
          options={[
            { value: 'production', label: 'Production' },
            { value: 'staging', label: 'Staging' }
          ]}
        />
      </div>
    </Card>
    <Card title="Feedback" description="Semantic colour stays inside small status surfaces.">
      <div class="stack">
        <Notice tone="success" title="Changes saved">Your workspace is up to date.</Notice><Notice
          tone="warning"
          title="Enrollment paused"
        >
          Existing Hosts can still reconnect.
        </Notice><Notice tone="danger" title="Removal not confirmed">
          Access is retained until enforcement is confirmed.
        </Notice><Notice loading title="Checking status">Waiting for the regional service.</Notice>
      </div>
    </Card>
    <Card title="Floating layers" description="24 px blur · 14 px radius · content-driven height">
      <div class="row">
        <Button onclick={() => (dialogOpen = true)}>Open dialog</Button><Button
          variant="danger"
          onclick={() => (alertOpen = true)}
        >
          Remove Host
        </Button><DropdownMenu label="Actions">
          <MenuItem onSelect={() => (decision = 'Rename selected')}>Rename</MenuItem><MenuItem
            disabled
          >
            Unavailable
          </MenuItem><MenuItem onSelect={() => (alertOpen = true)}>Remove</MenuItem>
        </DropdownMenu><Popover label="Workspace details">
          <p>Personal workspace</p>
          <p class="muted">Hosts used: 1 of 3</p>
        </Popover><Tooltip text="Only confirmed enforcement revokes access.">
          <Info size={16} /><span class="sr-only">About removal</span>
        </Tooltip>
      </div>
      <p role="status">{decision}</p>
    </Card>
    <Card title="Values and verification">
      <div class="stack">
        <Progress value={42} aria-label="Enrollment progress" /><Slider
          bind:value={slider}
          label="Capacity"
        />
        <p class="muted">Capacity: {slider}%</p>
        <PinInput bind:value={pin} label="Verification code" /><FileUpload
          label="Choose files"
          hint="Select one or more files"
          removeLabel="Clear files"
          multiple
        />
      </div>
    </Card>
    <Card title="Date and time">
      <div class="stack">
        <DatePicker
          label="Start date"
          previousLabel="Previous month"
          nextLabel="Next month"
        /><DateRangePicker
          label="Date range"
          startLabel="Start of range"
          endLabel="End of range"
          previousLabel="Previous month"
          nextLabel="Next month"
        /><TimeField label="Start time" /><Combobox
          label="Find workspace"
          emptyLabel="No matching workspace"
          options={[
            { value: 'personal', label: 'Personal workspace' },
            { value: 'team', label: 'Team workspace' }
          ]}
        />
      </div>
    </Card>
    <Card title="Date range">
      <RangeCalendar label="Choose range" previousLabel="Previous month" nextLabel="Next month" />
    </Card>
    <Card title="Calendar" description="Compact 7-column grid; no range underline.">
      <Calendar label="Choose date" previousLabel="Previous month" nextLabel="Next month" />
    </Card>
  </div>
</main>
<AlertDialog
  bind:open={alertOpen}
  title="Remove this Host?"
  description="Access is revoked only after the service confirms enforcement."
  confirmLabel="Remove Host"
  cancelLabel="Keep connected"
  onConfirm={() => {
    decision = 'Removal requested';
    alertOpen = false;
  }}
/>
<Dialog
  bind:open={dialogOpen}
  title="Workspace details"
  description="Manage your personal workspace."
  closeLabel="Close dialog"
>
  <Field id="dialog-name" label="Name">
    {#snippet children(props)}<Input {...props} value="Personal workspace" />{/snippet}
  </Field>{#snippet actions()}<Button onclick={() => (dialogOpen = false)}>
      Save changes
    </Button>{/snippet}
</Dialog>
<Toaster closeButtonAriaLabel="Dismiss notification" theme={dark ? 'dark' : 'light'} />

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
    max-width: 1120px;
    margin: auto;
    padding: 40px 24px;
  }
  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
    margin-bottom: 32px;
  }
  h1 {
    font-size: 36px;
    letter-spacing: -0.04em;
    margin: 0;
  }
  p {
    margin: 4px 0;
  }
  .eyebrow {
    font-size: 11px;
    letter-spacing: 0.16em;
    color: var(--wr-text-muted);
  }
  .grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 20px;
    align-items: start;
  }
  .row {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
  }
  .spaced {
    margin-top: 20px;
  }
  .stack {
    display: grid;
    gap: 16px;
  }
  .choice {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .muted,
  header > div > p:last-child {
    color: var(--wr-text-muted);
    font-size: 13px;
  }
  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip: rect(0, 0, 0, 0);
  }
  @media (max-width: 700px) {
    main {
      padding: 24px 16px;
    }
    .grid {
      grid-template-columns: 1fr;
    }
    h1 {
      font-size: 28px;
    }
  }
</style>
