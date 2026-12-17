package store_test

import (
	"bytes"
	"context"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

const (
	sessionPayloadWorkspace = "workspace"
	sessionPayloadHost      = "host"
	sessionPayloadDevice    = "device"
	sessionPayloadSession   = "session-1"
)

func newSessionPayloadStore(t *testing.T) (*store.Store, context.Context, time.Time, store.DeviceSession) {
	t.Helper()
	s, _ := storetest.NewSQLite(t)
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	enrollCloudHost(t, s, sessionPayloadWorkspace, sessionPayloadHost, "1", "enroll-session", now)
	session := store.DeviceSession{
		ID: sessionPayloadSession, WorkspaceID: sessionPayloadWorkspace, RegionID: "region",
		DeviceID: sessionPayloadDevice, KeyFingerprint: "fingerprint", AuthorityRevision: "authority",
		CredentialHash: bytes.Repeat([]byte{9}, 32), Revision: 1, ExpiresAt: now.Add(time.Minute),
	}
	if err := s.AdmitDeviceSession(ctx, session, now); err != nil {
		t.Fatal(err)
	}
	return s, ctx, now, session
}

// reserveSessionAuthorizedPayload stores a reservation as a session-only Host
// would: grant shape (1,0,0), no local grant row, and an empty app_session_id
// for attachment/event objects. withEnrollment records the frozen enrollment
// generation when the caller supplies one; false exercises a legacy reservation
// created before relay recorded the admission grant's enrollment generation.
func reserveSessionAuthorizedPayload(t *testing.T, s *store.Store, ctx context.Context, now time.Time, objectID, purpose string, withEnrollment bool) {
	t.Helper()
	grant, err := s.AdmissionGrantFor(ctx, sessionPayloadHost, sessionPayloadDevice)
	if err != nil || !grant.Active {
		t.Fatalf("session-authorized grant = %+v, err=%v", grant, err)
	}
	length := int64(10)
	gen, rev, devRev := int64(grant.GrantGeneration), int64(grant.RevocationGeneration), int64(grant.DeviceRevocationGeneration)
	reservation := store.PayloadReservation{
		ObjectID: objectID, NodeID: "node", OwnerID: "node",
		HostID: sessionPayloadHost, DeviceID: sessionPayloadDevice,
		Purpose: purpose, PartID: "part-1", MessageID: "message-" + objectID,
		Length: length, ReservedBytes: length, Digest: bytes.Repeat([]byte{7}, 32),
		ExpiresAt:       now.Add(time.Hour),
		GrantGeneration: &gen, RevocationGeneration: &rev, DeviceRevocationGeneration: &devRev,
	}
	if withEnrollment {
		enrollment := int64(grant.EnrollmentGeneration)
		reservation.EnrollmentGeneration = &enrollment
	}
	if purpose == "PAYLOAD_PURPOSE_ATTACHMENT_PART" {
		reservation.AttachmentScope = "conversation-1"
	}
	limits := store.PayloadLimits{
		MaxObjectBytes: 1024, MaxHostBytes: 1024, MaxNodeBytes: 1024,
		MaxObjects: 8, MaxActiveUploads: 8,
	}
	admission, err := s.ReservePayload(ctx, reservation, limits)
	if err != nil || admission.Reason != "" {
		t.Fatalf("reserve %s = %+v, err=%v", objectID, admission, err)
	}
}

func stalePayloadIDs(t *testing.T, s *store.Store, ctx context.Context) map[string]bool {
	t.Helper()
	objects, err := s.StalePayloadScopes(ctx, 20)
	if err != nil {
		t.Fatal(err)
	}
	ids := make(map[string]bool, len(objects))
	for _, object := range objects {
		ids[object.ObjectID] = true
	}
	return ids
}

// A live session authorizes attachment and event reservations even though those
// objects deliberately store an empty app_session_id. Both the current shape
// (the admission grant's enrollment generation recorded) and a legacy omitted
// generation survive the stale sweep while the initial managed enrollment is
// live.
func TestStalePayloadScopesProtectsLiveSessionAuthorizedObjects(t *testing.T) {
	s, ctx, now, _ := newSessionPayloadStore(t)
	const (
		attachmentNoEnrollment = "0123456789abcdef0123456789abcdef"
		attachmentEnrollment   = "11111111111111111111111111111111"
		eventObject            = "22222222222222222222222222222222"
	)
	reserveSessionAuthorizedPayload(t, s, ctx, now, attachmentNoEnrollment, "PAYLOAD_PURPOSE_ATTACHMENT_PART", false)
	reserveSessionAuthorizedPayload(t, s, ctx, now, attachmentEnrollment, "PAYLOAD_PURPOSE_ATTACHMENT_PART", true)
	reserveSessionAuthorizedPayload(t, s, ctx, now, eventObject, "PAYLOAD_PURPOSE_EVENT", false)

	stale := stalePayloadIDs(t, s, ctx)
	for _, objectID := range []string{attachmentNoEnrollment, attachmentEnrollment, eventObject} {
		if stale[objectID] {
			t.Fatalf("live session-authorized object %s was classified stale", objectID)
		}
	}
}

// Once the authorizing session is revoked, the Host is evicted, or a foreign
// tombstone fences the Device, session-only objects become stale again.
func TestStalePayloadScopesMarksSessionAuthorizedObjectsStaleWhenAuthorityEnds(t *testing.T) {
	const objectID = "0123456789abcdef0123456789abcdef"
	for _, tc := range []struct {
		name           string
		withEnrollment bool
		expire         func(t *testing.T, s *store.Store, ctx context.Context, now time.Time, session store.DeviceSession)
	}{
		{
			name: "revoked session",
			expire: func(t *testing.T, s *store.Store, ctx context.Context, _ time.Time, session store.DeviceSession) {
				if err := s.RevokeDeviceSession(ctx, session.ID, session.Revision+1); err != nil {
					t.Fatal(err)
				}
			},
		},
		{
			name: "foreign tombstone",
			expire: func(t *testing.T, s *store.Store, ctx context.Context, now time.Time, _ store.DeviceSession) {
				if err := s.RecordForeignDeviceRevocation(ctx, sessionPayloadHost, sessionPayloadDevice, now.Add(time.Second)); err != nil {
					t.Fatal(err)
				}
			},
		},
		{
			name: "host evicted",
			expire: func(t *testing.T, s *store.Store, ctx context.Context, _ time.Time, _ store.DeviceSession) {
				evicted, err := s.EvictEnrollments(ctx, []string{sessionPayloadHost})
				if err != nil || evicted != 1 {
					t.Fatalf("evict = %d, err=%v", evicted, err)
				}
			},
		},
		{
			name:           "superseded enrollment generation",
			withEnrollment: true,
			expire: func(t *testing.T, s *store.Store, ctx context.Context, now time.Time, _ store.DeviceSession) {
				evicted, err := s.EvictEnrollments(ctx, []string{sessionPayloadHost})
				if err != nil || evicted != 1 {
					t.Fatalf("evict = %d, err=%v", evicted, err)
				}
				enrollCloudHost(t, s, sessionPayloadWorkspace, sessionPayloadHost, "2", "enroll-session-v2", now)
			},
		},
		{
			name:           "superseded enrollment generation with legacy omitted generation",
			withEnrollment: false,
			expire: func(t *testing.T, s *store.Store, ctx context.Context, now time.Time, _ store.DeviceSession) {
				evicted, err := s.EvictEnrollments(ctx, []string{sessionPayloadHost})
				if err != nil || evicted != 1 {
					t.Fatalf("evict = %d, err=%v", evicted, err)
				}
				enrollCloudHost(t, s, sessionPayloadWorkspace, sessionPayloadHost, "2", "enroll-session-v2", now)
			},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s, ctx, now, session := newSessionPayloadStore(t)
			reserveSessionAuthorizedPayload(t, s, ctx, now, objectID, "PAYLOAD_PURPOSE_ATTACHMENT_PART", tc.withEnrollment)
			if stale := stalePayloadIDs(t, s, ctx); stale[objectID] {
				t.Fatal("object was stale before authority ended")
			}
			tc.expire(t, s, ctx, now, session)
			if stale := stalePayloadIDs(t, s, ctx); !stale[objectID] {
				t.Fatal("session-authorized object was not classified stale after its authority ended")
			}
		})
	}
}
