package requests

import (
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"github.com/whalerein/whalerein/services/access/internal/store/storetest"
)

// TestAmbiguousPublishedRequestIsNotFinalizedHostOfflineOnRetry covers the
// publication-error path: PublishRequest may have written the frame before
// returning an ambiguous error, so published_once stays false while
// forward_attempts records the attempt. An offline retry must not turn that
// uncertain delivery into the final "never forwarded" host_offline status; it
// keeps retrying and records unknown when the bounded budget is exhausted, and
// a later authenticated Host result can still settle it.
func TestAmbiguousPublishedRequestIsNotFinalizedHostOfflineOnRetry(t *testing.T) {
	ctx := context.Background()
	data, _ := storetest.NewSQLite(t)
	current := time.Now().UTC().Truncate(time.Millisecond)
	grants := &fakeGrantAuthority{grants: map[string]store.AdmissionGrant{
		"h1|d1": {
			HostID: "h1", DeviceID: "d1", Active: true,
			GrantGeneration: 7, RevocationGeneration: 3, DeviceRevocationGeneration: 2,
		},
	}}
	relay := &fakeRelay{err: errors.New("ambiguous publish result")}
	presence := &fakePresence{online: map[string]bool{"h1": true}}
	service := newRealStoreRequestsService(t, data, relay, presence, grants, current)
	service.now = func() time.Time { return current }

	request := validRequest(current, "c1")
	row, created, err := service.Submit(ctx, input(request))
	if err != nil || !created {
		t.Fatalf("submit: row=%+v created=%v err=%v", row, created, err)
	}
	afterSubmit, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if afterSubmit.PublishedOnce || afterSubmit.ForwardAttempts != 1 || afterSubmit.Status != whalereinv1.OnlineStatus_received {
		t.Fatalf("ambiguous first attempt state = published_once:%v attempts:%d status:%v",
			afterSubmit.PublishedOnce, afterSubmit.ForwardAttempts, afterSubmit.Status)
	}
	// Keep the client lease live while the offline retries run; the device is
	// still waiting for this request.
	if renewed, err := data.RenewClientLease(ctx, "d1", row.RequestID, time.Hour); err != nil || !renewed {
		t.Fatalf("renew client lease: renewed=%v err=%v", renewed, err)
	}

	// The Host is offline when the retry runs. The earlier attempt may have
	// delivered the frame, so this retry must not finalize host_offline.
	current = current.Add(service.cfg.RetryInterval + time.Second)
	presence.online["h1"] = false
	relay.err = errors.New("still offline")
	if err := service.ForwardDue(ctx); err != nil {
		t.Fatal(err)
	}
	retried, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if retried.Status != whalereinv1.OnlineStatus_received || retried.ForwardAttempts != 2 ||
		retried.ForwardState != store.ForwardPending {
		t.Fatalf("first offline retry = status:%v attempts:%d state:%q, want received attempt 2 pending",
			retried.Status, retried.ForwardAttempts, retried.ForwardState)
	}

	// One more offline retry exhausts the budget; the outcome becomes the
	// documented unconfirmed unknown instead of host_offline.
	current = current.Add(service.cfg.RetryInterval + time.Second)
	if err := service.ForwardDue(ctx); err != nil {
		t.Fatal(err)
	}
	exhausted, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if exhausted.Status != whalereinv1.OnlineStatus_unknown || exhausted.ForwardAttempts != 3 {
		t.Fatalf("exhausted ambiguous delivery = status:%v attempts:%d, want unknown attempt 3",
			exhausted.Status, exhausted.ForwardAttempts)
	}

	// A later authenticated result can still settle unknown.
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
		t.Fatalf("later authenticated result did not settle the ambiguous request: status=%v body=%q", final.Status, final.ResultBody)
	}
}
