//go:build acceptance

package acceptance

import (
	"context"
	"database/sql"
	"testing"
	"time"
)

// TestRequestMetadataRetentionPolicy pins the database-capacity policy:
//
//   - disposable query/handshake records (`command_id = ”`, kind 1/2) are
//     deleted in bounded batches after expiry, and expired bodies are cleared;
//   - command deduplication records (`command_id <> ”`) are deliberately
//     retained even after expiry. Deleting them would allow a restored,
//     retried or replayed command to execute twice, so unbounded growth of
//     those small metadata rows is the safe trade-off. See docs/deploy.md.
func TestRequestMetadataRetentionPolicy(t *testing.T) {
	s := newStack(t)
	queryID := uniqueID("accept-retention-query")
	commandRequest := uniqueID("accept-retention-command")
	commandID := uniqueID("accept-retention-command-id")
	// Query metadata is pruned only outside the 24-hour retention window, so
	// this row must be older than that cutoff.
	expired := time.Now().Add(-25 * time.Hour)
	s.withStoppedDatabase(t, func(db *sql.DB) {
		insertRequest(t, db, s.hostID, s.devices[0], queryID, "", 2, "succeeded", expired, "none", []byte("query-body"), []byte("query-result"))
		insertRequest(t, db, s.hostID, s.devices[0], commandRequest, commandID, 3, "succeeded", expired, "none", []byte("command-body"), []byte("command-result"))
	})

	// Access runs one cleanup pass at startup, so a restart avoids waiting for
	// the configured one-minute interval. The result is read with Access
	// stopped, because the host must not share the live WAL database.
	for attempt := 0; attempt < 3; attempt++ {
		restart(t, s.restartAccess)
		waitReady(t, s.accessURL)
		var queryRows int
		var bodiesCleared int
		var requestBody, resultBody []byte
		var commandRows int
		s.withStoppedDatabase(t, func(db *sql.DB) {
			if err := db.QueryRowContext(context.Background(), "SELECT count(*) FROM requests WHERE request_id=$1", queryID).Scan(&queryRows); err != nil {
				t.Fatalf("count query metadata: %v", err)
			}
			if err := db.QueryRowContext(context.Background(), `
				SELECT bodies_cleared, request_body, result_body
				FROM requests WHERE request_id=$1`, commandRequest).Scan(&bodiesCleared, &requestBody, &resultBody); err != nil {
				t.Fatalf("read retained command dedupe row: %v", err)
			}
			if err := db.QueryRowContext(context.Background(), "SELECT count(*) FROM requests WHERE command_id=$1", commandID).Scan(&commandRows); err != nil {
				t.Fatalf("count retained command records: %v", err)
			}
		})
		if queryRows != 0 {
			t.Logf("cleanup pass %d left %d query rows", attempt+1, queryRows)
			continue
		}
		if bodiesCleared == 0 || len(requestBody) != 0 || len(resultBody) != 0 {
			t.Fatalf("expired command bodies were not cleared: cleared=%d body=%q result=%q", bodiesCleared, requestBody, resultBody)
		}
		if commandRows != 1 {
			t.Fatalf("command dedupe rows = %d, want the row retained exactly once", commandRows)
		}
		return
	}
	t.Fatalf("expired query metadata %s was not cleaned up after three startup passes", queryID)
}
