package requests

import (
	"context"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

// Hub answers a duplicate command whose first execution is still Admitted with
// explicit host_accepted (in-progress). That is a transient duplicate answer,
// not permission to make Core stop waiting: the immediate publish retry may
// race the first execution. Keep the row retryable so a later duplicate can
// recover the confirmed journal result.
func TestHostAcceptedDuplicateCommandResultIsDeferred(t *testing.T) {
	f := newFixture(t)
	f.store.rows["r1"] = store.Request{
		RequestID: "r1", HostID: "h1", DeviceID: "d1", CommandID: "c1",
		Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND, PayloadDigest: []byte("digest"),
		ChannelID: "channel-1", Status: whalereinv1.OnlineStatus_received,
		ForwardAttempts: 1, ForwardState: store.ForwardPending, ExpiresAt: f.now.Add(time.Minute),
	}
	uncertain := &whalereinv1.HostResult{
		ProtocolVersion: 1, RequestId: "r1", HostId: "h1", DeviceId: "d1", CommandId: "c1",
		PayloadDigest: []byte("digest"), ChannelId: "channel-1",
		Status: whalereinv1.OnlineStatus_host_accepted, ErrorCode: whalereinv1.ErrorCode_conflict,
		ErrorMessage: "operation is still in progress", RelayVersion: RelayEpoch,
	}
	if err := f.service.HandleHostResult(context.Background(), "h1", uncertain); err != nil {
		t.Fatal(err)
	}
	if len(f.store.applyCalls) != 0 {
		t.Fatalf("uncertain duplicate was stored as a terminal result: %+v", f.store.applyCalls)
	}
	if len(f.store.failures) != 1 || f.store.failures[0] != "r1" {
		t.Fatalf("uncertain duplicate did not schedule retry: %v", f.store.failures)
	}

	confirmed := proto.Clone(uncertain).(*whalereinv1.HostResult)
	confirmed.Status = whalereinv1.OnlineStatus_succeeded
	confirmed.ErrorCode = whalereinv1.ErrorCode_error_code_unspecified
	confirmed.ErrorMessage = ""
	confirmed.ResultBody = []byte("answer")
	if err := f.service.HandleHostResult(context.Background(), "h1", confirmed); err != nil {
		t.Fatal(err)
	}
	if len(f.store.applyCalls) != 1 || f.store.applyCalls[0].Status != whalereinv1.OnlineStatus_succeeded {
		t.Fatalf("confirmed duplicate did not settle: %+v", f.store.applyCalls)
	}
}

// A journal Unknown answer is outer unknown + unavailable. It is a genuine
// terminal uncertain outcome and must be persisted as unknown, not deferred.
func TestTerminalUnknownUnavailableResultIsPersisted(t *testing.T) {
	f := newFixture(t)
	f.store.rows["r1"] = store.Request{
		RequestID: "r1", HostID: "h1", DeviceID: "d1", CommandID: "c1",
		Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND, PayloadDigest: []byte("digest"),
		ChannelID: "channel-1", Status: whalereinv1.OnlineStatus_received,
		ForwardAttempts: 1, ForwardState: store.ForwardPending, ExpiresAt: f.now.Add(time.Minute),
	}
	result := &whalereinv1.HostResult{
		ProtocolVersion: 1, RequestId: "r1", HostId: "h1", DeviceId: "d1", CommandId: "c1",
		PayloadDigest: []byte("digest"), ChannelId: "channel-1",
		Status: whalereinv1.OnlineStatus_unknown, ErrorCode: whalereinv1.ErrorCode_unavailable,
		ErrorMessage: "operation outcome is uncertain", RelayVersion: RelayEpoch,
	}
	if err := f.service.HandleHostResult(context.Background(), "h1", result); err != nil {
		t.Fatal(err)
	}
	if len(f.store.applyCalls) != 1 || f.store.applyCalls[0].Status != whalereinv1.OnlineStatus_unknown ||
		f.store.applyCalls[0].ErrorCode != whalereinv1.ErrorCode_unavailable ||
		f.store.applyCalls[0].ErrorMessage != "operation outcome is uncertain" {
		t.Fatalf("terminal unknown result = %+v", f.store.applyCalls)
	}
	if len(f.store.failures) != 0 {
		t.Fatalf("terminal unknown scheduled a retry: %v", f.store.failures)
	}
}

// A duplicate command whose journal row is already Unknown also answers outer
// unknown + unavailable and must settle as unknown even on a retried row.
func TestDuplicateWhileJournalUnknownUnavailablePersistsUnknown(t *testing.T) {
	f := newFixture(t)
	f.store.rows["r1"] = store.Request{
		RequestID: "r1", HostID: "h1", DeviceID: "d1", CommandID: "c1",
		Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND, PayloadDigest: []byte("digest"),
		ChannelID: "channel-1", Status: whalereinv1.OnlineStatus_received,
		ForwardAttempts: 2, ForwardState: store.ForwardPending, ExpiresAt: f.now.Add(time.Minute),
	}
	result := &whalereinv1.HostResult{
		ProtocolVersion: 1, RequestId: "r1", HostId: "h1", DeviceId: "d1", CommandId: "c1",
		PayloadDigest: []byte("digest"), ChannelId: "channel-1",
		Status: whalereinv1.OnlineStatus_unknown, ErrorCode: whalereinv1.ErrorCode_unavailable,
		ErrorMessage: "operation outcome is uncertain", RelayVersion: RelayEpoch,
	}
	if err := f.service.HandleHostResult(context.Background(), "h1", result); err != nil {
		t.Fatal(err)
	}
	if len(f.store.applyCalls) != 1 || f.store.applyCalls[0].Status != whalereinv1.OnlineStatus_unknown {
		t.Fatalf("duplicate Unknown journal result = %+v", f.store.applyCalls)
	}
	if len(f.store.failures) != 0 {
		t.Fatalf("duplicate Unknown journal result scheduled a retry: %v", f.store.failures)
	}
}

// A legacy/pre-existing PAIRING_AUTHORIZE row in the generic requests table
// (kind 5) must follow the pairing retry lifecycle when its first claim finds
// the Host offline, not become a final host_offline outcome. Current pairing
// COMMITs use the separate pairing_evidence outbox; this preserves the
// request-table compatibility path.
func TestLegacyPairingAuthorizeOfflineFirstClaimRetries(t *testing.T) {
	f := newFixture(t)
	f.store.claimRows = []store.Request{{
		RequestID: "pair-commit-1", HostID: "h1", DeviceID: "d1",
		Kind:   whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE,
		Status: whalereinv1.OnlineStatus_received, ForwardState: store.ForwardPending,
		ForwardAttempts: 1, ExpiresAt: f.now.Add(time.Minute),
	}}
	f.presence.online["h1"] = false
	if err := f.service.ForwardDue(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(f.store.applyCalls) != 0 {
		t.Fatalf("offline pairing row was finalized: %+v", f.store.applyCalls)
	}
	if len(f.store.failures) != 1 || f.store.failures[0] != "pair-commit-1" {
		t.Fatalf("offline pairing row was not scheduled for retry: %v", f.store.failures)
	}
}
