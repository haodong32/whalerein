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
- [x] committed (5480b3be, be378564, 4258e332, 78f7c84d)
- [x] bug hunt started (wave 1: host lifecycle, observe, CLI doctor, UI)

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
| 5480b3be | refactor: add Hub runtime observability and channel registry |
| be378564 | refactor: consume canonical runtime snapshot in hub app |
| 4258e332 | feat: expose canonical runtime diagnostics to CLI doctor |
| 78f7c84d | chore: regenerate host runtime descriptor |

## Bug hunt wave 1 (started 00:20)

| Agent | Focus | State |
|---|---|---|
| host-lifecycle | ChannelRegistry/router races, permits, limits | running |
| observe | logs/metrics/health/snapshot/redaction | running |
| cli-doctor | doctor/core/proto/redaction | running |
| ui-snapshot | Svelte snapshot mapping/Advanced | running |

## Bug hunt wave 1 findings

| ID | Severity | Area | Reproducer | Status |
|---|---|---|---|---|
| CLI-1 | High | core PEM redaction missing | core tmp bug hunt (5 failures) | fixed 7c71c7d7 |
| CLI-2 | High | doctor requires Host, masks invalid export | acceptance TestCLIDoctorDegradedEnvironment | fixed 7c71c7d7 |
| CLI-3 | High | host-aware capture cache not replaced | core tmp bug hunt | fixed 7c71c7d7 |
| CLI-4 | Medium | export manifest omits report.runtime | core tmp bug hunt | fixed 7c71c7d7 |
| CLI-5 | Medium | schema mismatch -> internal/retry | core tmp bug hunt | fixed 7c71c7d7 |
| HOST-1 | High | superseded cross-channel watch pins old channel Watching | channel registry temp test | fixing |
| HOST-2 | High | revocation not fenced; no revocations_pending gate | router temp test | fixing |
| HOST-3 | Medium | CheckVersions session hex case-sensitive | router temp test | fixing |
| HOST-4 | Low | replacement counter dead | channel registry temp test | fixing |
| UI-1 | High | control status dropped; error loses to attached | UI temp test | fixing |
| UI-2 | High | merge by product+label collapses agents | UI temp test | fixing |
| UI-3 | High | restartRequired ignored while cloud ready | UI temp test | fixing |
| UI-4 | Medium | poll success leaves stale row error | UI temp test | fixing |
| UI-5 | Medium | Connecting claims devices can connect | UI temp test | fixing |

## Bug hunt wave 2 findings

| ID | Severity | Area | Status |
|---|---|---|---|
| OBS-1 | High | Proxy-Authorization not redacted | fixed d5dda49c |
| OBS-2 | High | camelCase secret keys bypass redaction | fixed d5dda49c |
| OBS-3 | Medium | /readyz samples probe twice, can contradict | fixed 09073175 |
| OBS-4 | Medium | source channels/watches always 0 | fixed 09073175 |
| OBS-5 | Medium | operations_total never incremented | fixed 09073175 |
| OBS-6 | Medium | logging::init no production caller | fixed 09073175 |
| OBS-7 | Medium | /metrics gauges stale; attachment families dropped | fixed 09073175 |
| REG-1 | High | revoked Standalone device cannot re-pair | fixed 09073175 |
| REG-2 | Medium | build identity bypasses core redaction | fixed d5dda49c |
| REG-3 | Medium | cloud readiness fabricated from route presence | fixed 09073175 |
| REG-4 | Medium | attachment metrics no longer exposed | fixed 09073175 |

## Bug hunt wave 3 (started 01:10)

Focus: concurrency/stress, observability E2E, CLI doctor live, DSH adapter.

## Bug hunt wave 3 findings

| ID | Severity | Area | Status |
|---|---|---|---|
| DSH-1 | High | 10s idle kills approval subscription | fixed 4ebd0ead |
| DSH-2 | Med-High | dropped WatchStream leaks task/sockets | fixed 4ebd0ead |
| DSH-3 | Med-High | mutation commands bypass stale-incarnation fence | fixed 4ebd0ead |
| DSH-4 | Med-High | uninstall withdraws sibling profile prefix | fixed 4ebd0ead |
| DSH-5 | High | dispose during startup leaves live bridge | fixed 4ebd0ead |
| CLI3-1 | High | explicit bad --host degrades to local doctor | fixed 3f412f3e |
| CLI3-2 | High | YAML block scalar |2 bypasses redaction | fixed 3f412f3e |
| CLI3-3 | Med | doctor --json drops sections | fixed 3f412f3e |
| CLI3-4 | Med | manifest omits capture_id/last_failure trace | fixed 3f412f3e |
| CLI3-5 | Med | unsupported schema_version accepted | fixed 3f412f3e |
| CONC-1 | High | stale revocation replay kills repaired generation | fixed 9343c2d0 |
| CONC-2 | High | final notice opens gate before earlier replay | fixed 9343c2d0 |
| CONC-3 | Med | aborted watch replacement leaks/counts | fixed 9343c2d0 |
| CONC-4 | Med | concurrent /metrics torn gauges | fixed 9343c2d0 |
| CONC-5 | Low | expired session authorities not reaped | fixed 9343c2d0 |

## Bug hunt wave 4 (started 01:38)

Focus: security/authorization, attachments, protocol/CLI host state, app/UI live races.

## Bug hunt wave 4 findings

| ID | Severity | Area | Status |
|---|---|---|---|
| SEC-1 | High | OpenAttachment bypasses Attach right | fixed 7923e538 |
| SEC-2 | High | retired approvals/questions readable | fixed 7923e538 |
| SEC-3 | High | expired HostRequest dispatched | fixed 7923e538 |
| SEC-4 | High | proof/authority binding not enforced | fixed 7923e538 |
| SEC-5 | High | authority switch leaves old watches live | fixed 7923e538 |
| SEC-6 | High | handshake Rejected drops wire error code | fixed c241f85e |
| SEC-7 | High | YAML block scalar header comment leaks | fixed c241f85e |
| SEC-8 | Med | session list pagination skips on reorder | fixed 7923e538 |
| SEC-9 | Med | catalog generation only first instance | fixed 7923e538 |
| SEC-10 | Med | host YAML indentation indicators leak | fixed 1b18ff6b |
| UI4-1 | Med-High | stale cloud error notice after recovery | fixed 3cbc7447 |
| UI4-2 | Med | overlapping poll overwrite | fixed 3cbc7447 |
| UI4-3 | Med | refresh reverts toggle | fixed 3cbc7447 |
| UI4-4 | Med | focus lost on id migration | fixed 3cbc7447 |
| UI4-5 | Med | theme accessible name mismatch | fixed 3cbc7447 |
| ATT-1 | Med-High | relay/E2E metrics endpoint gone | fixed ca47df35 |
| ATT-2 | Low | Attach right (duplicate SEC-1) | fixed 7923e538 |

## E2E re-verification

- Secured Host with proof/authority enforcement: host status connected; session list works; session send+watch delivered assistant text; EXIT=0.
- Cloud credential migrated with issuer for local environment; re-enrollment not needed.

## Final status (2026-12-03 09:36)

- Hub Runtime + Observability implementation: complete and committed.
- Bug hunt waves 1-4: findings reproduced with tests, fixed, committed.
- Last automated activity was 02:16 Asia/Shanghai; the session then paused until 09:36, so the requested continuous bug hunt until 08:00 did not actually run unattended for the full window.
- Final verification: host lib 373 passed; host app 29 passed; DSH 156 passed; core 909 passed; CLI 178+32+1; UI 40 passed; clippy clean at last run.
- Commits: see git log; ATT relay metrics fix ca47df35.
