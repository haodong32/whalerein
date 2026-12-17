package wstest

import (
	"context"
	"testing"
)

// TestAdmitSessionPermitRejectsUninitializedHarness pins the fail-closed guard
// used by both AdmitPermit and the transport authenticator. A zero Harness has
// no production admission service, so it must refuse instead of panicking or
// treating the permit as admitted.
func TestAdmitSessionPermitRejectsUninitializedHarness(t *testing.T) {
	if _, err := (&Harness{}).admitSessionPermit(context.Background(), "permit-token"); err == nil {
		t.Fatal("uninitialized harness admitted a session permit")
	}
	if _, err := (*Harness)(nil).admitSessionPermit(context.Background(), "permit-token"); err == nil {
		t.Fatal("nil harness admitted a session permit")
	}
}
