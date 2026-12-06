# UI (`ui`)

Project ID: `ui` (consumer: `hub-ui` in `apps/hub/ui`). Read the [README](README.md) first.

- Svelte 5 component package with no service API, account, router or translation dependency; consumers supply data and accessible copy.
- Bits UI owns interactive semantics and focus; keep native inputs native.
- Use the `daisyui` skill when writing HTML or JSX.
- Iterate: `./repo check ui`, `./repo test ui --only TEXT`. Finish once: `./repo test ui --coverage` (≥90%), then `./repo test hub-ui`.
