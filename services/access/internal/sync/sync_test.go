package sync

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"sync"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/encoding/protojson"
)

const testBearer = "node-token-value"

type fakeCloud struct {
	server   *httptest.Server
	mu       sync.Mutex
	requests []*whalereinv1.NodeSyncRequest
	status   int
	respond  func(*whalereinv1.NodeSyncRequest, int) *whalereinv1.NodeSyncResponse
}

func newFakeCloud(t *testing.T, respond func(*whalereinv1.NodeSyncRequest, int) *whalereinv1.NodeSyncResponse) *fakeCloud {
	t.Helper()
	cloud := &fakeCloud{respond: respond}
	cloud.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost || r.URL.Path != "/api/v1/nodes/sync" {
			http.NotFound(w, r)
			return
		}
		if r.Header.Get("Authorization") != "Bearer "+testBearer {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		raw, err := io.ReadAll(io.LimitReader(r.Body, 4<<20))
		if err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		request := &whalereinv1.NodeSyncRequest{}
		if err := protojson.Unmarshal(raw, request); err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		cloud.mu.Lock()
		index := len(cloud.requests)
		cloud.requests = append(cloud.requests, request)
		status := cloud.status
		respond := cloud.respond
		cloud.mu.Unlock()
		if status != 0 {
			w.WriteHeader(status)
			return
		}
		response := &whalereinv1.NodeSyncResponse{}
		if respond != nil {
			if produced := respond(request, index); produced != nil {
				response = produced
			}
		}
		if response.Hints == nil && len(response.Commands) == 0 && len(response.Snapshots) == 0 &&
			len(response.EventResults) == 0 && len(response.Responses) == 0 {
			response.Hints = &whalereinv1.NodeSyncHints{NextSyncAfterMs: 5}
		}
		body, err := protojson.Marshal(response)
		if err != nil {
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write(body)
	}))
	t.Cleanup(cloud.server.Close)
	return cloud
}

func (f *fakeCloud) snapshot() []*whalereinv1.NodeSyncRequest {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make([]*whalereinv1.NodeSyncRequest, len(f.requests))
	copy(out, f.requests)
	return out
}

func (f *fakeCloud) setStatus(status int) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.status = status
}

func newTestStore(t *testing.T) *store.Store {
	t.Helper()
	db, err := store.Open(context.Background(), filepath.Join(t.TempDir(), "access.db"))
	if err != nil {
		t.Fatalf("open store: %v", err)
	}
	if err := db.MigrateSQLite(context.Background()); err != nil {
		db.Close()
		t.Fatalf("migrate store: %v", err)
	}
	t.Cleanup(db.Close)
	return db
}

func newTestClient(t *testing.T, db *store.Store, cloud *fakeCloud, mutate func(*Config)) *Client {
	t.Helper()
	config := Config{
		BaseURL: cloud.server.URL, Token: testBearer, NodeID: "node-a", Incarnation: "inc-1",
		RegionID: "region-a", HTTPSURL: "https://access.test", WSURL: "wss://access.fixture.test/v1/ws",
		Hold: 200 * time.Millisecond, ReportInterval: time.Minute,
		RequestTimeout: 500 * time.Millisecond, PushTimeout: 500 * time.Millisecond,
	}
	if mutate != nil {
		mutate(&config)
	}
	client, err := New(config, db, nil)
	if err != nil {
		t.Fatalf("new sync client: %v", err)
	}
	return client
}

func startClient(t *testing.T, client *Client) context.CancelFunc {
	t.Helper()
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() {
		defer close(done)
		_ = client.Run(ctx)
	}()
	t.Cleanup(func() {
		cancel()
		select {
		case <-done:
		case <-time.After(3 * time.Second):
			t.Error("sync client did not stop")
		}
	})
	return cancel
}

func waitFor(t *testing.T, description string, check func() bool) {
	t.Helper()
	deadline := time.Now().Add(4 * time.Second)
	for time.Now().Before(deadline) {
		if check() {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %s", description)
}

func blockPayload(t *testing.T, workspace string) *whalereinv1.NodeSyncPayload {
	t.Helper()
	return &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_WorkspaceBlock{
		WorkspaceBlock: &whalereinv1.WorkspaceBlock{WorkspaceId: workspace, Meter: "relay", Blocked: true},
	}}
}

func revocationPayload(t *testing.T, item string) *whalereinv1.NodeSyncPayload {
	t.Helper()
	return &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_DeviceRevocation{
		DeviceRevocation: &whalereinv1.DeviceRevocationCommand{DeviceId: item},
	}}
}

func TestPollDeliversCommandsInOrderAndAcksAfterApply(t *testing.T) {
	var mu sync.Mutex
	var applied []uint64
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if index != 0 || request.GetPush() {
			return nil
		}
		return &whalereinv1.NodeSyncResponse{Commands: []*whalereinv1.NodeSyncCommand{
			{ItemId: "cmd-1", Kind: "device_revocation", ResourceId: "device-a", Revision: 1, Payload: revocationPayload(t, "device-a")},
			{ItemId: "cmd-2", Kind: "device_revocation", ResourceId: "device-a", Revision: 2, Payload: revocationPayload(t, "device-a")},
		}}
	})
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	if err := client.RegisterCommand("device_revocation", HandlerFunc(func(_ context.Context, command Command) (Receipt, error) {
		mu.Lock()
		applied = append(applied, command.Revision)
		mu.Unlock()
		return Receipt{Payload: command.Payload}, nil
	})); err != nil {
		t.Fatal(err)
	}
	startClient(t, client)

	waitFor(t, "both commands applied", func() bool {
		revision, ok, err := db.NodeSyncAppliedRevision(context.Background(), "device_revocation", "device-a")
		return err == nil && ok && revision == 2
	})
	mu.Lock()
	order := append([]uint64(nil), applied...)
	mu.Unlock()
	if len(order) != 2 || order[0] != 1 || order[1] != 2 {
		t.Fatalf("apply order = %v, want [1 2]", order)
	}
	waitFor(t, "both acknowledgements sent", func() bool {
		for _, request := range cloud.snapshot() {
			if len(request.GetAcks()) >= 2 {
				statuses := map[string]string{}
				for _, ack := range request.GetAcks() {
					statuses[ack.GetItemId()] = ack.GetStatus()
				}
				if statuses["cmd-1"] == "applied" && statuses["cmd-2"] == "applied" {
					return true
				}
			}
		}
		return false
	})
	requests := cloud.snapshot()
	if requests[0].GetHello() == nil || requests[0].GetHealth() == nil {
		t.Fatal("first poll did not advertise hello and health")
	}
	if requests[0].GetHealth().GetSequence() == 0 {
		t.Fatal("first health sequence is zero")
	}
}

func TestHelloIsSentAgainWhenAdvertisedFactsChange(t *testing.T) {
	var stateMu sync.Mutex
	state := "ready"
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, func(config *Config) {
		config.State = func() string {
			stateMu.Lock()
			defer stateMu.Unlock()
			return state
		}
	})
	startClient(t, client)
	waitFor(t, "first hello", func() bool {
		requests := cloud.snapshot()
		return len(requests) > 0 && requests[0].GetHello() != nil
	})
	stateMu.Lock()
	state = "draining"
	stateMu.Unlock()
	waitFor(t, "hello with new state", func() bool {
		for _, request := range cloud.snapshot() {
			if hello := request.GetHello(); hello != nil && hello.GetState() == "draining" {
				return true
			}
		}
		return false
	})
}

func TestDuplicateEventKeyReusesOneDurableIDUntilResult(t *testing.T) {
	var mu sync.Mutex
	ids := map[string]bool{}
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		mu.Lock()
		for _, event := range request.GetEvents() {
			ids[event.GetEventId()] = true
		}
		mu.Unlock()
		if index == 0 {
			return nil
		}
		response := &whalereinv1.NodeSyncResponse{}
		for _, event := range request.GetEvents() {
			response.EventResults = append(response.EventResults, &whalereinv1.NodeSyncEventResult{
				EventId: event.GetEventId(), Status: "applied",
			})
		}
		return response
	})
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	payload := &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_UsageBatch{
		UsageBatch: &whalereinv1.UsageBatch{BatchId: "batch-1"},
	}}
	first, err := client.EnqueueEvent(context.Background(), "usage_batch", payload, "batch-1")
	if err != nil {
		t.Fatal(err)
	}
	second, err := client.EnqueueEvent(context.Background(), "usage_batch", payload, "batch-1")
	if err != nil {
		t.Fatal(err)
	}
	if first != "batch-1" || second != first {
		t.Fatalf("event ids = %q / %q", first, second)
	}
	startClient(t, client)
	waitFor(t, "event acknowledged", func() bool {
		state, err := db.NodeSyncOutboxItemState(context.Background(), "batch-1")
		return err == nil && state == store.NodeSyncOutboxAcked
	})
	mu.Lock()
	seen := len(ids)
	mu.Unlock()
	if seen != 1 {
		t.Fatalf("Cloud saw %d distinct event ids, want 1", seen)
	}
}

func TestLostAckRedeliveryDoesNotReapplyACommand(t *testing.T) {
	var mu sync.Mutex
	applies := 0
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if request.GetPush() || index >= 3 {
			return nil
		}
		return &whalereinv1.NodeSyncResponse{Commands: []*whalereinv1.NodeSyncCommand{{
			ItemId: "cmd-1", Kind: "device_revocation", ResourceId: "device-a",
			Revision: 1, Payload: revocationPayload(t, "device-a"),
		}}}
	})
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	if err := client.RegisterCommand("device_revocation", HandlerFunc(func(context.Context, Command) (Receipt, error) {
		mu.Lock()
		applies++
		mu.Unlock()
		return Receipt{}, nil
	})); err != nil {
		t.Fatal(err)
	}
	startClient(t, client)
	waitFor(t, "redelivery acknowledged", func() bool {
		for _, request := range cloud.snapshot() {
			for _, ack := range request.GetAcks() {
				if ack.GetItemId() == "cmd-1" && ack.GetStatus() == "applied" {
					return true
				}
			}
		}
		return false
	})
	mu.Lock()
	count := applies
	mu.Unlock()
	if count != 1 {
		t.Fatalf("handler applied %d times, want 1", count)
	}
}

func TestStaleRevisionIsAckedAndIgnored(t *testing.T) {
	var mu sync.Mutex
	var applied []uint64
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if index != 0 || request.GetPush() {
			return nil
		}
		return &whalereinv1.NodeSyncResponse{Commands: []*whalereinv1.NodeSyncCommand{
			{ItemId: "cmd-old", Kind: "device_revocation", ResourceId: "device-a", Revision: 4, Payload: revocationPayload(t, "device-a")},
			{ItemId: "cmd-new", Kind: "device_revocation", ResourceId: "device-a", Revision: 6, Payload: revocationPayload(t, "device-a")},
		}}
	})
	db := newTestStore(t)
	if _, err := db.AdvanceNodeSyncApplied(context.Background(), "device_revocation", "device-a", 5, time.Time{}); err != nil {
		t.Fatal(err)
	}
	client := newTestClient(t, db, cloud, nil)
	if err := client.RegisterCommand("device_revocation", HandlerFunc(func(_ context.Context, command Command) (Receipt, error) {
		mu.Lock()
		applied = append(applied, command.Revision)
		mu.Unlock()
		return Receipt{}, nil
	})); err != nil {
		t.Fatal(err)
	}
	startClient(t, client)
	waitFor(t, "newer revision applied", func() bool {
		revision, ok, err := db.NodeSyncAppliedRevision(context.Background(), "device_revocation", "device-a")
		return err == nil && ok && revision == 6
	})
	mu.Lock()
	order := append([]uint64(nil), applied...)
	mu.Unlock()
	if len(order) != 1 || order[0] != 6 {
		t.Fatalf("applied revisions = %v, want [6]", order)
	}
	waitFor(t, "stale acknowledgement", func() bool {
		for _, request := range cloud.snapshot() {
			for _, ack := range request.GetAcks() {
				if ack.GetItemId() == "cmd-old" {
					return ack.GetStatus() == "applied"
				}
			}
		}
		return false
	})
}

func TestPushCarriesRequestsWithoutDrainingCommands(t *testing.T) {
	commandApplied := false
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if !request.GetPush() {
			return nil
		}
		if len(request.GetRequests()) == 0 {
			return nil
		}
		item := request.GetRequests()[0]
		return &whalereinv1.NodeSyncResponse{
			Commands: []*whalereinv1.NodeSyncCommand{{
				ItemId: "pushed-command", Kind: "device_revocation", ResourceId: "device-a",
				Revision: 9, Payload: revocationPayload(t, "device-a"),
			}},
			Responses: []*whalereinv1.NodeSyncResponseItem{{
				RequestId: item.GetRequestId(),
				Payload:   blockPayload(t, "ws-1"),
			}},
		}
	})
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	if err := client.RegisterCommand("device_revocation", HandlerFunc(func(context.Context, Command) (Receipt, error) {
		commandApplied = true
		return Receipt{}, nil
	})); err != nil {
		t.Fatal(err)
	}
	startClient(t, client)
	payload, err := client.Request(context.Background(), "authority_renewal",
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_AuthorityRenewal{
			AuthorityRenewal: &whalereinv1.AuthorityRenewalBatch{},
		}}, time.Now().Add(2*time.Second))
	if err != nil {
		t.Fatalf("Request: %v", err)
	}
	if payload.GetWorkspaceBlock().GetWorkspaceId() != "ws-1" {
		t.Fatalf("response payload = %v", payload)
	}
	if commandApplied {
		t.Fatal("push response command was applied; push must never drain the command outbox")
	}
	sawPush := false
	for _, request := range cloud.snapshot() {
		if !request.GetPush() {
			continue
		}
		sawPush = true
		if request.GetWaitMs() != 0 {
			t.Fatalf("push wait_ms = %d, want 0", request.GetWaitMs())
		}
	}
	if !sawPush {
		t.Fatal("no push request was sent")
	}
}

func TestRedeliveredAppliedCommandPreservesReceipt(t *testing.T) {
	db := newTestStore(t)
	cloud := newFakeCloud(t, nil)
	client := newTestClient(t, db, cloud, nil)
	wantReceipt := blockPayload(t, "ws-receipt")
	calls := 0
	if err := client.RegisterCommand("workspace_block", HandlerFunc(func(context.Context, Command) (Receipt, error) {
		calls++
		return Receipt{Payload: wantReceipt}, nil
	})); err != nil {
		t.Fatal(err)
	}
	cmd := &whalereinv1.NodeSyncCommand{
		ItemId: "cmd-redeliver-1", Kind: "workspace_block", ResourceId: "ws-receipt",
		Revision: 5, Payload: blockPayload(t, "ws-receipt"),
	}
	ctx := context.Background()
	if err := client.acceptCommand(ctx, cmd); err != nil {
		t.Fatalf("first acceptCommand: %v", err)
	}
	if err := client.acceptCommand(ctx, cmd); err != nil {
		t.Fatalf("redelivered acceptCommand: %v", err)
	}
	if calls != 1 {
		t.Fatalf("handler calls = %d, want 1", calls)
	}
	acks, err := db.NodeSyncPendingAcks(ctx, 10)
	if err != nil {
		t.Fatal(err)
	}
	if len(acks) != 1 {
		t.Fatalf("acks = %+v", acks)
	}
	if acks[0].State != store.NodeSyncCommandApplied {
		t.Fatalf("state = %q, want %q", acks[0].State, store.NodeSyncCommandApplied)
	}
	if len(acks[0].Receipt) == 0 {
		t.Fatalf("saved receipt was wiped on redelivery: %+v", acks[0])
	}
}

func TestRestartReplaysPersistedEvent(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	first := newTestClient(t, db, cloud, nil)
	eventID, err := first.EnqueueEvent(context.Background(), "usage_batch", &whalereinv1.NodeSyncPayload{
		Body: &whalereinv1.NodeSyncPayload_UsageBatch{UsageBatch: &whalereinv1.UsageBatch{BatchId: "restart-1"}},
	}, "restart-1")
	if err != nil {
		t.Fatal(err)
	}
	// A fresh client on the same database represents a process restart.
	second := newTestClient(t, db, cloud, nil)
	startClient(t, second)
	waitFor(t, "persisted event replayed", func() bool {
		for _, request := range cloud.snapshot() {
			for _, event := range request.GetEvents() {
				if event.GetEventId() == eventID {
					return true
				}
			}
		}
		return false
	})
}

func TestHoldHalvesAfterRepeatedProxyTimeouts(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	cloud.setStatus(http.StatusGatewayTimeout)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, func(config *Config) { config.Hold = 8 * time.Second })
	startClient(t, client)
	waitFor(t, "hold halved twice", func() bool {
		return client.Hold() <= 2*time.Second
	})
	var waits []uint32
	for _, request := range cloud.snapshot() {
		if !request.GetPush() {
			waits = append(waits, request.GetWaitMs())
		}
	}
	if len(waits) < 4 {
		t.Fatalf("poll count = %d, want at least 4", len(waits))
	}
	if waits[0] != 8000 || waits[1] != 8000 {
		t.Fatalf("first holds = %v, want 8000,8000 (halving needs repeated failures)", waits[:2])
	}
	if waits[2] != 4000 || waits[3] != 4000 {
		t.Fatalf("holds after repeated 504 = %v, want 4000,4000", waits[:4])
	}
}

func TestHoldProbesUpwardAfterSuccess(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, func(config *Config) { config.Hold = 8 * time.Second })
	client.hold = time.Second
	startClient(t, client)
	waitFor(t, "hold probes upward", func() bool { return client.Hold() > time.Second })
	if hold := client.Hold(); hold > 8*time.Second {
		t.Fatalf("hold %s exceeded the configured maximum", hold)
	}
}

func TestSnapshotAppliesOnlyNewerRevisions(t *testing.T) {
	var mu sync.Mutex
	var applied []string
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if index != 0 || request.GetPush() {
			return nil
		}
		return &whalereinv1.NodeSyncResponse{Snapshots: []*whalereinv1.NodeSyncSnapshot{{
			Kind: "workspace_block",
			Items: []*whalereinv1.NodeSyncSnapshotItem{
				{ResourceId: "ws-a", Revision: 3, Payload: blockPayload(t, "ws-a")},
				{ResourceId: "ws-a", Revision: 1, Payload: blockPayload(t, "ws-a")},
				{ResourceId: "ws-b", Revision: 2, Payload: blockPayload(t, "ws-b")},
			},
		}}}
	})
	db := newTestStore(t)
	if _, err := db.AdvanceNodeSyncApplied(context.Background(), "workspace_block", "ws-a", 1, time.Time{}); err != nil {
		t.Fatal(err)
	}
	client := newTestClient(t, db, cloud, nil)
	if err := client.RegisterCommand("workspace_block", HandlerFunc(func(_ context.Context, command Command) (Receipt, error) {
		mu.Lock()
		applied = append(applied, command.ResourceID)
		mu.Unlock()
		return Receipt{}, nil
	})); err != nil {
		t.Fatal(err)
	}
	startClient(t, client)
	waitFor(t, "snapshot applied", func() bool {
		a, okA, errA := db.NodeSyncAppliedRevision(context.Background(), "workspace_block", "ws-a")
		b, okB, errB := db.NodeSyncAppliedRevision(context.Background(), "workspace_block", "ws-b")
		return errA == nil && errB == nil && okA && okB && a == 3 && b == 2
	})
	mu.Lock()
	count := len(applied)
	mu.Unlock()
	if count != 2 {
		t.Fatalf("snapshot applied %d items, want 2 (stale revision skipped)", count)
	}
}

func TestHintsCapHoldAndSetReportInterval(t *testing.T) {
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if request.GetPush() {
			return nil
		}
		return &whalereinv1.NodeSyncResponse{Hints: &whalereinv1.NodeSyncHints{
			HoldMs: 1000, ReportIntervalMs: 5000, PlacementEligible: true, NextSyncAfterMs: 5,
		}}
	})
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, func(config *Config) { config.Hold = 8 * time.Second })
	startClient(t, client)
	waitFor(t, "hints applied", func() bool { return client.ReportInterval() == 5*time.Second })
	if hold := client.Hold(); hold != time.Second {
		t.Fatalf("hold = %s, want the 1s Cloud cap", hold)
	}
	if !client.PlacementEligible() {
		t.Fatal("placement hint not recorded")
	}
}

func TestRequestDeadlineExpiresWithoutResponse(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	startClient(t, client)
	_, err := client.Request(context.Background(), "authority_renewal",
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_AuthorityRenewal{
			AuthorityRenewal: &whalereinv1.AuthorityRenewalBatch{},
		}}, time.Now().Add(50*time.Millisecond))
	if err == nil {
		t.Fatal("request without a response did not fail")
	}
}

func TestRegisterCommandRejectsInvalidRegistration(t *testing.T) {
	db := newTestStore(t)
	cloud := newFakeCloud(t, nil)
	client := newTestClient(t, db, cloud, nil)
	handler := HandlerFunc(func(context.Context, Command) (Receipt, error) { return Receipt{}, nil })
	if err := client.RegisterCommand("", handler); err == nil {
		t.Fatal("empty kind was accepted")
	}
	if err := client.RegisterCommand("workspace_block", nil); err == nil {
		t.Fatal("nil handler was accepted")
	}
	if err := client.RegisterCommand("workspace_block", handler); err != nil {
		t.Fatal(err)
	}
	if err := client.RegisterCommand("workspace_block", handler); err == nil {
		t.Fatal("duplicate kind was accepted")
	}
}

func TestNewRejectsIncompleteConfiguration(t *testing.T) {
	db := newTestStore(t)
	if _, err := New(Config{}, db, nil); err == nil {
		t.Fatal("empty config was accepted")
	}
	if _, err := New(Config{BaseURL: "not-a-url", Token: "t", NodeID: "n", Incarnation: "i"}, db, nil); err == nil {
		t.Fatal("relative base URL was accepted")
	}
	if _, err := New(Config{BaseURL: "https://cloud.test", Token: "t", NodeID: "n", Incarnation: "i"}, nil, nil); err == nil {
		t.Fatal("missing store was accepted")
	}
}

func TestMarshalPayloadRejectsNil(t *testing.T) {
	if _, err := marshalPayload(nil); err == nil {
		t.Fatal("nil payload was accepted")
	}
}

func TestClientResponseErrorText(t *testing.T) {
	if (&ResponseError{}).Error() != "sync: request failed" {
		t.Fatal("empty response error text changed")
	}
	if (&ResponseError{Message: "denied"}).Error() != "sync: request failed: denied" {
		t.Fatal("response error text changed")
	}
	if (&HTTPError{StatusCode: 504}).Error() == "" || (&HTTPError{StatusCode: 504, Body: "x"}).Error() == "" {
		t.Fatal("HTTP error text is empty")
	}
}

func TestAFailedRequestResendsTheHello(t *testing.T) {
	db := newTestStore(t)
	cloud := newFakeCloud(t, nil)
	client := newTestClient(t, db, cloud, nil)
	ctx := context.Background()

	first, err := client.buildRequest(ctx, false, nil, nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	if first.GetHello() == nil {
		t.Fatal("the first request omitted the registration hello")
	}
	cloud.setStatus(http.StatusBadGateway)
	if _, err := client.post(ctx, first, time.Second); err == nil {
		t.Fatal("the synthetic gateway failure was accepted")
	}

	// The account service never registered the incarnation, so the retry must
	// carry the hello again; otherwise every later request is 409.
	second, err := client.buildRequest(ctx, false, nil, nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	if second.GetHello() == nil {
		t.Fatal("a request the account service never accepted consumed the hello")
	}
	cloud.setStatus(0)
	if _, err := client.post(ctx, second, time.Second); err != nil {
		t.Fatalf("retry with hello failed: %v", err)
	}
}

func TestAppliedReportStaysWithinThePeerEnvelopeCap(t *testing.T) {
	db := newTestStore(t)
	ctx := context.Background()
	const total = 2500
	for index := 0; index < total; index++ {
		if _, err := db.AdvanceNodeSyncApplied(ctx, "session_permit", fmt.Sprintf("session:%04d", index), 1, time.Time{}); err != nil {
			t.Fatal(err)
		}
	}
	cloud := newFakeCloud(t, nil)
	client := newTestClient(t, db, cloud, nil)

	seen := make(map[string]struct{}, total)
	reported := 0
	for poll := 0; poll < 4; poll++ {
		request, err := client.buildRequest(ctx, false, nil, nil, nil)
		if err != nil {
			t.Fatal(err)
		}
		if len(request.GetApplied()) > maxReportedApplied {
			t.Fatalf("poll %d reported %d applied entries", poll, len(request.GetApplied()))
		}
		reported += len(request.GetApplied())
		for _, entry := range request.GetApplied() {
			seen[entry.GetResourceId()] = struct{}{}
		}
	}
	if len(seen) != total {
		t.Fatalf("four bounded polls covered %d/%d applied resources (reported %d entries)", len(seen), total, reported)
	}
}
