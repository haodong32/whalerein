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

// The relay verify route is Host-only (WIRE route table): a Device bearer may
// fetch or delete its own object but must not invoke the Host provider-backed
// existence/length check or consume the Host verify budget.
func TestVerifyRejectsDeviceBearer(t *testing.T) {
	backend := &fakeBackend{statFound: true, statLength: 4, statDigest: digestOf([]byte("body"))}
	service, authority, metadata := newBackendService(t, backend)
	object := testObject()
	metadata.grant = testGrant()
	metadata.objects[object.ObjectID] = object
	authority.identity = auth.Identity{DeviceID: object.DeviceID, SessionID: object.AppSession}

	err := service.Verify(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, BearerToken: "device-token",
	})
	if !errors.Is(err, ErrForbidden) {
		t.Fatalf("device-bearer verify = %v, want ErrForbidden", err)
	}
	if backend.statCalls != 0 {
		t.Fatalf("device-bearer verify reached the provider (%d stat calls)", backend.statCalls)
	}
}

func verifyRequest(object store.PayloadObject) ObjectRequest {
	return ObjectRequest{
		ObjectID:       object.ObjectID,
		RelayVersion:   Epoch,
		SignedAtUnixMs: testNow.UnixMilli(),
		Signature:      []byte("signed"),
	}
}

func TestVerifyUsesObjectSignatureAndExactLength(t *testing.T) {
	backend := &fakeBackend{statFound: true, statLength: 4, statDigest: digestOf([]byte("body"))}
	service, authority, metadata := newBackendService(t, backend)
	object := testObject()
	metadata.grant = testGrant()
	metadata.objects[object.ObjectID] = object
	request := verifyRequest(object)

	if err := service.Verify(context.Background(), request); err != nil {
		t.Fatal(err)
	}
	if len(authority.purposes) != 1 || authority.purposes[0] != auth.RelayAuthObject {
		t.Fatalf("verify signed with purposes %v", authority.purposes)
	}
	fields := authority.fields[0]
	if fields.RelayVersion != Epoch || fields.HostID != object.HostID ||
		fields.ObjectID != object.ObjectID || fields.SignedAtUnixMs != request.SignedAtUnixMs {
		t.Fatalf("verify signed fields = %+v", fields)
	}
	if backend.statCalls != 1 {
		t.Fatalf("stat calls = %d", backend.statCalls)
	}
	if backend.statRef.ObjectID != object.ObjectID || backend.statRef.HostID != object.HostID ||
		backend.statRef.DeviceID != object.DeviceID || backend.statRef.AppSession != object.AppSession ||
		backend.statRef.ChannelID != object.ChannelID || backend.statRef.Purpose != object.Purpose {
		t.Fatalf("stat ref = %+v", backend.statRef)
	}
}

func TestVerifyReportsMissingAndMismatchedObjects(t *testing.T) {
	cases := []struct {
		name    string
		found   bool
		length  int64
		statErr error
		state   string
		want    error
	}{
		{name: "missing", found: false, length: 4, want: ErrNotFound},
		{name: "short", found: true, length: 3, want: ErrContractMismatch},
		{name: "long", found: true, length: 5, want: ErrContractMismatch},
		{name: "provider unavailable", found: true, length: 4, statErr: ErrProviderUnavailable, want: ErrProviderUnavailable},
		{name: "reserved object", found: true, length: 4, state: store.PayloadReserved, want: ErrNotFound},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			backend := &fakeBackend{statFound: test.found, statLength: test.length, statErr: test.statErr}
			service, _, metadata := newBackendService(t, backend)
			object := testObject()
			if test.state != "" {
				object.State = test.state
			}
			metadata.grant = testGrant()
			metadata.objects[object.ObjectID] = object

			err := service.Verify(context.Background(), verifyRequest(object))
			if !errors.Is(err, test.want) {
				t.Fatalf("verify = %v, want %v", err, test.want)
			}
			if test.state != "" && backend.statCalls != 0 {
				t.Fatalf("unpublished object reached the backend (%d stat calls)", backend.statCalls)
			}
		})
	}
}

func TestVerifyRequiresHostSignatureAndLiveGrant(t *testing.T) {
	backend := &fakeBackend{statFound: true, statLength: 4, statDigest: digestOf([]byte("body"))}
	service, _, metadata := newBackendService(t, backend)
	object := testObject()
	metadata.grant = testGrant()
	metadata.objects[object.ObjectID] = object

	request := verifyRequest(object)
	request.Signature = nil
	if err := service.Verify(context.Background(), request); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("unsigned verify = %v, want ErrUnauthorized", err)
	}
	if backend.statCalls != 0 {
		t.Fatal("unsigned verify reached the backend")
	}

	// A revoked grant fences the reference before the provider is read.
	metadata.grant = store.AdmissionGrant{
		HostID: "host-1", DeviceID: "device-1", Active: false,
		GrantGeneration: 4, RevocationGeneration: 5, DeviceRevocationGeneration: 6,
	}
	if err := service.Verify(context.Background(), verifyRequest(object)); !errors.Is(err, ErrForbidden) {
		t.Fatalf("revoked verify = %v, want ErrForbidden", err)
	}
	if backend.statCalls != 0 {
		t.Fatal("revoked verify reached the backend")
	}
}

func TestVerifyIsDisabledWhenTheDirectoryIsDisabled(t *testing.T) {
	service, _, _, _ := newTestService(t, false)
	object := testObject()
	service.backend = &fakeBackend{statFound: true, statLength: 4, statDigest: digestOf([]byte("body"))}
	err := service.Verify(context.Background(), verifyRequest(object))
	if !errors.Is(err, ErrDisabled) {
		t.Fatalf("disabled verify = %v, want ErrDisabled", err)
	}
}
func TestVerifyFindsReadyObjectAndMissesAfterCancel(t *testing.T) {
	ctx := context.Background()
	db, _ := storetest.NewSQLite(t)
	if _, err := db.EnsureHost(ctx, "host-1"); err != nil {
		t.Fatal(err)
	}
	if err := db.CreatePairedDevice(ctx, "host-1", "device-1", "fp", []byte("auth-device-1"), time.Now().UTC()); err != nil {
		t.Fatal(err)
	}
	storage, err := payload.New(payload.Dependencies{Store: db, Config: payload.Config{
		Enabled: true, RootDir: t.TempDir(), NodeID: "node-1",
		MaxObjectBytes: 1 << 20, MaxHostBytes: 4 << 20, MaxNodeBytes: 8 << 20,
		MaxObjects: 10, MaxActiveUploads: 4, FreeSpaceReserveBytes: 1,
		Retention: time.Hour, CleanupInterval: time.Minute, CleanupBatch: 10,
		UploadTimeout: 5 * time.Second, ReadTimeout: 5 * time.Second,
	}})
	if err != nil {
		t.Fatal(err)
	}
	service, err := New(Dependencies{
		Auth: &fakeAuth{}, Store: db, Payloads: storage,
		Config: Config{
			Enabled: true, NodeID: "node-1", Retention: time.Hour,
			UploadTimeout: 5 * time.Second, ReadTimeout: 5 * time.Second,
		},
	})
	if err != nil {
		t.Fatal(err)
	}

	body := []byte("ciphertext-body")
	digest := sha256.Sum256(body)
	signature := []byte("signed")
	signedAt := time.Now().UnixMilli()
	reservation, err := service.Reserve(ctx, ReserveRequest{
		RelayVersion: Epoch, HostID: "host-1", DeviceID: "device-1",
		ChannelID:       "channel-1",
		Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
		CiphertextBytes: uint64(len(body)), SHA256: digest[:],
		ExpiresAtUnixMs: time.Now().Add(5 * time.Minute).UnixMilli(),
		SignedAtUnixMs:  signedAt, Signature: signature,
	})
	if err != nil {
		t.Fatal(err)
	}
	objectRequest := ObjectRequest{
		ObjectID: reservation.ObjectID, RelayVersion: Epoch,
		SignedAtUnixMs: signedAt, Signature: signature,
	}
	target, err := service.PrepareUpload(ctx, UploadRequest{
		ObjectRequest: objectRequest, ContentLength: int64(len(body)), HasContentLength: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := service.Upload(ctx, target, bytes.NewReader(body)); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Finish(ctx, FinishRequest{
		ObjectRequest: objectRequest, CiphertextBytes: uint64(len(body)), SHA256: digest[:],
	}); err != nil {
		t.Fatal(err)
	}

	if err := service.Verify(ctx, objectRequest); err != nil {
		t.Fatalf("ready verify = %v", err)
	}
	if _, err := service.Delete(ctx, objectRequest); err != nil {
		t.Fatalf("delete = %v", err)
	}
	if err := service.Verify(ctx, objectRequest); !errors.Is(err, ErrNotFound) {
		t.Fatalf("verify after delete = %v, want ErrNotFound", err)
	}
}
