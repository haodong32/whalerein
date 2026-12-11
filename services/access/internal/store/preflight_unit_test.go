package store

import (
	"context"
	"errors"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
)

func TestStoreRejectsInvalidInputsBeforeDatabaseAccess(t *testing.T) {
	ctx := context.Background()
	// A nil pool makes any accidental database access fail the test.
	s := &Store{}
	for _, tc := range []struct {
		name    string
		request Request
	}{
		{"unsupported receiver capability", Request{ClientTransportVersion: 3}},
		{"unspecified status", Request{Status: whalereinv1.OnlineStatus_online_status_unspecified}},
		{"invalid forward state", Request{Status: whalereinv1.OnlineStatus_received, ForwardState: ForwardState("invalid")}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := s.CreateRequest(ctx, tc.request); err == nil {
				t.Fatal("invalid request was accepted")
			}
		})
	}
	if accepted, err := s.ApplyHostResult(ctx, HostResultUpdate{}); accepted || err == nil {
		t.Fatal("invalid result status was accepted")
	}
	if _, err := s.EnsureHost(ctx, ""); err == nil {
		t.Fatal("missing host was accepted")
	}
	for _, tc := range []struct {
		host string
		key  []byte
	}{{"", make([]byte, 32)}, {"host", make([]byte, 31)}} {
		if err := s.SetHostAuthorizationKey(ctx, tc.host, tc.key); !errors.Is(err, ErrNotFound) {
			t.Fatal("invalid authorization key was accepted")
		}
	}
	if err := s.MarkRevocationsReplayed(ctx, "host", nil, time.Time{}, time.Time{}, nil); err != nil {
		t.Fatalf("empty acknowledgement: %v", err)
	}
	for _, limit := range []int{0, -1} {
		rows, err := s.ClaimDueRequests(ctx, time.Time{}, limit, time.Second)
		if err != nil || len(rows) != 0 {
			t.Fatal("nonpositive lease limit must not access the database")
		}
	}
	if err := s.Ping(ctx); err == nil {
		t.Fatal("missing pool was accepted")
	}
	s.Close()
}
