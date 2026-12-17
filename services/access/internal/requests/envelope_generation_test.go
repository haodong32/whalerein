package requests

import (
	"context"
	"io"
	"log/slog"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

func newRealStoreRequestsService(t *testing.T, data *store.Store, relay Transport, presence Presence, grants GrantAuthority, now time.Time) *Service {
	t.Helper()
	service, err := New(Dependencies{
		Store: data, Transport: relay, Presence: presence, Grants: grants, Payloads: &fakePayloadChecker{},
		Config: Config{
			ProtocolVersion: 1, MaxTTL: time.Hour, ForwardInterval: time.Second,
			Lease: 30 * time.Second, RetryInterval: 5 * time.Second, MaxAttempts: 3, BatchSize: 10,
			MaxResultBytes: 1 << 20, MaxDeliveryBytes: 2 << 20,
		},
		Metrics: diagnostics.NewMetrics(),
		Masker:  diagnostics.NewMaskerWithKey([]byte("req")),
		Logger:  slog.New(slog.NewTextHandler(io.Discard, nil)),
		Now:     func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	return service
}

// TestForwardDueForwardsPersistedGenerationsAfterRestart wires the real
// SQLite store, admits while forwarding is unavailable, reopens the database
// and forwards the stored row. The restarted service is given a grant source
// with different generations, proving the forwarded top-level and transport
// metadata comes from the persisted stamp rather than a live recomputation.
func TestForwardDueForwardsPersistedGenerationsAfterRestart(t *testing.T) {
	ctx := context.Background()
	data, database := storetest.NewSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	grants := &fakeGrantAuthority{grants: map[string]store.AdmissionGrant{
		"h1|d1": {
			HostID: "h1", DeviceID: "d1", Active: true,
			GrantGeneration: 7, RevocationGeneration: 3, DeviceRevocationGeneration: 2,
			EnrollmentGeneration: 77,
		},
	}}
	available := false
	relay := &fakeRelay{}
	service := newRealStoreRequestsService(t, data, relay,
		&fakePresence{online: map[string]bool{"h1": true}, available: &available}, grants, now)
	request := validRequest(now, "c1")
	request.Transport = &whalereinv1.RequestTransportMetadata{
		ResultMaxBytes: 1 << 20, GrantGeneration: 999, RevocationGeneration: 999, EnrollmentGeneration: 999,
	}
	row, created, err := service.Submit(ctx, input(request))
	if err != nil || !created {
		t.Fatalf("submit: row=%+v created=%v err=%v", row, created, err)
	}
	if row.Stamp == nil || row.Stamp.EnrollmentGeneration != 77 {
		t.Fatalf("admitted stamp = %+v", row.Stamp)
	}
	if len(relay.published) != 0 {
		t.Fatalf("forwarded while presence was unavailable: %d", len(relay.published))
	}
	stored, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if stored.Stamp == nil || stored.Stamp.GrantGeneration != 7 || stored.Stamp.EnrollmentGeneration != 77 {
		t.Fatalf("stored stamp = %+v", stored.Stamp)
	}
	data.Close()

	reopened := database.Open(t)
	liveGrants := &fakeGrantAuthority{grants: map[string]store.AdmissionGrant{
		"h1|d1": {
			HostID: "h1", DeviceID: "d1", Active: true,
			GrantGeneration: 999, RevocationGeneration: 998, DeviceRevocationGeneration: 997,
			EnrollmentGeneration: 996,
		},
	}}
	restartedRelay := &fakeRelay{}
	restarted := newRealStoreRequestsService(t, reopened, restartedRelay,
		&fakePresence{online: map[string]bool{"h1": true}}, liveGrants, now)
	if err := restarted.ForwardDue(ctx); err != nil {
		t.Fatal(err)
	}
	if len(restartedRelay.published) != 1 {
		t.Fatalf("restarted forward published %d requests", len(restartedRelay.published))
	}
	if len(liveGrants.calls) != 0 {
		t.Fatalf("restart replay recomputed live grant state: %v", liveGrants.calls)
	}
	forwarded := restartedRelay.published[0]
	if forwarded.GetGrantGeneration() != 7 || forwarded.GetEnrollmentGeneration() != 77 {
		t.Fatalf("forwarded top-level generations = grant %d enrollment %d",
			forwarded.GetGrantGeneration(), forwarded.GetEnrollmentGeneration())
	}
	metadata := forwarded.GetTransport()
	if metadata == nil || metadata.GetGrantGeneration() != 7 ||
		metadata.GetRevocationGeneration() != 3 || metadata.GetEnrollmentGeneration() != 77 {
		t.Fatalf("forwarded transport metadata = %+v", metadata)
	}
	if wantBound := uint64(EncodedResultLimit(row.Stamp.ResultLimitBytes)); metadata.GetResultMaxBytes() != wantBound {
		t.Fatalf("forwarded result bound = %d, want %d", metadata.GetResultMaxBytes(), wantBound)
	}
}

// TestEnvelopeForLegacyStampForwardsZeroEnrollmentGeneration keeps the
// pre-migration shape valid: a stored stamp with no enrollment generation
// still forwards the top-level grant generation and complete transport
// metadata with enrollment generation zero.
func TestEnvelopeForLegacyStampForwardsZeroEnrollmentGeneration(t *testing.T) {
	f := newFixture(t)
	row := store.Request{
		RequestID: "legacy-request", HostID: "h1", DeviceID: "d1", CommandID: "legacy-command",
		Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND, ProtocolVersion: 1, RelayVersion: RelayEpoch,
		Status: whalereinv1.OnlineStatus_received, ExpiresAt: f.now.Add(5 * time.Minute),
		PayloadDigest: []byte("digest"), ChannelID: "channel-1", RequestBody: []byte("ciphertext"),
		Stamp: &store.GrantStamp{
			GrantGeneration: 7, RevocationGeneration: 3, DeviceRevocationGeneration: 2,
			ResultLimitBytes: 1 << 20,
		},
	}
	direct := f.service.envelopeFor(row)
	if direct.GetGrantGeneration() != 7 || direct.GetEnrollmentGeneration() != 0 {
		t.Fatalf("legacy envelope top-level generations = grant %d enrollment %d",
			direct.GetGrantGeneration(), direct.GetEnrollmentGeneration())
	}
	if direct.GetTransport() == nil || direct.GetTransport().GetGrantGeneration() != 7 ||
		direct.GetTransport().GetEnrollmentGeneration() != 0 {
		t.Fatalf("legacy envelope transport = %+v", direct.GetTransport())
	}

	f.store.claimRows = []store.Request{row}
	if err := f.service.ForwardDue(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(f.relay.published) != 1 {
		t.Fatalf("forwarded %d legacy rows", len(f.relay.published))
	}
	forwarded := f.relay.published[0]
	metadata := forwarded.GetTransport()
	if forwarded.GetGrantGeneration() != 7 || forwarded.GetEnrollmentGeneration() != 0 ||
		metadata == nil || metadata.GetGrantGeneration() != 7 ||
		metadata.GetRevocationGeneration() != 3 || metadata.GetEnrollmentGeneration() != 0 {
		t.Fatalf("forwarded legacy envelope = %+v transport %+v", forwarded, metadata)
	}
}
