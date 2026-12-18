package store_test

import (
	"bytes"
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// A refreshed Cloud pairing authorization follows the same scope row. The
// stored window must extend to the newer authorization, never shorten it, and
// must not move when a different Host claims the same hash.
func TestUpsertPairingTokenExtendsOnlyTheMatchingHostWindow(t *testing.T) {
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	hash := append([]byte{1}, bytes.Repeat([]byte{7}, 32)...)

	if err := s.UpsertPairingToken(ctx, hash, "host-a", now.Add(time.Minute), now); err != nil {
		t.Fatalf("initial upsert: %v", err)
	}
	if err := s.UpsertPairingToken(ctx, hash, "host-a", now.Add(5*time.Minute), now.Add(time.Second)); err != nil {
		t.Fatalf("extend upsert: %v", err)
	}
	token, err := s.PairingTokenByHash(ctx, hash)
	if err != nil || !token.ExpiresAt.Equal(now.Add(5*time.Minute)) {
		t.Fatalf("extended token = %+v, err=%v", token, err)
	}
	if err := s.UpsertPairingToken(ctx, hash, "host-a", now.Add(30*time.Second), now.Add(2*time.Second)); err != nil {
		t.Fatalf("shorter upsert: %v", err)
	}
	if err := s.UpsertPairingToken(ctx, hash, "host-b", now.Add(time.Hour), now.Add(3*time.Second)); err != nil {
		t.Fatalf("foreign host upsert: %v", err)
	}
	stored, err := s.PairingTokenByHash(ctx, hash)
	if err != nil || stored.HostID != "host-a" || !stored.ExpiresAt.Equal(now.Add(5*time.Minute)) {
		t.Fatalf("token after shorter/foreign upserts = %+v, err=%v", stored, err)
	}
}
