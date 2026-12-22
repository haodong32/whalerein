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

func channelRejectionResult(
	requestID, commandID string,
	status whalereinv1.OnlineStatus,
	code whalereinv1.ErrorCode,
	detail string,
) *whalereinv1.HostResult {
	return &whalereinv1.HostResult{
		ProtocolVersion: 1,
		RequestId:       requestID,
		HostId:          "h1",
		DeviceId:        "d1",
		CommandId:       commandID,
		PayloadDigest:   []byte("digest"),
		ChannelId:       "channel-1",
		Status:          status,
		ErrorCode:       code,
		ErrorMessage:    detail,
		RelayVersion:    RelayEpoch,
	}
}

func succeededResult(requestID, commandID string) *whalereinv1.HostResult {
	result := channelRejectionResult(requestID, commandID,
		whalereinv1.OnlineStatus_succeeded, whalereinv1.ErrorCode_error_code_unspecified, "")
	result.ResultBody = []byte("answer")
	return result
}

// A Host reports a pre-dispatch channel failure when a durable command retry
// reaches a replacement Host connection before the Device channel is
// reinstalled. The previous attempt may already have executed, so neither the
// structured channel_replaced code nor the legacy Unauthorized + canonical
// channel detail may be stored as a terminal rejection.
func TestPreDispatchChannelRejectionIsDeferredNotApplied(t *testing.T) {
	cases := []struct {
		name   string
		status whalereinv1.OnlineStatus
		code   whalereinv1.ErrorCode
		detail string
	}{
		{
			name:   "legacy unauthorized channel not installed",
			status: whalereinv1.OnlineStatus_rejected,
			code:   whalereinv1.ErrorCode_unauthorized,
			detail: "channel is not installed",
		},
		{
			name:   "structured channel replaced",
			status: whalereinv1.OnlineStatus_rejected,
			code:   whalereinv1.ErrorCode_channel_replaced,
			detail: "channel is not installed",
		},
		{
			name:   "post-dispatch failed channel replaced",
			status: whalereinv1.OnlineStatus_failed,
			code:   whalereinv1.ErrorCode_channel_replaced,
			detail: "channel is not installed",
		},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			f := newFixture(t)
			f.store.rows["r1"] = store.Request{
				RequestID: "r1", HostID: "h1", DeviceID: "d1", CommandID: "c1",
				Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND, PayloadDigest: []byte("digest"),
				ChannelID: "channel-1", Status: whalereinv1.OnlineStatus_received,
				ForwardAttempts: 2, ForwardState: store.ForwardPending,
				PublishedOnce: true, ExpiresAt: f.now.Add(time.Minute),
			}
			result := channelRejectionResult("r1", "c1", test.status, test.code, test.detail)
			if err := f.service.HandleHostResult(context.Background(), "h1", result); err != nil {
				t.Fatal(err)
			}
			if len(f.store.applyCalls) != 0 {
				t.Fatalf("pre-dispatch channel rejection was applied as a terminal result: %+v", f.store.applyCalls)
			}
			if len(f.store.failures) != 1 || f.store.failures[0] != "r1" {
				t.Fatalf("pre-dispatch channel rejection did not schedule a retry: %v", f.store.failures)
			}
			// A later authenticated result still settles the ambiguous row.
			if err := f.service.HandleHostResult(context.Background(), "h1", succeededResult("r1", "c1")); err != nil {
				t.Fatal(err)
			}
			if len(f.store.applyCalls) != 1 || f.store.applyCalls[0].Status != whalereinv1.OnlineStatus_succeeded {
				t.Fatalf("later authenticated result did not settle the row: %+v", f.store.applyCalls)
			}
		})
	}
}

// The classification is narrow: an ordinary terminal command rejection with
// command_id must still be applied, not deferred as a channel failure.
func TestOrdinaryCommandRejectionIsStillTerminal(t *testing.T) {
	f := newFixture(t)
	f.store.rows["r1"] = store.Request{
		RequestID: "r1", HostID: "h1", DeviceID: "d1", CommandID: "c1",
		Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND, PayloadDigest: []byte("digest"),
		ChannelID: "channel-1", Status: whalereinv1.OnlineStatus_received,
		ForwardAttempts: 2, ForwardState: store.ForwardPending,
		PublishedOnce: true, ExpiresAt: f.now.Add(time.Minute),
	}
	result := channelRejectionResult("r1", "c1",
		whalereinv1.OnlineStatus_rejected, whalereinv1.ErrorCode_unauthorized, "device unauthorized")
	if err := f.service.HandleHostResult(context.Background(), "h1", result); err != nil {
		t.Fatal(err)
	}
	if len(f.store.failures) != 0 {
		t.Fatalf("ordinary rejection scheduled a retry: %v", f.store.failures)
	}
	if len(f.store.applyCalls) != 1 ||
		f.store.applyCalls[0].Status != whalereinv1.OnlineStatus_rejected ||
		f.store.applyCalls[0].ErrorCode != whalereinv1.ErrorCode_unauthorized {
		t.Fatalf("ordinary rejection was not applied: %+v", f.store.applyCalls)
	}
}

// An unpublished row whose publication was ambiguous exhausts its bounded
// retry budget as unknown/unavailable, never as a terminal rejection.
func TestAmbiguousCommandChannelRejectionExhaustsAsUnknown(t *testing.T) {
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
	if renewed, err := data.RenewClientLease(ctx, "d1", row.RequestID, time.Hour); err != nil || !renewed {
		t.Fatalf("renew client lease: renewed=%v err=%v", renewed, err)
	}
	afterSubmit, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if afterSubmit.PublishedOnce || afterSubmit.ForwardAttempts != 1 {
		t.Fatalf("ambiguous first attempt = published_once:%v attempts:%d",
			afterSubmit.PublishedOnce, afterSubmit.ForwardAttempts)
	}

	// The retry reaches a replacement Host connection before the Device channel
	// is reinstalled and the Host answers with the legacy pre-dispatch detail.
	rejection := channelRejectionResult(row.RequestID, "c1",
		whalereinv1.OnlineStatus_rejected, whalereinv1.ErrorCode_unauthorized, "channel is not installed")
	if err := service.HandleHostResult(ctx, "h1", rejection); err != nil {
		t.Fatal(err)
	}
	afterRejection, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if afterRejection.Status != whalereinv1.OnlineStatus_received {
		t.Fatalf("channel rejection finalized the ambiguous row: status=%v error=%v",
			afterRejection.Status, afterRejection.ErrorCode)
	}

	// Two more ambiguous attempts exhaust MaxAttempts=3; the row becomes the
	// documented unconfirmed unknown, not a terminal rejection.
	for attempt := 2; attempt <= 3; attempt++ {
		current = current.Add(service.cfg.RetryInterval + time.Second)
		if err := service.ForwardDue(ctx); err != nil {
			t.Fatal(err)
		}
	}
	exhausted, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if exhausted.Status != whalereinv1.OnlineStatus_unknown ||
		exhausted.ErrorCode != whalereinv1.ErrorCode_unavailable ||
		exhausted.ForwardAttempts != 3 {
		t.Fatalf("exhausted ambiguous command = status:%v error:%v attempts:%d, want unknown/unavailable/3",
			exhausted.Status, exhausted.ErrorCode, exhausted.ForwardAttempts)
	}

	// A later authenticated result still settles an unknown durable command.
	if err := service.HandleHostResult(ctx, "h1", succeededResult(row.RequestID, "c1")); err != nil {
		t.Fatal(err)
	}
	settled, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if settled.Status != whalereinv1.OnlineStatus_succeeded || string(settled.ResultBody) != "answer" {
		t.Fatalf("later result did not settle the unknown row: status=%v body=%q",
			settled.Status, settled.ResultBody)
	}
}

// A row known to have been published (published_once=1) keeps the documented
// received state when its retry budget exhausts after a channel rejection; a
// later authenticated result still settles it. It never becomes rejected.
func TestPublishedCommandChannelRejectionStaysReceivedUntilSettled(t *testing.T) {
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
	if renewed, err := data.RenewClientLease(ctx, "d1", row.RequestID, time.Hour); err != nil || !renewed {
		t.Fatalf("renew client lease: renewed=%v err=%v", renewed, err)
	}
	published, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if !published.PublishedOnce || published.ForwardAttempts != 1 {
		t.Fatalf("published first attempt = published_once:%v attempts:%d",
			published.PublishedOnce, published.ForwardAttempts)
	}

	// Current Hosts report the structured channel_replaced outcome.
	rejection := channelRejectionResult(row.RequestID, "c1",
		whalereinv1.OnlineStatus_rejected, whalereinv1.ErrorCode_channel_replaced, "channel is not installed")
	if err := service.HandleHostResult(ctx, "h1", rejection); err != nil {
		t.Fatal(err)
	}
	afterRejection, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if afterRejection.Status != whalereinv1.OnlineStatus_received ||
		afterRejection.ForwardState != store.ForwardPending ||
		!afterRejection.PublishedOnce {
		t.Fatalf("published channel rejection = status:%v state:%q published_once:%v, want received/pending/published",
			afterRejection.Status, afterRejection.ForwardState, afterRejection.PublishedOnce)
	}

	// Retries after the rejection fail at transport; the published row stays
	// received rather than becoming terminal host_offline/unknown/rejected.
	relay.err = errors.New("still offline")
	for attempt := 2; attempt <= 3; attempt++ {
		current = current.Add(service.cfg.RetryInterval + time.Second)
		if err := service.ForwardDue(ctx); err != nil {
			t.Fatal(err)
		}
	}
	exhausted, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if exhausted.Status != whalereinv1.OnlineStatus_received ||
		exhausted.ForwardAttempts != 3 ||
		exhausted.PublishedOnce != true {
		t.Fatalf("exhausted published command = status:%v attempts:%d published_once:%v, want received/3/true",
			exhausted.Status, exhausted.ForwardAttempts, exhausted.PublishedOnce)
	}

	if err := service.HandleHostResult(ctx, "h1", succeededResult(row.RequestID, "c1")); err != nil {
		t.Fatal(err)
	}
	settled, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if settled.Status != whalereinv1.OnlineStatus_succeeded || string(settled.ResultBody) != "answer" {
		t.Fatalf("later result did not settle the published row: status=%v body=%q",
			settled.Status, settled.ResultBody)
	}
}

// An ambiguous command already recorded as unknown must not be terminalized as
// failed by a later pre-dispatch channel failure. That reply says nothing about
// whether the original attempt executed, and WIRE requires the channel failure
// to be treated as deferred/retry, never terminal; only a later authenticated
// succeeded/failed journal result may settle the unknown row.
func TestUnknownCommandChannelFailureDoesNotTerminalizeAsFailed(t *testing.T) {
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
	if renewed, err := data.RenewClientLease(ctx, "d1", row.RequestID, time.Hour); err != nil || !renewed {
		t.Fatalf("renew client lease: renewed=%v err=%v", renewed, err)
	}
	for attempt := 2; attempt <= 3; attempt++ {
		current = current.Add(service.cfg.RetryInterval + time.Second)
		if err := service.ForwardDue(ctx); err != nil {
			t.Fatal(err)
		}
	}
	exhausted, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if exhausted.Status != whalereinv1.OnlineStatus_unknown ||
		exhausted.ErrorCode != whalereinv1.ErrorCode_unavailable ||
		exhausted.ForwardAttempts != 3 {
		t.Fatalf("exhausted ambiguous command = status:%v error:%v attempts:%d, want unknown/unavailable/3",
			exhausted.Status, exhausted.ErrorCode, exhausted.ForwardAttempts)
	}

	// The replacement Host reports a post-dispatch channel failure for a
	// replay. It must leave the unknown row uncertain, not terminal failed.
	failure := channelRejectionResult(row.RequestID, "c1",
		whalereinv1.OnlineStatus_failed, whalereinv1.ErrorCode_channel_replaced, "channel is not installed")
	if err := service.HandleHostResult(ctx, "h1", failure); err != nil {
		t.Fatal(err)
	}
	afterFailure, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if afterFailure.Status != whalereinv1.OnlineStatus_unknown ||
		afterFailure.ErrorCode != whalereinv1.ErrorCode_unavailable {
		t.Fatalf("pre-dispatch channel failure terminalized the unknown row: status=%v error=%v",
			afterFailure.Status, afterFailure.ErrorCode)
	}

	// A later authenticated journal result still settles the unknown row.
	if err := service.HandleHostResult(ctx, "h1", succeededResult(row.RequestID, "c1")); err != nil {
		t.Fatal(err)
	}
	settled, err := data.GetRequest(ctx, row.RequestID)
	if err != nil {
		t.Fatal(err)
	}
	if settled.Status != whalereinv1.OnlineStatus_succeeded || string(settled.ResultBody) != "answer" {
		t.Fatalf("later result did not settle the unknown row: status=%v body=%q",
			settled.Status, settled.ResultBody)
	}
}
