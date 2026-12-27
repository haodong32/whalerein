package relay

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/ws"
)

func TestStagerS3StagePublishesThroughBackend(t *testing.T) {
	ciphertext := bytes.Repeat([]byte{0x5a}, stagerS3PartBytes+1)
	digest := sha256.Sum256(ciphertext)
	finished := testObject()
	finished.Backend = store.ObjectBackendS3
	finished.Purpose = "PAYLOAD_PURPOSE_EVENT"
	finished.Length = int64(len(ciphertext))
	finished.Digest = digest[:]
	finished.ExpiresAt = time.Now().UTC().Add(time.Hour)

	backend := &fakeBackend{mode: BackendS3, finishObject: finished}
	metadata := &fakeStore{objects: map[string]store.PayloadObject{}, grant: testGrant()}
	stager, err := NewStagerWithBackend(metadata, backend, StagerConfig{
		Enabled: true, Backend: string(BackendS3), NodeID: "node-1", OwnerID: "owner-1",
		Retention: 10 * time.Minute,
	})
	if err != nil {
		t.Fatal(err)
	}

	reference, err := stager.Stage(context.Background(), StageRequest{
		HostID: "host-1", DeviceID: "device-1", ChannelID: "channel-1",
		Purpose:   whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT,
		MessageID: "message-1", Ciphertext: ciphertext,
	})
	if err != nil {
		t.Fatal(err)
	}
	if reference.GetObjectId() != finished.ObjectID || reference.GetOwnerNodeId() != "owner-1" ||
		reference.GetCiphertextBytes() != uint64(len(ciphertext)) ||
		!bytes.Equal(reference.GetSha256(), digest[:]) ||
		reference.GetPurpose() != whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT {
		t.Fatalf("reference = %+v", reference)
	}
	if len(backend.reservedParts) != 2 {
		t.Fatalf("reserved parts = %+v", backend.reservedParts)
	}
	if backend.reservedParts[0].Number != 1 || backend.reservedParts[0].Bytes != stagerS3PartBytes ||
		backend.reservedParts[1].Number != 2 || backend.reservedParts[1].Bytes != 1 {
		t.Fatalf("reserved part geometry = %+v", backend.reservedParts)
	}
	if backend.uploadCalls != 2 || len(backend.uploaded) != 2 || backend.uploaded[0] != 1 || backend.uploaded[1] != 2 {
		t.Fatalf("upload calls = %d parts=%v", backend.uploadCalls, backend.uploaded)
	}
	if len(backend.finishParts) != 2 || backend.finishParts[0].ETag == "" || backend.finishParts[1].Bytes != 1 {
		t.Fatalf("finish parts = %+v", backend.finishParts)
	}
	if backend.written != nil {
		t.Fatal("s3 staging must not use the access-http whole-body write")
	}
}

func TestStagerCheckPayloadWorksInS3Mode(t *testing.T) {
	backend := &fakeBackend{mode: BackendS3}
	metadata := &fakeStore{objects: map[string]store.PayloadObject{}, grant: testGrant()}
	stager, err := NewStagerWithBackend(metadata, backend, StagerConfig{
		Enabled: true, Backend: string(BackendS3), NodeID: "node-1", OwnerID: "owner-1",
		Retention: 10 * time.Minute,
	})
	if err != nil {
		t.Fatal(err)
	}
	reference := &whalereinv1.PayloadReference{
		ObjectId:        "0123456789abcdef0123456789abcdef",
		OwnerNodeId:     "owner-1",
		CiphertextBytes: 4,
		Sha256:          digestOf([]byte("body")),
		Purpose:         whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT,
	}
	object := testObject()
	object.ObjectID = reference.GetObjectId()
	object.Backend = store.ObjectBackendS3
	object.Purpose = "PAYLOAD_PURPOSE_EVENT"
	object.ExpiresAt = time.Now().UTC().Add(time.Hour)
	metadata.objects[object.ObjectID] = object

	scope := store.PayloadCheckScope{
		HostID: "host-1", DeviceID: "device-1", ChannelID: "channel-1",
		Purpose: whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT,
	}
	if err := stager.CheckPayload(context.Background(), reference, scope); err != nil {
		t.Fatalf("s3 check: %v", err)
	}

	// The same row under the other backend must never be claimed by this
	// deployment, even when every other field matches.
	object.Backend = store.ObjectBackendHTTP
	metadata.objects[object.ObjectID] = object
	if err := stager.CheckPayload(context.Background(), reference, scope); err != payload.ErrForbidden {
		t.Fatalf("foreign backend check = %v", err)
	}
}

func TestNewStagerValidatesBackendMode(t *testing.T) {
	metadata := &fakeStore{objects: map[string]store.PayloadObject{}}
	_, err := NewStagerWithBackend(metadata, NewAccessHTTPBackend(&stagerPayloads{}), StagerConfig{
		Enabled: true, Backend: string(BackendS3), NodeID: "node-1", Retention: 10 * time.Minute,
	})
	if err == nil {
		t.Fatal("s3 config with an access-http payload service must fail")
	}
	_, err = NewStagerWithBackend(metadata, &fakeBackend{mode: BackendAccessHTTP}, StagerConfig{
		Enabled: true, Backend: string(BackendS3), NodeID: "node-1", Retention: 10 * time.Minute,
	})
	if err == nil {
		t.Fatal("configured and injected stager backend mismatch must fail")
	}
	_, err = NewStagerWithBackend(metadata, &fakeBackend{mode: BackendS3}, StagerConfig{
		Enabled: true, Backend: string(BackendS3), NodeID: "node-1", Retention: 10 * time.Minute,
	})
	if err != nil {
		t.Fatal(err)
	}
}

func TestStagerS3PendingCompletionIsNotAborted(t *testing.T) {
	ciphertext := []byte("pending-body")
	backend := &fakeBackend{mode: BackendS3, finishErr: ErrPendingVerification}
	metadata := &fakeStore{objects: map[string]store.PayloadObject{}, grant: testGrant()}
	stager, err := NewStagerWithBackend(metadata, backend, StagerConfig{
		Enabled: true, Backend: string(BackendS3), NodeID: "node-1", OwnerID: "owner-1",
		Retention: 10 * time.Minute,
	})
	if err != nil {
		t.Fatal(err)
	}
	reference, err := stager.Stage(context.Background(), StageRequest{
		HostID: "host-1", DeviceID: "device-1", ChannelID: "channel-1",
		Purpose:   whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT,
		MessageID: "message-1", Ciphertext: ciphertext,
	})
	if err == nil || !errors.Is(err, ws.ErrPeerTransportUnsupported) {
		t.Fatalf("pending staging must fail, got %v", err)
	}
	if reference != nil {
		t.Fatalf("pending staging published a reference: %+v", reference)
	}
	if backend.cancelCalls != 0 {
		t.Fatal("pending completion must stay charged for reconciliation")
	}
}

func TestStagerClampsParentDeadlineToRetention(t *testing.T) {
	now := testNow.UTC()
	retention := 10 * time.Minute
	ciphertext := []byte("bounded-body")
	digest := sha256.Sum256(ciphertext)
	finished := testObject()
	finished.Backend = store.ObjectBackendS3
	finished.Purpose = "PAYLOAD_PURPOSE_EVENT"
	finished.Length = int64(len(ciphertext))
	finished.Digest = digest[:]
	finished.ExpiresAt = now.Add(retention)

	backend := &fakeBackend{mode: BackendS3, finishObject: finished}
	metadata := &fakeStore{objects: map[string]store.PayloadObject{}, grant: testGrant()}
	stager, err := NewStagerWithBackend(metadata, backend, StagerConfig{
		Enabled: true, Backend: string(BackendS3), NodeID: "node-1", OwnerID: "owner-1",
		Retention: retention,
	})
	if err != nil {
		t.Fatal(err)
	}
	stager.now = func() time.Time { return now }

	// ParentDeadline exceeding now + retention is clamped to now + retention.
	_, err = stager.Stage(context.Background(), StageRequest{
		HostID: "host-1", DeviceID: "device-1", ChannelID: "channel-1",
		Purpose:    whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT,
		MessageID:  "message-long",
		ExpiresAt:  now.Add(time.Hour),
		Ciphertext: ciphertext,
	})
	if err != nil {
		t.Fatalf("stage long deadline: %v", err)
	}
	if !backend.reservedInput.ParentDeadline.Equal(now.Add(retention)) {
		t.Fatalf("clamped deadline = %v, want %v", backend.reservedInput.ParentDeadline, now.Add(retention))
	}

	// ParentDeadline shorter than now + retention remains unchanged.
	shortDeadline := now.Add(3 * time.Minute)
	_, err = stager.Stage(context.Background(), StageRequest{
		HostID: "host-1", DeviceID: "device-1", ChannelID: "channel-1",
		Purpose:    whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_EVENT,
		MessageID:  "message-short",
		ExpiresAt:  shortDeadline,
		Ciphertext: ciphertext,
	})
	if err != nil {
		t.Fatalf("stage short deadline: %v", err)
	}
	if !backend.reservedInput.ParentDeadline.Equal(shortDeadline) {
		t.Fatalf("short deadline = %v, want %v", backend.reservedInput.ParentDeadline, shortDeadline)
	}
}

// REQUEST and RESULT staging replaces the wire deadline with the durable
// request row's ExpiresAt before applying the retention clamp. Pin both
// directions: a row deadline beyond retention is clamped, and a shorter row
// deadline wins over a later wire value.
func TestStagerClampsRequestAndResultDeadlinesToRetention(t *testing.T) {
	now := testNow.UTC()
	retention := 10 * time.Minute
	ciphertext := []byte("bounded-request-body")
	digest := sha256.Sum256(ciphertext)
	finished := testObject()
	finished.Backend = store.ObjectBackendS3
	finished.Length = int64(len(ciphertext))
	finished.Digest = digest[:]
	finished.ExpiresAt = now.Add(time.Hour)

	for _, tc := range []struct {
		name         string
		purpose      whalereinv1.PayloadPurpose
		rowDeadline  time.Time
		wireDeadline time.Time
		want         time.Time
	}{
		{
			name:         "request row deadline beyond retention is clamped",
			purpose:      whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_REQUEST,
			rowDeadline:  now.Add(time.Hour),
			wireDeadline: now.Add(3 * time.Minute),
			want:         now.Add(retention),
		},
		{
			name:         "result row deadline below retention wins over later wire value",
			purpose:      whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
			rowDeadline:  now.Add(3 * time.Minute),
			wireDeadline: now.Add(time.Hour),
			want:         now.Add(3 * time.Minute),
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			finished.Purpose = whalereinv1.PayloadPurpose_name[int32(tc.purpose)]
			backend := &fakeBackend{mode: BackendS3, finishObject: finished}
			metadata := &fakeStore{
				command: store.Request{
					RequestID: "request-1", HostID: "host-1", DeviceID: "device-1",
					DeviceSessionID: "app-session-1", ChannelID: "channel-1",
					ExpiresAt: tc.rowDeadline,
					Stamp: &store.GrantStamp{
						GrantGeneration: 7, RevocationGeneration: 3,
						DeviceRevocationGeneration: 2,
					},
				},
				objects: map[string]store.PayloadObject{},
				grant:   testGrant(),
			}
			stager, err := NewStagerWithBackend(metadata, backend, StagerConfig{
				Enabled: true, Backend: string(BackendS3), NodeID: "node-1", OwnerID: "owner-1",
				Retention: retention,
			})
			if err != nil {
				t.Fatal(err)
			}
			stager.now = func() time.Time { return now }

			_, err = stager.Stage(context.Background(), StageRequest{
				HostID: "host-1", DeviceID: "device-1", ChannelID: "channel-1",
				RequestID: "request-1", Purpose: tc.purpose,
				ExpiresAt: tc.wireDeadline, Ciphertext: ciphertext,
			})
			if err != nil {
				t.Fatalf("stage %s: %v", tc.purpose, err)
			}
			if !backend.reservedInput.ParentDeadline.Equal(tc.want) {
				t.Fatalf("reserved ParentDeadline = %v, want %v", backend.reservedInput.ParentDeadline, tc.want)
			}
		})
	}
}
