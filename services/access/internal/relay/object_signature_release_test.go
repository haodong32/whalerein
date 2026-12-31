package relay

import (
	"context"
	"errors"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// The object routes authenticate the one-time Host signature before the
// fallible fence/grant/store reads. A transient local failure after that
// authentication must release the signature so the Host's retry of the exact
// same signed request succeeds instead of being rejected as a replay.
func TestVerifyReleasesSignatureAfterTransientStoreFailure(t *testing.T) {
	object := testObject()
	service, authority, metadata, _ := newRetryService(t, &fakeBackend{
		mode:       BackendAccessHTTP,
		statFound:  true,
		statLength: int64(object.Length),
		statDigest: object.Digest,
	})
	metadata.grant = testGrant()
	metadata.objects[object.ObjectID] = object
	request := ObjectRequest{
		ObjectID:       object.ObjectID,
		RelayVersion:   Epoch,
		SignedAtUnixMs: testNow.UnixMilli(),
		Signature:      []byte("signed"),
	}

	metadata.grantErr = store.ErrUnavailable
	if err := service.Verify(context.Background(), request); !errors.Is(err, store.ErrUnavailable) {
		t.Fatalf("transient verify = %v, want store.ErrUnavailable", err)
	}
	if authority.releases != 1 {
		t.Fatalf("signature releases = %d, want 1", authority.releases)
	}

	metadata.grantErr = nil
	if err := service.Verify(context.Background(), request); err != nil {
		t.Fatalf("retried verify = %v, want success", err)
	}
}

// A definitive refusal must keep the replay guard so a rejected proof cannot be
// retried with the same signature.
func TestVerifyDefinitiveRefusalKeepsReplayGuard(t *testing.T) {
	service, authority, metadata, _ := newRetryService(t, &fakeBackend{mode: BackendAccessHTTP})
	metadata.grant = testGrant()
	object := testObject()
	object.ExpiresAt = testNow.Add(-1)
	metadata.objects[object.ObjectID] = object
	request := ObjectRequest{
		ObjectID:       object.ObjectID,
		RelayVersion:   Epoch,
		SignedAtUnixMs: testNow.UnixMilli(),
		Signature:      []byte("signed"),
	}

	if err := service.Verify(context.Background(), request); !errors.Is(err, ErrExpired) {
		t.Fatalf("expired verify = %v, want ErrExpired", err)
	}
	if authority.releases != 0 {
		t.Fatalf("definitive refusal released %d signatures", authority.releases)
	}
	if err := service.Verify(context.Background(), request); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("replayed verify = %v, want ErrUnauthorized", err)
	}
}

// A transient store failure on a Finish request that never verified a Host
// signature must not call ReleaseSignature with zero-valued auth fields.
func TestFinishDoesNotReleaseSignatureBeforeHostAuth(t *testing.T) {
	object := testObject()
	service, authority, metadata, _ := newRetryService(t, &fakeBackend{mode: BackendAccessHTTP})
	authority.identity = auth.Identity{DeviceID: object.DeviceID, SessionID: "session-1"}
	metadata.objects[object.ObjectID] = object
	metadata.grantErr = store.ErrUnavailable

	_, err := service.Finish(context.Background(), FinishRequest{
		ObjectRequest: ObjectRequest{
			ObjectID:     object.ObjectID,
			RelayVersion: Epoch,
			BearerToken:  "token",
		},
		CiphertextBytes: uint64(object.Length),
		SHA256:          object.Digest,
	})
	if !errors.Is(err, store.ErrUnavailable) {
		t.Fatalf("finish with store error = %v, want store.ErrUnavailable", err)
	}
	if authority.releases != 0 {
		t.Fatalf("signature releases before host auth = %d, want 0", authority.releases)
	}
}
