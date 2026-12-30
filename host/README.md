# WhaleRein Host

This directory contains the Rust host-side runtime and harness adapters:

| Directory | Responsibility |
| --- | --- |
| `hub` | Shared protocol endpoint, networking, security, command tracking, watched publication and durable Host state. |
| `adapters` | Harness-specific adapters (DSH, Codex) binding source sessions to the shared Host contract. |
| `adapters/app-server` | Generic, product-agnostic App Server adapter engine (`whalerein-hub-app-server`) parameterized by a `ProductSpec`. |
| `adapters/dsh` | DSH `ProductSpec`, plugin installation and compatibility surface on top of the App Server engine. |
| `plugins/app-server-kit` | Public zero-dependency Node/Bun foundation for App Server plugins (`@whalerein/app-server-kit`). |

The App Server wire contract is the public
[App Server Protocol v1](../docs/specs/app-server-protocol-v1.md). For the local
DSH Cordis server plugin, see
[`host/plugins/dsh-app-server`](plugins/dsh-app-server/README.md). See the
[architecture overview](../docs/architecture.md) and
[DSH architecture](../docs/architecture/dsh-plugin.md) for boundaries with Core
and Access.
