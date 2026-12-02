# Hub Runtime & Observability Progress

Deadline: 2026-12-03 08:00 Asia/Shanghai
Mode: goal, multi-agent, no stop for user decisions (record and skip).
Single source of truth for progress: this file.

## Status

- [x] RuntimeSnapshot (implemented; 15 observe + 3 snapshot tests)
- [x] ChannelRegistry (implemented; 328 lib tests pass)
- [x] structured logging (tracing JSON + file)
- [x] metrics (HubMetrics /metrics)
- [x] health/readyz/debug/state (loopback)
- [x] UI integration (snapshot-only status; diagnostics in Advanced) (Rust: `runtime_snapshot` + `diagnostics_endpoint` commands, runtime-owned supervisor; Svelte still reads legacy projections)
- [x] CLI doctor integration (Host GetRuntimeSnapshot)
- [~] old paths removed (hub_status + attachment metrics endpoint removed; remaining eprintln cleanup)
- [ ] committed (pending)
- [ ] bug hunt started

## Decisions (record and skip)

| Time | Decision needed | Chosen default | Why |
|---|---|---|---|
| 23:32 | New crate for runtime? | No; add modules to host/hub | Avoid over-splitting |
| 23:32 | OpenTelemetry/external collector? | No | Local tray app; JSON logs + Prometheus text are enough |
| 23:32 | Per-session metric labels? | No | High cardinality; counters only |
| 23:32 | Keep attachment-only metrics endpoint? | Remove after unified metrics lands | One observability surface |
| 23:52 | Where does the app build RuntimeSnapshot? | App runtime composition (`apps/hub/src/runtime`) with host/hub exports for channel summaries and start time | RuntimeSnapshot type stays in host/hub; UI commands stay thin |

## Skipped / deferred

| Time | Item | Reason |
|---|---|---|

## Bug hunt log

| Time | Agent/focus | Reproducer test | Status |
|---|---|---|---|

## Commits

| Commit | Subject |
|---|---|
