package relay

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// replayingAuth models the durable replay guard: one signature is accepted at
// most once until the relay releases it after a provably effect-free failure.
type replayingAuth struct {
	*fakeAuth
	used     map[string]bool
	releases int
}

func newReplayingAuth() *replayingAuth {
	return &replayingAuth{fakeAuth: &fakeAuth{}, used: map[string]bool{}}
}

func (r *replayingAuth) AuthenticateRelayRequest(ctx context.Context, purpose string, fields auth.RelayFields, signature []byte) error {
	key := purpose + "|" + string(signature)
	if r.used[key] {
		return auth.ErrUnauthorized
	}
	r.used[key] = true
	return r.fakeAuth.AuthenticateRelayRequest(ctx, purpose, fields, signature)
}

func (r *replayingAuth) ReleaseRelaySignature(_ context.Context, purpose string, _ auth.RelayFields, signature []byte) error {
	delete(r.used, purpose+"|"+string(signature))
	r.releases++
	return nil
}

func newRetryService(t *testing.T, backend *fakeBackend) (*Service, *replayingAuth, *fakeStore, *fakePayloads) {
	t.Helper()
	authority := newReplayingAuth()
	metadata := &fakeStore{objects: map[string]store.PayloadObject{}}
	payloads := &fakePayloads{}
	service, err := New(Dependencies{
		Auth: authority, Store: metadata, Payloads: payloads,
		Config: Config{
			Enabled: true, NodeID: "node-1", OwnerID: "owner-1",
			Retention: 10 * time.Minute, UploadTimeout: time.Minute,
		},
		Now: func() time.Time { return testNow },
	})
	if err != nil {
		t.Fatal(err)
	}
	service.backend = backend
	return service, authority, metadata, payloads
}

// TestReserveRetryAfterTransientStoreFailure proves the same signed reserve can
// be retried after a failure that produced no reservation. Authentication
// consumes the signature before the store transaction, so without a bounded
// release the Host's retry would be rejected as a replay.
func TestReserveRetryAfterTransientStoreFailure(t *testing.T) {
	backend := &fakeBackend{reserveErr: store.ErrUnavailable}
	service, authority, metadata, _ := newRetryService(t, backend)
	metadata.grant = testGrant()
	request := validReserveRequest()

	if _, err := service.Reserve(context.Background(), request); !errors.Is(err, store.ErrUnavailable) {
		t.Fatalf("transient reserve = %v, want store.ErrUnavailable", err)
	}
	if authority.releases != 1 {
		t.Fatalf("signature releases = %d, want 1", authority.releases)
	}

	backend.reserveErr = nil
	reservation, err := service.Reserve(context.Background(), request)
	if err != nil {
		t.Fatalf("retried reserve = %v, want success", err)
	}
	if reservation.ObjectID == "" {
		t.Fatalf("retried reservation = %+v", reservation)
	}
}

// TestReserveDefinitiveFailureKeepsReplayGuard proves a refusal that may have
// produced no object still does not release the signature, so a rejected
// request cannot be retried with the same proof.
func TestReserveDefinitiveFailureKeepsReplayGuard(t *testing.T) {
	backend := &fakeBackend{reserveErr: payload.ErrQuota}
	service, authority, metadata, _ := newRetryService(t, backend)
	metadata.grant = testGrant()
	request := validReserveRequest()

	if _, err := service.Reserve(context.Background(), request); !errors.Is(err, ErrQuota) {
		t.Fatalf("quota reserve = %v, want ErrQuota", err)
	}
	if authority.releases != 0 {
		t.Fatalf("definitive failure released %d signatures", authority.releases)
	}
	if _, err := service.Reserve(context.Background(), request); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("replayed reserve = %v, want ErrUnauthorized", err)
	}
}
