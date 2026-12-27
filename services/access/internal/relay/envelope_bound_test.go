package relay

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/auth"
)

func newEnvelopeService(t *testing.T, backend *fakeBackend, now *time.Time, envelope uint64) (*Service, *fakeAuth, *fakeStore) {
	t.Helper()
	authority, metadata, _ := newFakes()
	if backend.mode == "" {
		backend.mode = BackendS3
	}
	service, err := New(Dependencies{
		Auth: authority, Store: metadata, Backend: backend,
		Quota: newFakeObjectQuota(), Meter: &fakeTrafficMeter{},
		Config: Config{
			Enabled: true, Backend: string(backend.mode), NodeID: "node-1", OwnerID: "owner-1",
			Retention: 30 * time.Minute, UploadTimeout: 30 * time.Second, ReadTimeout: time.Minute,
			PresignTTL: 10 * time.Minute, MaxInflightObjects: 2, EnvelopeBytes: envelope,
		},
		Now: func() time.Time { return *now },
	})
	if err != nil {
		t.Fatal(err)
	}
	return service, authority, metadata
}

// WIRE's relay body-budget table requires every resolved ciphertext object to
// fit one logical transport envelope. A default-profile deployment aligns the
// envelope with the object limit (16 MiB), but a compact or overridden profile
// can be smaller; the relay must still reject a reservation or fetch above the
// negotiated envelope instead of storing/serving a body no receiver can accept.
func TestReserveRefusesCiphertextAboveTransportEnvelope(t *testing.T) {
	now := testNow
	backend := &fakeBackend{mode: BackendS3}
	service, authority, metadata := newEnvelopeService(t, backend, &now, 1024)
	metadata.grant = testGrant()
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "session-1"}

	request := validS3ReserveRequest()
	request.CiphertextBytes = 1025
	request.PartIntents = []PartIntent{{Number: 1, Bytes: 1025, MD5: partMD5(1)}}
	if _, err := service.Reserve(context.Background(), request); !errors.Is(err, ErrTooLarge) {
		t.Fatalf("oversized reservation error = %v, want ErrTooLarge", err)
	}
	if backend.reserveCalls != 0 {
		t.Fatalf("oversized reservation reached the backend: calls=%d", backend.reserveCalls)
	}
}

func TestReserveAcceptsCiphertextAtTransportEnvelope(t *testing.T) {
	now := testNow
	backend := &fakeBackend{mode: BackendS3}
	service, authority, metadata := newEnvelopeService(t, backend, &now, 1024)
	metadata.grant = testGrant()
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "session-1"}

	request := validS3ReserveRequest()
	request.CiphertextBytes = 1024
	request.PartIntents = []PartIntent{{Number: 1, Bytes: 1024, MD5: partMD5(1)}}
	if _, err := service.Reserve(context.Background(), request); err != nil {
		t.Fatalf("at-envelope reservation refused: %v", err)
	}
	if backend.reserveCalls != 1 {
		t.Fatalf("reserve calls = %d, want 1", backend.reserveCalls)
	}
}

func TestFetchRefusesResolvedCiphertextAboveTransportEnvelope(t *testing.T) {
	now := testNow
	backend := &fakeBackend{mode: BackendS3, plan: DownloadPlan{
		URL: "https://provider.example/object", ExpiresAt: testNow.Add(time.Minute),
	}}
	service, authority, metadata := newEnvelopeService(t, backend, &now, 1024)
	metadata.grant = testGrant()
	object := testObject()
	object.Backend = string(BackendS3)
	object.Length = 1025
	metadata.objects[object.ObjectID] = object
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "session-1"}

	if _, err := service.Fetch(context.Background(), s3FetchRequest(object.ObjectID)); !errors.Is(err, ErrTooLarge) {
		t.Fatalf("oversized fetch error = %v, want ErrTooLarge", err)
	}
	if backend.planCalls != 0 {
		t.Fatalf("oversized object reached the provider plan: calls=%d", backend.planCalls)
	}
}
