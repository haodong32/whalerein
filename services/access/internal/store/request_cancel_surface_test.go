package store_test

import (
	"database/sql"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// TestSQLiteRequestsSchemaDropsTheRetiredCancelSurface pins the hard cut: the
// push-cancel bookkeeping columns and their partial index no longer exist, so a
// rebuilt node database cannot silently resurrect the retired surface.
func TestSQLiteRequestsSchemaDropsTheRetiredCancelSurface(t *testing.T) {
	_, db := storetest.NewSQLite(t)
	raw, err := sql.Open("sqlite", db.SQLitePath)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()

	rows, err := raw.Query(`SELECT name FROM pragma_table_info('requests')`)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = rows.Close() }()
	columns := map[string]bool{}
	for rows.Next() {
		var name string
		if err := rows.Scan(&name); err != nil {
			t.Fatal(err)
		}
		columns[name] = true
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	for _, retired := range []string{"cancel_pending", "cancel_published_at", "cancel_attempts"} {
		if columns[retired] {
			t.Fatalf("retired cancel column %q is still in the requests schema", retired)
		}
	}
	if !columns["client_lease_state"] {
		t.Fatal("lease state column missing from the requests schema")
	}

	var indexes int
	if err := raw.QueryRow(`SELECT count(*) FROM pragma_index_list('requests') WHERE name = 'requests_cancel_pending'`).Scan(&indexes); err != nil {
		t.Fatal(err)
	}
	if indexes != 0 {
		t.Fatalf("retired cancel index still present (%d)", indexes)
	}
}
