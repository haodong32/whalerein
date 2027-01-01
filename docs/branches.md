# Branches

Follow this document when creating, naming, and cleaning up a git branch.

## Naming

Use a change-type prefix followed by a short lowercase kebab-case slug:

```text
<type>/<slug>
```

- **type** is `feat`, `fix`, `docs`, `test`, `refactor`, `chore`, `ci`, or `release`.
- **slug** for non-release types uses lowercase ASCII letters, digits, and single hyphens (`a-z`, `0-9`, `-`), with no leading, trailing, or consecutive hyphens and no extra `/`.
- **release** branches use `release/<version>` with a semantic version (`x.y.z` or `x.y.z-rc.N`, numeric components without leading zeros), matching [pull request rules](pull-requests.md#release-prs).
- Keep the full branch name at most 64 characters so worktree paths stay short (including Unix socket path limits in local harnesses).

Human contributors and AI agents share the same convention. Do not add personal usernames or tool prefixes such as `codex/` or `wip/` to new branches.

| Type | Use for |
|---|---|
| `feat` | New behavior or capability |
| `fix` | Defect fix |
| `docs` | Documentation-only changes |
| `test` | Test-only changes |
| `refactor` | Structural changes without behavior changes |
| `chore` | Tooling, dependencies, and repository maintenance |
| `ci` | CI/CD workflow and runner changes |
| `release` | Release preparation PRs |

## Creation and lifecycle

- **Base branch:** Create short-lived branches from the latest `main` unless stacking on an unmerged prerequisite branch. Do not develop directly on `main`.
- **One change per branch:** Keep each branch focused on one coherent change targeting `main`.
- **Worktrees:** Start every edit, review, or documentation task in a fresh worktree:
  - Prefer `wt switch --create "<type>/<slug>" --base main` when `wt` is available and non-interactive.
  - Otherwise run `git worktree add -b "<type>/<slug>" "../whalerein.<type>-<slug>" main`.
- **Cleanup:** Delete the remote branch after merge, then remove the local worktree and local branch (`git worktree remove <path> && git branch -d <branch>`, or `wt remove`).

## Hook

From the repository root, point Git at the committed hooks (the same setup as [commit rules](commits.md#hook)):

```bash
git config core.hooksPath tools/hooks
```

The `pre-push` hook invokes the internal `repo.branches` module through `uv` before running `git lfs pre-push`. It is not a public `./repo` command.

The hook enforces:

- every pushed branch ref (`refs/heads/*`) is either `main` or matches `<type>/<slug>` (or `release/<version>`) within 64 characters
- both the local branch name and the target remote branch name are valid

Branch deletions and tag pushes (`refs/tags/*`) skip the branch-name check so legacy branches can be deleted cleanly. `git push --no-verify` skips the hook.

## Examples

Valid:

```text
feat/session-sliding-renewal
fix/foreground-reconnect-latency
docs/branch-convention
test/core-coverage
refactor/app-state-bootstrap
chore/upgrade-rust-toolchain
ci/ios-simulator-cache
release/0.5.0
release/0.5.0-rc.1
```

Invalid:

```text
codex/fix-reconnect          # tool prefix instead of change type
feature/reconnect            # unsupported type; use feat/
fix/Reconnect_Bug            # uppercase and underscore
feat/a/b                     # extra slash
chore/branch-convention-     # trailing hyphen
release/2.0.0-beta.12        # prerelease must be rc.N
release/01.02.003            # leading zeros are not semver
```
