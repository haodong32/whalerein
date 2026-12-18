# Access operations runbook

Copy-paste procedures referenced by [deployment operations](../deploy.md).

## Correlate an operator-held IP with a record

Relate an operator-held IP (for example from a firewall or load-balancer log) to a record by computing the same reference as Access (Python 3). Pass the base64 master key, the
`client_ref_window` from the record and the candidate address, then search the
Access logs for the printed value.

```python
import base64, hashlib, hmac, sys
key = base64.b64decode(sys.argv[1])
window, address = sys.argv[2], sys.argv[3]
digest = hmac.new(key, f"whalerein/client/v1\n{window}\n{address}".encode(),
                  hashlib.sha256).hexdigest()
print("c1_" + digest[:32])
```

The raw address never appears in the Access logs.

## Monitor the requests table

Table growth follows unique control commands, not payloads.

```sql
SELECT (SELECT COALESCE(SUM(pgsize), 0) FROM dbstat
        WHERE name = 'requests'
           OR name IN (SELECT name FROM sqlite_master
                       WHERE type = 'index' AND tbl_name = 'requests'))
           AS table_and_index_bytes,
       count(*) FILTER (WHERE command_id <> '') AS command_rows,
       count(*) FILTER (WHERE command_id = '') AS bodyless_query_rows,
       count(*) FILTER (WHERE request_body <> x'' OR result_body <> x'') AS rows_with_bodies,
       count(*) FILTER (WHERE client_lease_state = 'expired') AS expired_client_leases
FROM requests;
```

`dbstat` reports the allocated page bytes of the `requests` table and its
indexes. If the operator's SQLite build omits the optional `dbstat` virtual
table, `PRAGMA page_count` and `PRAGMA page_size` report whole-database bytes
instead.
