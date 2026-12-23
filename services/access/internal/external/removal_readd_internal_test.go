package external

import (
	"context"
	"encoding/json"
	"errors"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

// The superseded-generation branch must trigger only on store.ErrTargetMismatch.
// A real operation conflict (for example, the same operation already bound to
// a different payload or target) must still fail the page and must not write a
// tombstone, even when the removal target also looks older than the current
// enrollment.
func TestRemoveHostFromLogDoesNotSwallowOperationConflict(t *testing.T) {
	h := enrollReadyHost(t)
	hostID := h.data.request.GetHostId()
	// Model a strictly newer re-add so the target below would pass the
	// superseded-generation preconditions if the error were misclassified.
	enrolled := h.data.enrollments[hostID]
	enrolled.EnrollmentRevision = "2"
	enrolled.OperationID = "enroll-readd"
	enrolled.CurrentCredentialOperationID = "enroll-readd"
	h.data.enrollments[hostID] = enrolled
	h.service.store = &hookStore{fakeStore: h.data,
		disableHook: func(context.Context, string, string, *store.RemovalTarget, time.Time) (store.DisabledEnrollment, error) {
			return store.DisabledEnrollment{}, store.ErrOperationConflict
		}}
	target := json.RawMessage(`{"workspace_id":"` + h.data.request.GetAuthorization().GetWorkspaceId() +
		`","host_id":"` + hostID + `","enrollment_operation_id":"enroll-original","enrollment_revision":"1"}`)
	err := h.service.RemoveHostFromLog(context.Background(), hostID, "rm-op-1", target)
	if !errors.Is(err, ErrOperationConflict) {
		t.Fatalf("operation conflict error = %v, want %v", err, ErrOperationConflict)
	}
	if len(h.data.foreign) != 0 {
		t.Fatalf("operation conflict wrote foreign tombstones: %+v", h.data.foreign)
	}
	if len(h.data.removals) != 0 {
		t.Fatalf("operation conflict recorded removals: %+v", h.data.removals)
	}
}

// A superseded-generation tombstone write that itself diverges from the local
// removal row must fail closed rather than report the entry applied.
func TestRemoveHostFromLogPropagatesSupersededTombstoneConflict(t *testing.T) {
	h := enrollReadyHost(t)
	hostID := h.data.request.GetHostId()
	enrolled := h.data.enrollments[hostID]
	enrolled.EnrollmentRevision = "2"
	enrolled.OperationID = "enroll-readd"
	enrolled.CurrentCredentialOperationID = "enroll-readd"
	h.data.enrollments[hostID] = enrolled
	h.service.store = &hookStore{fakeStore: h.data,
		disableHook: func(context.Context, string, string, *store.RemovalTarget, time.Time) (store.DisabledEnrollment, error) {
			return store.DisabledEnrollment{}, store.ErrTargetMismatch
		},
		recordForeignHook: func(context.Context, string, string, *store.RemovalTarget, time.Time) error {
			return store.ErrTargetMismatch
		}}
	target := json.RawMessage(`{"workspace_id":"` + h.data.request.GetAuthorization().GetWorkspaceId() +
		`","host_id":"` + hostID + `","enrollment_operation_id":"enroll-original","enrollment_revision":"1"}`)
	err := h.service.RemoveHostFromLog(context.Background(), hostID, "rm-op-1", target)
	if !errors.Is(err, ErrTargetMismatch) {
		t.Fatalf("divergent tombstone error = %v, want %v", err, ErrTargetMismatch)
	}
}
