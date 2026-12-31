# WhaleRein Guidelines

## Hard invariants

- **Core owns all client business logic.** State machines, policies, protocol rules, and persistence live in `crates/core` (`app_state` + `ffi`). Platform apps (`apps/ios`, `apps/android`, `apps/cli`) are thin UI/OS adapter shells: render `StoreSnapshot`, apply `LiveDelta`, dispatch `AppAction`, and integrate native OS capabilities (navigation, Keychain/Keystore, system OAuth/share sheets, logging).
- **Keep Core self-contained Rust.** Inject only `SecretStore` and an optional `DiagnosticSink`. Keep `app_state` free of shell dependencies and keep CLI `whalerein app --json` projections identical to mobile.
- **DSH owns sessions.** Access DSH APIs only through the plugin adapter (`host/plugins/dsh-app-server/`).
- **Access stays node-local SQLite.** Review new infrastructure before adding it.
- **Protect secrets and user content.** Keep credentials, message contents, tool parameters, private keys, and pairing tokens out of logs, tests, and commits.
- **English for code, comments, and developer docs.** Use `WhaleRein` for display names and `whalerein` for packages, paths, and keys.
- **Claim only verified behavior.** Skip OS-incompatible tests with an explicit platform gate (`cfg`, build tags, `t.Skip`, `pytest.mark.skipif`); never emulate or treat a skip as evidence.

## Workflow

- **Worktree per task:** Start every edit, review, or doc task in a fresh worktree on a unique `<type>/<slug>` branch per [docs/branches.md](docs/branches.md) (`wt switch --create "$branch" --base "$base"` when `wt` is available and non-interactive; otherwise `git worktree add`). Read-only questions need no worktree.
- **Use `./repo` for monorepo tasks:** Run `./repo plan` to pick the smallest affected checks, iterate with `./repo check TARGET` and `./repo test TARGET --only TEXT`, and finish with affected-project unit tests and ≥90% coverage per package/crate.
- **UI changes and visual audits use golden snapshots:** Every UI client (currently `apps/ios` and `host/desktop/ui`, and any future UI surface) maintains golden screenshot baselines. Any new or modified screen, sheet, modal, or component state must add or update its golden snapshots (`ios-snapshot`, `hub-snapshot`, or the client's snapshot target), update `snapshot_flows.py` if navigation changes, and be visually reviewed via `./repo report snapshots --serve`. For proactive UX/visual reviews or bug patrols—even when no UI code is modified—inspect the committed baseline PNGs under each UI client's `__Snapshots__/` directory alongside `tools/repo/src/repo/reports/snapshot_flows.py` (or the unified gallery via `./repo report snapshots --serve`). See [docs/testing.md](docs/testing.md).
- **Keep working artifacts untracked:** Put temporary plans and acceptance notes in `.local-docs/plans/` and `.local-docs/acceptance/`.

## Context pointers

Read the matching guide before acting on that area:

- **Editing a specific package/app:** read the nearest `AGENTS.md` under `crates/`, `apps/`, `services/`, `host/`, or `tools/repo/`.
- **Changing architecture, boundaries, or adding components:** [docs/architecture.md](docs/architecture.md), [Core](docs/architecture/core.md), [AppState](docs/architecture/app-state.md), [CLI](docs/architecture/cli.md), [Access](docs/architecture/access.md), [DSH plugin](docs/architecture/dsh-plugin.md), [iOS](docs/architecture/ios.md); confirm placement with `./repo check repo`.
- **Choosing test layers or integration scope:** [docs/testing.md](docs/testing.md).
- **Worktree build caches or `./repo` runner changes:** [tools/repo/README.md](tools/repo/README.md) and [whalerein-repo](.agents/skills/whalerein-repo/SKILL.md).
- **Branching, committing, or opening a PR:** [docs/branches.md](docs/branches.md), [docs/commits.md](docs/commits.md), and [docs/pull-requests.md](docs/pull-requests.md).
- **Full docs index:** [docs/README.md](docs/README.md).
