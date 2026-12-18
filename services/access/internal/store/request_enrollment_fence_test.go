package store_test

import (
	"bytes"
	"context"
	"database/sql"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
	_ "modernc.org/sqlite"
)

const (
	requestFenceWorkspace = "workspace-fence"
	requestFenceHost      = "host-fence"
	requestFenceDevice    = "device-fence"
	requestFenceSession   = "session-fence"
)

// newRequestEnrollmentFenceStore creates a managed workspace where the Device
// is authorized only by its live App session: the Host is enrolled at
// generation 1 and no local grant row exists.
func newRequestEnrollmentFenceStore(t *testing.T) (*store.Store, *storetest.DB, context.Context, time.Time, store.DeviceSession) {
	t.Helper()
	s, db := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	enrollCloudHost(t, s, requestFenceWorkspace, requestFenceHost, "1", "enroll-fence-1", now)
	session := store.DeviceSession{
		ID: requestFenceSession, WorkspaceID: requestFenceWorkspace, RegionID: "region",
		DeviceID: requestFenceDevice, KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
		CredentialHash: bytes.Repeat([]byte{9}, 32), Revision: 1, ExpiresAt: now.Add(time.Hour),
	}
	if err := s.AdmitDeviceSession(ctx, session, now); err != nil {
		t.Fatal(err)
	}
	return s, db, ctx, now, session
}

// reEnrollRequestFenceHost models a Host migration/re-enrollment on the same
// Access node: the old enrollment generation disappears and a strictly newer
// generation becomes ready in the same workspace.
func reEnrollRequestFenceHost(t *testing.T, s *store.Store, ctx context.Context, now time.Time) {
	t.Helper()
	evicted, err := s.EvictEnrollments(ctx, []string{requestFenceHost})
	if err != nil || evicted != 1 {
		t.Fatalf("evict enrollment = %d, err=%v", evicted, err)
	}
	enrollCloudHost(t, s, requestFenceWorkspace, requestFenceHost, "2", "enroll-fence-2", now)
}

func sessionFallbackCommandRequest(t *testing.T, s *store.Store, ctx context.Context, now time.Time, requestID string, status whalereinv1.OnlineStatus) store.Request {
	t.Helper()
	grant, err := s.AdmissionGrantFor(ctx, requestFenceHost, requestFenceDevice)
	if err != nil || !grant.Active {
		t.Fatalf("session fallback grant = %+v, err=%v", grant, err)
	}
	return store.Request{
		RequestID: requestID, HostID: requestFenceHost, DeviceID: requestFenceDevice,
		DeviceSessionID: requestFenceSession, CommandID: "command-" + requestID,
		Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND, ProtocolVersion: 1, RelayVersion: 6,
		Status: status, PayloadDigest: []byte("digest"), ResultBody: []byte("result-" + requestID),
		ChannelID: "channel-1", ExpiresAt: now.Add(time.Hour), CreatedAt: now, UpdatedAt: now,
		Stamp: &store.GrantStamp{
			GrantGeneration:            grant.GrantGeneration,
			RevocationGeneration:       grant.RevocationGeneration,
			DeviceRevocationGeneration: grant.DeviceRevocationGeneration,
			EnrollmentGeneration:       grant.EnrollmentGeneration,
			ResultLimitBytes:           1 << 20,
		},
	}
}

// markLegacyEnrollmentGeneration removes the recorded enrollment generation the
// way migration 003 leaves rows admitted by an earlier node version: NULL,
// which reads back as generation zero.
func markLegacyEnrollmentGeneration(t *testing.T, db *storetest.DB, requestID string) {
	t.Helper()
	raw, err := sql.Open("sqlite", db.SQLitePath)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = raw.Close() }()
	if _, err := raw.Exec(`UPDATE requests SET enrollment_generation = NULL WHERE request_id = ?`, requestID); err != nil {
		t.Fatal(err)
	}
}

// A command queued under a workspace session stays fenced once its Host has
// been re-enrolled at a higher generation, even though the same live App
// session still authorizes the new enrollment. A legacy NULL-generation row
// keeps working for the initial enrollment and is fenced by the superseding
// generation exactly like a recorded generation.
func TestSessionFallbackCommandForwardingFencesSupersededEnrollment(t *testing.T) {
	for _, tc := range []struct {
		name   string
		legacy bool
	}{
		{name: "recorded enrollment generation"},
		{name: "legacy null enrollment generation", legacy: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s, db, ctx, now, session := newRequestEnrollmentFenceStore(t)
			scoped := store.WithDeviceSessionAuthority(ctx, session.AuthorityRevision)
			old := sessionFallbackCommandRequest(t, s, scoped, now, "old-command", whalereinv1.OnlineStatus_received)
			if outcome, err := s.CreateRequest(scoped, old); err != nil || !outcome.Created {
				t.Fatalf("create old command = %+v, err=%v", outcome, err)
			}
			if tc.legacy {
				markLegacyEnrollmentGeneration(t, db, old.RequestID)
			}
			publishes := 0
			publish := func() error { publishes++; return nil }
			if err := s.PublishDuringDeviceSession(scoped, old.RequestID, publish); err != nil || publishes != 1 {
				t.Fatalf("initial enrollment publish = %d publications, err=%v; want 1 and nil", publishes, err)
			}

			reEnrollRequestFenceHost(t, s, ctx, now)

			if err := s.PublishDuringDeviceSession(scoped, old.RequestID, publish); !errors.Is(err, store.ErrDeviceSessionEnded) || publishes != 1 {
				t.Fatalf("superseded enrollment publish = %d publications, err=%v; want 1 and ErrDeviceSessionEnded", publishes, err)
			}
			// A command admitted under the current enrollment still forwards.
			current := sessionFallbackCommandRequest(t, s, scoped, now, "current-command", whalereinv1.OnlineStatus_received)
			if outcome, err := s.CreateRequest(scoped, current); err != nil || !outcome.Created {
				t.Fatalf("create current command = %+v, err=%v", outcome, err)
			}
			if err := s.PublishDuringDeviceSession(scoped, current.RequestID, publish); err != nil || publishes != 2 {
				t.Fatalf("current enrollment publish = %d publications, err=%v; want 2 and nil", publishes, err)
			}
		})
	}
}

// A stored command result admitted under a workspace session must not release
// its ciphertext after the Host is re-enrolled at a superseding generation. The
// metadata-only recovery row stays readable; only the body release is fenced.
func TestSessionFallbackCommandReleaseFencesSupersededEnrollment(t *testing.T) {
	for _, tc := range []struct {
		name   string
		legacy bool
	}{
		{name: "recorded enrollment generation"},
		{name: "legacy null enrollment generation", legacy: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s, db, ctx, now, session := newRequestEnrollmentFenceStore(t)
			scoped := store.WithDeviceSessionAuthority(ctx, session.AuthorityRevision)
			old := sessionFallbackCommandRequest(t, s, scoped, now, "old-result", whalereinv1.OnlineStatus_succeeded)
			if outcome, err := s.CreateRequest(scoped, old); err != nil || !outcome.Created {
				t.Fatalf("create old result = %+v, err=%v", outcome, err)
			}
			if tc.legacy {
				markLegacyEnrollmentGeneration(t, db, old.RequestID)
			}
			scope := store.ReleaseScope{DeviceID: requestFenceDevice, SessionID: requestFenceSession,
				RequestID: old.RequestID, DeliveryLimitBytes: 1 << 20}
			outcome, err := s.ReleaseRequest(ctx, scope)
			if err != nil {
				t.Fatal(err)
			}
			if !outcome.SessionValid || !outcome.GrantActive || !outcome.StampCurrent {
				t.Fatalf("initial release = %+v, want session, grant and stamp current", outcome)
			}

			reEnrollRequestFenceHost(t, s, ctx, now)

			outcome, err = s.ReleaseRequest(ctx, scope)
			if err != nil {
				t.Fatal(err)
			}
			if !outcome.SessionValid {
				t.Fatal("the live App session was still valid but reported ended")
			}
			if outcome.StampCurrent {
				t.Fatalf("superseded enrollment released the recorded stamp as current: %+v", outcome)
			}
			if outcome.Request.RequestID != old.RequestID || outcome.Request.Status != whalereinv1.OnlineStatus_succeeded {
				t.Fatalf("metadata-only recovery row was not preserved: %+v", outcome.Request)
			}

			// A result admitted under the current enrollment remains releasable.
			current := sessionFallbackCommandRequest(t, s, scoped, now, "current-result", whalereinv1.OnlineStatus_succeeded)
			if outcome, err := s.CreateRequest(scoped, current); err != nil || !outcome.Created {
				t.Fatalf("create current result = %+v, err=%v", outcome, err)
			}
			currentOutcome, err := s.ReleaseRequest(ctx, store.ReleaseScope{DeviceID: requestFenceDevice,
				SessionID: requestFenceSession, RequestID: current.RequestID, DeliveryLimitBytes: 1 << 20})
			if err != nil {
				t.Fatal(err)
			}
			if !currentOutcome.SessionValid || !currentOutcome.GrantActive || !currentOutcome.StampCurrent {
				t.Fatalf("current enrollment release = %+v, want session, grant and stamp current", currentOutcome)
			}
		})
	}
}
