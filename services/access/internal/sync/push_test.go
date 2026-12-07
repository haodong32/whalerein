package sync

import (
	"context"
	"io"
	"net/http"
	"path/filepath"
	"strings"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/encoding/protojson"
)

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(request *http.Request) (*http.Response, error) {
	return f(request)
}

func jsonResponse(t *testing.T, body string) *http.Response {
	t.Helper()
	return &http.Response{
		StatusCode: http.StatusOK,
		Header:     http.Header{"Content-Type": []string{"application/json"}},
		Body:       io.NopCloser(strings.NewReader(body)),
	}
}

func newPushTestClient(t *testing.T) (*Client, *store.Store) {
	t.Helper()
	db, err := store.Open(context.Background(), filepath.Join(t.TempDir(), "push.db"))
	if err != nil {
		t.Fatal(err)
	}
	if err := db.MigrateSQLite(context.Background()); err != nil {
		db.Close()
		t.Fatal(err)
	}
	t.Cleanup(db.Close)
	client, err := New(Config{
		BaseURL: "https://cloud.test", Token: "token", NodeID: "node-a", Incarnation: "inc-1",
		PushTimeout: time.Second, RequestTimeout: time.Second,
	}, db, nil)
	if err != nil {
		t.Fatal(err)
	}
	return client, db
}

func usagePayload(batch string) *whalereinv1.NodeSyncPayload {
	return &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_UsageBatch{
		UsageBatch: &whalereinv1.UsageBatch{BatchId: batch},
	}}
}

func TestPushEventSendsOneEventAndSettlesTheDurableRow(t *testing.T) {
	client, db := newPushTestClient(t)
	var received *whalereinv1.NodeSyncRequest
	client.http.Transport = roundTripFunc(func(request *http.Request) (*http.Response, error) {
		raw, _ := io.ReadAll(request.Body)
		received = &whalereinv1.NodeSyncRequest{}
		if err := protojson.Unmarshal(raw, received); err != nil {
			t.Fatal(err)
		}
		body, err := protojson.Marshal(&whalereinv1.NodeSyncResponse{EventResults: []*whalereinv1.NodeSyncEventResult{{
			EventId: received.GetEvents()[0].GetEventId(), Status: EventResultApplied,
		}}})
		if err != nil {
			t.Fatal(err)
		}
		return jsonResponse(t, string(body)), nil
	})
	result, err := client.PushEvent(context.Background(), KindHostRouteAttach,
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_HostRouteAttach{
			HostRouteAttach: &whalereinv1.HostRouteAttach{HostId: "host"},
		}}, "attach-host-1", time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if result.GetStatus() != EventResultApplied {
		t.Fatalf("result = %#v", result)
	}
	if !received.GetPush() {
		t.Fatal("PushEvent did not send a push request")
	}
	if len(received.GetEvents()) != 1 || received.GetEvents()[0].GetKind() != KindHostRouteAttach ||
		received.GetEvents()[0].GetEventId() != "attach-host-1" {
		t.Fatalf("event = %#v", received.GetEvents())
	}
	state, err := db.NodeSyncOutboxItemState(context.Background(), "attach-host-1")
	if err != nil || state != store.NodeSyncOutboxAcked {
		t.Fatalf("outbox state = %q, %v", state, err)
	}
}

func TestPushEventTimeoutLeavesTheDurableEventForRetry(t *testing.T) {
	client, db := newPushTestClient(t)
	client.http.Transport = roundTripFunc(func(request *http.Request) (*http.Response, error) {
		<-request.Context().Done()
		return nil, request.Context().Err()
	})
	_, err := client.PushEvent(context.Background(), KindHostRouteClose,
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_HostRouteClose{
			HostRouteClose: &whalereinv1.HostRouteClose{HostId: "host"},
		}}, "close-host-1", 20*time.Millisecond)
	if err == nil {
		t.Fatal("timed out push reported success")
	}
	state, stateErr := db.NodeSyncOutboxItemState(context.Background(), "close-host-1")
	if stateErr != nil || state == store.NodeSyncOutboxAcked || state == store.NodeSyncOutboxExpired {
		t.Fatalf("durable event after timeout = %q, %v", state, stateErr)
	}
}

func TestPushEventRetriesTheSameIdAfterATransportFailure(t *testing.T) {
	client, db := newPushTestClient(t)
	attempts := 0
	seen := map[string]bool{}
	client.http.Transport = roundTripFunc(func(request *http.Request) (*http.Response, error) {
		attempts++
		raw, _ := io.ReadAll(request.Body)
		parsed := &whalereinv1.NodeSyncRequest{}
		if err := protojson.Unmarshal(raw, parsed); err != nil {
			t.Fatal(err)
		}
		for _, event := range parsed.GetEvents() {
			seen[event.GetEventId()] = true
		}
		if attempts == 1 {
			return nil, &HTTPError{StatusCode: http.StatusServiceUnavailable}
		}
		body, err := protojson.Marshal(&whalereinv1.NodeSyncResponse{EventResults: []*whalereinv1.NodeSyncEventResult{{
			EventId: parsed.GetEvents()[0].GetEventId(), Status: EventResultApplied,
		}}})
		if err != nil {
			t.Fatal(err)
		}
		return jsonResponse(t, string(body)), nil
	})
	if _, err := client.PushEvent(context.Background(), "usage_batch", usagePayload("batch-1"), "event-retry-1", time.Second); err == nil {
		t.Fatal("first push did not fail")
	}
	if _, err := client.PushEvent(context.Background(), "usage_batch", usagePayload("batch-1"), "event-retry-1", time.Second); err != nil {
		t.Fatal(err)
	}
	if attempts != 2 || len(seen) != 1 || !seen["event-retry-1"] {
		t.Fatalf("attempts=%d ids=%v", attempts, seen)
	}
	state, err := db.NodeSyncOutboxItemState(context.Background(), "event-retry-1")
	if err != nil || state != store.NodeSyncOutboxAcked {
		t.Fatalf("outbox state = %q, %v", state, err)
	}
}

func TestPushEventWithoutAResultKeepsTheDurableEvent(t *testing.T) {
	client, db := newPushTestClient(t)
	client.http.Transport = roundTripFunc(func(*http.Request) (*http.Response, error) {
		return jsonResponse(t, `{}`), nil
	})
	_, err := client.PushEvent(context.Background(), "usage_batch", usagePayload("batch-2"), "no-result-1", time.Second)
	if err == nil {
		t.Fatal("push without an event result reported success")
	}
	state, stateErr := db.NodeSyncOutboxItemState(context.Background(), "no-result-1")
	if stateErr != nil || state == store.NodeSyncOutboxAcked {
		t.Fatalf("outbox state = %q, %v", state, stateErr)
	}
}

func TestPushEventReturnsATerminalRefusalAndSettlesIt(t *testing.T) {
	client, db := newPushTestClient(t)
	client.http.Transport = roundTripFunc(func(request *http.Request) (*http.Response, error) {
		raw, _ := io.ReadAll(request.Body)
		parsed := &whalereinv1.NodeSyncRequest{}
		if err := protojson.Unmarshal(raw, parsed); err != nil {
			t.Fatal(err)
		}
		body, err := protojson.Marshal(&whalereinv1.NodeSyncResponse{EventResults: []*whalereinv1.NodeSyncEventResult{{
			EventId: parsed.GetEvents()[0].GetEventId(), Status: EventResultRefused, Error: "not_registered",
		}}})
		if err != nil {
			t.Fatal(err)
		}
		return jsonResponse(t, string(body)), nil
	})
	result, err := client.PushEvent(context.Background(), "usage_batch", usagePayload("batch-3"), "refused-1", time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if result.GetStatus() != EventResultRefused || result.GetError() != "not_registered" {
		t.Fatalf("result = %#v", result)
	}
	state, stateErr := db.NodeSyncOutboxItemState(context.Background(), "refused-1")
	if stateErr != nil || state != store.NodeSyncOutboxAcked {
		t.Fatalf("outbox state = %q, %v", state, stateErr)
	}
}

func TestPushEventRejectsIncompleteInput(t *testing.T) {
	var nilClient *Client
	if _, err := nilClient.PushEvent(context.Background(), "usage_batch", usagePayload("batch"), "key", time.Second); err == nil {
		t.Fatal("nil client accepted a push")
	}
	client, _ := newPushTestClient(t)
	if _, err := client.PushEvent(context.Background(), "", usagePayload("batch"), "key", time.Second); err == nil {
		t.Fatal("empty kind accepted a push")
	}
	if _, err := client.PushEvent(context.Background(), "usage_batch", nil, "key", time.Second); err == nil {
		t.Fatal("nil payload accepted a push")
	}
}

func TestClientTimeoutAccessors(t *testing.T) {
	var nilClient *Client
	if nilClient.PushTimeout() != DefaultPushTimeout || nilClient.RequestTimeout() != DefaultRequestTimeout {
		t.Fatal("nil client did not return the defaults")
	}
	client := &Client{config: Config{PushTimeout: 3 * time.Second, RequestTimeout: 4 * time.Second}}
	if client.PushTimeout() != 3*time.Second || client.RequestTimeout() != 4*time.Second {
		t.Fatal("configured timeouts were not returned")
	}
	client = &Client{}
	if client.PushTimeout() != DefaultPushTimeout || client.RequestTimeout() != DefaultRequestTimeout {
		t.Fatal("zero timeouts did not return the defaults")
	}
}

func TestEnqueueEventHashesOversizedLogicalKeysStably(t *testing.T) {
	client, _ := newPushTestClient(t)
	long := "host_route_attach:" + strings.Repeat("node-incarnation-host-", 12)
	first, err := client.EnqueueEvent(context.Background(), KindHostRouteAttach, usagePayload("a"), long)
	if err != nil {
		t.Fatal(err)
	}
	second, err := client.EnqueueEvent(context.Background(), KindHostRouteAttach, usagePayload("a"), long)
	if err != nil {
		t.Fatal(err)
	}
	if first != second {
		t.Fatalf("same logical key produced different event ids: %q != %q", first, second)
	}
	if len(first) != 64 || strings.Contains(first, ":") {
		t.Fatalf("expected a 64-character hashed id, got %q", first)
	}
	other, err := client.EnqueueEvent(context.Background(), KindHostRouteAttach, usagePayload("a"), long+"x")
	if err != nil {
		t.Fatal(err)
	}
	if other == first {
		t.Fatal("different logical keys collided")
	}
	short, err := client.EnqueueEvent(context.Background(), KindHostRouteAttach, usagePayload("a"), "attach-1")
	if err != nil {
		t.Fatal(err)
	}
	if short != "attach-1" {
		t.Fatalf("short stable key changed: %q", short)
	}
}
