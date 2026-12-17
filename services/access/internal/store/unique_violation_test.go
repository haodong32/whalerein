package store

import (
	"errors"
	"testing"
)

// SQLite has no pgconn.PgError. The normalized ErrConflict keeps the driver
// message so uniqueness classification can still distinguish duplicate keys
// from other constraint failures.
func TestIsUniqueViolationRecognizesNormalizedSQLiteConstraint(t *testing.T) {
	duplicate := normalizeSQLiteError(errors.New("constraint failed: UNIQUE constraint failed: temporary_ciphertext_objects.object_id (1555)"))
	if !isUniqueViolation(duplicate) {
		t.Fatalf("SQLite unique violation was not recognized: %v", duplicate)
	}
	if !isUniqueViolation(errors.New("constraint failed: UNIQUE constraint failed: temporary_ciphertext_objects.object_id (1555)")) {
		t.Fatal("raw SQLite unique violation was not recognized")
	}
	other := normalizeSQLiteError(errors.New("constraint failed: NOT NULL constraint failed: foo.bar"))
	if isUniqueViolation(other) {
		t.Fatalf("non-unique constraint was misclassified: %v", other)
	}
	if isUniqueViolation(ErrConflict) {
		t.Fatal("bare ErrConflict without the SQLite unique spelling was misclassified")
	}
}
