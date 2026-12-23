package store

import (
	"context"
	"errors"
	"testing"
	"time"
)

// TestSQLiteValueConversionsCoversEveryDynamicType exercises the untyped-value
// normalizers the SQLite adapter uses for every row and argument. The adapter
// accepts exactly the dynamic types modernc.org/sqlite produces, so each branch
// is part of the storage contract rather than incidental code.
func TestSQLiteValueConversionsCoversEveryDynamicType(t *testing.T) {
	if got := stringValue(nil); got != "" {
		t.Fatalf("stringValue(nil) = %q", got)
	}
	if got := stringValue([]byte("bytes")); got != "bytes" {
		t.Fatalf("stringValue([]byte) = %q", got)
	}
	if got := stringValue(42); got != "42" {
		t.Fatalf("stringValue(int) = %q", got)
	}

	for _, tc := range []struct {
		value any
		want  int64
	}{
		{int64(1), 1}, {int(2), 2}, {int32(3), 3}, {uint64(4), 4},
		{float64(5), 5}, {true, 1}, {false, 0}, {"6", 6}, {nil, 0}, {struct{}{}, 0},
	} {
		if got := intValue(tc.value); got != tc.want {
			t.Fatalf("intValue(%T %v) = %d, want %d", tc.value, tc.value, got, tc.want)
		}
	}
	if got := uintValue(-1); got != 0 {
		t.Fatalf("uintValue(-1) = %d", got)
	}
	if got := uintValue(7); got != 7 {
		t.Fatalf("uintValue(7) = %d", got)
	}
	for _, tc := range []struct {
		value any
		want  float64
	}{
		{float64(1.5), 1.5}, {int64(2), 2}, {"3.5", 3.5}, {nil, 0}, {4, 4},
	} {
		if got := floatValue(tc.value); got != tc.want {
			t.Fatalf("floatValue(%T) = %v, want %v", tc.value, got, tc.want)
		}
	}
	for _, tc := range []struct {
		value any
		want  bool
	}{
		{true, true}, {false, false}, {int64(1), true}, {int64(0), false},
		{1, true}, {0, false}, {"1", true}, {"TRUE", true}, {"0", false},
		{[]byte("1"), true}, {[]byte("true"), true}, {[]byte("no"), false}, {3.5, false},
	} {
		if got := boolValue(tc.value); got != tc.want {
			t.Fatalf("boolValue(%T %v) = %t, want %t", tc.value, tc.value, got, tc.want)
		}
	}

	now := time.Now().UTC().Truncate(time.Millisecond)
	for _, tc := range []struct {
		value any
		want  time.Time
		ok    bool
	}{
		{now, now, true},
		{now.UnixMilli(), time.UnixMilli(now.UnixMilli()).UTC(), true},
		{int(now.UnixMilli()), time.UnixMilli(now.UnixMilli()).UTC(), true},
		{float64(now.UnixMilli()), time.UnixMilli(now.UnixMilli()).UTC(), true},
		{[]byte(now.Format(time.RFC3339Nano)), now, true},
		{now.Format(time.RFC3339Nano), now, true},
		{"2026-12-23 10:00:00", time.Date(2026, 12, 23, 10, 0, 0, 0, time.UTC), true},
		{"", time.Time{}, false},
		{"not-a-time", time.Time{}, false},
		{nil, time.Time{}, false},
		{struct{}{}, time.Time{}, false},
	} {
		got, ok := timeValue(tc.value)
		if ok != tc.ok || (ok && !got.Equal(tc.want)) {
			t.Fatalf("timeValue(%T %v) = %v,%t want %v,%t", tc.value, tc.value, got, ok, tc.want, tc.ok)
		}
	}

	// assignValue covers each destination shape and the reflection fallback for
	// aliases and pointers.
	var text string
	var raw []byte
	var when time.Time
	var optional *time.Time
	var number int64
	var unsigned uint64
	var flag bool
	var anything any
	if err := assignValues([]any{&anything, &text, &raw, &when, &optional, &number, &unsigned, &flag},
		[]any{"any", []byte("text"), "bytes", now.UnixMilli(), nil, int64(9), int64(10), int64(1)}); err != nil {
		t.Fatalf("assignValues: %v", err)
	}
	if anything != "any" || text != "text" || string(raw) != "bytes" || !when.Equal(now) ||
		optional != nil || number != 9 || unsigned != 10 || !flag {
		t.Fatalf("assigned values: %v %q %q %v %v %d %d %t",
			anything, text, raw, when, optional, number, unsigned, flag)
	}
	type aliasString string
	type aliasBytes []byte
	var alias aliasString
	var bytesAlias aliasBytes
	if err := assignValues([]any{&alias, &bytesAlias}, []any{"alias", []byte("bytes")}); err != nil {
		t.Fatalf("alias assignments: %v", err)
	}
	if string(alias) != "alias" || string(bytesAlias) != "bytes" {
		t.Fatalf("alias values = %q %q", alias, bytesAlias)
	}
	if err := assignValues([]any{&optional}, []any{now.UnixMilli()}); err != nil {
		t.Fatalf("pointer timestamp: %v", err)
	}
	if optional == nil || !optional.Equal(now) {
		t.Fatalf("pointer timestamp = %v", optional)
	}
	if err := assignValues([]any{&optional}, []any{nil}); err != nil || optional != nil {
		t.Fatalf("nil pointer timestamp = %v, %v", optional, err)
	}
	if err := assignValues([]any{&number}, []any{"not"}); err != nil {
		t.Fatalf("string into int: %v", err)
	}
	if number != 0 {
		t.Fatalf("unparseable int = %d", number)
	}
	if err := assignValues([]any{new(struct{})}, []any{1}); err == nil {
		t.Fatal("unsupported destination accepted")
	}
	if err := assignValues([]any{&when}, []any{"garbage"}); err == nil {
		t.Fatal("non-timestamp accepted into time.Time")
	}
	if err := assignValues([]any{&text}, []any{"a", "b"}); err == nil {
		t.Fatal("column count mismatch accepted")
	}
	// Pointer-to-pointer destinations use the reflection fallback.
	var pointer *string
	if err := assignValues([]any{&pointer}, []any{"value"}); err != nil {
		t.Fatalf("pointer-to-pointer assignment: %v", err)
	}
	if pointer == nil || *pointer != "value" {
		t.Fatalf("pointer-to-pointer value = %v", pointer)
	}
	if err := assignValues([]any{&pointer}, []any{nil}); err != nil || pointer != nil {
		t.Fatalf("nil pointer-to-pointer = %v, %v", pointer, err)
	}
	if err := assignValues([]any{&optional}, []any{"garbage"}); err == nil {
		t.Fatal("non-timestamp accepted into *time.Time")
	}
	// Aliased scalar and slice destinations use the typed reflection branches.
	type aliasBool bool
	type aliasInt int32
	type aliasUint uint32
	type aliasFloat float64
	var aliasFlag aliasBool
	var aliasNumber aliasInt
	var aliasUnsigned aliasUint
	var aliasFloatValue aliasFloat
	if err := assignValues([]any{&aliasFlag, &aliasNumber, &aliasUnsigned, &aliasFloatValue},
		[]any{int64(1), int64(-2), int64(3), float64(4.5)}); err != nil {
		t.Fatalf("alias scalar assignments: %v", err)
	}
	if !bool(aliasFlag) || int32(aliasNumber) != -2 || uint32(aliasUnsigned) != 3 || float64(aliasFloatValue) != 4.5 {
		t.Fatalf("alias scalars = %t %d %d %v", aliasFlag, aliasNumber, aliasUnsigned, aliasFloatValue)
	}

	// normalizeArg maps Go values to the exact SQLite bind types.
	var nilTime *time.Time
	normalized := normalizeArgs([]any{
		time.Second, now, &now, nilTime, true, false, uint64(1) << 63, uint64(5),
		uint32(6), float32(1.5), []any{time.Second, []string{"a"}}, []string{"b"}, "plain",
	})
	if normalized[0] != int64(1000) || normalized[1] != now.UnixMilli() || normalized[2] != now.UnixMilli() {
		t.Fatalf("normalized time arguments = %v", normalized[:3])
	}
	if normalized[3] != nil || normalized[4] != int64(1) || normalized[5] != int64(0) {
		t.Fatalf("normalized pointer/bool arguments = %v", normalized[3:6])
	}
	if normalized[6] != int64(^uint64(0)>>1) || normalized[7] != int64(5) || normalized[8] != int64(6) {
		t.Fatalf("normalized integer arguments = %v", normalized[6:9])
	}
	if normalized[9] != float64(1.5) {
		t.Fatalf("normalized float32 = %v", normalized[9])
	}
	nested, ok := normalized[10].([]any)
	if !ok || len(nested) != 2 || nested[0] != int64(1000) {
		t.Fatalf("normalized nested slice = %#v", normalized[10])
	}
	stringsSlice, ok := normalized[11].([]any)
	if !ok || len(stringsSlice) != 1 || stringsSlice[0] != "b" {
		t.Fatalf("normalized string slice = %#v", normalized[11])
	}
	if normalized[12] != "plain" {
		t.Fatalf("normalized default = %v", normalized[12])
	}

	// normalizeSQLiteError folds driver spellings into the storage sentinels.
	for _, tc := range []struct {
		message string
		want    error
	}{
		{"database is locked", ErrUnavailable},
		{"database table is locked", ErrUnavailable},
		{"busy", ErrUnavailable},
		{"database or disk is full", ErrStorageFull},
		{"disk I/O error", ErrStorageFull},
		{"database disk image is malformed", ErrCorrupt},
		{"file is not a database", ErrCorrupt},
		{"UNIQUE constraint failed: hosts.host_id", ErrConflict},
		{"constraint failed", ErrConflict},
	} {
		err := normalizeSQLiteError(errors.New(tc.message))
		if !errors.Is(err, tc.want) {
			t.Fatalf("normalizeSQLiteError(%q) = %v, want %v", tc.message, err, tc.want)
		}
	}
	if err := normalizeSQLiteError(nil); err != nil {
		t.Fatalf("normalizeSQLiteError(nil) = %v", err)
	}
	other := errors.New("syntax error")
	if got := normalizeSQLiteError(other); !errors.Is(got, other) {
		t.Fatalf("normalizeSQLiteError(other) = %v", got)
	}
}

// TestSQLiteOpenRejectsNonPathInputs covers the startup validation that keeps a
// network DSN from being treated as a local database.
func TestSQLiteOpenRejectsNonPathInputs(t *testing.T) {
	ctx := context.Background()
	if _, err := Open(ctx, ""); err == nil {
		t.Fatal("empty database path accepted")
	}
	if _, err := Open(ctx, "postgres://access@db/access"); err == nil {
		t.Fatal("network DSN accepted")
	}
	if _, err := Open(ctx, t.TempDir()); err == nil {
		t.Fatal("directory path accepted")
	}
}
