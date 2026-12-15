package store

import "encoding/json"

// jsonList encodes identifiers for SQLite's json_each, the portable way to
// bind a variable-length IN list without building SQL text.
func jsonList(values []string) string {
	encoded, err := json.Marshal(values)
	if err != nil {
		// A []string always marshals; keep the caller's query from binding a
		// non-JSON value if that ever changes.
		return "[]"
	}
	return string(encoded)
}
