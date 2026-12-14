package broker

import (
	"context"
	"testing"
	"time"
)

// The in-process transport is the presence authority: a subscribed session
// makes an empty node ready, and losing the session withdraws readiness. The
// retired broker-snapshot path used to leave this false forever.
func TestConnectedTransportMakesPresenceAvailable(t *testing.T) {
	session := newFakeSession()
	service := testService(t, &fakeConnector{sessions: []*fakeSession{session}})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go func() { _ = service.Run(ctx) }()

	deadline := time.Now().Add(2 * time.Second)
	for !service.Ready() && time.Now().Before(deadline) {
		time.Sleep(2 * time.Millisecond)
	}
	if !service.Ready() {
		t.Fatal("a subscribed transport did not become ready")
	}
	if !service.Presence().Available() {
		t.Fatal("an empty but subscribed node reported unavailable presence")
	}

	close(session.done)
	deadline = time.Now().Add(2 * time.Second)
	for service.Ready() && time.Now().Before(deadline) {
		time.Sleep(2 * time.Millisecond)
	}
	if service.Ready() {
		t.Fatal("a closed transport stayed ready")
	}
	if service.Presence().Available() {
		t.Fatal("presence stayed available after the transport closed")
	}
}
