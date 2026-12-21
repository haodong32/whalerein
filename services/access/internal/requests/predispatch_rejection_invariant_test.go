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

// TestPreDispatchChannelRejectionDoesNotTerminalizeAmbiguousCommand covers the
// retry case observed in the chain fixture: a command that was already
// published (or was published/retried before its confirmation was lost) is
// re-forwarded after the Host reconnects. The Host's secure channel registry
// was reset by that reconnect, and the Host rejects the replay with
// online_status=rejected, error_code=unauthorized, "channel is not installed"
// before touching its command journal.
//
// That pre-dispatch channel failure says nothing about the earlier delivery:
// the first attempt may already have executed. Access must therefore not store
// it as terminal rejected/failed/host_offline. Keeping the row uncertain lets
// the retry lifecycle finish and a later authenticated Host result settle it.
func TestPreDispatchChannelRejectionDoesNotTerminalizeAmbiguousCommand(t *testing.T) {
	cases := []struct {
		name    string
		prepare func(t *testing.T, ctx context.Context, service *Service, data *store.Store, relay *fakeRelay, presence *fakePresence, current *time.Time, request *whalereinv1.HostRequest) store.Request
	}{
		{
			name: "published first attempt",
			prepare: func(t *testing.T, ctx context.Context, service *Service, data *store.Store, relay *fakeRelay, presence *fakePresence, current *time.Time, request *whalereinv1.HostRequest) store.Request {
				row, created, err := service.Submit(ctx, input(request))
				if err != nil || !created {
					t.Fatalf("submit: row=%+v created=%v err=%v", row, created, err)
				}
				renewAmbiguousCommandLease(t, ctx, data, row.RequestID)
				return row
			},
		},
		{
			name: "published retry attempt",
			prepare: func(t *testing.T, ctx context.Context, service *Service, data *store.Store, relay *fakeRelay, presence *fakePresence, current *time.Time, request *whalereinv1.HostRequest) store.Request {
				row, created, err := service.Submit(ctx, input(request))
				if err != nil || !created {
					t.Fatalf("submit: row=%+v created=%v err=%v", row, created, err)
				}
				renewAmbiguousCommandLease(t, ctx, data, row.RequestID)
				// Requeue the published row and let one retry be published.
				*current = current.Add(service.cfg.RetryInterval + time.Second)
				presence.online["h1"] = true
				if err := service.ForwardDue(ctx); err != nil {
					t.Fatal(err)
				}
				stored, err := data.GetRequest(ctx, row.RequestID)
				if err != nil {
					t.Fatal(err)
				}
				if !stored.PublishedOnce || stored.ForwardAttempts != 2 {
					t.Fatalf("published retry state = published_once:%v attempts:%d, want published_once:true attempt 2",
						stored.PublishedOnce, stored.ForwardAttempts)
				}
				return row
			},
		},
		{
			name: "unpublished ambiguous retry attempt",
			prepare: func(t *testing.T, ctx context.Context, service *Service, data *store.Store, relay *fakeRelay, presence *fakePresence, current *time.Time, request *whalereinv1.HostRequest) store.Request {
				relay.err = errors.New("ambiguous publish result")
				row, created, err := service.Submit(ctx, input(request))
				if err != nil || !created {
					t.Fatalf("submit: row=%+v created=%v err=%v", row, created, err)
				}
				renewAmbiguousCommandLease(t, ctx, data, row.RequestID)
				// The first publish returned an ambiguous error, so the row is
				// not marked published but already has a prior attempt. A
				// second attempt is now retried and loses its confirmation too.
				*current = current.Add(service.cfg.RetryInterval + time.Second)
				presence.online["h1"] = true
				relay.err = errors.New("still ambiguous")
				if err := service.ForwardDue(ctx); err != nil {
					t.Fatal(err)
				}
				stored, err := data.GetRequest(ctx, row.RequestID)
				if err != nil {
					t.Fatal(err)
				}
				if stored.PublishedOnce || stored.ForwardAttempts != 2 {
					t.Fatalf("ambiguous retry state = published_once:%v attempts:%d, want published_once:false attempt 2",
						stored.PublishedOnce, stored.ForwardAttempts)
				}
				return row
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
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

			row := tc.prepare(t, ctx, service, data, relay, presence, &current, request)

			// The reconnected Host has no channel for the replayed request and
			// rejects it before journal/dedup lookup. This is a bodyless
			// pre-dispatch failure, not source proof about the earlier publish.
			rejected := &whalereinv1.HostResult{
				ProtocolVersion: 1,
				RequestId:       row.RequestID,
				HostId:          "h1",
				DeviceId:        "d1",
				CommandId:       "c1",
				PayloadDigest:   []byte("digest"),
				Status:          whalereinv1.OnlineStatus_rejected,
				ErrorCode:       whalereinv1.ErrorCode_unauthorized,
				ErrorMessage:    "channel is not installed",
				RelayVersion:    RelayEpoch,
			}
			if err := service.HandleHostResult(ctx, "h1", rejected); err != nil {
				t.Fatalf("handle pre-dispatch rejection: %v", err)
			}
			after, err := data.GetRequest(ctx, row.RequestID)
			if err != nil {
				t.Fatal(err)
			}
			switch after.Status {
			case whalereinv1.OnlineStatus_rejected, whalereinv1.OnlineStatus_failed, whalereinv1.OnlineStatus_host_offline:
				t.Fatalf("pre-dispatch rejection terminalized ambiguous command: status=%v error_code=%v error=%q",
					after.Status, after.ErrorCode, after.ErrorMessage)
			}
			if after.ErrorCode == whalereinv1.ErrorCode_unauthorized {
				t.Fatalf("pre-dispatch rejection stored an authoritative unauthorized outcome: %+v", after)
			}

			// The original execution's authenticated outcome must still be able
			// to settle the row.
			succeeded := &whalereinv1.HostResult{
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
			if err := service.HandleHostResult(ctx, "h1", succeeded); err != nil {
				t.Fatalf("late authenticated success: %v", err)
			}
			final, err := data.GetRequest(ctx, row.RequestID)
			if err != nil {
				t.Fatal(err)
			}
			if final.Status != whalereinv1.OnlineStatus_succeeded || string(final.ResultBody) != "answer" {
				t.Fatalf("authenticated success did not settle ambiguous command: status=%v body=%q",
					final.Status, final.ResultBody)
			}
		})
	}
}

func renewAmbiguousCommandLease(t *testing.T, ctx context.Context, data *store.Store, requestID string) {
	t.Helper()
	if renewed, err := data.RenewClientLease(ctx, "d1", requestID, time.Hour); err != nil || !renewed {
		t.Fatalf("renew client lease: renewed=%v err=%v", renewed, err)
	}
}
