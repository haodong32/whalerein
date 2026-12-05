# Host attachment metrics contract (e2e dependency)

The acceptance harness asserts relative deltas, never absolute process-lifetime
totals. When `WHALEREIN_HUB_METRICS_ADDR` is set (for example
`127.0.0.1:9464`), the Host must serve a Prometheus text endpoint at
`http://<addr>/metrics`, bound to loopback only. Without that variable, or
without the endpoint, the harness records `host_metrics=SKIP` and still asserts
Access `/metrics`.

## Minimum families

These names are the harness defaults. They can be overridden with
`HOST_METRIC_CACHE_HIT`, `HOST_METRIC_CACHE_MISS`, `HOST_METRIC_VERIFY_FOUND`,
`HOST_METRIC_VERIFY_MISSING`, `HOST_METRIC_REUPLOAD`,
`HOST_METRIC_UPLOAD_FAILURE` and `HOST_METRIC_FLIGHTS` until the Host owner
pins the final names.

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `whalerein_hub_attachment_cache_hits_total` | counter | none | An open was served from the durable Host cache and verify did not invalidate it. |
| `whalerein_hub_attachment_cache_misses_total` | counter | none | An open had to spool and upload a new object. |
| `whalerein_hub_attachment_verify_total` | counter | `result="found"\|"missing"\|"error"` | One provider verify attempt from a cache hit. |
| `whalerein_hub_attachment_reuploads_total` | counter | none | A verify miss invalidated the cache row and a replacement object was uploaded. |
| `whalerein_hub_attachment_upload_failures_total` | counter | none (or a bounded `reason`) | A spool/reserve/upload/finish attempt failed. |
| `whalerein_hub_attachment_flights` | gauge | none | Attachment materializations currently in flight. |

Optional/diagnostic families currently exported by the Host (not asserted by
the harness):

```text
whalerein_hub_attachment_upload_failure_reasons_total{reason="transport"|"rejected"}
whalerein_hub_attachment_ttl_evictions_total
```

## Harness assertions

On a cache miss followed by a cache hit for the same attachment:

```text
delta(cache_misses_total) >= 1
delta(cache_hits_total)   >= 1
```

On provider loss and self-heal:

```text
delta(verify_total{result="missing"}) >= 1
delta(reuploads_total)                >= 1
```

No label may carry a host id, device id, session id, attachment reference,
object id, provider key or URL. Counters are process-lifetime; restarting the
Host resets them, so the harness snapshots per Host incarnation.

If the endpoint exists but none of the expected families is present, the
harness records `host_metrics=BLOCKED` with a clear reason rather than
silently passing. That is intentional: an empty `/metrics` is not evidence.
