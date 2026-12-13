// Package requestlookup serves the read-only authoritative request state.
//
// The durable HTTP submit, heartbeat and forwarding lane is retired: commands
// and queries travel over the device WebSocket, and Access no longer accepts a
// request body over HTTP. The only remaining HTTP read is the authoritative
// status/result lookup a Device performs for a request it already owns, which
// Core uses to decide the proven outcome of a foreground wait.
package requestlookup

import (
	"context"
	"errors"
	"fmt"
	"time"

	"google.golang.org/protobuf/proto"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// ErrNotFound reports an unknown request or one owned by another Device. The
// two cases are deliberately indistinguishable.
var ErrNotFound = errors.New("request not found")

// ErrExpired reports a request that never reached a terminal state before its
// deadline. Callers must treat it as a proven non-outcome, not as a live row.
var ErrExpired = errors.New("request expired")

// ErrForbidden reports a request whose ciphertext may not be released to this
// session, or whose session no longer authorizes the read.
var ErrForbidden = errors.New("request forbidden")

// Store is the single durable release decision used by the lookup.
type Store interface {
	ReleaseRequest(ctx context.Context, scope store.ReleaseScope) (store.ReleaseOutcome, error)
}

// Payloads proves a stored result reference is readable under the recorded
// scope. A nil Payloads keeps every reference withheld.
type Payloads interface {
	CheckPayload(ctx context.Context, reference *whalereinv1.PayloadReference, scope store.PayloadCheckScope) error
}

// Service answers read-only authoritative request state.
type Service struct {
	store    Store
	payloads Payloads
	revision string
	now      func() time.Time
}

// New constructs the lookup. sessionAuthority is the serving authority
// revision bound into the release decision.
func New(store Store, payloads Payloads, sessionAuthority string) *Service {
	return &Service{store: store, payloads: payloads, revision: sessionAuthority, now: time.Now}
}

// ReleaseState returns the public status and only the ciphertext authorized by
// the durable release decision. A poll never renews an execution lease and
// never resurrects an expired request.
func (s *Service) ReleaseState(ctx context.Context, deviceID, sessionID, requestID string, deliveryLimitBytes int64) (*whalereinv1.RequestState, error) {
	ctx = store.WithDeviceSessionAuthority(ctx, s.revision)
	outcome, err := s.store.ReleaseRequest(ctx, store.ReleaseScope{
		DeviceID:           deviceID,
		SessionID:          sessionID,
		RequestID:          requestID,
		DeliveryLimitBytes: deliveryLimitBytes,
	})
	if err != nil {
		if errors.Is(err, store.ErrNotFound) {
			return nil, ErrNotFound
		}
		return nil, fmt.Errorf("release request: %w", err)
	}
	row := outcome.Request
	if !outcome.SessionValid {
		return nil, ErrForbidden
	}
	if !terminalStatus(row.Status) && !s.now().Before(row.ExpiresAt) {
		return nil, ErrExpired
	}
	allowed := outcome.StampPresent && outcome.GrantActive && outcome.StampCurrent &&
		!outcome.BodiesCleared && outcome.WithinResultBound && outcome.WithinDelivery
	switch row.Kind {
	case whalereinv1.RequestKind_REQUEST_KIND_QUERY:
		// An unfenced query never releases ciphertext, including after a later
		// re-grant. A query without its stamp fails closed even when no body
		// was stored yet.
		if !allowed {
			return nil, ErrForbidden
		}
	case whalereinv1.RequestKind_REQUEST_KIND_COMMAND:
		if !allowed {
			row.ResultBody = nil
			row.ResultReference = nil
		}
	}
	reference := s.readableReference(ctx, row)
	return &whalereinv1.RequestState{
		RequestId:       row.RequestID,
		HostId:          row.HostID,
		DeviceId:        row.DeviceID,
		Status:          row.Status,
		CommandId:       row.CommandID,
		PayloadDigest:   row.PayloadDigest,
		ResultBody:      row.ResultBody,
		ResultReference: reference,
		ErrorCode:       row.ErrorCode,
		ErrorMessage:    row.ErrorMessage,
		ExpiresAtUnixMs: row.ExpiresAt.UnixMilli(),
		UpdatedAtUnixMs: row.UpdatedAt.UnixMilli(),
		ChannelId:       row.ChannelID,
	}, nil
}

// readableReference returns the stored result reference only while its exact
// object is readable under the recorded scope. An opaque reference is never
// advertised from metadata alone, and a missing payload checker withholds it.
func (s *Service) readableReference(ctx context.Context, row store.Request) *whalereinv1.PayloadReference {
	if len(row.ResultReference) == 0 || s.payloads == nil {
		return nil
	}
	var reference whalereinv1.PayloadReference
	if err := proto.Unmarshal(row.ResultReference, &reference); err != nil {
		return nil
	}
	scope := store.PayloadCheckScope{
		HostID:     row.HostID,
		DeviceID:   row.DeviceID,
		AppSession: row.DeviceSessionID,
		ChannelID:  row.ChannelID,
		RequestID:  row.RequestID,
		Purpose:    whalereinv1.PayloadPurpose_PAYLOAD_PURPOSE_RESULT,
	}
	if err := s.payloads.CheckPayload(ctx, &reference, scope); err != nil {
		return nil
	}
	return &reference
}

func terminalStatus(status whalereinv1.OnlineStatus) bool {
	switch status {
	case whalereinv1.OnlineStatus_succeeded, whalereinv1.OnlineStatus_failed,
		whalereinv1.OnlineStatus_rejected, whalereinv1.OnlineStatus_host_offline,
		whalereinv1.OnlineStatus_unknown:
		return true
	default:
		return false
	}
}
