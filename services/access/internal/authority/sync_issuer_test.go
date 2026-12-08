package authority

import (
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"sync"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	accesssync "github.com/whalerein/whalerein/services/access/internal/sync"
	"google.golang.org/protobuf/encoding/protojson"
)

type syncCloud struct {
	server   *httptest.Server
	mu       sync.Mutex
	requests []*whalereinv1.NodeSyncRequest
	respond  func(*whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int)
}

func newSyncIssuerFixture(t *testing.T, respond func(*whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int)) *SyncIssuer {
	t.Helper()
	cloud := &syncCloud{respond: respond}
	cloud.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/v1/nodes/sync" {
			http.NotFound(w, r)
			return
		}
		raw, err := io.ReadAll(r.Body)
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
		cloud.requests = append(cloud.requests, request)
		cloud.mu.Unlock()
		if !request.GetPush() || len(request.GetRequests()) == 0 {
			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, `{}`)
			return
		}
		response, status := cloud.respond(request)
		if status != 0 {
			w.WriteHeader(status)
			return
		}
		if response == nil {
			response = &whalereinv1.NodeSyncResponse{}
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
	db, err := store.Open(context.Background(), filepath.Join(t.TempDir(), "sync.db"))
	if err != nil {
		t.Fatal(err)
	}
	if err := db.MigrateSQLite(context.Background()); err != nil {
		db.Close()
		t.Fatal(err)
	}
	t.Cleanup(db.Close)
	client, err := accesssync.New(accesssync.Config{
		BaseURL: cloud.server.URL, Token: "token", NodeID: "node-a", Incarnation: "inc-1",
		Hold: 100 * time.Millisecond, RequestTimeout: 200 * time.Millisecond,
		PushTimeout: 200 * time.Millisecond,
	}, db, nil)
	if err != nil {
		t.Fatal(err)
	}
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
	return &SyncIssuer{Client: client, Timeout: time.Second}
}

func renewalRequest() *whalereinv1.AuthorityRenewalRequest {
	return &whalereinv1.AuthorityRenewalRequest{
		HostId: "host", DeviceId: "device", SessionId: "session",
		GrantGeneration: 2, RouteGeneration: 4, NodeId: "node-a",
		Incarnation: "inc-1", Environment: "test",
		SessionProofPublicKey: make([]byte, 32),
	}
}

func renewalResponse(request *whalereinv1.NodeSyncRequest, item *whalereinv1.AuthorityRenewalResponse) *whalereinv1.NodeSyncResponse {
	response := &whalereinv1.NodeSyncResponse{}
	for _, message := range request.GetRequests() {
		if message.GetKind() != accesssync.KindAuthorityRenewal {
			continue
		}
		response.Responses = append(response.Responses, &whalereinv1.NodeSyncResponseItem{
			RequestId: message.GetRequestId(),
			Payload: &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_AuthorityRenewalResponse{
				AuthorityRenewalResponse: &whalereinv1.AuthorityRenewalBatchResponse{
					Items: []*whalereinv1.AuthorityRenewalResponse{item},
				},
			}},
		})
	}
	return response
}

func TestSyncIssuerRequestsOneBatchedItem(t *testing.T) {
	var received *whalereinv1.AuthorityRenewalBatch
	issuer := newSyncIssuerFixture(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		received = request.GetRequests()[0].GetPayload().GetAuthorityRenewal()
		return renewalResponse(request, &whalereinv1.AuthorityRenewalResponse{
			Authority:              &whalereinv1.ScopedAuthority{AuthorityId: "authority-1", SessionId: "session"},
			MaximumExpiresAtUnixMs: 99,
		}), 0
	})
	permit, err := issuer.Authority(context.Background(), renewalRequest())
	if err != nil {
		t.Fatal(err)
	}
	if permit.GetAuthorityId() != "authority-1" || permit.GetSessionId() != "session" {
		t.Fatalf("permit = %#v", permit)
	}
	if len(received.GetItems()) != 1 {
		t.Fatalf("batch items = %d, want 1", len(received.GetItems()))
	}
	item := received.GetItems()[0]
	if item.GetHostId() != "host" || item.GetSessionId() != "session" ||
		item.GetGrantGeneration() != 2 || item.GetRouteGeneration() != 4 {
		t.Fatalf("renewal item = %#v", item)
	}
}

func TestSyncIssuerMapsRefusalReasonAndCode(t *testing.T) {
	issuer := newSyncIssuerFixture(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		return renewalResponse(request, &whalereinv1.AuthorityRenewalResponse{
			ErrorCode: whalereinv1.ErrorCode_policy_denied,
			Reason:    "scope is revoked",
		}), 0
	})
	_, err := issuer.Authority(context.Background(), renewalRequest())
	if err == nil {
		t.Fatal("definitive refusal was treated as success")
	}
	var refusal *RefusalError
	if !errors.As(err, &refusal) {
		t.Fatalf("error type = %T, want *RefusalError", err)
	}
	if refusal.Code != whalereinv1.ErrorCode_policy_denied || refusal.Reason != "scope is revoked" {
		t.Fatalf("refusal = %#v", refusal)
	}
	if refusal.Error() == "" {
		t.Fatal("refusal error text is empty")
	}
}

func TestSyncIssuerRejectsAnEmptyResponse(t *testing.T) {
	issuer := newSyncIssuerFixture(t, func(request *whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		return renewalResponse(request, &whalereinv1.AuthorityRenewalResponse{}), 0
	})
	if _, err := issuer.Authority(context.Background(), renewalRequest()); err == nil {
		t.Fatal("empty renewal response was accepted")
	}
}

func TestSyncIssuerTreatsTransportFailureAsTransient(t *testing.T) {
	issuer := newSyncIssuerFixture(t, func(*whalereinv1.NodeSyncRequest) (*whalereinv1.NodeSyncResponse, int) {
		return nil, http.StatusServiceUnavailable
	})
	issuer.Timeout = 100 * time.Millisecond
	_, err := issuer.Authority(context.Background(), renewalRequest())
	if !errors.Is(err, accesssync.ErrRequestDeadline) {
		t.Fatalf("transport failure = %v, want ErrRequestDeadline", err)
	}
}

func TestSyncIssuerRejectsIncompleteInput(t *testing.T) {
	var nilIssuer *SyncIssuer
	if _, err := nilIssuer.Authority(context.Background(), renewalRequest()); err == nil {
		t.Fatal("nil issuer accepted a request")
	}
	issuer := &SyncIssuer{}
	if _, err := issuer.Authority(context.Background(), nil); err == nil {
		t.Fatal("nil request was accepted")
	}
	if _, err := issuer.Authority(context.Background(), renewalRequest()); err == nil {
		t.Fatal("missing sync client was accepted")
	}
}

func TestSyncIssuerRefusalErrorText(t *testing.T) {
	for _, tc := range []struct {
		err  *RefusalError
		want string
	}{
		{nil, "authority: renewal refused"},
		{&RefusalError{}, "authority: renewal refused"},
		{&RefusalError{Reason: "scope"}, "authority: renewal refused: scope"},
		{&RefusalError{Code: whalereinv1.ErrorCode_policy_denied}, "authority: renewal refused (policy_denied)"},
	} {
		if got := tc.err.Error(); got != tc.want {
			t.Fatalf("error text = %q, want %q", got, tc.want)
		}
	}
}
