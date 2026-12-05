# WhaleRein Host

This directory contains the Rust host-side runtime and harness adapters:

| Directory | Responsibility |
| --- | --- |
| `hub` | Shared protocol endpoint, networking, security, command tracking, watched publication and durable Host state. |
| `adapters` | Harness-specific adapters (DSH, Codex) binding source sessions to the shared Host contract. |

For the local DSH Cordis server plugin, see
[`host/plugins/dsh-app-server`](plugins/dsh-app-server/README.md). See the
[architecture overview](../docs/architecture.md) and
[DSH architecture](../docs/architecture/dsh-plugin.md) for boundaries with Core
and Access.
