package requests

import (
	"context"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// TestSubmitDoesNotBlockBehindUnrelatedSlowHostBatch proves that Submit for a
// healthy host returns its durable receipt immediately without draining due
// rows belonging to an unrelated slow/stalled host on the caller's goroutine.
func TestSubmitDoesNotBlockBehindUnrelatedSlowHostBatch(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)

	grants := &fakeGrantAuthority{grants: map[string]store.AdmissionGrant{
		"host-slow|d-slow": {HostID: "host-slow", DeviceID: "d-slow", Active: true, GrantGeneration: 1},
		"host-fast|d-fast": {HostID: "host-fast", DeviceID: "d-fast", Active: true, GrantGeneration: 1},
	}}
	presence := &fakePresence{online: map[string]bool{
		"host-slow": true,
		"host-fast": true,
	}}
	slowGate := make(chan struct{})
	defer close(slowGate)
	relay := &fakeRelay{
		publish: func(pubCtx context.Context, req *whalereinv1.HostRequest) error {
			if req.GetHostId() == "host-slow" {
				select {
				case <-slowGate:
					return nil
				case <-pubCtx.Done():
					return pubCtx.Err()
				}
			}
			return nil
		},
	}

	service := newRealStoreRequestsService(t, data, relay, presence, grants, now)
	service.now = func() time.Time { return now }

	// Seed 2 due received/pending rows for host-slow directly in SQLite.
	for _, id := range []struct{ reqID, cmdID string }{
		{"slow-req-1", "slow-cmd-1"},
		{"slow-req-2", "slow-cmd-2"},
	} {
		lease := now.Add(time.Minute)
		if _, err := data.CreateRequest(ctx, store.Request{
			RequestID:        id.reqID,
			HostID:           "host-slow",
			DeviceID:         "d-slow",
			CommandID:        id.cmdID,
			PayloadDigest:    []byte("digest"),
			Kind:             whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
			Status:           whalereinv1.OnlineStatus_received,
			ProtocolVersion:  1,
			RelayVersion:     RelayEpoch,
			RequestBody:      []byte("ciphertext"),
			ForwardState:     store.ForwardPending,
			ForwardAfter:     now.Add(-time.Second),
			ExpiresAt:        now.Add(time.Minute),
			CreatedAt:        now.Add(-time.Second),
			UpdatedAt:        now.Add(-time.Second),
			ClientLeaseUntil: &lease,
			ClientLeaseState: store.ClientLeaseLive,
			Stamp:            &store.GrantStamp{GrantGeneration: 1, ResultLimitBytes: 16 << 20},
		}); err != nil {
			t.Fatalf("seed %s: %v", id.reqID, err)
		}
	}

	fastReq := validRequest(now, "fast-cmd-1")
	fastReq.RequestId = "fast-req-1"
	fastReq.HostId = "host-fast"
	fastReq.DeviceId = "d-fast"

	submitCtx, cancel := context.WithTimeout(ctx, 200*time.Millisecond)
	defer cancel()
	start := time.Now()
	row, created, err := service.Submit(submitCtx, SubmitInput{
		HostID:   "host-fast",
		DeviceID: "d-fast",
		Request:  fastReq,
	})
	elapsed := time.Since(start)
	if err != nil || !created {
		t.Fatalf("Submit(host-fast): row=%+v created=%v err=%v", row, created, err)
	}
	if elapsed >= 150*time.Millisecond {
		t.Fatalf("Submit(host-fast) blocked %v behind unrelated host-slow batch; want immediate receipt", elapsed)
	}
}

// TestSubmitWakesBackgroundRunWithoutBlocking proves that when Service.Run is
// active, Submit returns immediately even if the submitting Host's own
// transport publish would block, and signals forwardWake so Run forwards it
// without waiting for the periodic ForwardInterval ticker.
func TestSubmitWakesBackgroundRunWithoutBlocking(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)

	grants := &fakeGrantAuthority{grants: map[string]store.AdmissionGrant{
		"h1|d1": {HostID: "h1", DeviceID: "d1", Active: true, GrantGeneration: 1},
	}}
	presence := &fakePresence{online: map[string]bool{"h1": true}}
	forwarded := make(chan string, 1)
	releasePublish := make(chan struct{})
	relay := &fakeRelay{
		publish: func(pubCtx context.Context, req *whalereinv1.HostRequest) error {
			select {
			case <-releasePublish:
			case <-pubCtx.Done():
				return pubCtx.Err()
			}
			select {
			case forwarded <- req.GetRequestId():
			default:
			}
			return nil
		},
	}

	service := newRealStoreRequestsService(t, data, relay, presence, grants, now)
	service.cfg.ForwardInterval = time.Hour // ticker must NOT be what wakes forwarding
	service.now = func() time.Time { return now }

	runCtx, stopRun := context.WithCancel(ctx)
	runDone := make(chan struct{})
	go func() {
		_ = service.Run(runCtx)
		close(runDone)
	}()
	defer func() {
		stopRun()
		<-runDone
	}()

	// Wait until Run has registered as active.
	deadline := time.Now().Add(time.Second)
	for service.runActive.Load() == 0 && time.Now().Before(deadline) {
		time.Sleep(time.Millisecond)
	}
	if service.runActive.Load() == 0 {
		t.Fatal("Service.Run did not become active")
	}

	req := validRequest(now, "cmd-wake-1")
	req.RequestId = "req-wake-1"
	submitCtx, cancelSubmit := context.WithTimeout(ctx, 200*time.Millisecond)
	defer cancelSubmit()
	row, created, err := service.Submit(submitCtx, input(req))
	if err != nil || !created || row.Status != whalereinv1.OnlineStatus_received {
		close(releasePublish)
		t.Fatalf("Submit: row=%+v created=%v err=%v", row, created, err)
	}
	close(releasePublish)
	select {
	case gotID := <-forwarded:
		if gotID != "req-wake-1" {
			t.Fatalf("forwarded request id = %q, want req-wake-1", gotID)
		}
	case <-time.After(time.Second):
		t.Fatal("Submit did not wake Service.Run to forward the new request")
	}
}
