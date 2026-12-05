package relay

import (
	"context"
	"errors"
	"strings"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestVerifyComparesProviderContentDigest proves verification rejects an object
// whose length matches the reservation but whose ciphertext does not, and an
// object whose provider exposes no digest at all.
func TestVerifyComparesProviderContentDigest(t *testing.T) {
	object := testObject()
	cases := []struct {
		name   string
		digest []byte
		want   error
	}{
		{name: "matching digest", digest: object.Digest},
		{name: "same length corruption", digest: digestOf([]byte("evil")), want: ErrDigestMismatch},
		{name: "missing provider digest", digest: nil, want: ErrConflict},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			backend := &fakeBackend{statFound: true, statLength: object.Length, statDigest: test.digest}
			service, _, metadata := newBackendService(t, backend)
			metadata.grant = testGrant()
			metadata.objects[object.ObjectID] = object

			err := service.Verify(context.Background(), verifyRequest(object))
			if !errors.Is(err, test.want) {
				t.Fatalf("verify = %v, want %v", err, test.want)
			}
			if backend.statCalls != 1 {
				t.Fatalf("stat calls = %d, want 1", backend.statCalls)
			}
		})
	}
}

// TestVerifyAuthenticatedMissingRowReturnsNotFound proves a Host that names
// itself is authenticated before the row is known to exist, so a completely
// missing row answers 404 and the cache can heal. A caller without a verifiable
// signature still sees the uniform 401 and learns nothing about existence.
func TestVerifyAuthenticatedMissingRowReturnsNotFound(t *testing.T) {
	service, authority, metadata := newBackendService(t, &fakeBackend{})
	metadata.grant = testGrant()
	missing := strings.Repeat("f", 32)
	base := ObjectRequest{
		ObjectID:       missing,
		RelayVersion:   Epoch,
		HostID:         "host-1",
		SignedAtUnixMs: testNow.UnixMilli(),
		Signature:      []byte("signed"),
	}

	if err := service.Verify(context.Background(), base); !errors.Is(err, ErrNotFound) {
		t.Fatalf("authenticated missing verify = %v, want ErrNotFound", err)
	}
	if len(authority.purposes) != 1 || authority.purposes[0] != auth.RelayAuthObject {
		t.Fatalf("missing verify purposes = %v", authority.purposes)
	}
	if fields := authority.fields[0]; fields.HostID != "host-1" || fields.ObjectID != missing {
		t.Fatalf("missing verify signed fields = %+v", fields)
	}

	// A present but invalid signature is a 401, not an existence answer.
	authority.proofErr = auth.ErrUnauthorized
	if err := service.Verify(context.Background(), base); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("invalid signature missing verify = %v, want ErrUnauthorized", err)
	}
	authority.proofErr = nil

	// No signature at all is unauthenticated regardless of the claimed host.
	unsigned := base
	unsigned.Signature = nil
	if err := service.Verify(context.Background(), unsigned); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("unsigned missing verify = %v, want ErrUnauthorized", err)
	}

	// An anonymous signature cannot be attributed to a Host key; the uniform
	// 401 is preserved so object existence never leaks.
	anonymous := base
	anonymous.HostID = ""
	if err := service.Verify(context.Background(), anonymous); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("anonymous missing verify = %v, want ErrUnauthorized", err)
	}

	// The authenticated-missing path never reaches a backend.
	if backend, ok := service.backend.(*fakeBackend); ok && backend.statCalls != 0 {
		t.Fatalf("missing row reached the backend (%d stat calls)", backend.statCalls)
	}
}

// TestVerifyExistingRowStillUsesOwnerKey proves the claimed host id cannot be
// used to substitute a foreign Host key for an existing object.
func TestVerifyExistingRowStillUsesOwnerKey(t *testing.T) {
	object := testObject()
	backend := &fakeBackend{statFound: true, statLength: object.Length, statDigest: object.Digest}
	service, authority, metadata := newBackendService(t, backend)
	metadata.grant = testGrant()
	metadata.objects[object.ObjectID] = object

	request := verifyRequest(object)
	request.HostID = "another-host"
	if err := service.Verify(context.Background(), request); err != nil {
		t.Fatal(err)
	}
	if fields := authority.fields[0]; fields.HostID != object.HostID {
		t.Fatalf("existing row verified against %q, want owner %q", fields.HostID, object.HostID)
	}
}

var _ = store.PayloadReady
