package route

import (
	"context"
	"errors"
	"net/http"
	"strings"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	accesssync "github.com/whalerein/whalerein/services/access/internal/sync"
)

func controlWithResponder(t *testing.T, respond func(*whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int)) *SyncControl {
	t.Helper()
	control, _ := syncControlFixture(t, respond)
	return control
}

func attachFixture(outcome whalereinv1.RouteOutcome) *whalereinv1.HostRouteAttach {
	return &whalereinv1.HostRouteAttach{
		HostId: "host", NodeId: "node-a", Incarnation: "inc-1", Generation: 3,
	}
}

func closeFixture() *whalereinv1.HostRouteClose {
	return &whalereinv1.HostRouteClose{
		HostId: "host", NodeId: "node-a", Incarnation: "inc-1", Generation: 3,
	}
}

func TestSyncControlMapsAttachOutcomes(t *testing.T) {
	for _, tc := range []struct {
		name    string
		outcome whalereinv1.RouteOutcome
		wantErr bool
	}{
		{"committed", whalereinv1.RouteOutcome_ROUTE_COMMITTED, false},
		{"idempotent", whalereinv1.RouteOutcome_ROUTE_IDEMPOTENT, false},
		{"refused", whalereinv1.RouteOutcome_ROUTE_REFUSED, true},
		{"stale", whalereinv1.RouteOutcome_ROUTE_STALE, true},
		{"conflict", whalereinv1.RouteOutcome_ROUTE_CONFLICT, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			control := controlWithResponder(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
				return eventsResponse(request, func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
					return routeAttachEvent(event, tc.outcome)
				}), 0
			})
			err := control.Attach(context.Background(), attachFixture(tc.outcome))
			if tc.wantErr {
				if !errors.Is(err, ErrRouteAttachRefused) {
					t.Fatalf("attach error = %v, want ErrRouteAttachRefused", err)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
		})
	}
}

func TestSyncControlAttachRequiresAReceipt(t *testing.T) {
	control := controlWithResponder(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		return eventsResponse(request, func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			return &whalereinv1.NodeSyncEventResult{EventId: event.GetEventId(), Status: accesssync.EventResultApplied}
		}), 0
	})
	if err := control.Attach(context.Background(), attachFixture(whalereinv1.RouteOutcome_ROUTE_COMMITTED)); err == nil ||
		!strings.Contains(err.Error(), "receipt is missing") {
		t.Fatalf("missing receipt error = %v", err)
	}
}

func TestSyncControlAttachMapsAReceiptlessRefusal(t *testing.T) {
	control := controlWithResponder(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		return eventsResponse(request, func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			return &whalereinv1.NodeSyncEventResult{
				EventId: event.GetEventId(), Status: accesssync.EventResultRefused,
				Error: "node incarnation does not match",
			}
		}), 0
	})
	err := control.Attach(context.Background(), attachFixture(whalereinv1.RouteOutcome_ROUTE_COMMITTED))
	if !errors.Is(err, ErrRouteAttachRefused) || !strings.Contains(err.Error(), "node incarnation") {
		t.Fatalf("refusal error = %v", err)
	}
}

func TestSyncControlAttachValidation(t *testing.T) {
	control := controlWithResponder(t, nil)
	if err := control.Attach(context.Background(), &whalereinv1.HostRouteAttach{}); err == nil {
		t.Fatal("empty attach was accepted")
	}
	if err := control.Attach(context.Background(), nil); err == nil {
		t.Fatal("nil attach was accepted")
	}
	var nilControl *SyncControl
	if err := nilControl.Attach(context.Background(), attachFixture(whalereinv1.RouteOutcome_ROUTE_COMMITTED)); err == nil {
		t.Fatal("nil control accepted an attach")
	}
	empty := &SyncControl{}
	if err := empty.Attach(context.Background(), attachFixture(whalereinv1.RouteOutcome_ROUTE_COMMITTED)); err == nil {
		t.Fatal("control without a client accepted an attach")
	}
}

func TestSyncControlCloseOutcomes(t *testing.T) {
	for _, tc := range []struct {
		name   string
		result func(*whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult
		want   bool
	}{
		{"committed", func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			return routeCloseEvent(event, whalereinv1.RouteOutcome_ROUTE_COMMITTED)
		}, false},
		{"stale", func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			return routeCloseEvent(event, whalereinv1.RouteOutcome_ROUTE_STALE)
		}, true},
		{"applied without receipt", func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			return &whalereinv1.NodeSyncEventResult{EventId: event.GetEventId(), Status: accesssync.EventResultApplied}
		}, false},
		{"refused without receipt", func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			return &whalereinv1.NodeSyncEventResult{EventId: event.GetEventId(), Status: accesssync.EventResultRefused, Error: "host mismatch"}
		}, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			control := controlWithResponder(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
				return eventsResponse(request, tc.result), 0
			})
			err := control.Close(context.Background(), closeFixture())
			if tc.want && err == nil {
				t.Fatal("refused close reported success")
			}
			if !tc.want && err != nil {
				t.Fatal(err)
			}
		})
	}
}

func TestSyncControlCloseValidation(t *testing.T) {
	control := controlWithResponder(t, nil)
	if err := control.Close(context.Background(), nil); err == nil {
		t.Fatal("nil close was accepted")
	}
	if err := control.Close(context.Background(), &whalereinv1.HostRouteClose{}); err == nil {
		t.Fatal("empty close was accepted")
	}
	empty := &SyncControl{}
	if err := empty.Close(context.Background(), closeFixture()); err == nil {
		t.Fatal("control without a client accepted a close")
	}
}

func TestSyncControlInventory(t *testing.T) {
	control := controlWithResponder(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		return eventsResponse(request, func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			return &whalereinv1.NodeSyncEventResult{
				EventId: event.GetEventId(), Status: accesssync.EventResultApplied,
				Receipt: &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_RouteInventoryAck{
					RouteInventoryAck: &whalereinv1.NodeInventoryAck{InventorySequence: 7},
				}},
			}
		}), 0
	})
	ack, err := control.Inventory(context.Background(), "node-a", "inc-1", []*whalereinv1.HostRoute{{HostId: "host"}})
	if err != nil {
		t.Fatal(err)
	}
	if ack.GetInventorySequence() != 7 {
		t.Fatalf("inventory ack = %#v", ack)
	}
	// The same inventory reuses the durable event id.
	if _, err := control.Inventory(context.Background(), "node-a", "inc-1", []*whalereinv1.HostRoute{{HostId: "host"}}); err != nil {
		t.Fatal(err)
	}
}

func TestSyncControlInventoryFailures(t *testing.T) {
	for _, tc := range []struct {
		name   string
		result func(*whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult
		want   string
	}{
		{"refused", func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			return &whalereinv1.NodeSyncEventResult{EventId: event.GetEventId(), Status: accesssync.EventResultRefused, Error: "not current"}
		}, "not current"},
		{"missing ack", func(event *whalereinv1.NodeSyncEvent) *whalereinv1.NodeSyncEventResult {
			return &whalereinv1.NodeSyncEventResult{EventId: event.GetEventId(), Status: accesssync.EventResultApplied}
		}, "acknowledgement is missing"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			control := controlWithResponder(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
				return eventsResponse(request, tc.result), 0
			})
			_, err := control.Inventory(context.Background(), "node-a", "inc-1", nil)
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("inventory error = %v", err)
			}
		})
	}
}

func TestSyncControlInventoryValidation(t *testing.T) {
	control := controlWithResponder(t, nil)
	if _, err := control.Inventory(context.Background(), "", "inc-1", nil); err == nil {
		t.Fatal("empty node scope was accepted")
	}
	if _, err := control.Inventory(context.Background(), "node-a", "", nil); err == nil {
		t.Fatal("empty incarnation was accepted")
	}
	empty := &SyncControl{}
	if _, err := empty.Inventory(context.Background(), "node-a", "inc-1", nil); err == nil {
		t.Fatal("control without a client accepted inventory")
	}
	if _, err := inventoryKey(nil); err == nil {
		t.Fatal("nil inventory key was accepted")
	}
}

func TestSyncControlReportsTransportFailures(t *testing.T) {
	control := controlWithResponder(t, func(*whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		return nil, http.StatusServiceUnavailable
	})
	if err := control.Attach(context.Background(), attachFixture(whalereinv1.RouteOutcome_ROUTE_COMMITTED)); err == nil {
		t.Fatal("attach transport failure was swallowed")
	}
	if err := control.Close(context.Background(), closeFixture()); err == nil {
		t.Fatal("close transport failure was swallowed")
	}
	if _, err := control.Inventory(context.Background(), "node-a", "inc-1", nil); err == nil {
		t.Fatal("inventory transport failure was swallowed")
	}
}

func TestSyncControlUsesTheClientTimeoutAndRegisterIsANoOp(t *testing.T) {
	control := controlWithResponder(t, nil)
	control.Timeout = 0
	if err := control.Attach(context.Background(), attachFixture(whalereinv1.RouteOutcome_ROUTE_COMMITTED)); err != nil {
		t.Fatal(err)
	}
	if err := control.Register(context.Background()); err != nil {
		t.Fatal(err)
	}
}

func TestRefusalDetailFallsBack(t *testing.T) {
	if refusalDetail("", "") != "no reason given" {
		t.Fatal("empty refusal detail changed")
	}
	if refusalDetail("", "stale") != "stale" || refusalDetail("reason", "stale") != "reason" {
		t.Fatal("refusal detail preference changed")
	}
}

func TestSyncControlKeysAreStablePerOperation(t *testing.T) {
	control, cloud := syncControlFixture(t, nil)
	for attempt := 0; attempt < 2; attempt++ {
		if err := control.Close(context.Background(), closeFixture()); err != nil {
			t.Fatal(err)
		}
	}
	events := cloud.events(accesssync.KindHostRouteClose)
	if len(events) != 2 || events[0].GetEventId() != events[1].GetEventId() {
		t.Fatalf("close event ids = %v", events)
	}
}
