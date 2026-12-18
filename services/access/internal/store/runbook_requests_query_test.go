package store

import (
	"context"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

var runbookSQLBlock = regexp.MustCompile("(?s)```sql\\r?\\n(.*?)```")

// TestRunbookRequestsQueryMatchesSchema executes the operator requests-table
// query from docs/operations/access-runbook.md against the migrated schema so
// a stale column name cannot ship again.
func TestRunbookRequestsQueryMatchesSchema(t *testing.T) {
	path := filepath.Join("..", "..", "..", "..", "docs", "operations", "access-runbook.md")
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read access runbook: %v", err)
	}
	var query string
	for _, match := range runbookSQLBlock.FindAllStringSubmatch(string(raw), -1) {
		if strings.Contains(match[1], "FROM requests") {
			query = strings.TrimSpace(match[1])
			break
		}
	}
	if query == "" {
		t.Fatal("access runbook has no SQL query over the requests table")
	}

	ctx := context.Background()
	data, err := Open(ctx, filepath.Join(t.TempDir(), "access.db"))
	if err != nil {
		t.Fatalf("open sqlite: %v", err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatalf("migrate sqlite: %v", err)
	}
	const seed = `
INSERT INTO requests(request_id, host_id, device_id, command_id, kind, status, expires_at, request_body, result_body, client_lease_state) VALUES
  ('command-1', 'host', 'device', 'cmd-1', 3, 'succeeded', 1000, x'0102', x'', 'live'),
  ('command-2', 'host', 'device', 'cmd-2', 3, 'succeeded', 1000, x'', x'', 'expired'),
  ('query-1', 'host', 'device', '', 1, 'succeeded', 1000, x'', x'', 'live')`
	if _, err := data.db.Exec(ctx, seed); err != nil {
		t.Fatalf("seed requests: %v", err)
	}

	rows, err := data.db.Query(ctx, query)
	if err != nil {
		t.Fatalf("runbook query failed: %v", err)
	}
	defer rows.Close()
	if !rows.Next() {
		t.Fatal("runbook query returned no row")
	}
	var tableBytes, commandRows, bodylessQueryRows, rowsWithBodies, expiredLeases int64
	if err := rows.Scan(&tableBytes, &commandRows, &bodylessQueryRows, &rowsWithBodies, &expiredLeases); err != nil {
		t.Fatalf("scan runbook query: %v", err)
	}
	if rows.Next() {
		t.Fatal("runbook query returned more than one aggregate row")
	}
	if err := rows.Err(); err != nil {
		t.Fatalf("iterate runbook query: %v", err)
	}
	if tableBytes <= 0 {
		t.Fatalf("table_and_index_bytes = %d, want positive", tableBytes)
	}
	if commandRows != 2 || bodylessQueryRows != 1 || rowsWithBodies != 1 || expiredLeases != 1 {
		t.Fatalf("counts = command:%d bodyless:%d bodies:%d expired:%d, want 2/1/1/1",
			commandRows, bodylessQueryRows, rowsWithBodies, expiredLeases)
	}
}
