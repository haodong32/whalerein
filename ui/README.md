# @whalerein/ui

WhaleRein Soft Glass components for Svelte 5. Bits UI owns interactive semantics,
keyboard navigation, focus management and positioning. Native inputs retain native
form behaviour. Official Lucide icons and svelte-sonner supply icons and toasts.
This standalone source package has no service API, account, router or translation
dependency; consuming applications supply their own data and accessible copy.

```svelte
<script lang="ts">
  import '@whalerein/ui/styles.css';
  import { Button, Field, Input } from '@whalerein/ui';
  let value = $state('');
</script>

<Field id="workspace" label="Workspace name">
  {#snippet children(attributes)}
    <Input {...attributes} bind:value />
  {/snippet}
</Field>
<Button>Save changes</Button>
```

## CSS source layers

`src/` ships three layered stylesheets:

- `tokens.css`: light/dark semantic `--wr-*` palette plus the shared material
  and interaction tokens (`--wr-panel-*`, `--wr-field-*`, `--wr-choice-*`,
  `--wr-selected-fill` and the `prefers-contrast` overrides).
- `recipes.css`: shared Soft Glass component recipes authored as Tailwind CSS
  v4 `@utility` rules with native nesting for hover, active, disabled and
  pseudo-element states.
- `styles.css`: the package entrypoint; it imports both layers, binds `.wr-*`
  classes to the recipes with `@apply`, and styles the remaining components.

Import `@whalerein/ui/styles.css` for the whole design system. Consumers that
need only the shared foundation can import the `@whalerein/ui/tokens.css` and
`@whalerein/ui/recipes.css` entrypoints directly (for example, external theme
generators). Keep layout (width, margin, grid and flex placement) in the
consumer; recipes own appearance, states and pseudo-elements.

The shared `@utility` recipes are `wr-surface-glass`, `wr-surface-solid`,
`wr-button-base`, `wr-button-primary`, `wr-button-secondary`, `wr-button-ghost`,
`wr-button-danger`, `wr-button-disabled`, `wr-field-shell`, `wr-field-invalid`,
`wr-field-disabled`, `wr-pin-cell`, `wr-switch-track`, `wr-switch-thumb` and
`wr-focus-ring`.

The standalone preview (`pnpm --filter @whalerein/ui dev`,
`pnpm --filter @whalerein/ui build:preview`) compiles these sources through
`@tailwindcss/vite` with Tailwind CSS v4 and without preflight, so gallery
specimens render the same recipes as consuming applications and generated
themes. The shared CSS requires the project's modern-browser baseline: Chrome
111+, Safari 16.4+ and Firefox 128+ (native nesting, `light-dark()`, `:has()`
and Tailwind CSS v4).

## Foundations

Import styles once. Semantic `--wr-*` CSS properties are the source of truth.
Use `data-theme="light"` or `data-theme="dark"` on the document root. Without
an explicit value, the system appearance applies. Theme persistence belongs to
the consuming app; it applies its saved preference before rendering.

- Neutral page surfaces, blue primary actions, restrained semantic status fills.
- Primary buttons use theme-specific gradients for default, hover, and pressed
  states. Disabled buttons use neutral surfaces.
- Text `#242424` / `#666666`; dark `#EEEEEE` / `#B3B3B3`.
- Buttons are 32, 34, or 40 px tall, with a 40 px square icon size. Fields are
  36 px tall. Control radius is 6 px and floating radius is 14 px.
- Button surfaces use directional highlights from Penpot. Glass panels use the
  light and dark Penpot materials with 24 px backdrop blur.
- Components use self-hosted Noto Sans SC. Button labels and field values use
  14 px type, with weight 600 for button labels and 400 for field values.
  [Noto Sans SC license](licenses/noto-sans-sc.txt)
- Fields use a neutral fill and a two-pixel blue focus outline. Invalid fields
  use a semantic border inside the focus ring. Increased contrast and forced
  colors show a visible field boundary.
- Reduced motion, reduced transparency and forced-colour fallbacks are included.

`Button` accepts `loading` to show a spinner, retain the variant's surface, and
disable repeat actions. Provide `loadingLabel` while idle and loading to reserve
width for both labels. The visible label determines the button height and can
wrap when space is limited. Buttons default to `type="button"`, so they do not
submit a surrounding form unless the consumer passes `type="submit"` or
`type="reset"`.

## Components

| Category             | Styled exports                                                   |
| -------------------- | ---------------------------------------------------------------- |
| Actions and surfaces | Button, Card, Badge                                              |
| Text and files       | Field, Input, Textarea, PinInput, FileUpload                     |
| Selection and values | Select, Combobox, Checkbox, Switch, RadioGroup, Slider, Progress |
| Dates                | Calendar, RangeCalendar, DatePicker, DateRangePicker, TimeField  |
| Overlays             | Dialog, AlertDialog, DropdownMenu, MenuItem, Tooltip, Popover    |
| Feedback             | Notice, Toaster, toast                                           |

`Primitives` exposes the underlying **unstyled** Bits UI API for advanced
composition. It is not a promise that every Bits UI primitive has been styled.
The previous Penpot library contains additional specialised form compositions;
these can be composed from the styled exports. Tabs, tables, navigation menus
and other backlog components are not part of this initial package.

`Input` forwards native input attributes (including password, number, search,
readonly, required, autocomplete and validation attributes). Leading/trailing
snippets share an 8 px gap and a 12 px outer inset. `Field` supplies stable label,
help and error associations through its child snippet.

`TimeField` labels its group and segments from `label`. Hour segments expose the
rendered 12- or 24-hour value as `aria-valuenow`/`aria-valuetext` and include the
day period only when the clock renders an AM/PM segment.

Dialog and AlertDialog are 440 px wide and adapt to narrow viewports. Both
hug content and cap their height to the viewport. AlertDialog focuses Cancel,
keeps focus inside and does not close merely because an async confirmation
started. Consumers close it after their operation succeeds and provide a
persistent `error` if it fails. `busy` blocks cancellation while submitting and
marks the surface `aria-busy`.

`Dialog` accepts `busy` so an async action can block Escape, overlay clicks and
close-control activation until it settles. While busy, focus stays inside the
dialog, the close control is exposed as disabled, and the content carries
`aria-busy`; the consumer can still close the dialog by setting `open` to
`false` when the operation completes. `onEscapeKeydown` and `onInteractOutside`
let a consumer veto a dismissal for another reason. `Popover`, `DropdownMenu`,
`Select`, `Combobox` and the date pickers pass their `label` to the floating
surface so assistive technology announces a named dialog, menu or listbox.
`Tooltip` exposes its floating content as `role="tooltip"` and describes its
trigger with `aria-describedby` while open.

Tooltip/Popover draw the rounded panel and arrow as one SVG silhouette, with a
matching backdrop clip. ResizeObserver measures content; Bits UI's actual
`data-side` handles collision flips. This small visual adapter is necessary to
avoid the doubled translucent seam of separate panel and arrow layers.

Notice is persistent by default. Set `live` only for meaningful dynamic changes.
Supply translated accessible names, dismiss labels and visible messages from
the consuming app. FileUpload uses the browser file picker and FileList; it does
not upload, validate server-side policy or claim completion. Pass `accept` so
the picker matches the hint copy. Clearing selected files returns focus to the
file picker.

Use `toast.success`, `toast.error`, `toast.loading` and `toast.promise` from
svelte-sonner. Required decisions and unresolved enforcement failures belong
in Notice or Dialog. Never announce successful revocation before enforcement.
svelte-sonner applies its default lifetime to `toast.loading` too; pass
`duration: Infinity` (or resolve the pending toast through `toast.promise`) for
work such as enforcement confirmation that must stay visible until it settles.

## Development and verification

This package is a pnpm workspace member. From the repository root:

```sh
pnpm install --frozen-lockfile
pnpm --filter @whalerein/ui dev          # gallery on 127.0.0.1:5174
pnpm --filter @whalerein/ui lint         # svelte-check
pnpm --filter @whalerein/ui fmt:check
pnpm --filter @whalerein/ui build:preview
```

The gallery is component-only. It imports the package through its published
name and style entry, so it exercises the same resolution a consuming app uses.

Browser checks need Chromium once per machine:

```sh
pnpm --filter @whalerein/ui exec playwright install chromium
pnpm --filter @whalerein/ui test
pnpm --filter @whalerein/ui test:visual   # opt-in button design baselines
```

`test` builds the gallery with Vite, serves the build on a loopback preview
server, then verifies the package export contract, light/dark/system themes,
keyboard focus, Dialog and Select keyboard interaction, the 360 px layout, an
axe scan and the distributable file and licence inventory. The button specimen
comparison against the committed Penpot design baselines under
`test/visual/goldens/button/` is opt-in: `test` skips those cases, and
`test:visual` sets `WR_UI_VISUAL=1` to run only them. No network service,
account or private fixture is used; every page is synthesized locally.

## Licences

Components are licensed under `AGPL-3.0-only`, the licence of this repository.
The bundled Noto Sans SC build is licensed under the SIL Open Font License 1.1;
see [licenses/noto-sans-sc.txt](licenses/noto-sans-sc.txt) and
[licenses/README.md](licenses/README.md).
