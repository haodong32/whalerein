package relay

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// newAccessHTTPQuotaService builds an access-http relay service whose bytes
// flow through this node (and therefore belong to the relay meter).
func newAccessHTTPQuotaService(t *testing.T, quota ObjectQuota, meter TrafficMeter, now *time.Time) (*Service, *fakeAuth, *fakeStore) {
	t.Helper()
	authority := &fakeAuth{}
	metadata := &fakeStore{objects: map[string]store.PayloadObject{}}
	service, err := New(Dependencies{
		Auth: authority, Store: metadata, Payloads: &fakePayloads{}, Quota: quota, Meter: meter,
		Config: Config{
			Enabled: true, Backend: string(BackendAccessHTTP), NodeID: "node-1", OwnerID: "owner-1",
			Retention: 30 * time.Minute, UploadTimeout: 30 * time.Second, ReadTimeout: time.Minute,
			PresignTTL: 10 * time.Minute, MaxInflightObjects: 2,
		},
		Now: func() time.Time { return *now },
	})
	if err != nil {
		t.Fatal(err)
	}
	return service, authority, metadata
}

// A relay quota block is enforced on the device WebSocket and Host authority
// routes, but access-http object transfers are relay-meter bytes too: a blocked
// workspace must not keep uploading or downloading through the object routes.
func TestAccessHTTPTransferRoutesRefuseRelayBlockedWorkspace(t *testing.T) {
	now := testNow
	resetAt := now.Add(10 * time.Minute)
	quota := newFakeObjectQuota()
	quota.block = &store.WorkspaceBlock{WorkspaceID: "workspace-1", Meter: "relay", Blocked: true, Until: resetAt}
	quota.blockMeter = "relay"
	service, authority, metadata := newAccessHTTPQuotaService(t, quota, &fakeTrafficMeter{}, &now)
	metadata.grant = testGrant()
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "session-1"}

	object := testObject()
	metadata.objects[object.ObjectID] = object

	fetch := ObjectRequest{ObjectID: object.ObjectID, RelayVersion: Epoch, BearerToken: "device-token"}
	_, err := service.Fetch(context.Background(), fetch)
	if !errors.Is(err, ErrRelayQuota) {
		t.Fatalf("fetch error = %v, want relay quota refusal", err)
	}
	var quotaErr *RelayQuotaError
	if !errors.As(err, &quotaErr) || !quotaErr.ResetAt.Equal(resetAt) {
		t.Fatalf("fetch refusal = %#v, want reset %v", err, resetAt)
	}

	_, err = service.PrepareUpload(context.Background(), UploadRequest{
		ObjectRequest: ObjectRequest{
			ObjectID: object.ObjectID, RelayVersion: Epoch,
			SignedAtUnixMs: testNow.UnixMilli(), Signature: []byte("signed"),
		},
		ContentLength: 4, HasContentLength: true,
	})
	if !errors.Is(err, ErrRelayQuota) {
		t.Fatalf("prepare upload error = %v, want relay quota refusal", err)
	}
}
