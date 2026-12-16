package requests

import (
	"context"
	"errors"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// SubmitReceipt admits a request and returns the public receipt.
func (s *Service) SubmitReceipt(ctx context.Context, input SubmitInput) (*whalereinv1.RequestReceipt, error) {
	row, _, err := s.Submit(ctx, input)
	if err != nil {
		return nil, clientError(err)
	}
	return &whalereinv1.RequestReceipt{
		RequestId:       row.RequestID,
		Status:          row.Status,
		CommandId:       row.CommandID,
		ExpiresAtUnixMs: row.ExpiresAt.UnixMilli(),
	}, nil
}

// ReleaseState returns the public status and only the ciphertext authorized by
// the durable release decision. A poll never renews the execution lease.
func (s *Service) ReleaseState(ctx context.Context, deviceID, sessionID, requestID string, deliveryLimitBytes int64) (*whalereinv1.RequestState, error) {
	row, err := s.Release(ctx, deviceID, sessionID, requestID, deliveryLimitBytes)
	if err != nil {
		return nil, clientError(err)
	}
	// A malformed stored reference is omitted. Release has already checked
	// readability and kept the request's status and any authorized body.
	reference, _ := decodeReference(row.ResultReference)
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

// HostForRequest returns the Host bound to this Device's request so the
// caller can authorize the current session before renewing its lease.
func (s *Service) HostForRequest(ctx context.Context, deviceID, requestID string) (string, error) {
	row, err := s.Get(ctx, deviceID, requestID)
	return row.HostID, clientError(err)
}

// RenewLease renews only the exact live request belonging to the caller.
func (s *Service) RenewLease(ctx context.Context, deviceID, sessionID, requestID string) error {
	_, err := s.Heartbeat(ctx, deviceID, sessionID, requestID)
	return clientError(err)
}

func clientError(err error) error {
	switch {
	case errors.Is(err, store.ErrNotFound):
		return errors.Join(ErrNotFound, err)
	case errors.Is(err, store.ErrConflict):
		return errors.Join(ErrConflict, err)
	case errors.Is(err, store.ErrUnavailable), errors.Is(err, store.ErrStorageFull):
		return errors.Join(ErrUnavailable, err)
	default:
		return err
	}
}
