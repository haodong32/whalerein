# Documentation

| Task | Read |
|---|---|
| Architecture | [Overview](architecture.md), [Hub](architecture/hub.md), [DSH App Server](../host/plugins/dsh-app-server/README.md), [OpenCode App Server](../host/plugins/opencode-app-server/README.md), [UI](../ui/README.md), [Core](architecture/core.md), [App state](architecture/app-state.md), [CLI](architecture/cli.md), [Access](architecture/access.md), [DSH plugin](architecture/dsh-plugin.md), [OpenCode plugin](architecture/opencode-plugin.md), [Harness contract](architecture/harness-contract.md), [Latency observation](architecture/latency-observation.md), [Client environment contract](../contracts/client-environment/README.md) |
| Domain language | [Conversation glossary](glossary.md) |
| Repository tasks | [Commands and architecture](../tools/repo/README.md) (start with `./repo plan`), [Agent skill](../.agents/skills/whalerein-repo/SKILL.md), module rules in the nearest `AGENTS.md`, [branch rules](branches.md), [commit rules](commits.md), [pull request rules](pull-requests.md) |
| Validation | [Testing policy](testing.md), [integration environment](../tests/integration/README.md) |
| iOS client | [Architecture](architecture/ios.md), [build, test plans and limits](ios.md), [behavior and contracts](ios-behavior.md) |
| StreamMarkdown renderer | [Architecture, arena IR, performance model and extraction guide](stream-markdown.md), [Rust kernel](../crates/stream-markdown-core/README.md), [iOS component](../apps/ios/WhaleRein/StreamMarkdown/README.md), [Android component](../apps/android/stream-markdown-compose/README.md) |
| Troubleshooting | [Failure diagnosis](troubleshooting.md) |
| Security | [Trust, credentials, revocation](security.md) |
| Protocol | [App Server Protocol v1](specs/app-server-protocol-v1.md), [binding layout](../proto/README.md), [wire contract](../proto/v1/WIRE.md), [protocol integration cases](../tests/integration/README.md#protocol) |
| Deployment | [Server](../deploy/README.md), [Host](../host/README.md), [operations runbook](operations/access-runbook.md), [attachment objects](operations/attachments.md), [attachment drills](operations/attachment-drills.md) |
| Brand assets | [Logo, icons, and geometry spec](../assets/brand/README.md) |

- [WhaleRein App Server Protocol v1](specs/app-server-protocol-v1.md): the public, agent-agnostic contract for a local App Server plugin (discovery, transport, normalized conversation, watches and approvals).
- [OpenCode App Server plugin](architecture/opencode-plugin.md): native OpenCode plugin loading, workspace-directory profiles, App Server Protocol v1 mapping, event-sourced approvals and known limits.
- [Codex App Server adapter](codex-app-server.md): verified protocol surface, lazy stdio lifecycle, item and error mapping.
- [ACP adapter](architecture/acp-adapter.md): 1:1 stdio Agent Client Protocol v1, Antigravity and owner-configured agents, turn, streaming and approval mapping.
- [Live conversation streaming](streaming.md): preview ownership, history budgets and recovery.
- [Access deployment and identity redesign](architecture/access-evolution.md): proposed self-hosting, managed identity, regional roles and implementation gates.
