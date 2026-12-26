# WhaleRein

<img src="assets/brand/svg/whalerein-icon-rounded.svg" width="96" height="96" alt="">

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
cover [Hub](docs/architecture/hub.md), [DSH App Server](host/plugins/dsh-app-server/README.md),
[Core](docs/architecture/core.md), [CLI](docs/architecture/cli.md),
[Access](docs/architecture/access.md), and [DSH plugin](docs/architecture/dsh-plugin.md).

```text
Clients (CLI / iOS / Android) -> WhaleRein Core (Rust)
  │  HTTPS (commands/recovery/objects) + WebSocket (SIGMA-I, queries, events, previews)
  ▼
WhaleRein Access (Go) ── SQLite (node-local)
  │  WebSocket
  ▼
WhaleRein Hub (host/hub) ── DSH (@whalerein/dsh-app-server) / Codex App Server
```

- `proto/v1/whalerein.proto` is the only wire contract: proto3 JSON over HTTPS,
  binary protobuf over WebSocket.
- After pairing, hybrid SIGMA-I handshakes and session queries use the WebSocket query lane;
  durable commands use the device request channels (`command`, `heartbeat`,
  `read`) with correlated `receipt`/`state`/`heartbeat-ack` replies.
- Hybrid post-quantum encryption (ephemeral X25519 + ML-KEM-768, Ed25519 + ML-DSA-65
  authentication) protects all traffic after pairing. Access sees
  routing and transport metadata only.

## Repository layout
```text
apps/                   # CLI, iOS and Android applications
host/                   # Hub tray, Host, agent adapters and local plugins
services/               # Access relay and server-side Go packages
crates/                 # Rust Core, cryptography and mobile bindings
ui/                     # shared Svelte 5 Soft Glass component library
proto/                  # wire schemas, fixtures and generated language bindings
contracts/              # cross-component configuration and observation contracts
deploy/                 # deployment manifests, images and Access configuration
tests/                  # integration, acceptance and end-to-end tests
tools/                  # repository runner, development stacks and peer tools
docs/                   # architecture, operations and developer documentation
assets/                 # brand and icon assets
```

`./repo` is the root entry point for repository engineering tasks.

The Compose stack lives only in `deploy/`. Run `pnpm install --frozen-lockfile`
at the repository root for workspace Node.js packages; use `./repo` for builds
and tests.

## Server stack

[Docker Compose](deploy/README.md) runs Access with a node-local SQLite
database and the in-process WebSocket data plane. WhaleRein Hub runs separately on the agent
host.

```bash
# Create deploy/.env from deploy/.env.example (mode 0600) and replace the placeholder tokens.
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml up -d --build
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml ps
```

See [deploy/README.md](deploy/README.md) for ports, development configuration,
readiness probes and shutdown, and [host/plugins/dsh-app-server/README.md](host/plugins/dsh-app-server/README.md)
for local DSH plugin setup. Repository engineering commands do not start the
server stack.

## Prerequisites

- CI toolchains: Rust 1.100.0 (via rustup), Go 1.27.4, Node.js 26.13.1 LTS,
  pnpm 12.21.0, Python 3.15.2, and uv 0.13.9.
- Build tools: Git, Git LFS, Bash, a C/C++ compiler, protoc 36.2, and
  protoc-gen-go 1.36.12.
- Local server stack: Docker with Compose (Access runs in a container;
  Access uses node-local SQLite). Integration tests: Docker with
  buildx/BuildKit (PostgreSQL runs in a container for storage/migration fixtures).
- Optional: cargo-llvm-cov and llvm-tools-preview for Rust coverage;
  DSH for real-host plugin development.

Run `./repo doctor` to check the basic toolchains. Use `./repo doctor integration`
or `./repo doctor proto` for target-specific prerequisites.

## Quickstart (self-hosted)

```bash
# 1. Toolchain report (never modifies the system)
./repo doctor

# 2. Local stack: Access (node-local SQLite) serves plaintext HTTP and the WebSocket
#    data plane on loopback 127.0.0.1:8080; production terminates TLS in front.
#    Docker checks image inputs and reuses cached layers.
# Create deploy/.env from deploy/.env.example (mode 0600) and replace the placeholder tokens.
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml up -d --build
curl -sS http://127.0.0.1:8080/readyz

# 3. Build the native CLI and install workspace dependencies.
./repo build cli
pnpm install --frozen-lockfile

# 4. Create the CLI's selected Standalone instance configuration.
cat > client.toml <<'TOML'
version = 1
service = "standalone"
data_dir = "./client-instance"
TOML

# 5. Read a Host invitation from a private file, then send to a Session.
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
- TLS is mandatory for public HTTPS and WebSocket. Access serves its public listener
  as plaintext HTTP and `/v1/ws`; the Compose stack publishes it on loopback only.
  There is no setting to disable that listener, so a production deployment must
  terminate TLS in front and never expose the plaintext port. A dedicated `ws.listen`
  is optional: a plaintext `ws.listen` must bind loopback, and TLS on it requires
  both `ws.tls_cert` and `ws.tls_key`.
- Access terminates the WebSocket data plane in-process; there is no broker image.
- All deployment secrets live in mode-0600 environment files.
- The built-in `local` Cloud environment uses the platform trust store for
  `*.local.whalerein.com` by default; a developer running a local mkcert CA can
  still opt into it with `ca_provider = "mkcert"`. Never use development trust
  material in production.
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
