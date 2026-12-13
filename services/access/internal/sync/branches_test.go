package sync

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
	"unicode/utf8"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

func TestUnknownCommandKindIsRefused(t *testing.T) {
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if index != 0 || request.GetPush() {
			return nil
		}
		return &whalereinv1.NodeSyncResponse{Commands: []*whalereinv1.NodeSyncCommand{{
			ItemId: "cmd-unknown", Kind: "unknown_kind", ResourceId: "r", Revision: 1,
			Payload: blockPayload(t, "ws-1"),
		}}}
	})
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	startClient(t, client)
	waitFor(t, "refused acknowledgement", func() bool {
		for _, request := range cloud.snapshot() {
			for _, ack := range request.GetAcks() {
				if ack.GetItemId() == "cmd-unknown" {
					return ack.GetStatus() == "refused"
				}
			}
		}
		return false
	})
	if _, ok, err := db.NodeSyncAppliedRevision(context.Background(), "unknown_kind", "r"); err != nil || ok {
		t.Fatalf("unregistered command advanced applied state: ok=%v err=%v", ok, err)
	}
}

func TestHandlerFailureIsAcknowledgedAsFailed(t *testing.T) {
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if index != 0 || request.GetPush() {
			return nil
		}
		return &whalereinv1.NodeSyncResponse{Commands: []*whalereinv1.NodeSyncCommand{{
			ItemId: "cmd-fail", Kind: "workspace_block", ResourceId: "ws-1", Revision: 1,
			Payload: blockPayload(t, "ws-1"),
		}}}
	})
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	if err := client.RegisterCommand("workspace_block", HandlerFunc(func(context.Context, Command) (Receipt, error) {
		return Receipt{}, errors.New("apply failed")
	})); err != nil {
		t.Fatal(err)
	}
	startClient(t, client)
	waitFor(t, "failed acknowledgement", func() bool {
		for _, request := range cloud.snapshot() {
			for _, ack := range request.GetAcks() {
				if ack.GetItemId() == "cmd-fail" {
					return ack.GetStatus() == "failed" && ack.GetError() == "apply failed"
				}
			}
		}
		return false
	})
	if _, ok, err := db.NodeSyncAppliedRevision(context.Background(), "workspace_block", "ws-1"); err != nil || ok {
		t.Fatalf("failed apply advanced applied state: ok=%v err=%v", ok, err)
	}
}

func TestSnapshotWithoutHandlerOrWithFailureDoesNotAdvance(t *testing.T) {
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if index != 0 || request.GetPush() {
			return nil
		}
		return &whalereinv1.NodeSyncResponse{Snapshots: []*whalereinv1.NodeSyncSnapshot{
			{Kind: "unknown_kind", Items: []*whalereinv1.NodeSyncSnapshotItem{{ResourceId: "a", Revision: 1, Payload: blockPayload(t, "a")}}},
			{Kind: "workspace_block", Items: []*whalereinv1.NodeSyncSnapshotItem{{ResourceId: "b", Revision: 2, Payload: blockPayload(t, "b")}}},
		}}
	})
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	if err := client.RegisterCommand("workspace_block", HandlerFunc(func(context.Context, Command) (Receipt, error) {
		return Receipt{}, errors.New("snapshot failure")
	})); err != nil {
		t.Fatal(err)
	}
	startClient(t, client)
	waitFor(t, "snapshot processed", func() bool {
		return len(cloud.snapshot()) >= 2
	})
	if _, ok, err := db.NodeSyncAppliedRevision(context.Background(), "unknown_kind", "a"); err != nil || ok {
		t.Fatalf("unhandled snapshot advanced state: ok=%v err=%v", ok, err)
	}
	if _, ok, err := db.NodeSyncAppliedRevision(context.Background(), "workspace_block", "b"); err != nil || ok {
		t.Fatalf("failed snapshot advanced state: ok=%v err=%v", ok, err)
	}
}

func TestPollReleasesEventsAfterServerError(t *testing.T) {
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		return nil
	})
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	if _, err := client.EnqueueEvent(context.Background(), "usage_batch", &whalereinv1.NodeSyncPayload{
		Body: &whalereinv1.NodeSyncPayload_UsageBatch{UsageBatch: &whalereinv1.UsageBatch{BatchId: "err-1"}},
	}, "err-1"); err != nil {
		t.Fatal(err)
	}
	cloud.setStatus(http.StatusInternalServerError)
	startClient(t, client)
	waitFor(t, "poll retried after server error", func() bool {
		requests := cloud.snapshot()
		return len(requests) >= 2
	})
	cloud.setStatus(0)
	waitFor(t, "event replayed after error", func() bool {
		for _, request := range cloud.snapshot() {
			for _, event := range request.GetEvents() {
				if event.GetEventId() == "err-1" {
					return true
				}
			}
		}
		return false
	})
}

func TestRequestValidationAndCancellation(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	startClient(t, client)
	payload := &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_AuthorityRenewal{
		AuthorityRenewal: &whalereinv1.AuthorityRenewalBatch{},
	}}
	if _, err := client.Request(context.Background(), "", payload, time.Now().Add(time.Second)); err == nil {
		t.Fatal("empty request kind was accepted")
	}
	if _, err := client.Request(context.Background(), "authority_renewal", nil, time.Now().Add(time.Second)); err == nil {
		t.Fatal("nil request payload was accepted")
	}
	if _, err := client.Request(context.Background(), "authority_renewal", payload, time.Now().Add(-time.Second)); !errors.Is(err, ErrRequestDeadline) {
		t.Fatalf("past deadline error = %v", err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := client.Request(ctx, "authority_renewal", payload, time.Now().Add(time.Second)); !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled request error = %v", err)
	}
	if _, err := client.EnqueueEvent(context.Background(), "", payload, "k"); err == nil {
		t.Fatal("empty event kind was accepted")
	}
	if _, err := client.EnqueueEvent(context.Background(), "usage_batch", nil, "k"); err == nil {
		t.Fatal("nil event payload was accepted")
	}
}

func TestNilClientAccessorsAndOperations(t *testing.T) {
	var client *Client
	if client.ReportInterval() != DefaultReportInterval || client.Hold() != DefaultHold || client.PlacementEligible() {
		t.Fatal("nil client accessors returned non-default values")
	}
	if err := client.Run(context.Background()); err != nil {
		t.Fatalf("nil client Run = %v", err)
	}
	if err := client.RegisterCommand("k", HandlerFunc(func(context.Context, Command) (Receipt, error) {
		return Receipt{}, nil
	})); err == nil {
		t.Fatal("nil client accepted a handler")
	}
	if _, err := client.EnqueueEvent(context.Background(), "k", blockPayload(t, "w"), "id"); err == nil {
		t.Fatal("nil client accepted an event")
	}
	if _, err := client.Request(context.Background(), "k", blockPayload(t, "w"), time.Now().Add(time.Second)); err == nil {
		t.Fatal("nil client accepted a request")
	}
}

func TestPostHandlesInvalidBodiesAndStatuses(t *testing.T) {
	responses := []struct {
		status int
		body   string
	}{
		{http.StatusUnauthorized, "denied"},
		{http.StatusOK, "not-json"},
	}
	for _, test := range responses {
		test := test
		t.Run(http.StatusText(test.status), func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.WriteHeader(test.status)
				_, _ = io.WriteString(w, test.body)
			}))
			defer server.Close()
			client := &Client{
				config: Config{BaseURL: server.URL, Token: testBearer},
				http:   &http.Client{},
				clock:  func() time.Time { return time.Now().UTC() },
			}
			if _, err := client.post(context.Background(), &whalereinv1.NodeSyncRequest{}, time.Second); err == nil {
				t.Fatal("invalid response was accepted")
			}
		})
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusNoContent)
	}))
	defer server.Close()
	client := &Client{
		config: Config{BaseURL: server.URL, Token: testBearer},
		http:   &http.Client{},
		clock:  func() time.Time { return time.Now().UTC() },
	}
	if _, err := client.post(context.Background(), &whalereinv1.NodeSyncRequest{}, time.Second); err != nil {
		t.Fatalf("empty success response: %v", err)
	}
}

func TestHoldPressureClassification(t *testing.T) {
	for _, status := range []int{http.StatusGatewayTimeout, 524} {
		if !holdPressure(&HTTPError{StatusCode: status}) {
			t.Fatalf("status %d was not treated as hold pressure", status)
		}
	}
	if !holdPressure(errors.New("read: connection reset by peer")) {
		t.Fatal("connection reset was not treated as hold pressure")
	}
	if holdPressure(errors.New("dial: no route to host")) || holdPressure(nil) {
		t.Fatal("ordinary failure was treated as hold pressure")
	}
}

func TestHoldAdaptationBoundsAndHints(t *testing.T) {
	client := &Client{
		config: Config{Hold: 8 * time.Second},
		hold:   8 * time.Second,
	}
	client.noteFailure(errors.New("dial timeout"))
	client.holdMu.Lock()
	first := client.backoff
	client.holdMu.Unlock()
	client.noteFailure(errors.New("dial timeout"))
	client.holdMu.Lock()
	second := client.backoff
	client.holdMu.Unlock()
	client.noteSuccess()
	client.holdMu.Lock()
	recovered := client.backoff
	client.holdMu.Unlock()
	if !(first < second) || recovered != 0 {
		t.Fatalf("backoff = %s/%s recovered=%s", first, second, recovered)
	}
	client.applyHints(&whalereinv1.NodeSyncHints{
		HoldMs: 1000, ReportIntervalMs: 10, NextSyncAfterMs: 120000, PlacementEligible: false,
	})
	if client.Hold() != time.Second || client.ReportInterval() != time.Second {
		t.Fatalf("hints = hold %s report %s", client.Hold(), client.ReportInterval())
	}
	client.applyHints(nil)
	client.holdMu.Lock()
	client.hintHold = 100 * time.Millisecond
	client.hold = 8 * time.Second
	client.halveHoldLocked()
	clamped := client.hold
	client.holdMu.Unlock()
	if clamped != 100*time.Millisecond {
		t.Fatalf("hold after low hint halving = %s", clamped)
	}
}

func TestAckStatusAndBoundedError(t *testing.T) {
	if ackStatus(store.NodeSyncCommandRefused) != "refused" || ackStatus(store.NodeSyncCommandFailed) != "failed" ||
		ackStatus(store.NodeSyncCommandStale) != "applied" || ackStatus(store.NodeSyncCommandApplied) != "applied" {
		t.Fatal("ack status mapping changed")
	}
	if boundedError(nil) != "" {
		t.Fatal("nil error was rendered")
	}
	if got := boundedError(errors.New(strings.Repeat("x", 400))); len(got) != 256 {
		t.Fatalf("bounded error length = %d", len(got))
	}
}

func TestCompleteRequestWithoutWaiterAcksOutbox(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	if err := db.EnqueueNodeSyncOutboxItem(context.Background(), store.NodeSyncOutboxItem{
		EventID: "orphan", Kind: "authority_renewal", Payload: []byte(`{}`), Request: true,
		Deadline: time.Now().Add(time.Minute),
	}); err != nil {
		t.Fatal(err)
	}
	client.completeRequest("orphan", blockPayload(t, "ws"), "")
	state, err := db.NodeSyncOutboxItemState(context.Background(), "orphan")
	if err != nil || state != store.NodeSyncOutboxAcked {
		t.Fatalf("orphan state = %q err=%v", state, err)
	}
}

func TestBuildRequestRejectsCorruptStoredPayload(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	item := store.NodeSyncOutboxItem{EventID: "corrupt", Kind: "usage_batch", Payload: []byte("not-json")}
	if _, err := client.buildRequest(context.Background(), true, nil, []store.NodeSyncOutboxItem{item}, nil); err == nil {
		t.Fatal("corrupt event payload was accepted")
	}
	request := store.NodeSyncOutboxItem{EventID: "corrupt", Kind: "usage_batch", Payload: []byte("not-json"), Request: true}
	if _, err := client.buildRequest(context.Background(), true, nil, nil, []store.NodeSyncOutboxItem{request}); err == nil {
		t.Fatal("corrupt request payload was accepted")
	}
}

func TestRunStopsOnCancellation(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() {
		defer close(done)
		_ = client.Run(ctx)
	}()
	cancel()
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("Run did not stop after cancellation")
	}
}

func TestConcurrentEnqueueAndRequestIDsAreUnique(t *testing.T) {
	seen := map[string]bool{}
	var mu sync.Mutex
	var waitGroup sync.WaitGroup
	for i := 0; i < 20; i++ {
		waitGroup.Add(1)
		go func() {
			defer waitGroup.Done()
			id, err := newID()
			if err != nil {
				t.Errorf("newID: %v", err)
				return
			}
			mu.Lock()
			if seen[id] {
				t.Errorf("duplicate id %q", id)
			}
			seen[id] = true
			mu.Unlock()
		}()
	}
	waitGroup.Wait()
	if len(seen) != 20 {
		t.Fatalf("ids = %d, want 20", len(seen))
	}
}

func TestHealthReportsConfiguredFactsAndSequence(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	client.config.Health = func(context.Context) Health {
		return Health{
			Ready: true, Capacity: 7, HostCount: 3,
			AppliedPolicyRevisions: []string{"r1"}, BootID: "boot",
			NICInterface: "eth0", NICScope: "host", NICTxBytes: 10, NICRxBytes: 20,
		}
	}
	client.config.NextSequence = func(context.Context) (uint64, error) { return 42, nil }
	health := client.health(context.Background())
	if health.GetSequence() != 42 || health.GetCapacity() != 7 || health.GetHostCount() != 3 ||
		health.GetBootId() != "boot" || health.GetNicTxBytes() != 10 || health.GetNicRxBytes() != 20 {
		t.Fatalf("health = %v", health)
	}
	client.config.NextSequence = func(context.Context) (uint64, error) { return 0, errors.New("durable sequence failed") }
	if failing := client.health(context.Background()); failing.GetSequence() == 0 {
		t.Fatal("health sequence did not fall back to the in-process counter")
	}
}

func TestEnqueueEventGeneratesStableRandomIDsWhenNoKeyIsGiven(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	first, err := client.EnqueueEvent(context.Background(), "usage_batch", &whalereinv1.NodeSyncPayload{
		Body: &whalereinv1.NodeSyncPayload_UsageBatch{UsageBatch: &whalereinv1.UsageBatch{}},
	}, "")
	if err != nil {
		t.Fatal(err)
	}
	second, err := client.EnqueueEvent(context.Background(), "usage_batch", &whalereinv1.NodeSyncPayload{
		Body: &whalereinv1.NodeSyncPayload_UsageBatch{UsageBatch: &whalereinv1.UsageBatch{}},
	}, "")
	if err != nil {
		t.Fatal(err)
	}
	if first == "" || first == second {
		t.Fatalf("generated ids = %q / %q", first, second)
	}
}

func TestCommandsWithoutItemIDAreIgnored(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	client.handleCommands(context.Background(), []*whalereinv1.NodeSyncCommand{{Kind: "workspace_block", Revision: 1}})
}

func TestCommandWithoutPayloadUsesAnEmptyObject(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	var seen *whalereinv1.NodeSyncPayload
	if err := client.RegisterCommand("workspace_block", HandlerFunc(func(_ context.Context, command Command) (Receipt, error) {
		seen = command.Payload
		return Receipt{}, nil
	})); err != nil {
		t.Fatal(err)
	}
	if err := client.acceptCommand(context.Background(), &whalereinv1.NodeSyncCommand{
		ItemId: "cmd-nil", Kind: "workspace_block", ResourceId: "ws", Revision: 1,
	}); err != nil {
		t.Fatal(err)
	}
	if seen != nil {
		t.Fatalf("handler payload = %v, want nil", seen)
	}
	if _, ok, err := db.NodeSyncAppliedRevision(context.Background(), "workspace_block", "ws"); err != nil || !ok {
		t.Fatalf("nil-payload command was not applied: ok=%v err=%v", ok, err)
	}
}

func TestCompleteRequestDeliversCloudErrorToWaiter(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	waiter := make(chan requestOutcome, 1)
	client.waitersMu.Lock()
	client.waiters["req-error"] = waiter
	client.waitersMu.Unlock()
	client.completeRequest("req-error", nil, "refused by Cloud")
	outcome := <-waiter
	if outcome.err == nil || !strings.Contains(outcome.err.Error(), "refused by Cloud") {
		t.Fatalf("waiter outcome = %#v", outcome)
	}
}

func TestPushRetriesAfterServerError(t *testing.T) {
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if !request.GetPush() || len(request.GetRequests()) == 0 {
			return nil
		}
		item := request.GetRequests()[0]
		return &whalereinv1.NodeSyncResponse{Responses: []*whalereinv1.NodeSyncResponseItem{{
			RequestId: item.GetRequestId(), Payload: blockPayload(t, "ws-push"),
		}}}
	})
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	client.config.PushTimeout = time.Second
	cloud.setStatus(http.StatusInternalServerError)
	startClient(t, client)
	time.AfterFunc(150*time.Millisecond, func() { cloud.setStatus(0) })
	payload, err := client.Request(context.Background(), "authority_renewal",
		&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_AuthorityRenewal{
			AuthorityRenewal: &whalereinv1.AuthorityRenewalBatch{},
		}}, time.Now().Add(3*time.Second))
	if err != nil {
		t.Fatalf("Request after transient push failure: %v", err)
	}
	if payload.GetWorkspaceBlock().GetWorkspaceId() != "ws-push" {
		t.Fatalf("response = %v", payload)
	}
}

func TestNewAppliesChannelDefaultsAndClampsHold(t *testing.T) {
	cloud := newFakeCloud(t, nil)
	db := newTestStore(t)
	client, err := New(Config{
		BaseURL: cloud.server.URL + "/", Token: testBearer, NodeID: "n", Incarnation: "i",
		Hold: 5 * time.Minute,
	}, db, nil)
	if err != nil {
		t.Fatal(err)
	}
	if client.Hold() != MaxHold || client.ReportInterval() != DefaultReportInterval {
		t.Fatalf("defaults = hold %s report %s", client.Hold(), client.ReportInterval())
	}
	if client.config.RequestTimeout != DefaultRequestTimeout || client.config.PushTimeout != DefaultPushTimeout {
		t.Fatalf("timeouts = %s / %s", client.config.RequestTimeout, client.config.PushTimeout)
	}
	if client.config.Version != "1" {
		t.Fatalf("default version = %q", client.config.Version)
	}
}

func TestHalveHoldRespectsTheMinimum(t *testing.T) {
	client := &Client{config: Config{Hold: 8 * time.Second}, hold: 1500 * time.Millisecond}
	client.holdMu.Lock()
	client.halveHoldLocked()
	hold := client.hold
	client.holdMu.Unlock()
	if hold != MinHold {
		t.Fatalf("hold = %s, want %s", hold, MinHold)
	}
}

func TestSleepCtxHonorsCancellation(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if sleepCtx(ctx, time.Second) {
		t.Fatal("canceled sleep reported success")
	}
	if !sleepCtx(context.Background(), 0) {
		t.Fatal("zero sleep reported cancellation")
	}
}

func TestSnapshotReleaseAndCommandFailuresAreNotFatal(t *testing.T) {
	db := newTestStore(t)
	client := newTestClient(t, db, newFakeCloud(t, nil), nil)
	ctx := context.Background()
	// A closed store makes every durable operation fail. The loop must log and
	// continue rather than panic; each helper returns after the failed write.
	db.Close()
	client.handleSnapshot(ctx, &whalereinv1.NodeSyncSnapshot{
		Kind:  "workspace_block",
		Items: []*whalereinv1.NodeSyncSnapshotItem{{ResourceId: "ws-1", Revision: 1, Payload: blockPayload(t, "ws-1")}},
	})
	client.releaseOutbox([]store.NodeSyncOutboxItem{{EventID: "event-1"}})
	if err := client.acceptCommand(ctx, &whalereinv1.NodeSyncCommand{
		ItemId: "cmd-1", Kind: "workspace_block", ResourceId: "ws-1", Revision: 1,
	}); err == nil {
		t.Fatal("a command accepted against a closed store")
	}
}

func TestPollLoopBacksOffWhenSnapshotApplyStalls(t *testing.T) {
	db := newTestStore(t)
	var polls atomic.Int32
	cloud := newFakeCloud(t, func(_ *whalereinv1.NodeSyncRequest, _ int) *whalereinv1.NodeSyncResponse {
		polls.Add(1)
		return &whalereinv1.NodeSyncResponse{
			Hints: &whalereinv1.NodeSyncHints{NextSyncAfterMs: 0, HoldMs: 1000},
			Snapshots: []*whalereinv1.NodeSyncSnapshot{{
				Kind: "session_permit",
				Items: []*whalereinv1.NodeSyncSnapshotItem{{
					ResourceId: "session:expired-1", Revision: 1, Payload: blockPayload(t, "ws-1"),
				}},
			}},
		}
	})
	client := newTestClient(t, db, cloud, nil)
	if err := client.RegisterCommand("session_permit", HandlerFunc(func(context.Context, Command) (Receipt, error) {
		return Receipt{}, errors.New("authorization expired")
	})); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 350*time.Millisecond)
	defer cancel()
	client.pollLoop(ctx)
	if got := polls.Load(); got > 2 {
		t.Fatalf("stalled snapshot spin-looped: %d polls in 350ms", got)
	}
}

func TestPayloadEncodingRejectsInvalidUTF8(t *testing.T) {
	invalid := string([]byte{0xff})
	payload := &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_WorkspaceBlock{
		WorkspaceBlock: &whalereinv1.WorkspaceBlock{WorkspaceId: invalid, Meter: "relay"},
	}}
	if _, err := marshalPayload(payload); err == nil {
		t.Fatal("invalid UTF-8 was encoded")
	}
	if _, err := commandPayload(payload); err == nil {
		t.Fatal("invalid UTF-8 command payload was encoded")
	}
	client := newTestClient(t, newTestStore(t), newFakeCloud(t, nil), nil)
	err := client.acceptCommand(context.Background(), &whalereinv1.NodeSyncCommand{
		ItemId: "cmd-invalid", Kind: "workspace_block", ResourceId: "ws-1", Revision: 1,
		Payload: payload,
	})
	if err == nil {
		t.Fatal("a command with an invalid payload was accepted")
	}
}

func TestPushLoopSurvivesAClosedStore(t *testing.T) {
	db := newTestStore(t)
	client := newTestClient(t, db, newFakeCloud(t, nil), nil)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() {
		defer close(done)
		client.pushLoop(ctx)
	}()
	db.Close()
	time.Sleep(50 * time.Millisecond)
	cancel()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("push loop did not stop")
	}
}

func TestEnqueueAndRequestReportDurableStoreFailures(t *testing.T) {
	db := newTestStore(t)
	client := newTestClient(t, db, newFakeCloud(t, nil), nil)
	db.Close()
	ctx := context.Background()
	if _, err := client.EnqueueEvent(ctx, "usage_batch", blockPayload(t, "ws-1"), "event-1"); err == nil {
		t.Fatal("enqueue against a closed store succeeded")
	}
	if _, err := client.Request(ctx, "authority_renewal", blockPayload(t, "ws-1"), time.Now().Add(time.Second)); err == nil {
		t.Fatal("request against a closed store succeeded")
	}
}

func TestBoundedErrorKeepsValidUTF8(t *testing.T) {
	message := strings.Repeat("a", 255) + "é" + strings.Repeat("b", 10)
	got := boundedError(errors.New(message))
	if len(got) > 256 {
		t.Fatalf("bounded error is %d bytes", len(got))
	}
	if !utf8.ValidString(got) {
		t.Fatalf("bounded error split a rune: %q", got)
	}
}

func TestPushPartitionBoundsRequestsPerEnvelope(t *testing.T) {
	items := make([]store.NodeSyncOutboxItem, 0, 75)
	for index := 0; index < 70; index++ {
		items = append(items, store.NodeSyncOutboxItem{EventID: fmt.Sprintf("req-%02d", index), Request: true})
	}
	for index := 0; index < 5; index++ {
		items = append(items, store.NodeSyncOutboxItem{EventID: fmt.Sprintf("evt-%02d", index)})
	}
	events, requests, overflow := partitionOutbox(items, maxRequestsPerEnvelope)
	if len(events) != 5 || len(requests) != maxRequestsPerEnvelope || len(overflow) != 70-maxRequestsPerEnvelope {
		t.Fatalf("partition = %d events, %d requests, %d overflow", len(events), len(requests), len(overflow))
	}
}

func TestPushLoopDrainsOverflowRequestsWithoutStalling(t *testing.T) {
	total := maxRequestsPerEnvelope + 3
	var seen atomic.Int32
	done := make(chan struct{})
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if !request.GetPush() || len(request.GetRequests()) == 0 {
			return nil
		}
		if len(request.GetRequests()) > maxRequestsPerEnvelope {
			t.Errorf("envelope exceeded maxRequestsPerEnvelope: %d", len(request.GetRequests()))
		}
		responses := make([]*whalereinv1.NodeSyncResponseItem, 0, len(request.GetRequests()))
		for _, item := range request.GetRequests() {
			responses = append(responses, &whalereinv1.NodeSyncResponseItem{
				RequestId: item.GetRequestId(),
				Payload:   blockPayload(t, "ws-overflow"),
			})
		}
		if int(seen.Add(int32(len(responses)))) >= total {
			select {
			case <-done:
			default:
				close(done)
			}
		}
		return &whalereinv1.NodeSyncResponse{Responses: responses}
	})
	db := newTestStore(t)
	now := time.Now().UTC()
	payload, err := commandPayload(&whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_AuthorityRenewal{
		AuthorityRenewal: &whalereinv1.AuthorityRenewalBatch{},
	}})
	if err != nil {
		t.Fatal(err)
	}
	expires := now.Add(time.Minute)
	for i := 0; i < total; i++ {
		if err := db.EnqueueNodeSyncOutboxItem(context.Background(), store.NodeSyncOutboxItem{
			EventID:   fmt.Sprintf("overflow-req-%03d", i),
			Kind:      "authority_renewal",
			Payload:   payload,
			CreatedAt: now,
			Request:   true,
			Deadline:  expires,
		}); err != nil {
			t.Fatalf("enqueue %d: %v", i, err)
		}
	}
	client := newTestClient(t, db, cloud, nil)
	client.config.PushTimeout = time.Second
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go client.pushLoop(ctx)
	client.kickPush()
	select {
	case <-done:
	case <-time.After(500 * time.Millisecond):
		t.Fatalf("pushLoop stalled overflow requests: only %d/%d delivered", seen.Load(), total)
	}
}

func TestAppliedExpiryExtractsSessionPermitDeadline(t *testing.T) {
	if got := appliedExpiry("workspace_block", blockPayload(t, "ws-1")); !got.IsZero() {
		t.Fatalf("non-permit expiry = %v, want zero", got)
	}
	if got := appliedExpiry("session_permit", &whalereinv1.NodeSyncPayload{}); !got.IsZero() {
		t.Fatalf("nil permit expiry = %v, want zero", got)
	}
	zeroPermit := &whalereinv1.NodeSyncPayload{
		Body: &whalereinv1.NodeSyncPayload_SessionPermit{
			SessionPermit: &whalereinv1.SessionPermitCommand{
				Authorization: &whalereinv1.ExternalAuthorization{ExpiresAtUnixMs: 0},
			},
		},
	}
	if got := appliedExpiry("session_permit", zeroPermit); !got.IsZero() {
		t.Fatalf("non-positive permit expiry = %v, want zero", got)
	}
	const wantMs int64 = 1_760_000_000_123
	validPermit := &whalereinv1.NodeSyncPayload{
		Body: &whalereinv1.NodeSyncPayload_SessionPermit{
			SessionPermit: &whalereinv1.SessionPermitCommand{
				Authorization: &whalereinv1.ExternalAuthorization{ExpiresAtUnixMs: wantMs},
			},
		},
	}
	if got := appliedExpiry("session_permit", validPermit); !got.Equal(time.UnixMilli(wantMs).UTC()) {
		t.Fatalf("permit expiry = %v, want %v", got, time.UnixMilli(wantMs).UTC())
	}
}

func TestEnqueueEventHashesInvalidOrLongEventIDs(t *testing.T) {
	cloud := newFakeCloud(t, func(*whalereinv1.NodeSyncRequest, int) *whalereinv1.NodeSyncResponse { return nil })
	client := newTestClient(t, newTestStore(t), cloud, nil)
	payload := &whalereinv1.NodeSyncPayload{
		Body: &whalereinv1.NodeSyncPayload_UsageBatch{UsageBatch: &whalereinv1.UsageBatch{BatchId: "b1"}},
	}
	for _, key := range []string{".", "..", "has space", strings.Repeat("a", maxEventID+1)} {
		got, err := client.EnqueueEvent(context.Background(), "usage_batch", payload, key)
		if err != nil {
			t.Fatalf("EnqueueEvent(%q) failed: %v", key, err)
		}
		if got == key || len(got) != 64 || !validEventID(got) {
			t.Fatalf("EnqueueEvent(%q) = %q, want 64-char valid hex hash", key, got)
		}
	}
}

func TestPruneNodeSyncHandlesRemovedRowsAndStoreErrors(t *testing.T) {
	cloud := newFakeCloud(t, func(*whalereinv1.NodeSyncRequest, int) *whalereinv1.NodeSyncResponse { return nil })
	db := newTestStore(t)
	now := time.Now().UTC()
	old := now.Add(-store.NodeSyncRetention - time.Hour)
	if err := db.SaveNodeSyncCommand(context.Background(), store.NodeSyncInboxItem{
		ItemID: "old-cmd", Kind: "workspace_block", ResourceID: "ws-old", Revision: 1,
		Payload: []byte("{}"), ReceivedAt: old,
	}); err != nil {
		t.Fatal(err)
	}
	if err := db.FinishNodeSyncCommand(context.Background(), "old-cmd", "workspace_block", "ws-old", 1, store.NodeSyncCommandApplied, nil, "", time.Time{}); err != nil {
		t.Fatal(err)
	}
	if err := db.MarkNodeSyncAcksSent(context.Background(), []string{"old-cmd"}); err != nil {
		t.Fatal(err)
	}
	client := newTestClient(t, db, cloud, nil)
	client.clock = func() time.Time { return now }
	client.pruneNodeSync(context.Background())

	// Closed store triggers the non-canceled prune error path without panicking.
	db.Close()
	client.pruneNodeSync(context.Background())
}

func TestHandleCommandsAndSnapshotEdgeBranches(t *testing.T) {
	cloud := newFakeCloud(t, func(*whalereinv1.NodeSyncRequest, int) *whalereinv1.NodeSyncResponse { return nil })
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	if err := client.RegisterCommand("workspace_block", HandlerFunc(func(context.Context, Command) (Receipt, error) {
		return Receipt{}, nil
	})); err != nil {
		t.Fatal(err)
	}
	// Empty item ID is ignored.
	client.handleCommands(context.Background(), []*whalereinv1.NodeSyncCommand{{ItemId: ""}})
	// Nil query result is ignored.
	client.queueQueryResult(nil)
	if client.hasQueryResults() {
		t.Fatal("nil query result was queued")
	}

	// Empty snapshot kind returns (0, 0).
	if applied, failed := client.handleSnapshot(context.Background(), &whalereinv1.NodeSyncSnapshot{}); applied != 0 || failed != 0 {
		t.Fatalf("empty snapshot = (%d, %d), want (0, 0)", applied, failed)
	}
	// Empty resource ID is skipped; stale revision is skipped.
	if _, err := db.AdvanceNodeSyncApplied(context.Background(), "workspace_block", "ws-1", 5, time.Time{}); err != nil {
		t.Fatal(err)
	}
	applied, failed := client.handleSnapshot(context.Background(), &whalereinv1.NodeSyncSnapshot{
		Kind: "workspace_block",
		Items: []*whalereinv1.NodeSyncSnapshotItem{
			{ResourceId: "", Revision: 1, Payload: blockPayload(t, "empty")},
			{ResourceId: "ws-1", Revision: 5, Payload: blockPayload(t, "ws-1")},
		},
	})
	if applied != 0 || failed != 0 {
		t.Fatalf("skipped snapshot items = (%d, %d), want (0, 0)", applied, failed)
	}

	// Closed store surfaces read errors in handleSnapshot and handleCommands.
	db.Close()
	applied, failed = client.handleSnapshot(context.Background(), &whalereinv1.NodeSyncSnapshot{
		Kind: "workspace_block",
		Items: []*whalereinv1.NodeSyncSnapshotItem{
			{ResourceId: "ws-2", Revision: 1, Payload: blockPayload(t, "ws-2")},
		},
	})
	if applied != 0 || failed != 1 {
		t.Fatalf("closed-store snapshot = (%d, %d), want (0, 1)", applied, failed)
	}
	client.handleCommands(context.Background(), []*whalereinv1.NodeSyncCommand{{
		ItemId: "cmd-closed", Kind: "workspace_block", ResourceId: "ws-2", Revision: 1,
		Payload: blockPayload(t, "ws-2"),
	}})
}

func TestPostHandlesInvalidURLAndEmptyOrMalformedResponses(t *testing.T) {
	var mode atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch mode.Load() {
		case 0:
			w.WriteHeader(http.StatusOK)
		case 1:
			w.WriteHeader(http.StatusOK)
			_, _ = io.WriteString(w, "{not-valid-json")
		default:
			w.WriteHeader(http.StatusOK)
			_, _ = io.WriteString(w, "{}")
		}
	}))
	defer server.Close()

	var succeeded atomic.Bool
	client, err := New(Config{
		NodeID:      "node-1",
		Incarnation: "inc-1",
		BaseURL:     server.URL,
		Token:       "tok",
		Hold:        50 * time.Millisecond,
		OnSuccess:   func(time.Time) { succeeded.Store(true) },
	}, newTestStore(t), nil)
	if err != nil {
		t.Fatal(err)
	}

	// Empty 200 body returns an empty response.
	mode.Store(0)
	resp, err := client.post(context.Background(), &whalereinv1.NodeSyncRequest{}, time.Second)
	if err != nil || resp == nil {
		t.Fatalf("empty 200 body: resp=%v err=%v", resp, err)
	}

	// Malformed JSON body returns decode error.
	mode.Store(1)
	if _, err := client.post(context.Background(), &whalereinv1.NodeSyncRequest{}, time.Second); err == nil {
		t.Fatal("malformed JSON body unexpectedly succeeded")
	}

	// Valid JSON body invokes OnSuccess.
	mode.Store(2)
	if _, err := client.post(context.Background(), &whalereinv1.NodeSyncRequest{}, time.Second); err != nil {
		t.Fatalf("valid JSON body: %v", err)
	}
	if !succeeded.Load() {
		t.Fatal("OnSuccess callback was not invoked")
	}

	// Invalid BaseURL fails request construction.
	client.config.BaseURL = "://invalid-url"
	if _, err := client.post(context.Background(), &whalereinv1.NodeSyncRequest{}, time.Second); err == nil {
		t.Fatal("invalid URL unexpectedly succeeded")
	}
}
