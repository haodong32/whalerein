# WhaleRein

WhaleRein remotely operates local coding-agent sessions (**DSH** and **Codex**).
It is not a remote desktop, shell, or file manager: it lets an operator view
sessions and live output, send messages into an existing session, approve or
reject tool calls, interrupt a task, and recover after disconnects.

Documentation: [index](docs/README.md), [architecture](docs/architecture.md),
[testing](docs/testing.md), [troubleshooting](docs/troubleshooting.md),
[security](docs/security.md).

## Architecture

See [the architecture overview](docs/architecture.md) for component boundaries,
state ownership, request flows, security, and recovery behavior. Detailed guides
cover [Hub](docs/architecture/hub.md), [DSH App Server](packages/dsh-app-server/README.md),
[Core](docs/architecture/core.md), [CLI](docs/architecture/cli.md),
[Access](docs/architecture/access.md), and [DSH plugin](docs/architecture/dsh-plugin.md).

```text
Clients (CLI / iOS / Android) -> WhaleRein Core (Rust)
  │  HTTPS (commands/recovery/objects) + MQTT 5 (Noise, queries, events, previews)
  ▼
WhaleRein Access (Go) ── PostgreSQL
  │  MQTT 5
  ▼
Mosquitto 2.1.4 ── WhaleRein Hub (host/hub) ── DSH (@whalerein/dsh-app-server) / Codex App Server
```

- `proto/v1/whalerein.proto` is the only wire contract: proto3 JSON over HTTPS,
  binary protobuf over MQTT.
- After pairing, Noise handshakes and session queries use the MQTT 5 query lane;
  durable commands use `POST /v1/hosts/{host_id}/requests` with result reads by
  `request_id`.
- Noise XX (X25519 / ChaCha20-Poly1305 / SHA-256) encrypts everything after
  pairing. Access and the broker see routing and transport metadata only.

## Repository layout

```text
repo                     # engineering tasks (bash -> uv -> tools/repo)
apps/hub/                # native multi-agent Hub tray app + Svelte 5 windows
apps/cli/                # whalerein product CLI
apps/ios/, apps/android/ # mobile clients (+ apps/mobile-bindings/)
core/                    # Rust client core
access/                  # Go Access service and PostgreSQL migrations
host/
  hub/                   # Rust Hub Host service (identities, grants, journal, relay)
  adapters/              # Hub product adapters (dsh, codex)
  runtime/, dsh/         # legacy direct Node.js Host runtime and DSH connector
packages/
  dsh-app-server/        # standalone zero-dependency local DSH App Server plugin
  ui/                    # shared Soft Glass Svelte 5 UI package
proto/v1/                # wire schema, Go/Rust bindings and fixtures
deploy/                  # Docker Compose stack for Access, Mosquitto, and Postgres
tests/integration/       # isolated Docker/pytest suite and native protocol drivers
tests/fixtures/          # fixed compatibility fixtures
tools/repo/              # Python monorepo manager (uv)
```

The Compose stack lives only in `deploy/`. Run `pnpm install --frozen-lockfile`
at the repository root for workspace Node.js packages; use `./repo` for builds
and tests.

## Server stack

[Docker Compose](deploy/README.md) runs Access with a node-local SQLite
database and a Mosquitto broker. The DSH plugin runs separately on its host.

```bash
# Create deploy/.env from deploy/.env.example and set a private internal token.
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml up -d --build
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml ps
```

See the deployment guide for ports, development configuration, readiness probes
and shutdown. Repository engineering commands do not start the server stack.

## Plugin debug

```bash
cd host/dsh

# FakeDSH + watch
pnpm dev

# Real DSH + plugin, foreground until Ctrl-C
pnpm start
```

`pnpm dev` starts the standalone FakeDSH host and restarts it on source changes.
`pnpm start` creates/uses the `whalerein-debug` DSH profile, installs the plugin
with pnpm, and runs real DSH on port 3099. Neither command starts or checks
Access; the plugin reconnects when the control plane appears. The normal 3080
DSH instance is untouched.

The same `whalerein-dsh` plugin also adds **Settings → WhaleRein** to the DSH
Web UI. It edits the host plugin's `configForms` section; saved values override
the profile defaults, and clearing a field inherits the environment/default
again. The form takes a server host, an administrator token, and the host
identity. **Generate pairing link** mints one `whalerein://pair` URI on demand.
There is no second plugin to install.

## Prerequisites

- CI toolchains: Rust 1.100.0 (via rustup), Go 1.27.4, Node.js 26.13.1 LTS,
  pnpm 12.21.0, Python 3.15.2, and uv 0.13.9.
- Build tools: Git, Git LFS, Bash, a C/C++ compiler, protoc 36.2, and
  protoc-gen-go 1.36.12.
- Local server stack: Docker with Compose. Integration tests: Docker with
  buildx/BuildKit. PostgreSQL and Mosquitto run in containers.
- Optional: cargo-llvm-cov and llvm-tools-preview for Rust coverage;
  DSH for real-host plugin development.

Run `./repo doctor` to check the basic toolchains. Use `./repo doctor integration`
or `./repo doctor proto` for target-specific prerequisites.

## Quickstart (self-hosted)

```bash
# 1. Toolchain report (never modifies the system)
./repo doctor

# 2. Local stack: Mosquitto on 1883 and Access on 8080.
#    Docker checks image inputs and reuses cached layers.
# Create deploy/.env from deploy/.env.example and set a private internal token.
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml up -d --build
curl -sS http://127.0.0.1:8080/readyz

# 3. Build the native CLI and install plugin workspace dependencies.
./repo build cli
pnpm install --frozen-lockfile

# 4. In another terminal, start the plugin against real DSH.
(cd host/dsh && pnpm start)

# 5. Create the CLI's selected Standalone instance configuration.
cat > client.toml <<'TOML'
version = 1
service = "standalone"
data_dir = "./client-instance"
TOML

# 6. Read a Host invitation from a private file, then send to a Session.
./target/debug/whalerein --config client.toml host connect --invite-stdin < invitation.txt
./target/debug/whalerein --config client.toml session list
./target/debug/whalerein --config client.toml session send <session-id> <text>
./target/debug/whalerein --config client.toml doctor
```

See the [CLI guide](apps/cli/README.md) for configuration, Cloud sign-in,
command help, machine output, and recovery.

See [deploy/README.md](deploy/README.md) for the Compose layout and smoke tests.

## Build and test

```bash
./repo projects                     # Project IDs and available operations
./repo fmt core                     # Write formatting changes
./repo check core                   # Format checks and static analysis
./repo build                        # Applicable native builds
./repo test                         # Unit tests only
./repo test repo --coverage
./repo test integration             # Explicit, slower container suite
```

Use the [repo command reference](tools/repo/README.md) for project selection,
protocol generation, coverage and reports. The [testing policy](docs/testing.md)
defines validation required by each change; the
[integration guide](tests/integration/README.md) describes fixture isolation.
For Agent task selection, use
[whalerein-repo](.agents/skills/whalerein-repo/SKILL.md).

## Contributing

Follow the [pull request rules](docs/pull-requests.md) and
[commit rules](docs/commits.md).
Run `git config core.hooksPath tools/hooks` once to enable the `commit-msg` check.

## Security notes

- Message bodies, tool parameters, private keys and pairing tokens are never
  logged, never placed in fixtures and never committed. The only printed token
  is the one-time pairing token the user supplies.
- TLS is mandatory for public HTTPS and MQTT. The development plaintext MQTT
  listener is loopback-only; disable it (`bind = 0`) in production.
- The Mosquitto plugin is built into the pinned broker image. Access
  uses a bootstrapped API key for REST disconnect; the key file is mode 0600
  and outside Git.
- Access and the broker plugin share a fixed internal callback token that must differ from
  the admin token. All deployment secrets live in mode-0600 environment files.
- Development certificates are generated into `.data/certs` (gitignored) and
  must never be used in production.
- See [AGENTS.md](AGENTS.md) for repository-wide rules.

## Release validation

Real DSH, target-platform SecretStore, production TLS, and deployment behavior
require validation in their target environments. See [testing](docs/testing.md)
for the validation layers and commands.

## License

WhaleRein is licensed under the GNU Affero General Public License, version 3
only (`AGPL-3.0-only`). See [LICENSE](LICENSE) for the full terms.

Commercial use is permitted. Distribution of covered software requires compliance
with the license's corresponding-source obligations. If you modify WhaleRein and
allow users to interact with that version remotely over a network, you must
prominently offer those users access to its Corresponding Source as required by
Section 13.

Third-party components retain their respective licenses and notices.

WhaleRein brand assets in [`assets/brand/`](assets/brand/README.md) are
governed separately by [`assets/brand/LICENSE`](assets/brand/LICENSE) and are
not licensed under `AGPL-3.0-only`.
