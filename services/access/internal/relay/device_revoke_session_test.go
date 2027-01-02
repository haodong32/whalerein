package relay

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// newSessionOnlyRelayService wires the relay over the real SQLite store and
// local payload backend with one migrated session-only pair: a ready external
// enrollment plus a live managed device session, and deliberately no local
// grants or devices row. Host signatures are accepted by the package fakeAuth
// while the grant authority reads the real store.
func newSessionOnlyRelayService(t *testing.T) (*Service, *store.Store, *fakeAuth, store.DeviceSession, time.Time) {
	t.Helper()
	ctx := context.Background()
	db, _ := storetest.NewSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	const (
		workspace = "ws-mig"
		hostID    = "host-1"
		deviceID  = "device-1"
	)
	operation := store.ExternalOperation{
		OperationID: "op-" + hostID, AuthorizationID: "auth-op-" + hostID,
		Purpose: "host_enrollment", WorkspaceID: workspace, RegionID: "region",
		HostID: hostID, PayloadDigest: []byte{1}, EnrollmentRevision: "1",
		State: "operation_committed",
	}
	if _, _, _, err := db.EnrollHost(ctx, operation, store.ExternalEnrollment{
		HostID: hostID, WorkspaceID: workspace, EnrollmentRevision: "1",
		State: "enrollment_pending", HostSigningPublicKey: bytes.Repeat([]byte{3}, 32),
		HostPqPublicKey: bytes.Repeat([]byte{1}, 32),
	}); err != nil {
		t.Fatalf("enroll host: %v", err)
	}
	if _, err := db.EnsureHost(ctx, hostID); err != nil {
		t.Fatalf("ensure host: %v", err)
	}
	if _, advanced, err := db.MarkEnrollmentReady(ctx, hostID, now); err != nil || !advanced {
		t.Fatalf("mark enrollment ready: advanced=%v err=%v", advanced, err)
	}
	session := store.DeviceSession{
		ID: "session-1", WorkspaceID: workspace, RegionID: "region", DeviceID: deviceID,
		KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
		CredentialHash: bytes.Repeat([]byte{9}, 32), Revision: 1, ExpiresAt: now.Add(time.Hour),
	}
	if err := db.AdmitDeviceSession(ctx, session, now); err != nil {
		t.Fatalf("admit device session: %v", err)
	}
	storage, err := payload.New(payload.Dependencies{Store: db, Config: payload.Config{
		Enabled: true, RootDir: t.TempDir(), NodeID: "node-1",
		MaxObjectBytes: 1 << 20, MaxHostBytes: 4 << 20, MaxNodeBytes: 8 << 20,
		MaxObjects: 10, MaxActiveUploads: 4, FreeSpaceReserveBytes: 1,
		Retention: time.Hour, CleanupInterval: time.Minute, CleanupBatch: 10,
		UploadTimeout: 5 * time.Second, ReadTimeout: 5 * time.Second,
	}})
	if err != nil {
		t.Fatalf("payload service: %v", err)
	}
	authority := &fakeAuth{}
	service, err := New(Dependencies{
		Auth: authority, Store: db, Payloads: storage,
		Config: Config{
			Enabled: true, NodeID: "node-1", Retention: time.Hour,
			UploadTimeout: 5 * time.Second, ReadTimeout: 5 * time.Second,
		},
	})
	if err != nil {
		t.Fatalf("relay service: %v", err)
	}
	return service, db, authority, session, now
}

// TestRevokeDeviceFencesSessionOnlyCiphertext proves a global device revocation
// stops the session-only fallback from releasing ciphertext to either the Host
// or the Device bearer, and that the session-only object becomes stale for the
// cleanup sweep. The same fetch succeeds while the session is live.
func TestRevokeDeviceFencesSessionOnlyCiphertext(t *testing.T) {
	ctx := context.Background()
	service, db, authority, session, now := newSessionOnlyRelayService(t)
	body := []byte("session-only ciphertext")
	digest := sha256.Sum256(body)
	signedAt := time.Now().UnixMilli()
	reserved, err := service.Reserve(ctx, ReserveRequest{
		RelayVersion: Epoch, HostID: "host-1", DeviceID: "device-1",
		ChannelID:       "channel-1",
		Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_ATTACHMENT_PART,
		PartID:          "part-1",
		AttachmentScope: "conversation-1",
		CiphertextBytes: uint64(len(body)), SHA256: digest[:],
		ExpiresAtUnixMs: now.Add(5 * time.Minute).UnixMilli(),
		SignedAtUnixMs:  signedAt, Signature: []byte("signed"),
	})
	if err != nil {
		t.Fatalf("reserve session-only attachment: %v", err)
	}
	request := ObjectRequest{
		ObjectID: reserved.ObjectID, RelayVersion: Epoch,
		SignedAtUnixMs: signedAt, Signature: []byte("signed"),
	}
	target, err := service.PrepareUpload(ctx, UploadRequest{
		ObjectRequest: request, ContentLength: int64(len(body)), HasContentLength: true,
	})
	if err != nil {
		t.Fatalf("prepare upload: %v", err)
	}
	if err := service.Upload(ctx, target, bytes.NewReader(body)); err != nil {
		t.Fatalf("upload: %v", err)
	}
	if _, err := service.Finish(ctx, FinishRequest{
		ObjectRequest: request, CiphertextBytes: uint64(len(body)), SHA256: digest[:],
	}); err != nil {
		t.Fatalf("finish: %v", err)
	}
	// While the managed session is live both the Host-signed path and the
	// Device-bearer path can read the ciphertext.
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: session.ID, ExpiresAt: session.ExpiresAt}
	read := func(req ObjectRequest) error {
		result, err := service.Fetch(ctx, req)
		if err == nil {
			_ = result.Body.Close()
		}
		return err
	}
	if err := read(request); err != nil {
		t.Fatalf("Host fetch before revocation = %v", err)
	}
	deviceRequest := request
	deviceRequest.BearerToken = "session-permit"
	if err := read(deviceRequest); err != nil {
		t.Fatalf("Device fetch before revocation = %v", err)
	}

	hosts, exists, err := db.RevokeDeviceGrants(ctx, "device-1", now.Add(time.Second))
	if err != nil || !exists {
		t.Fatalf("RevokeDeviceGrants hosts=%v exists=%v err=%v; want exists true", hosts, exists, err)
	}
	if err := read(request); !errors.Is(err, ErrForbidden) {
		t.Fatalf("Host fetch after device revocation = %v, want ErrForbidden", err)
	}
	if err := read(deviceRequest); !errors.Is(err, ErrForbidden) {
		t.Fatalf("Device fetch after device revocation = %v, want ErrForbidden", err)
	}
	stale, err := db.StalePayloadScopes(ctx, 20)
	if err != nil {
		t.Fatalf("StalePayloadScopes: %v", err)
	}
	found := false
	for _, object := range stale {
		if object.ObjectID == reserved.ObjectID {
			found = true
		}
	}
	if !found {
		t.Fatal("session-only ciphertext object was not classified stale after device revocation")
	}
}
