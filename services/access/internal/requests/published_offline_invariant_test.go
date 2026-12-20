package requests

import (
	"context"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// TestPublishedRequestIsNotFinalizedHostOfflineOnRetry wires the real SQLite
// store. A command that was acknowledged once is requeued for retry; if the
// Host is offline when that retry runs, Access must not report the already
// published delivery as "host_offline" (never forwarded), which would be final
// and would reject the Host's later authenticated result.
func TestPublishedRequestIsNotFinalizedHostOfflineOnRetry(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	current := time.Now().UTC().Truncate(time.Millisecond)
	grants := &fakeGrantAuthority{grants: map[string]store.AdmissionGrant{
		"h1|d1": {
			HostID: "h1", DeviceID: "d1", Active: true,
			GrantGeneration: 7, RevocationGeneration: 3, DeviceRevocationGeneration: 2,
		},
	}}
	relay := &fakeRelay{}
	presence := &fakePresence{online: map[string]bool{"h1": true}}
	service := newRealStoreRequestsService(t, data, relay, presence, grants, current)
	service.now = func() time.Time { return current }

	request := validRequest(current, "c1")
	row, created, err := service.Submit(ctx, input(request))
	if err != nil || !created {
		t.Fatalf("submit: row=%+v created=%v err=%v", row, created, err)
	}
	if len(relay.published) != 1 {
		t.Fatalf("first submission published %d requests, want 1", len(relay.published))
	}
	stored, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if !stored.PublishedOnce || stored.ForwardState != store.ForwardPublished {
		t.Fatalf("stored publication state = published_once:%v forward_state:%q", stored.PublishedOnce, stored.ForwardState)
	}
	// Keep the client lease live while the offline retries run; the device is
	// still waiting for this request.
	if renewed, err := data.RenewClientLease(ctx, "d1", row.RequestID, time.Hour); err != nil || !renewed {
		t.Fatalf("renew client lease: renewed=%v err=%v", renewed, err)
	}

	// The retry interval elapses while the Host is offline. The row was already
	// published once, so this retry cannot retroactively claim it was never
	// forwarded.
	current = current.Add(service.cfg.RetryInterval + time.Second)
	presence.online["h1"] = false
	if err := service.ForwardDue(ctx); err != nil {
		t.Fatal(err)
	}
	after, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if after.Status == whalereinv1.OnlineStatus_host_offline {
		t.Fatalf("published request was finalized host_offline after offline retry: %+v", after.Status)
	}
	if after.Status != whalereinv1.OnlineStatus_received || after.ForwardAttempts != 2 ||
		after.ForwardState != store.ForwardPending {
		t.Fatalf("first offline retry = status:%v attempts:%d state:%q, want received attempt 2 pending",
			after.Status, after.ForwardAttempts, after.ForwardState)
	}

	// One more offline retry exhausts the bounded forwarding budget. The
	// already-published row must still not become host_offline: it stays
	// received so the eventual Host result can settle it.
	current = current.Add(service.cfg.RetryInterval + time.Second)
	if err := service.ForwardDue(ctx); err != nil {
		t.Fatal(err)
	}
	exhausted, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if exhausted.Status != whalereinv1.OnlineStatus_received || exhausted.ForwardAttempts != 3 ||
		exhausted.ForwardState != store.ForwardPublished {
		t.Fatalf("published request after retry budget = status:%v attempts:%d state:%q, want received attempt 3 published",
			exhausted.Status, exhausted.ForwardAttempts, exhausted.ForwardState)
	}

	// The Host reconnects and returns its authenticated result; it must still
	// settle the already published command.
	result := &whalereinv1.HostResult{
		ProtocolVersion: 1,
		RequestId:       row.RequestID,
		HostId:          "h1",
		DeviceId:        "d1",
		CommandId:       "c1",
		PayloadDigest:   []byte("digest"),
		Status:          whalereinv1.OnlineStatus_succeeded,
		ResultBody:      []byte("answer"),
		RelayVersion:    RelayEpoch,
	}
	if err := service.HandleHostResult(ctx, "h1", result); err != nil {
		t.Fatalf("late host result: %v", err)
	}
	final, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if final.Status != whalereinv1.OnlineStatus_succeeded || string(final.ResultBody) != "answer" {
		t.Fatalf("later authenticated result did not settle the published request: status=%v body=%q", final.Status, final.ResultBody)
	}
}

func TestExpiredClientLeaseIsNotForwardedBeforeSweep(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	current := time.Now().UTC().Truncate(time.Millisecond)
	grants := &fakeGrantAuthority{grants: map[string]store.AdmissionGrant{
		"h1|d1": {
			HostID: "h1", DeviceID: "d1", Active: true,
			GrantGeneration: 7, RevocationGeneration: 3, DeviceRevocationGeneration: 2,
		},
	}}
	relay := &fakeRelay{}
	presence := &fakePresence{online: map[string]bool{"h1": true}}
	service := newRealStoreRequestsService(t, data, relay, presence, grants, current)
	service.now = func() time.Time { return current }

	request := validRequest(current, "c-lease")
	row, created, err := service.Submit(ctx, input(request))
	if err != nil || !created {
		t.Fatalf("submit: row=%+v created=%v err=%v", row, created, err)
	}
	if len(relay.published) != 1 {
		t.Fatalf("first submission published %d requests, want 1", len(relay.published))
	}

	// The client lease elapsed, but the periodic expiry sweep has not run yet.
	// Forwarding must not retry the request in that window: the device channel
	// may already be gone, so a Host retry could reject a still-owned command.
	current = current.Add(clientPollLease + time.Second)
	if err := service.ForwardDue(ctx); err != nil {
		t.Fatal(err)
	}
	after, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if after.Status != whalereinv1.OnlineStatus_received || after.ForwardAttempts != 1 ||
		after.ForwardState != store.ForwardPublished || len(relay.published) != 1 {
		t.Fatalf("expired-lease request was retried before sweep: status=%v attempts=%d state=%q publishes=%d",
			after.Status, after.ForwardAttempts, after.ForwardState, len(relay.published))
	}
}
