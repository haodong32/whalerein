//go:build unix

package payload

import (
	"context"
	"errors"
	"path/filepath"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// A duplicate payload reservation on the real SQLite runtime must report the
// typed payload duplicate error, not the raw storage conflict.
func TestReserveDuplicateOnSQLiteReturnsTypedDuplicate(t *testing.T) {
	ctx := context.Background()
	database, err := store.Open(ctx, filepath.Join(t.TempDir(), "access.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer database.Close()
	if err := database.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	now := time.Unix(1_700_000_000, 0).UTC()
	service := newTestService(t, database, testConfig(t.TempDir()), now)
	input := ReserveInput{
		ObjectID: "0123456789abcdef0123456789abcdef",
		HostID:   "host-1", DeviceID: "device-1", ChannelID: "channel-1",
		RequestID: "request-1", Purpose: "result", Length: 16,
		Digest: digestOf([]byte("ciphertext")), ParentDeadline: now.Add(10 * time.Minute),
	}
	if _, err := service.Reserve(ctx, input); err != nil {
		t.Fatalf("first reserve: %v", err)
	}
	_, err = service.Reserve(ctx, input)
	if !errors.Is(err, ErrDuplicate) {
		t.Fatalf("duplicate reserve error = %v, want ErrDuplicate", err)
	}
	if errors.Is(err, store.ErrPayloadDuplicate) || errors.Is(err, store.ErrConflict) {
		t.Fatalf("leaked storage classification: %v", err)
	}
}
