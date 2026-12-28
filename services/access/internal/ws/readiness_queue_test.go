package ws

import (
	"context"
	"fmt"
	"sync/atomic"
	"testing"
	"time"
)

func TestStartReadinessWorkQueuesBeyondSlotCapAndCoalescesPerHost(t *testing.T) {
	srv := newRelayTestServer(t)
	ctx := context.Background()
	srv.relay.baseCtx.Store(&ctx)

	block := make(chan struct{})
	started := make(chan struct{}, maxReadyWorkSlots)

	// Fill all 32 readiness worker slots.
	for i := 0; i < maxReadyWorkSlots; i++ {
		key := readyWorkKey{hostID: fmt.Sprintf("blocker-%d", i), kind: "ready"}
		if !srv.startReadinessWork(key, 5*time.Second, func(context.Context) {
			started <- struct{}{}
			<-block
		}) {
			t.Fatalf("failed to start blocker slot %d", i)
		}
	}
	for i := 0; i < maxReadyWorkSlots; i++ {
		<-started
	}

	// Queue two updates for the same host+kind while saturated: the second
	// should coalesce over the first without dropping the host's readiness work.
	var staleRan atomic.Bool
	latestDone := make(chan struct{})
	hostKey := readyWorkKey{hostID: "host-burst", kind: "ready"}
	if !srv.startReadinessWork(hostKey, 5*time.Second, func(context.Context) {
		staleRan.Store(true)
	}) {
		t.Fatal("expected saturated readiness work to queue instead of dropping")
	}
	if !srv.startReadinessWork(hostKey, 5*time.Second, func(context.Context) {
		close(latestDone)
	}) {
		t.Fatal("expected coalesced readiness work to succeed")
	}

	// Queue an advertise item for the same host (distinct kind must not collide).
	advertiseDone := make(chan struct{})
	if !srv.startReadinessWork(readyWorkKey{hostID: "host-burst", kind: "advertise"}, 5*time.Second, func(context.Context) {
		close(advertiseDone)
	}) {
		t.Fatal("expected advertise work to queue")
	}

	// Release the blockers and verify the queued work drains cleanly.
	close(block)
	select {
	case <-latestDone:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for queued readiness work to run")
	}
	select {
	case <-advertiseDone:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for queued advertise work to run")
	}
	srv.ShutdownRelay()
	if staleRan.Load() {
		t.Fatal("superseded queued readiness item for the same host should have been coalesced")
	}
}
