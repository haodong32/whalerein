package sync

import (
	"context"
	"errors"
	"io"
	"net/http"
	"strings"
	"sync"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"google.golang.org/protobuf/encoding/protojson"
)

func enrollmentStatusQueryPayload(hostID string) *whalereinv1.NodeSyncPayload {
	return &whalereinv1.NodeSyncPayload{Body: &whalereinv1.NodeSyncPayload_EnrollmentStatusQuery{
		EnrollmentStatusQuery: &whalereinv1.EnrollmentStatusQuery{HostId: hostID},
	}}
}

func TestRegisterQueryRejectsInvalidRegistrationAndDuplicates(t *testing.T) {
	db := newTestStore(t)
	client := newTestClient(t, db, newFakeCloud(t, nil), nil)
	handler := QueryHandlerFunc(func(context.Context, Command) (Receipt, error) { return Receipt{}, nil })
	var nilClient *Client
	if err := nilClient.RegisterQuery("enrollment_status", handler); err == nil {
		t.Fatal("nil client accepted a query handler")
	}
	if err := client.RegisterQuery("", handler); err == nil {
		t.Fatal("empty query kind was accepted")
	}
	if err := client.RegisterQuery("enrollment_status", nil); err == nil {
		t.Fatal("nil query handler was accepted")
	}
	if err := client.RegisterQuery("enrollment_status", handler); err != nil {
		t.Fatal(err)
	}
	if err := client.RegisterQuery("enrollment_status", handler); err == nil {
		t.Fatal("duplicate query kind was accepted")
	}
}

func TestPollAppliesQueriesAndSendsResultsInTheNextRequest(t *testing.T) {
	cloud := newFakeCloud(t, func(request *whalereinv1.NodeSyncRequest, index int) *whalereinv1.NodeSyncResponse {
		if index != 0 || request.GetPush() {
			return nil
		}
		return &whalereinv1.NodeSyncResponse{Queries: []*whalereinv1.NodeSyncQuery{
			{QueryId: "q-success", Kind: "enrollment_status", Payload: enrollmentStatusQueryPayload("host-1")},
			{QueryId: "q-unknown", Kind: "missing_kind"},
			{QueryId: "q-error", Kind: "device_status"},
			{QueryId: "", Kind: "enrollment_status"},
		}}
	})
	db := newTestStore(t)
	client := newTestClient(t, db, cloud, nil)
	if err := client.RegisterQuery("enrollment_status", QueryHandlerFunc(func(_ context.Context, command Command) (Receipt, error) {
		return Receipt{Payload: &whalereinv1.NodeSyncPayload{
			Body: &whalereinv1.NodeSyncPayload_EnrollmentStatusResult{
				EnrollmentStatusResult: &whalereinv1.EnrollmentStatusResult{
					HostId: command.Payload.GetEnrollmentStatusQuery().GetHostId(),
				},
			},
		}}, nil
	})); err != nil {
		t.Fatal(err)
	}
	if err := client.RegisterQuery("device_status", QueryHandlerFunc(func(context.Context, Command) (Receipt, error) {
		return Receipt{}, errors.New("device read failed")
	})); err != nil {
		t.Fatal(err)
	}
	startClient(t, client)

	waitFor(t, "query results sent", func() bool {
		for _, request := range cloud.snapshot() {
			results := map[string]*whalereinv1.NodeSyncQueryResult{}
			for _, result := range request.GetQueryResults() {
				results[result.GetQueryId()] = result
			}
			if len(results) != 3 {
				continue
			}
			if results["q-success"].GetPayload().GetEnrollmentStatusResult().GetHostId() != "host-1" {
				t.Fatalf("success payload = %#v", results["q-success"].GetPayload())
			}
			if results["q-unknown"].GetError() != ErrUnknownQueryKind.Error() {
				t.Fatalf("unknown kind error = %q", results["q-unknown"].GetError())
			}
			if results["q-error"].GetError() != "device read failed" {
				t.Fatalf("handler error = %q", results["q-error"].GetError())
			}
			return true
		}
		return false
	})
}

func TestBuildRequestCarriesPendingQueryResultsOnPush(t *testing.T) {
	client, _ := newPushTestClient(t)
	client.queueQueryResult(&whalereinv1.NodeSyncQueryResult{QueryId: "q-1"})
	request, err := client.buildRequest(context.Background(), true, nil, nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	if len(request.GetQueryResults()) != 1 || request.GetQueryResults()[0].GetQueryId() != "q-1" {
		t.Fatalf("push query results = %#v", request.GetQueryResults())
	}
	next, err := client.buildRequest(context.Background(), true, nil, nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	if len(next.GetQueryResults()) != 0 {
		t.Fatalf("query results were not drained: %#v", next.GetQueryResults())
	}
}

func TestPollRestoresQueryResultsAfterAFailedRequest(t *testing.T) {
	client, _ := newPushTestClient(t)
	if err := client.RegisterQuery("enrollment_status", QueryHandlerFunc(func(context.Context, Command) (Receipt, error) {
		return Receipt{Payload: &whalereinv1.NodeSyncPayload{
			Body: &whalereinv1.NodeSyncPayload_EnrollmentStatusResult{
				EnrollmentStatusResult: &whalereinv1.EnrollmentStatusResult{HostId: "host-1"},
			},
		}}, nil
	})); err != nil {
		t.Fatal(err)
	}
	var mu sync.Mutex
	var attempts int
	var delivered [][]*whalereinv1.NodeSyncQueryResult
	client.http.Transport = roundTripFunc(func(request *http.Request) (*http.Response, error) {
		raw, _ := io.ReadAll(request.Body)
		parsed := &whalereinv1.NodeSyncRequest{}
		if err := protojson.Unmarshal(raw, parsed); err != nil {
			t.Fatal(err)
		}
		mu.Lock()
		attempts++
		attempt := attempts
		if len(parsed.GetQueryResults()) > 0 {
			delivered = append(delivered, parsed.GetQueryResults())
		}
		mu.Unlock()
		switch attempt {
		case 1:
			body, err := protojson.Marshal(&whalereinv1.NodeSyncResponse{Queries: []*whalereinv1.NodeSyncQuery{{
				QueryId: "q-retry", Kind: "enrollment_status", Payload: enrollmentStatusQueryPayload("host-1"),
			}}})
			if err != nil {
				t.Fatal(err)
			}
			return jsonResponse(t, string(body)), nil
		case 2:
			return &http.Response{
				StatusCode: http.StatusServiceUnavailable,
				Header:     http.Header{"Content-Type": []string{"application/json"}},
				Body:       io.NopCloser(strings.NewReader("unavailable")),
			}, nil
		default:
			return jsonResponse(t, "{}"), nil
		}
	})
	startClient(t, client)

	waitFor(t, "query result retried after a failed request", func() bool {
		mu.Lock()
		defer mu.Unlock()
		if len(delivered) < 2 {
			return false
		}
		first, second := delivered[0][0], delivered[1][0]
		return first.GetQueryId() == "q-retry" && second.GetQueryId() == "q-retry"
	})
}
