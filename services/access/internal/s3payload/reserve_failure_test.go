package s3payload_test

import (
	"context"
	"errors"
	"testing"

	"github.com/whalerein/whalerein/services/access/internal/s3payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// A failure to persist the provider upload id must fence the durable row that
// was already inserted and abort the just-created multipart upload. The row is
// identified by the reservation captured before SetPayloadUploadID; overwriting
// it with the failed call's zero value silently skips cleanup scheduling and
// leaves the row charged as reserved until its full expiry.
func TestReserveSchedulesCleanupWhenUploadIDPersistenceFails(t *testing.T) {
	f := newFixture(t)
	f.execSQL(`CREATE TRIGGER fail_upload_id
		BEFORE UPDATE OF upload_id ON temporary_ciphertext_objects
		BEGIN
			SELECT RAISE(ABORT, 'injected upload id write failure');
		END`)

	_, _, err := f.service.Reserve(
		context.Background(),
		f.reserveInput(77, []byte("x")),
		partsOf([]byte("x")),
		f.limits(),
	)
	if !errors.Is(err, s3payload.ErrUnavailable) {
		t.Fatalf("reserve error = %v, want unavailable", err)
	}
	object, getErr := f.store.GetPayload(context.Background(), objectID(77))
	if getErr != nil {
		t.Fatalf("reservation row was lost: %v", getErr)
	}
	if object.State != store.PayloadExpired {
		t.Fatalf("state = %q, want expired so cleanup owns the row", object.State)
	}
	if f.fake.uploadCount() != 0 {
		t.Fatalf("provider uploads = %d, want the unrecorded attempt aborted", f.fake.uploadCount())
	}
}
