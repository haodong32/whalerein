package store_test

import (
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// TestS3TransportHelpersFailClosed proves the additive S3 statements report a
// storage failure instead of an empty success. Cleanup and restart
// reconciliation treat a nil result as "nothing to do", so a swallowed error
// would silently keep ciphertext bytes and their quota charge forever.
func TestS3TransportHelpersFailClosed(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	if _, err := data.SetPayloadUploadID(ctx, "", "", now); err == nil {
		t.Fatal("SetPayloadUploadID accepted an empty object id")
	}
	if _, err := data.SetPayloadUploadID(ctx, "0123456789abcdef0123456789abcdef", "", now); err == nil {
		t.Fatal("SetPayloadUploadID accepted an empty upload id")
	}
	data.Close()

	cases := []struct {
		name string
		call func() error
	}{
		{"ObjectTransport", func() error {
			_, err := data.ObjectTransport(ctx)
			return err
		}},
		{"BindObjectTransport", func() error {
			return data.BindObjectTransport(ctx, store.ObjectBackendHTTP, "/payloads")
		}},
		{"SetPayloadUploadID", func() error {
			_, err := data.SetPayloadUploadID(ctx, "0123456789abcdef0123456789abcdef", "upload-1", now)
			return err
		}},
		{"ExpirePayloads", func() error {
			_, err := data.ExpirePayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now, 10)
			return err
		}},
		{"ClaimPayloadCleanup", func() error {
			// A zero lease must fall back to the bounded default, not hang the
			// claim query with an unbounded retry window.
			_, err := data.ClaimPayloadCleanup(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now, 10, 0)
			return err
		}},
		{"StaleReservedPayloads", func() error {
			_, err := data.StaleReservedPayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now, 10)
			return err
		}},
		{"S3PendingUploads", func() error {
			_, err := data.S3PendingUploads(ctx, 10)
			return err
		}},
		{"DeletePayloadTombstones", func() error {
			_, err := data.DeletePayloadTombstones(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now, 10)
			return err
		}},
		{"S3PayloadStats", func() error {
			_, err := data.S3PayloadStats(ctx, now)
			return err
		}},
	}
	for _, testCase := range cases {
		if err := testCase.call(); err == nil {
			t.Fatalf("%s reported success after the database closed", testCase.name)
		}
	}
}

// TestS3ClaimPayloadCleanupDefaultsTheLease pins the bounded lease default on a
// live database: a zero lease still claims an expired object.
func TestS3ClaimPayloadCleanupDefaultsTheLease(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	reserveS3Payload(t, data, ctx, "22222222222222222222222222222222", now.Add(time.Hour))
	expired, err := data.ExpirePayloads(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now.Add(2*time.Hour), 10)
	if err != nil || len(expired) != 1 {
		t.Fatalf("expire = %#v, %v", expired, err)
	}
	claimed, err := data.ClaimPayloadCleanup(ctx, store.PayloadCleanupScope{Backend: store.ObjectBackendS3, Destination: "bucket|endpoint|relay"}, now.Add(2*time.Hour), 10, 0)
	if err != nil || len(claimed) != 1 {
		t.Fatalf("zero-lease claim = %#v, %v", claimed, err)
	}
}
